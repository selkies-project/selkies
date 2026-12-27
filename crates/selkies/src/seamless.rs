/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's windows told to a client that shows each as a window of its own: the server's
//! half of seamless mode.
//!
//! The stream stays the one picture of the whole desktop. Beside it a client that asks is told
//! where every window lies in that picture, so it can cut each out and show it in a window of its
//! user's desktop, and it asks the window manager to act on them. Both ride the control channel
//! every transport has: the client sends the `wm` verb, a controller's
//! ([`crate::input::authority`]), and the server answers that connection alone with the system
//! action `windows`. Nothing is read or sent until a client asks.
//!
//! `wm,<json>` holds one [`WmAction`]. `set_mode` with `seamless` subscribes the connection, or
//! starts it over with a whole list where it lost its place, and any other mode ends it. The
//! others act on one window.
//!
//! `windows,<json>` holds one [`Message`]: `full` with every window, then a `delta` for what
//! changed, each numbered one past the last (`frame_seq`), so a client that misses one asks for
//! the whole list again. Rectangles are pixels of the primary display's stream and include the
//! frame the window manager draws. A window's title and class are text its program chose: they
//! are cut to [`TEXT_LIMIT`] characters and are never more than text. Where the session cannot do
//! it the message is `unavailable` with the reason: only Selkies' own window manager knows the
//! windows, so another desktop, a remote machine, and Windows have none to tell.
//!
//! The window manager is read once a [`PERIOD`] for each subscriber, rather than telling of each
//! change, because the windows that place themselves change without it: a read costs a message to
//! its thread and is compared with the last one, and an unchanged desktop sends nothing.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use log::{debug, info};
use parking_lot::Mutex;
use pixelflux::wm::{DesktopView, Extents, Rect, Request, ResizeEdge, WindowId, WindowType};
use serde::{Deserialize, Serialize};

use crate::core::{PRIMARY_DISPLAY, Role};
use crate::gamepad::ConnId;
use crate::input::InputHost;

/// How often a subscriber's windows are read: once a frame of a 60 Hz stream.
const PERIOD: Duration = Duration::from_millis(16);

/// The most windows a client is told of, the topmost ones: each may cost it a window of its own.
const WINDOW_LIMIT: usize = 128;

/// The most characters of a title or a class that are sent.
const TEXT_LIMIT: usize = 256;

/// The most connections told of the windows at a time.
const SUBSCRIBER_LIMIT: usize = 4;

/// The first number a level of the window manager's own menu is sent under, above every window's
/// and every popup's.
const MENU_IDS: u32 = 0xFFFE_0000;

/// The largest coordinate or length taken from a client, beyond any desktop.
const EXTENT_LIMIT: i32 = 65_535;

/// The window manager as this module needs it, a trait so that tests stand in a desktop.
pub trait Desktop: Send + Sync {
    /// Blocking. Every window, or `None` where no window manager of Selkies' own runs.
    fn view(&self) -> Option<DesktopView>;
    /// Blocking. Ask for something done to a window; false where it is not known.
    fn request(&self, id: WindowId, request: Request) -> bool;
    /// Blocking. Tell whether any client shows the windows apart, so that none fills a screen
    /// that is not there.
    fn apart(&self, _on: bool) {}
}

/// The window manager this server runs.
pub struct SessionDesktop;

impl Desktop for SessionDesktop {
    fn view(&self) -> Option<DesktopView> {
        crate::wm::desktop_view()
    }

    fn request(&self, id: WindowId, request: Request) -> bool {
        crate::wm::window_request(id, request)
    }

    fn apart(&self, on: bool) {
        crate::wm::shown_apart(on);
        apply_panel_seamless(on);
    }
}

/// What a client asks for.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "action", content = "data", rename_all = "snake_case")]
pub enum WmAction {
    /// How the client shows the session: `seamless` for windows of their own.
    SetMode(String),
    /// Focus and raise a window, restoring a minimized one.
    Activate(WindowId),
    Raise(WindowId),
    /// Move and size a window, its frame included, in pixels of the stream.
    Geometry {
        id: WindowId,
        rect: PixelRect,
    },
    Minimize(WindowId),
    /// Maximize a window, or restore a maximized one.
    Maximize(WindowId),
    Close(WindowId),
    /// Ask the desktop shell to place its panel on `"top"` or `"bottom"` (opposite the host OS
    /// taskbar in seamless mode).
    PanelEdge(String),
}

/// A rectangle in pixels of the primary display's stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// What a window is to the client's desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A program's window, which its user moves, focuses, and closes.
    Toplevel,
    /// A menu, a list, or a tooltip of another window.
    Popup,
    /// A window its program placed itself that is none of the known kinds.
    OverrideRedirect,
    Notification,
}

/// One window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WindowEntry {
    pub id: u32,
    pub parent: Option<u32>,
    pub kind: Kind,
    pub rect: PixelRect,
    /// A higher window lies over a lower one.
    pub z_order: u32,
    pub title: String,
    pub app_id: String,
    pub icon_hash: Option<String>,
    pub focused: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub undecorated: bool,
}

/// A move or a resize the pointer holds in the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Drag {
    pub id: WindowId,
    /// The edges a resize pulls (`top`, `bottom-left`, ...); absent for a move.
    pub edge: Option<&'static str>,
}

/// What a subscriber is sent.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Message {
    Full {
        frame_seq: u64,
        /// The primary display's width and height, which the rectangles count in.
        size: [i32; 2],
        windows: Vec<WindowEntry>,
        drag: Option<Drag>,
    },
    Delta {
        frame_seq: u64,
        upsert: Vec<WindowEntry>,
        remove: Vec<u32>,
        drag: Option<Drag>,
    },
    /// Frame-attached chop mode is active on this display's stream.
    Chop { available: bool },
    /// The mask of the picture as it stands since frame `after`, whose own came too late for it:
    /// [`AskedMasks`]. `data` is what a frame carries, in base64.
    Mask { after: u16, data: String },
    /// The session's windows are not to be had; `reason` is a key for the client to explain.
    Unavailable { reason: &'static str },
}

/// No window manager of Selkies' own runs, or it has stopped.
const NO_WINDOW_MANAGER: &str = "no_window_manager";
/// The connection shows another display than the primary one.
const SECONDARY_DISPLAY: &str = "secondary_display";
/// [`SUBSCRIBER_LIMIT`] connections are told already.
const TOO_MANY: &str = "too_many_clients";
/// The connection's transport carries no mask with its frames (WebRTC), without which a client would
/// lay an opaque picture over its user's desktop and take every click on it.
const NO_MASKS: &str = "no_frame_masks";

/// The desktop as a subscriber sees it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Scene {
    size: [i32; 2],
    windows: BTreeMap<u32, WindowEntry>,
    drag: Option<Drag>,
}

/// The primary display's place in the layout and how its logical pixels become the stream's.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    rect: Rect,
    scale: f64,
}

impl Frame {
    fn of(view: &DesktopView) -> Option<Frame> {
        let output = view
            .outputs
            .iter()
            .find(|o| o.primary)
            .or_else(|| view.outputs.first())?;
        let scale = if output.scale.is_finite() && output.scale > 0.0 {
            output.scale
        } else {
            1.0
        };
        Some(Frame {
            rect: output.rect,
            scale,
        })
    }

    fn pixels(&self, r: Rect) -> PixelRect {
        let px = |v: i32| (f64::from(v) * self.scale).round() as i32;
        let (x, y) = (r.x - self.rect.x, r.y - self.rect.y);
        PixelRect {
            x: px(x),
            y: px(y),
            w: px(x + r.w) - px(x),
            h: px(y + r.h) - px(y),
        }
    }

    fn logical(&self, r: PixelRect) -> Rect {
        let edge =
            |v: i32| (f64::from(v.clamp(-EXTENT_LIMIT, EXTENT_LIMIT)) / self.scale).round() as i32;
        let (x, y) = (edge(r.x), edge(r.y));
        Rect::new(
            x + self.rect.x,
            y + self.rect.y,
            edge(r.x.saturating_add(r.w)) - x,
            edge(r.y.saturating_add(r.h)) - y,
        )
    }
}

/// A program's text as it is sent: cut short, its control characters gone.
fn text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(TEXT_LIMIT)
        .collect()
}

/// The rectangle of the client area `frame`d by `extents`, for a rectangle that includes it.
fn client_of(frame: Rect, extents: Extents) -> Rect {
    Rect::new(
        frame.x + extents.left,
        frame.y + extents.top,
        (frame.w - extents.left - extents.right).max(1),
        (frame.h - extents.top - extents.bottom).max(1),
    )
}

/// What a client is shown of the desktop: the windows of the current virtual desktop that have
/// been drawn and reach onto the primary display, then the popups, then the levels of the window
/// manager's own menu. A panel and the wallpaper are the session's desktop, not a program's
/// window, and are left out.
fn scene(view: &DesktopView) -> Option<Scene> {
    let frame = Frame::of(view)?;
    let desktop = |kind: WindowType| matches!(kind, WindowType::Dock | WindowType::Desktop);
    let blank = |id, kind, parent, rect| WindowEntry {
        id,
        parent,
        kind,
        rect: frame.pixels(rect),
        z_order: 0,
        title: String::new(),
        app_id: String::new(),
        icon_hash: None,
        focused: false,
        minimized: false,
        maximized: false,
        fullscreen: false,
        undecorated: true,
    };
    let on_screen = |rect: Rect| !rect.intersection(&frame.rect).is_empty();
    let mut listed: Vec<WindowEntry> = view
        .windows
        .iter()
        .filter(|w| w.mapped && !w.states.hidden && !desktop(w.info.window_type))
        .filter(|w| w.states.minimized || on_screen(w.rect.grown(w.frame)))
        .map(|w| WindowEntry {
            title: text(&w.info.title),
            app_id: text(&w.info.app_id),
            focused: view.focus == Some(w.info.id),
            minimized: w.states.minimized,
            maximized: w.states.maximized,
            fullscreen: w.states.fullscreen,
            undecorated: w.frame == Extents::default(),
            ..blank(
                w.info.id,
                match w.info.window_type {
                    WindowType::Notification => Kind::Notification,
                    _ => Kind::Toplevel,
                },
                w.info.parent,
                w.rect.grown(w.frame),
            )
        })
        .collect();
    listed.extend(
        view.popups
            .iter()
            .filter(|p| !desktop(p.window_type) && on_screen(p.rect))
            .map(|p| {
                let kind = match p.window_type {
                    WindowType::Notification => Kind::Notification,
                    WindowType::Menu
                    | WindowType::DropdownMenu
                    | WindowType::PopupMenu
                    | WindowType::Tooltip
                    | WindowType::Combo => Kind::Popup,
                    _ => Kind::OverrideRedirect,
                };
                blank(p.id, kind, p.parent, p.rect)
            }),
    );
    listed.extend(
        (MENU_IDS..)
            .zip(&view.menus)
            .map(|(id, level)| blank(id, Kind::Popup, view.focus, level.rect)),
    );
    let first = listed.len().saturating_sub(WINDOW_LIMIT);
    let windows = (0u32..)
        .zip(listed.drain(first..))
        .map(|(z_order, window)| (window.id, WindowEntry { z_order, ..window }))
        .collect();
    let size = frame.pixels(frame.rect);
    Some(Scene {
        size: [size.w, size.h],
        windows,
        drag: view.drag.map(|drag| Drag {
            id: drag.window,
            edge: edge_name(drag.edge),
        }),
    })
}

/// The name an edge is sent by.
fn edge_name(edge: ResizeEdge) -> Option<&'static str> {
    Some(match edge {
        ResizeEdge::None => return None,
        ResizeEdge::Top => "top",
        ResizeEdge::Bottom => "bottom",
        ResizeEdge::Left => "left",
        ResizeEdge::Right => "right",
        ResizeEdge::TopLeft => "top-left",
        ResizeEdge::TopRight => "top-right",
        ResizeEdge::BottomLeft => "bottom-left",
        ResizeEdge::BottomRight => "bottom-right",
    })
}

/// What tells a subscriber that has `old`, or nothing yet, of `new`; `None` where nothing
/// changed. A display of another size starts over, since every rectangle counts in it.
fn message(old: Option<&Scene>, new: &Scene, frame_seq: u64) -> Option<Message> {
    let Some(old) = old.filter(|old| old.size == new.size) else {
        return Some(Message::Full {
            frame_seq,
            size: new.size,
            windows: new.windows.values().cloned().collect(),
            drag: new.drag,
        });
    };
    let upsert: Vec<WindowEntry> = new
        .windows
        .values()
        .filter(|w| old.windows.get(&w.id) != Some(w))
        .cloned()
        .collect();
    let remove: Vec<u32> = old
        .windows
        .keys()
        .filter(|id| !new.windows.contains_key(id))
        .copied()
        .collect();
    (!upsert.is_empty() || !remove.is_empty() || old.drag != new.drag).then_some(Message::Delta {
        frame_seq,
        upsert,
        remove,
        drag: new.drag,
    })
}

/// How many subscriptions run and what the window manager was last told of it.
#[derive(Default)]
struct Apart {
    count: usize,
    told: bool,
}

/// One running subscription. While any is held the window manager lays the windows out to be
/// shown apart.
struct Held {
    desktop: Arc<dyn Desktop>,
    apart: Arc<Mutex<Apart>>,
}

impl Held {
    fn new(desktop: Arc<dyn Desktop>, apart: Arc<Mutex<Apart>>) -> Held {
        apart.lock().count += 1;
        let held = Held { desktop, apart };
        held.tell();
        held
    }

    /// Tell the window manager what holds when it is reached, off the runtime's threads: a
    /// subscription that ends as another starts tells it nothing.
    fn tell(&self) {
        let (desktop, apart) = (self.desktop.clone(), self.apart.clone());
        let run = move || {
            let mut apart = apart.lock();
            let on = apart.count > 0;
            if apart.told != on {
                apart.told = on;
                desktop.apart(on);
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(run);
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.apart.lock().count -= 1;
        self.tell();
    }
}

/// One active seamless subscription on a connection.
enum Subscription {
    /// Legacy JSON window-list polling task.
    List(tokio::task::JoinHandle<()>),
    /// Frame-attached Y-X banded chop mask subscription (zero polling, multi-monitor).
    Chop {
        _held: Held,
        display_id: String,
        host: Arc<dyn InputHost>,
        conn: ConnId,
    },
}

impl Drop for Subscription {
    fn drop(&mut self) {
        match self {
            Subscription::List(task) => task.abort(),
            Subscription::Chop {
                display_id,
                host,
                conn,
                ..
            } => {
                host.set_chop(Some(*conn), display_id, false);
            }
        }
    }
}

/// The subscribed connections and the window manager they are told of.
pub struct Feed {
    desktop: Arc<dyn Desktop>,
    apart: Arc<Mutex<Apart>>,
    subscribers: Mutex<HashMap<ConnId, Subscription>>,
}

impl Feed {
    pub fn new(desktop: Arc<dyn Desktop>) -> Feed {
        Feed {
            desktop,
            apart: Arc::default(),
            subscribers: Mutex::new(HashMap::new()),
        }
    }

    /// Act on one `wm` message, already admitted, of `conn`, which shows `display_id`.
    ///
    /// The window manager's answer is awaited, so the pointer and the keys that follow on the
    /// connection meet the window as asked for.
    pub async fn handle(
        &self,
        json: &str,
        display_id: &str,
        conn: Option<ConnId>,
        host: &Arc<dyn InputHost>,
    ) -> Result<(), String> {
        let action: WmAction = serde_json::from_str(json).map_err(|e| format!("wm: {e}"))?;
        let conn = conn.ok_or("wm: no connection to answer")?;
        debug!(target: "wm", "connection {conn} asks: {action:?}");
        let (id, request) = match action {
            WmAction::SetMode(mode) => {
                if mode == "chop" {
                    self.subscribe_chop(conn, display_id, host).await;
                } else if mode == "seamless" {
                    self.subscribe(conn, display_id, host).await;
                } else {
                    self.release(conn);
                }
                return Ok(());
            }
            WmAction::PanelEdge(edge) => {
                apply_panel_edge(&edge);
                return Ok(());
            }
            WmAction::Activate(id) => (id, Request::Activate),
            WmAction::Raise(id) => (id, Request::Raise),
            WmAction::Minimize(id) => (id, Request::Minimize),
            WmAction::Close(id) => (id, Request::Close),
            WmAction::Maximize(_) | WmAction::Geometry { .. } => {
                let Some(view) = self.view().await else {
                    return Ok(());
                };
                let Some(request) = placed(&action, &view) else {
                    debug!(target: "wm", "a client asked for a window that is gone: {action:?}");
                    return Ok(());
                };
                // A maximized window takes no place of its own.
                if let (id, Request::Geometry(_)) = request
                    && view
                        .windows
                        .iter()
                        .any(|w| w.info.id == id && w.states.maximized)
                {
                    let desktop = self.desktop.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        desktop.request(id, Request::Unmaximize)
                    })
                    .await;
                }
                request
            }
        };
        let desktop = self.desktop.clone();
        let known = tokio::task::spawn_blocking(move || desktop.request(id, request))
            .await
            .unwrap_or(false);
        if !known {
            debug!(target: "wm", "a client asked for window {id}, which is gone");
        }
        Ok(())
    }

    /// End what `conn` is told, as it goes or asks for the whole picture again.
    pub fn release(&self, conn: ConnId) {
        let _ = self.subscribers.lock().remove(&conn);
    }

    /// Subscribe `conn` on any display to frame-attached Y-X banded chop masks.
    async fn subscribe_chop(&self, conn: ConnId, display_id: &str, host: &Arc<dyn InputHost>) {
        let held = Held::new(self.desktop.clone(), self.apart.clone());
        self.release(conn);
        let has_wm = self.view().await.as_ref().and_then(Frame::of).is_some();
        let mut subscribers = self.subscribers.lock();
        subscribers.retain(|_, sub| match sub {
            Subscription::List(task) => !task.is_finished(),
            Subscription::Chop { .. } => true,
        });
        let refused = if !has_wm {
            Some(NO_WINDOW_MANAGER)
        } else if subscribers.len() >= SUBSCRIBER_LIMIT {
            Some(TOO_MANY)
        } else if !host.set_chop(Some(conn), display_id, true) {
            Some(NO_MASKS)
        } else {
            None
        };
        if let Some(reason) = refused {
            info!(target: "wm", "connection {conn} ({display_id}) cannot use seamless chop: {reason}");
            send(host, conn, &Message::Unavailable { reason });
            return;
        }
        info!(target: "wm", "connection {conn} ({display_id}) streams with frame-attached seamless chop");
        apply_panel_seamless(true);
        send(host, conn, &Message::Chop { available: true });
        subscribers.insert(
            conn,
            Subscription::Chop {
                _held: held,
                display_id: display_id.to_owned(),
                host: host.clone(),
                conn,
            },
        );
    }

    async fn view(&self) -> Option<DesktopView> {
        let desktop = self.desktop.clone();
        tokio::task::spawn_blocking(move || desktop.view())
            .await
            .ok()
            .flatten()
    }

    /// Tell `conn` of the windows from here on, from the whole list, or why it cannot be.
    async fn subscribe(&self, conn: ConnId, display_id: &str, host: &Arc<dyn InputHost>) {
        // Held before the last one goes, so asking again leaves the windows as they lie.
        let held = Held::new(self.desktop.clone(), self.apart.clone());
        self.release(conn);
        let refused = if display_id != PRIMARY_DISPLAY {
            Some(SECONDARY_DISPLAY)
        } else if self.view().await.as_ref().and_then(scene).is_none() {
            Some(NO_WINDOW_MANAGER)
        } else {
            None
        };
        let mut subscribers = self.subscribers.lock();
        subscribers.retain(|_, sub| match sub {
            Subscription::List(task) => !task.is_finished(),
            Subscription::Chop { .. } => true,
        });
        let full = (subscribers.len() >= SUBSCRIBER_LIMIT).then_some(TOO_MANY);
        if let Some(reason) = refused.or(full) {
            info!(target: "wm", "connection {conn} cannot have the session's windows: {reason}");
            send(host, conn, &Message::Unavailable { reason });
            return;
        }
        info!(target: "wm", "connection {conn} shows the session's windows as its own");
        let task = tokio::spawn(tell(held, conn, host.clone()));
        subscribers.insert(conn, Subscription::List(task));
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.subscribers.get_mut().clear();
    }
}

/// How long a frame waits for its mask from the window manager.
const MASK_WAIT: Duration = Duration::from_millis(4);

/// How long no frame comes until a mask that was late for the last one is looked at again.
pub(crate) const MASK_QUIET: Duration = Duration::from_millis(100);

/// The masks of a capture that attaches none, asked of the window manager one at a time.
///
/// It answers within a fraction of a millisecond, and in two seconds at worst, while the frames
/// of everybody who watches the display stand behind the one that waits. So a frame waits only
/// [`MASK_WAIT`] and then goes without, by which a client keeps the mask it has, and the answer
/// goes with the next frame after it. Where none comes, the picture stands still under a mask of
/// before: the masks are [`stale`](Self::stale) then, and [`late`](Self::late) has the right one,
/// which is told by itself ([`late_mask`]). No frame is asked for: it would be one for everybody.
#[derive(Default)]
pub(crate) struct AskedMasks {
    asked: Option<tokio::task::JoinHandle<Option<bytes::Bytes>>>,
    /// Whether a frame came after that was asked.
    old: bool,
    /// The mask that was given last.
    given: Option<bytes::Bytes>,
    stale: bool,
}

impl AskedMasks {
    /// The mask for the next frame. `ask` blocks; it is called unless an answer is still due.
    pub(crate) async fn next(
        &mut self,
        ask: impl FnOnce() -> Option<bytes::Bytes> + Send + 'static,
    ) -> Option<bytes::Bytes> {
        self.old = self.asked.is_some();
        let mask = self.answer(ask).await?;
        self.given = Some(mask.clone());
        Some(mask)
    }

    /// Whether the last frame may have gone with a mask from before it.
    pub(crate) fn stale(&self) -> bool {
        self.stale
    }

    /// The mask, where it is another by now than the last one given, asked while no frame comes.
    pub(crate) async fn late(
        &mut self,
        ask: impl FnOnce() -> Option<bytes::Bytes> + Send + 'static,
    ) -> Option<bytes::Bytes> {
        let mask = self.answer(ask).await?;
        if self.stale || self.given.as_ref() == Some(&mask) {
            return None;
        }
        self.given = Some(mask.clone());
        Some(mask)
    }

    async fn answer(
        &mut self,
        ask: impl FnOnce() -> Option<bytes::Bytes> + Send + 'static,
    ) -> Option<bytes::Bytes> {
        self.stale = true;
        let asked = self
            .asked
            .get_or_insert_with(|| tokio::task::spawn_blocking(ask));
        let mask = tokio::time::timeout(MASK_WAIT, asked).await.ok()?;
        self.asked = None;
        self.stale = std::mem::take(&mut self.old);
        mask.ok().flatten()
    }
}

/// What tells a client of `mask`, which is that of the picture since frame `after`.
pub(crate) fn late_mask(after: u16, mask: &[u8]) -> String {
    use base64::Engine as _;
    let data = base64::engine::general_purpose::STANDARD.encode(mask);
    let message = serde_json::to_string(&Message::Mask { after, data }).unwrap_or_default();
    format!("windows,{message}")
}

/// Computes a fallback Y-X banded chop mask for `display_id` from [`crate::wm::desktop_view`]
/// when the capture backend (such as X11) does not attach one atomically inside `pixelflux`.
pub(crate) fn display_chop(display_id: &str) -> Option<bytes::Bytes> {
    let mask = view_chop(&crate::wm::desktop_view()?, display_id)?;
    mask.encode().map(bytes::Bytes::from)
}

/// The mask of what `view` has on `display_id`: each window with its frame, one that cut itself
/// to a shape as that, and the popups and menus.
fn view_chop(view: &DesktopView, display_id: &str) -> Option<pixelflux::chop::ChopMask> {
    let output_index = display_id
        .strip_prefix("display")
        .and_then(|s| s.parse::<usize>().ok())
        .and_then(|n| n.checked_sub(1))
        .unwrap_or(0);
    let output = if display_id == PRIMARY_DISPLAY {
        view.outputs
            .iter()
            .find(|o| o.primary)
            .or_else(|| view.outputs.first())?
    } else {
        view.outputs.get(output_index)?
    };
    let scale = if output.scale.is_finite() && output.scale > 0.0 {
        output.scale
    } else {
        1.0
    };
    let frame = Frame {
        rect: output.rect,
        scale,
    };
    let size = frame.pixels(frame.rect);
    let (Ok(w), Ok(h)) = (u16::try_from(size.w), u16::try_from(size.h)) else {
        return None;
    };
    let mut rects: Vec<(i32, i32, i32, i32)> = Vec::new();
    let mut push = |r: Rect| {
        if r.intersection(&frame.rect).is_empty() {
            return;
        }
        let px = frame.pixels(r);
        if px.w > 0 && px.h > 0 {
            rects.push((px.x, px.y, px.w, px.h));
        }
    };
    for win in &view.windows {
        if win.mapped
            && !win.states.hidden
            && !win.states.minimized
            && !matches!(win.info.window_type, WindowType::Desktop)
        {
            match &win.shape {
                None => push(win.rect.grown(win.frame)),
                Some(parts) => {
                    parts.iter().copied().for_each(&mut push);
                    sides(win.rect, win.frame).into_iter().for_each(&mut push);
                }
            }
        }
    }
    for popup in &view.popups {
        if !matches!(popup.window_type, WindowType::Desktop) {
            push(popup.rect);
        }
    }
    for menu in &view.menus {
        push(menu.rect);
    }
    Some(pixelflux::chop::ChopMask::from_rects(w, h, &rects))
}

/// The four sides of a frame around `client`, of which one without a width is empty.
fn sides(client: Rect, frame: Extents) -> [Rect; 4] {
    let around = client.grown(frame);
    [
        Rect::new(around.x, around.y, around.w, frame.top),
        Rect::new(around.x, client.y + client.h, around.w, frame.bottom),
        Rect::new(around.x, client.y, frame.left, client.h),
        Rect::new(client.x + client.w, client.y, frame.right, client.h),
    ]
}

/// Moves the `selkies-desktop` panel to `"top"` or `"bottom"` when requested by a seamless client
/// so the remote bar sits opposite the host OS taskbar.
#[cfg(unix)]
fn apply_panel_edge(edge: &str) {
    let pos = match edge {
        "top" => "top",
        "bottom" => "bottom",
        _ => return,
    };
    send_desktop_ipc(format!("panel-position {pos}\n"));
}

#[cfg(not(unix))]
fn apply_panel_edge(_edge: &str) {}

/// Tells `selkies-desktop` whether seamless mode is active so it forces the panel flush while
/// seamless clients are connected and restores floating when seamless ends.
#[cfg(unix)]
fn apply_panel_seamless(on: bool) {
    let line = if on {
        "panel-seamless on\n"
    } else {
        "panel-seamless off\n"
    };
    send_desktop_ipc(line.to_owned());
}

#[cfg(not(unix))]
fn apply_panel_seamless(_on: bool) {}

/// Sends a single one-line command to the running `selkies-desktop` control socket without
/// blocking the server's Tokio worker threads.
#[cfg(unix)]
fn send_desktop_ipc(line: String) {
    let Some(env) = crate::wm::session_env() else {
        return;
    };
    let Ok(path) = selkies_draw::style::desktop_socket(|name| env.get(name).map(str::to_string))
    else {
        return;
    };
    std::thread::spawn(move || {
        use std::io::Write;
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&path) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
            let _ = stream.write_all(line.as_bytes());
        }
    });
}

/// The window and the request a client's action comes to where that depends on how the window
/// stands; `None` for one that is gone. A client's rectangle includes the frame, the window
/// manager's does not.
fn placed(action: &WmAction, view: &DesktopView) -> Option<(WindowId, Request)> {
    let window = |id: WindowId| view.windows.iter().find(|w| w.info.id == id);
    match *action {
        WmAction::Maximize(id) => Some((
            id,
            if window(id)?.states.maximized {
                Request::Unmaximize
            } else {
                Request::Maximize
            },
        )),
        WmAction::Geometry { id, rect } => {
            if rect.w <= 0 || rect.h <= 0 {
                return None;
            }
            let rect = Frame::of(view)?.logical(rect);
            Some((id, Request::Geometry(client_of(rect, window(id)?.frame))))
        }
        _ => None,
    }
}

fn send(host: &Arc<dyn InputHost>, conn: ConnId, message: &Message) {
    if let Ok(json) = serde_json::to_string(message) {
        host.send_system_action(Some(conn), &format!("windows,{json}"));
    }
}

/// Tell `conn` of the windows until it is gone, no longer a controller, or the window manager
/// has ended, which it is told.
async fn tell(held: Held, conn: ConnId, host: Arc<dyn InputHost>) {
    let mut ticks = tokio::time::interval(PERIOD);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut told: Option<Scene> = None;
    let mut frame_seq = 0;
    loop {
        ticks.tick().await;
        if host.sender(Some(conn)).role != Some(Role::Controller) {
            return;
        }
        let desktop = held.desktop.clone();
        let view = tokio::task::spawn_blocking(move || desktop.view())
            .await
            .ok()
            .flatten();
        let Some(now) = view.as_ref().and_then(scene) else {
            let reason = NO_WINDOW_MANAGER;
            return send(&host, conn, &Message::Unavailable { reason });
        };
        if let Some(message) = message(told.as_ref(), &now, frame_seq + 1) {
            frame_seq += 1;
            send(&host, conn, &message);
            told = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pixelflux::wm::{
        DragView, MenuView, OutputInfo, POPUP_IDS, PopupView, States, WindowInfo, WindowView,
    };

    fn window(id: WindowId, rect: Rect) -> WindowView {
        WindowView {
            info: WindowInfo {
                id,
                title: format!("window {id}"),
                app_id: "app".into(),
                ..WindowInfo::default()
            },
            rect,
            frame: Extents {
                top: 30,
                left: 1,
                right: 1,
                bottom: 1,
            },
            mapped: true,
            ..WindowView::default()
        }
    }

    fn desktop(windows: Vec<WindowView>) -> DesktopView {
        DesktopView {
            outputs: vec![OutputInfo {
                id: 0,
                rect: Rect::new(0, 0, 1280, 720),
                workarea: Rect::new(0, 0, 1280, 690),
                scale: 1.0,
                primary: true,
            }],
            focus: windows.last().map(|w| w.info.id),
            windows,
            ..DesktopView::default()
        }
    }

    /// The panel's window covers the screen, and is cut to its bar and an open menu.
    #[test]
    fn a_window_cut_to_a_shape_masks_no_more_than_that() {
        let mut panel = window(1, Rect::new(0, 0, 1280, 720));
        panel.info.window_type = WindowType::Dock;
        panel.frame = Extents::default();
        panel.shape = Some(vec![Rect::new(0, 0, 1280, 44), Rect::new(0, 44, 200, 300)]);
        let mut dialog = window(2, Rect::new(500, 300, 100, 80));
        dialog.shape = Some(vec![Rect::new(510, 300, 80, 80)]);
        let mask = view_chop(&desktop(vec![panel, dialog]), PRIMARY_DISPLAY).expect("a mask");
        let is_in = |x: u16, y: u16| {
            let mut all = mask.iter_rects();
            all.any(|r| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y))
        };
        for (x, y, shows, what) in [
            (1000, 20, true, "the bar"),
            (100, 200, true, "its menu"),
            (900, 600, false, "the rest of the panel's window"),
            (550, 340, true, "the dialog"),
            (505, 340, false, "what the dialog cut off"),
            (505, 280, true, "the dialog's title bar"),
        ] {
            assert_eq!(is_in(x, y), shows, "{what}");
        }
    }

    fn ids(scene: &Scene) -> Vec<u32> {
        let mut windows: Vec<_> = scene.windows.values().collect();
        windows.sort_by_key(|w| w.z_order);
        windows.iter().map(|w| w.id).collect()
    }

    #[tokio::test]
    async fn a_window_manager_that_is_slow_holds_up_no_frame() {
        let mask = bytes::Bytes::from_static(b"mask");
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let mut masks = AskedMasks::default();
        let slow = {
            let mask = mask.clone();
            move || {
                wait.recv().ok()?;
                Some(mask)
            }
        };
        let begun = std::time::Instant::now();
        assert_eq!(masks.next(slow).await, None);
        for _ in 0..20 {
            let again = masks.next(|| unreachable!("one question at a time"));
            assert_eq!(again.await, None);
        }
        assert!(begun.elapsed() < Duration::from_secs(1));
        go.send(()).unwrap();
        let mut late = None;
        while late.is_none() {
            late = masks.next(|| None).await;
        }
        assert_eq!(late, Some(mask.clone()));
        assert!(masks.stale(), "the answer is from before the frame");
        while masks.stale() {
            let same = mask.clone();
            assert_eq!(masks.late(move || Some(same)).await, None);
        }
        let begun = std::time::Instant::now();
        let moved = || Some(bytes::Bytes::from_static(b"moved"));
        let told = loop {
            if let Some(mask) = masks.late(moved).await {
                break mask;
            }
            assert!(begun.elapsed() < Duration::from_secs(5));
        };
        assert_eq!(told, moved().unwrap());
        assert!(!masks.stale());
        assert_eq!(masks.late(moved).await, None, "it is told once");
        // One that never answers within a frame's wait is heard all the same
        let slow = |mask: &'static [u8]| {
            move || {
                std::thread::sleep(MASK_WAIT * 4);
                Some(bytes::Bytes::from_static(mask))
            }
        };
        assert_eq!(masks.next(slow(b"before the frame")).await, None);
        assert_eq!(masks.next(slow(b"unasked")).await, None);
        let begun = std::time::Instant::now();
        let told = loop {
            if let Some(mask) = masks.late(slow(b"after it")).await {
                break mask;
            }
            assert!(begun.elapsed() < Duration::from_secs(5));
        };
        assert_eq!(told, b"after it".as_slice());
        assert!(!masks.stale());
        assert_eq!(
            late_mask(7, b"mask"),
            r#"windows,{"kind":"mask","after":7,"data":"bWFzaw=="}"#
        );
        let now = {
            let mask = mask.clone();
            move || Some(mask)
        };
        let mut masks = AskedMasks::default();
        let mut at_once = masks.next(now).await;
        while at_once.is_none() {
            at_once = masks.next(|| None).await;
        }
        assert_eq!(at_once, Some(mask));
    }

    #[test]
    fn a_window_is_told_with_its_frame_in_pixels_of_the_stream() {
        let mut view = desktop(vec![window(1, Rect::new(101, 80, 400, 300))]);
        view.outputs[0].rect = Rect::new(100, 0, 640, 360);
        view.outputs[0].scale = 2.0;
        let scene = scene(&view).unwrap();
        assert_eq!(scene.size, [1280, 720]);
        let told = &scene.windows[&1];
        assert_eq!(
            told.rect,
            PixelRect {
                x: 0,
                y: 100,
                w: 804,
                h: 662
            }
        );
        assert!(told.focused && !told.undecorated);
        // What the client sends back names the same client area.
        let back = placed(
            &WmAction::Geometry {
                id: 1,
                rect: told.rect,
            },
            &view,
        );
        assert_eq!(
            back,
            Some((1, Request::Geometry(Rect::new(101, 80, 400, 300))))
        );
    }

    #[test]
    fn popups_and_menus_lie_over_the_windows_and_the_desktop_is_left_out() {
        let mut view = desktop(vec![
            WindowView {
                info: WindowInfo {
                    id: 9,
                    window_type: WindowType::Desktop,
                    ..WindowInfo::default()
                },
                ..window(9, Rect::new(0, 0, 1280, 720))
            },
            WindowView {
                states: States {
                    hidden: true,
                    ..States::default()
                },
                ..window(7, Rect::new(0, 0, 100, 100))
            },
            WindowView {
                mapped: false,
                ..window(8, Rect::new(0, 0, 100, 100))
            },
            window(3, Rect::new(10, 40, 100, 100)),
            window(2, Rect::new(20, 40, 100, 100)),
        ]);
        view.popups = vec![
            PopupView {
                id: POPUP_IDS + 1,
                window_type: WindowType::DropdownMenu,
                rect: Rect::new(30, 60, 80, 90),
                parent: Some(2),
            },
            PopupView {
                id: POPUP_IDS + 2,
                window_type: WindowType::Dock,
                rect: Rect::new(0, 690, 1280, 30),
                parent: None,
            },
            PopupView {
                id: POPUP_IDS + 3,
                window_type: WindowType::Notification,
                rect: Rect::new(-500, 0, 10, 10),
                parent: None,
            },
        ];
        view.menus = vec![MenuView {
            id: "client-menu".into(),
            rect: Rect::new(20, 10, 90, 200),
            entries: Vec::new(),
        }];
        let scene = scene(&view).unwrap();
        assert_eq!(ids(&scene), [3, 2, POPUP_IDS + 1, MENU_IDS]);
        assert_eq!(scene.windows[&(POPUP_IDS + 1)].kind, Kind::Popup);
        assert_eq!(scene.windows[&(POPUP_IDS + 1)].parent, Some(2));
    }

    #[test]
    fn a_change_is_told_alone_and_no_change_not_at_all() {
        let mut view = desktop(vec![
            window(1, Rect::new(10, 40, 100, 100)),
            window(2, Rect::new(20, 40, 100, 100)),
        ]);
        let first = scene(&view).unwrap();
        assert!(
            matches!(message(None, &first, 1), Some(Message::Full { windows, .. }) if windows.len() == 2)
        );
        assert_eq!(message(Some(&first), &first, 2), None);
        view.windows[1].rect.x = 25;
        view.drag = Some(DragView {
            window: 2,
            edge: ResizeEdge::None,
        });
        let moved = scene(&view).unwrap();
        let Some(Message::Delta {
            upsert,
            remove,
            drag,
            ..
        }) = message(Some(&first), &moved, 2)
        else {
            panic!("a move is a delta");
        };
        assert_eq!(upsert.iter().map(|w| w.id).collect::<Vec<_>>(), [2]);
        assert!(remove.is_empty());
        assert_eq!(drag, Some(Drag { id: 2, edge: None }));
        view.windows.remove(0);
        let gone = scene(&view).unwrap();
        assert!(
            matches!(message(Some(&moved), &gone, 3), Some(Message::Delta { remove, .. }) if remove == [1])
        );
        view.outputs[0].rect.w = 1920;
        let grown = scene(&view).unwrap();
        assert!(matches!(
            message(Some(&gone), &grown, 4),
            Some(Message::Full { .. })
        ));
    }

    #[test]
    fn what_programs_and_clients_send_is_bounded() {
        let mut long = window(1, Rect::new(10, 40, 100, 100));
        long.info.title = format!("a\u{7}{}", "\u{e9}".repeat(5000));
        let told = scene(&desktop(vec![long])).unwrap();
        assert_eq!(told.windows[&1].title.chars().count(), TEXT_LIMIT);
        assert!(!told.windows[&1].title.contains('\u{7}'));

        let many = (1..=300)
            .map(|id| window(id, Rect::new(10, 40, 100, 100)))
            .collect();
        let told = scene(&desktop(many)).unwrap();
        assert_eq!(told.windows.len(), WINDOW_LIMIT);
        assert!(told.windows.contains_key(&300) && !told.windows.contains_key(&1));

        let view = desktop(vec![window(1, Rect::new(10, 40, 100, 100))]);
        for (w, h) in [(0, 10), (10, -1)] {
            let rect = PixelRect { x: 0, y: 0, w, h };
            assert_eq!(placed(&WmAction::Geometry { id: 1, rect }, &view), None);
        }
        let rect = PixelRect {
            x: i32::MIN,
            y: i32::MAX,
            w: i32::MAX,
            h: i32::MAX,
        };
        assert!(placed(&WmAction::Geometry { id: 1, rect }, &view).is_some());
        let rect = PixelRect {
            x: 0,
            y: 0,
            w: 5,
            h: 5,
        };
        assert_eq!(placed(&WmAction::Geometry { id: 4, rect }, &view), None);
    }

    /// The wire form a client reads and writes, held here as text.
    #[test]
    fn the_messages_keep_their_form() {
        let view = desktop(vec![window(1, Rect::new(11, 70, 100, 100))]);
        let told = message(None, &scene(&view).unwrap(), 1).unwrap();
        assert_eq!(
            serde_json::to_string(&told).unwrap(),
            r#"{"kind":"full","frame_seq":1,"size":[1280,720],"windows":[{"id":1,"parent":null,"kind":"toplevel","rect":{"x":10,"y":40,"w":102,"h":131},"z_order":0,"title":"window 1","app_id":"app","icon_hash":null,"focused":true,"minimized":false,"maximized":false,"fullscreen":false,"undecorated":false}],"drag":null}"#
        );
        for (json, action) in [
            (
                r#"{"action":"set_mode","data":"seamless"}"#,
                WmAction::SetMode("seamless".into()),
            ),
            (r#"{"action":"close","data":7}"#, WmAction::Close(7)),
            (
                r#"{"action":"geometry","data":{"id":7,"rect":{"x":1,"y":2,"w":3,"h":4}}}"#,
                WmAction::Geometry {
                    id: 7,
                    rect: PixelRect {
                        x: 1,
                        y: 2,
                        w: 3,
                        h: 4,
                    },
                },
            ),
        ] {
            assert_eq!(serde_json::from_str::<WmAction>(json).unwrap(), action);
        }
    }
}
