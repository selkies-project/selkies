/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The server's half of seamless mode, in which a client lays the session's windows over its user's
//! own desktop.
//!
//! The stream stays the one picture of each display. With each frame goes the mask of what of it is
//! windows ([`pixelflux::chop`]), so that the client shows no more than those and lets clicks beside
//! them through. The client sends the `wm` verb on the control channel every transport has, a
//! controller's ([`crate::input::authority`]), and the server answers that connection alone with the
//! system action `windows`. Nothing is made until a client asks.
//!
//! `wm,<json>` holds one [`WmAction`]. `set_mode` with `chop` subscribes the connection, and any
//! other mode ends that, as does the loss of the input: the windows are the controller's to have
//! ([`Feed::withdraw`]). `windows,<json>` holds one [`Message`]. Where the session cannot do it the
//! message is `unavailable` with the reason: only Selkies' own window manager knows the windows, so
//! another desktop, a remote machine, and Windows have none to tell.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use log::{debug, info};
use parking_lot::Mutex;
use pixelflux::wm::{DesktopView, Rect, WindowType};
use serde::{Deserialize, Serialize};

use crate::core::{PRIMARY_DISPLAY, Role};
use crate::gamepad::ConnId;
use crate::input::InputHost;

/// The most connections in the mode at a time.
const SUBSCRIBER_LIMIT: usize = 4;

/// The window manager as this module needs it, a trait so that tests stand in a desktop.
pub trait Desktop: Send + Sync {
    /// Blocking. Every window, or `None` where no window manager of Selkies' own runs.
    fn view(&self) -> Option<DesktopView>;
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

    fn apart(&self, on: bool) {
        crate::wm::shown_apart(on);
        apply_panel_seamless(on);
    }
}

/// What a client asks for.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "action", content = "data", rename_all = "snake_case")]
pub enum WmAction {
    /// How the client shows the session: `chop` for its windows alone.
    SetMode(String),
    /// Ask the desktop shell to place its panel on `"top"` or `"bottom"` (opposite the host OS
    /// taskbar in seamless mode).
    PanelEdge(String),
}

/// What a subscriber is sent.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Message {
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
/// [`SUBSCRIBER_LIMIT`] connections are in the mode already.
const TOO_MANY: &str = "too_many_clients";
/// The connection watches the session and does not control it, or not any more.
const VIEWER: &str = "viewer";
/// The connection's transport carries no mask with its frames (WebRTC), without which a client would
/// lay an opaque picture over its user's desktop and take every click on it.
const NO_MASKS: &str = "no_frame_masks";

/// A display's place in the layout and how its logical pixels become the stream's.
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

    /// The left and top edge, the width, and the height of `r` in the display's pixels.
    fn pixels(&self, r: Rect) -> (i32, i32, i32, i32) {
        let px = |v: i32| (f64::from(v) * self.scale).round() as i32;
        let (x, y) = (r.x - self.rect.x, r.y - self.rect.y);
        (px(x), px(y), px(x + r.w) - px(x), px(y + r.h) - px(y))
    }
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

/// A connection whose frames carry masks.
struct Subscription {
    _held: Held,
    display_id: String,
    host: Arc<dyn InputHost>,
    conn: ConnId,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.host.set_chop(Some(self.conn), &self.display_id, false);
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
        match action {
            WmAction::SetMode(mode) if mode == "chop" => {
                self.subscribe(conn, display_id, host).await;
                // The right to it may have gone while the window manager was asked.
                let sender = host.sender(Some(conn));
                if sender.role != Some(Role::Controller) || !sender.input_authorized {
                    self.withdraw(conn);
                }
            }
            WmAction::SetMode(_) => self.release(conn),
            WmAction::PanelEdge(edge) => apply_panel_edge(&edge),
        }
        Ok(())
    }

    /// End what `conn` is told, as it goes or shows the whole picture again.
    pub fn release(&self, conn: ConnId) {
        let _ = self.subscribers.lock().remove(&conn);
    }

    /// End what `conn` is told as it may not ask for it any more, and say so: left alone, it would
    /// go on showing the windows it was told of last.
    pub fn withdraw(&self, conn: ConnId) {
        let ended = self.subscribers.lock().remove(&conn);
        if let Some(ended) = ended {
            info!(target: "wm", "connection {conn} ({}) may not have the windows any more", ended.display_id);
            send(&ended.host, conn, &Message::Unavailable { reason: VIEWER });
        }
    }

    /// Subscribe `conn` on any display to frame-attached Y-X banded chop masks.
    async fn subscribe(&self, conn: ConnId, display_id: &str, host: &Arc<dyn InputHost>) {
        let held = Held::new(self.desktop.clone(), self.apart.clone());
        self.release(conn);
        let has_wm = self.view().await.as_ref().and_then(Frame::of).is_some();
        let mut subscribers = self.subscribers.lock();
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
            Subscription {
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
    view_chop(&crate::wm::desktop_view()?, display_id).map(bytes::Bytes::from)
}

/// The mask of what `view` has on `display_id`: each window with its frame, as far as it
/// shows, the popups and menus, and the room the panel has for itself.
fn view_chop(view: &DesktopView, display_id: &str) -> Option<Vec<u8>> {
    let agent_rect = crate::display::agent_screen_rect();
    let mut user_outputs = view.outputs.iter().filter(|o| agent_rect != Some(o.rect));
    let output_index = display_id
        .strip_prefix("display")
        .and_then(|s| s.parse::<usize>().ok())
        .and_then(|n| n.checked_sub(1))
        .unwrap_or(0);
    let output = if display_id == PRIMARY_DISPLAY {
        user_outputs
            .clone()
            .find(|o| o.primary)
            .or_else(|| user_outputs.next())?
    } else {
        user_outputs.nth(output_index)?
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
    let (Ok(w), Ok(h)) = (u16::try_from(size.2), u16::try_from(size.3)) else {
        return None;
    };
    let mut rects: Vec<(i32, i32, i32, i32)> = Vec::new();
    let mut ends = Vec::new();
    let push = |rects: &mut Vec<_>, r: Rect| {
        if r.intersection(&frame.rect).is_empty() {
            return;
        }
        let px = frame.pixels(r);
        if px.2 > 0 && px.3 > 0 {
            rects.push(px);
        }
    };
    for win in &view.windows {
        if win.mapped
            && !win.states.hidden
            && !win.states.minimized
            && !matches!(win.info.window_type, WindowType::Desktop)
        {
            match &win.shape {
                None => push(&mut rects, win.rect.grown(win.frame)),
                Some(parts) => parts.iter().for_each(|part| push(&mut rects, *part)),
            }
            ends.push(rects.len());
        }
    }
    for popup in &view.popups {
        if !matches!(popup.window_type, WindowType::Desktop) {
            push(&mut rects, popup.rect);
            ends.push(rects.len());
        }
    }
    for menu in &view.menus {
        push(&mut rects, menu.rect);
        ends.push(rects.len());
    }
    let (x, y, area_w, area_h) = frame.pixels(output.workarea);
    let insets = if area_w > 0 && area_h > 0 {
        [y, size.3 - y - area_h, x, size.2 - x - area_w]
            .map(|room| u16::try_from(room.max(0)).unwrap_or(u16::MAX))
    } else {
        [0; 4]
    };
    pixelflux::chop::ChopMask::encode_shapes((w, h), &rects, &ends, insets)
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
    tell_desktop("panel-position", pos);
}

#[cfg(not(unix))]
fn apply_panel_edge(_edge: &str) {}

/// Tells `selkies-desktop` whether seamless mode is active so it forces the panel flush while
/// seamless clients are connected and restores floating when seamless ends.
#[cfg(unix)]
fn apply_panel_seamless(on: bool) {
    tell_desktop("panel-seamless", if on { "on" } else { "off" });
}

#[cfg(not(unix))]
fn apply_panel_seamless(_on: bool) {}

/// Tells the running `selkies-desktop` through its control socket what one of its settings is to be.
/// Returns at once.
#[cfg(unix)]
fn tell_desktop(setting: &'static str, value: &'static str) {
    static WISHES: std::sync::LazyLock<Arc<Wishes>> = std::sync::LazyLock::new(Arc::default);
    let Some(env) = crate::wm::session_env() else {
        return;
    };
    let Ok(path) = selkies_draw::style::desktop_socket(|name| env.get(name).map(str::to_string))
    else {
        return;
    };
    WISHES.tell(path, setting, value);
}

/// How long the desktop has to take a wish, before the next one is tried.
#[cfg(unix)]
const WISH_TAKES: Duration = Duration::from_millis(500);

/// What the desktop is still to be told. A client may ask for it as often as it likes, and a desktop
/// that hangs takes nothing: one task tells it, for as long as there is something to tell, and of each
/// setting the last wish alone.
#[cfg(unix)]
#[derive(Default)]
struct Wishes(Mutex<Waiting>);

#[cfg(unix)]
#[derive(Default)]
struct Waiting {
    wishes: std::collections::BTreeMap<&'static str, (std::path::PathBuf, &'static str)>,
    /// Whether the task runs, which takes what is put here.
    told: bool,
}

#[cfg(unix)]
impl Wishes {
    fn tell(
        self: &Arc<Self>,
        path: std::path::PathBuf,
        setting: &'static str,
        value: &'static str,
    ) {
        let mut waiting = self.0.lock();
        waiting.wishes.insert(setting, (path, value));
        if waiting.told {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            waiting.told = true;
            let wishes = Arc::clone(self);
            runtime.spawn(async move { wishes.work().await });
        }
    }

    async fn work(&self) {
        loop {
            let next = {
                let mut waiting = self.0.lock();
                let next = waiting.wishes.pop_first();
                waiting.told = next.is_some();
                next
            };
            let Some((setting, (path, value))) = next else {
                return;
            };
            let line = format!("{setting} {value}\n");
            let given = tokio::time::timeout(WISH_TAKES, give(&path, &line)).await;
            if let Err(error) = given.unwrap_or_else(|late| Err(late.into())) {
                debug!(target: "wm", "the desktop was not told {setting} {value}: {error}");
            }
        }
    }
}

/// Writes `line` to the socket at `path`.
#[cfg(unix)]
async fn give(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let mut desktop = loop {
        match tokio::net::UnixStream::connect(path).await {
            // As many as it has room for wait for it already.
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(WISH_TAKES / 20).await;
            }
            answered => break answered?,
        }
    };
    desktop.write_all(line.as_bytes()).await
}

fn send(host: &Arc<dyn InputHost>, conn: ConnId, message: &Message) {
    if let Ok(json) = serde_json::to_string(message) {
        host.send_system_action(Some(conn), &format!("windows,{json}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pixelflux::wm::{
        Extents, MenuView, OutputInfo, PopupView, States, WindowId, WindowInfo, WindowView,
    };

    /// A desktop that hangs is told by one task, and once it is back of the last wish.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_desktop_that_hangs_is_told_the_last_wish_alone() {
        use std::os::fd::AsRawFd as _;
        use tokio::io::AsyncReadExt as _;
        let dir = std::env::temp_dir().join(format!("selkies-wishes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop.sock");
        let desktop = tokio::net::UnixListener::bind(&path).unwrap();
        // SAFETY: the socket is open; one connection fills its queue from here on.
        assert_eq!(unsafe { libc::listen(desktop.as_raw_fd(), 0) }, 0);
        let first = tokio::net::UnixStream::connect(&path).await.unwrap();
        let lost = tokio::time::timeout(WISH_TAKES, give(&path, "lost\n"));
        assert!(lost.await.is_err());

        let wishes = Arc::new(Wishes::default());
        for _ in 0..500 {
            wishes.tell(path.clone(), "panel-position", "top");
            wishes.tell(path.clone(), "panel-seamless", "on");
            tokio::task::yield_now().await;
        }
        wishes.tell(path.clone(), "panel-position", "bottom");
        assert!(wishes.0.lock().wishes.len() <= 2);
        assert_eq!(Arc::strong_count(&wishes), 2, "one task tells it");

        // It is back
        drop(first);
        let mut heard = Vec::new();
        while heard
            .last()
            .is_none_or(|line| line != "panel-position bottom\n")
        {
            let (mut taken, _) = tokio::time::timeout(WISH_TAKES * 10, desktop.accept())
                .await
                .expect("the last wish")
                .unwrap();
            let mut line = String::new();
            taken.read_to_string(&mut line).await.unwrap();
            heard.push(line);
        }
        assert!(heard.len() <= 4, "{heard:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
                agent: false,
            }],
            focus: windows.last().map(|w| w.info.id),
            windows,
            ..DesktopView::default()
        }
    }

    fn mask_of(view: &DesktopView) -> pixelflux::chop::ChopMask {
        let wire = view_chop(view, PRIMARY_DISPLAY).expect("a mask");
        pixelflux::chop::ChopMask::decode(&wire).expect("a whole mask")
    }

    /// The panel's window covers the screen, and is cut to its bar and an open menu.
    #[test]
    fn a_window_cut_to_a_shape_masks_no_more_than_that() {
        let mut panel = window(1, Rect::new(0, 0, 1280, 720));
        panel.info.window_type = WindowType::Dock;
        panel.frame = Extents::default();
        panel.shape = Some(vec![Rect::new(0, 0, 1280, 44), Rect::new(0, 44, 200, 300)]);
        let mut dialog = window(2, Rect::new(500, 300, 100, 80));
        dialog.shape = Some(vec![
            Rect::new(504, 270, 92, 30),
            Rect::new(510, 300, 80, 80),
        ]);
        let mask = mask_of(&desktop(vec![panel, dialog]));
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
            (500, 271, false, "its round corner"),
        ] {
            assert_eq!(is_in(x, y), shows, "{what}");
        }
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
        while masks.stale() {
            assert_eq!(masks.late(moved).await, None, "nor by a later answer");
        }
        // One that never answers within a frame's wait is heard all the same
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let before = move || {
            wait.recv().ok()?;
            Some(bytes::Bytes::from_static(b"before the frame"))
        };
        assert_eq!(masks.next(before).await, None);
        let again = masks.next(|| unreachable!("one question at a time"));
        assert_eq!(again.await, None);
        go.send(()).unwrap();
        let after = || {
            std::thread::sleep(MASK_WAIT * 4);
            Some(bytes::Bytes::from_static(b"after it"))
        };
        let begun = std::time::Instant::now();
        let told = loop {
            if let Some(mask) = masks.late(after).await {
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
    fn a_mask_is_what_shows_of_the_display_in_its_own_pixels() {
        let mut view = desktop(vec![
            window(1, Rect::new(101, 80, 400, 200)),
            WindowView {
                info: WindowInfo {
                    window_type: WindowType::Desktop,
                    ..WindowInfo::default()
                },
                ..window(9, Rect::new(100, 0, 640, 360))
            },
            WindowView {
                states: States {
                    hidden: true,
                    ..States::default()
                },
                ..window(7, Rect::new(600, 300, 50, 50))
            },
            WindowView {
                mapped: false,
                ..window(8, Rect::new(600, 300, 50, 50))
            },
        ]);
        view.outputs[0].rect = Rect::new(100, 0, 640, 360);
        view.outputs[0].scale = 2.0;
        view.popups = vec![PopupView {
            window_type: WindowType::DropdownMenu,
            rect: Rect::new(600, 60, 80, 90),
            ..PopupView::default()
        }];
        view.menus = vec![MenuView {
            rect: Rect::new(600, 200, 90, 50),
            ..MenuView::default()
        }];
        view.outputs[0].workarea = Rect::new(100, 22, 640, 338);
        let mask = mask_of(&view);
        assert_eq!(mask.insets(), [44, 0, 0, 0], "the panel's room");
        assert_eq!((mask.width(), mask.height()), (1280, 720));
        let mut seen: Vec<_> = mask.iter_rects().map(|r| (r.x, r.y, r.w, r.h)).collect();
        seen.sort_unstable();
        let shown = pixelflux::chop::ChopMask::from_rects(
            1280,
            720,
            &[
                (0, 100, 804, 462),
                (1000, 120, 160, 180),
                (1000, 400, 180, 100),
            ],
        );
        let mut want: Vec<_> = shown.iter_rects().map(|r| (r.x, r.y, r.w, r.h)).collect();
        want.sort_unstable();
        assert_eq!(seen, want);
    }

    /// The wire form a client writes, held here as text.
    #[test]
    fn what_a_client_asks_keeps_its_form() {
        for (json, action) in [
            (
                r#"{"action":"set_mode","data":"chop"}"#,
                WmAction::SetMode("chop".into()),
            ),
            (
                r#"{"action":"panel_edge","data":"top"}"#,
                WmAction::PanelEdge("top".into()),
            ),
        ] {
            assert_eq!(serde_json::from_str::<WmAction>(json).unwrap(), action);
        }
        assert!(serde_json::from_str::<WmAction>(r#"{"action":"close","data":7}"#).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn view_chop_skips_reserved_agent_output() {
        if crate::http::testing::rerun_alone(
            "seamless::tests::view_chop_skips_reserved_agent_output",
        ) {
            return;
        }
        let agent_rect = Rect::new(3208, 1088, 1920, 1080);
        let output = |id: u32, rect: Rect, primary: bool| OutputInfo {
            id,
            rect,
            workarea: rect,
            scale: 1.0,
            primary,
            agent: false,
        };
        let view = DesktopView {
            outputs: vec![
                output(0, Rect::new(0, 0, 1920, 1080), true),
                output(1, Rect::new(1920, 0, 1280, 720), false),
                output(2, agent_rect, false),
                output(3, Rect::new(3200, 0, 1024, 768), false),
            ],
            ..DesktopView::default()
        };
        crate::display::set_agent_screen_rect(Some((3208, 1088, 1920, 1080)));
        let wire = view_chop(&view, "display3").expect("display3 mask");
        crate::display::set_agent_screen_rect(None);
        let mask = pixelflux::chop::ChopMask::decode(&wire).expect("valid mask");
        assert_eq!((mask.width(), mask.height()), (1024, 768));
    }
}
