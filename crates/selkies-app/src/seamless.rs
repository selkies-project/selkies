/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Seamless mode on the user's desktop: a borderless window for each of the session's.
//!
//! The session is sized to the monitor the client is on, and each window stands on that monitor
//! where it stands in the session, showing its own pixels ([`WindowPixels`]); the title bar in it
//! is the session's. Menus, tooltips, and notifications are windows the local window manager
//! leaves alone. The client's own window, with the whole picture and the controls, waits
//! minimized.
//!
//! Both desktops have a window manager, so every change is one side's and is told to the other
//! once:
//!
//! - A move or a resize begun in the session (its title bar or its edge pressed) is handed to the
//!   local window manager with the button still down, so the window follows the hand and not the
//!   network, and where it goes is sent as it goes.
//! - For [`SETTLE`] after a change made here, what the server says of that window's place is the
//!   answer to it and moves nothing here. Where the session settled elsewhere (it keeps a window
//!   on its screen, a terminal its cells) the size is then taken over and the difference in place
//!   is kept, so the window stays where its user put it.
//! - Any other change of place, focus, or state in the session is carried out here. What the local
//!   window manager reports of the window for [`PLACING`] after is on the way there and not its
//!   user's doing; where it then stands elsewhere it is put there once more, since a desktop may
//!   drop a place asked for while it was busy with the last, and after that left as it is.
//!
//! A local window is presented by the CPU: its pixels are kept in memory as they are, and only a
//! window whose pixels changed is presented again.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use selkies_client_core::input::{
    MOUSE_BUTTON_MIDDLE, MOUSE_BUTTON_PRIMARY, MOUSE_BUTTON_SECONDARY, Wheel, encoder,
};
use selkies_client_core::seamless::{DragEdge, Picture, RemoteDesktop, WindowPixels};
use selkies_ui::contract::{Rect, SeamlessWindowKind, SeamlessWindowMeta, WmAction};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::{
    CursorIcon, Fullscreen, ResizeDirection, Window, WindowAttributes, WindowId, WindowLevel,
};

use crate::desktop::hands::turned;
use crate::front::FrontController;

/// How long after a local change the server's word on that window counts as its answer.
const SETTLE: Duration = Duration::from_millis(700);

/// How long the local desktop has to carry out a place asked of it.
const PLACING: Duration = Duration::from_millis(400);

/// How long a window that is given the keyboard may take to appear.
const APPEARING: Duration = Duration::from_secs(2);

/// The least time between two places sent for a window that is being dragged.
const GEOMETRY_PERIOD: Duration = Duration::from_millis(16);

/// How often the windows are asked whether their user minimized them, which nothing reports.
const MINIMIZED_PERIOD: Duration = Duration::from_millis(500);

/// How deep into a window that draws its own frame its edges can be pulled, and how far along
/// them its corners reach, in logical pixels.
const EDGE: f64 = 4.0;
const CORNER: f64 = 14.0;

/// The left button in the pointer's button mask.
const LEFT: u32 = MOUSE_BUTTON_PRIMARY;

/// One window of the session on the user's desktop.
struct LocalWindow {
    window: Arc<Window>,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    pixels: WindowPixels,
    /// The window as last carried out here.
    meta: SeamlessWindowMeta,
    /// Where the window was last put or found, on the user's desktop.
    at: (i32, i32),
    /// Its size as last asked for or found.
    size: (i32, i32),
    /// How far its user has it from where the session has it.
    offset: (i32, i32),
    /// When its user last moved or sized it, until the session's answer has been taken over.
    changed: Option<Instant>,
    /// When the window was last put somewhere from here, until that has been checked, and whether
    /// it has been put there twice.
    placed: Option<Instant>,
    again: bool,
    /// A place not sent yet, and when one was last sent.
    unsent: bool,
    sent: Option<Instant>,
    minimized: bool,
    minimized_at: Instant,
    shown: bool,
    /// Whether the window has the session's pointer as it is now.
    has_cursor: bool,
    /// The edge the pointer is over ([`LocalWindow::edge_at`]).
    edge: Option<DragEdge>,
}

impl LocalWindow {
    fn is_popup(&self) -> bool {
        is_popup(self.meta.kind)
    }

    /// The edge under a point of the window that pulls it to another size here. A program that
    /// draws its own frame has its edges in the shadow around it, which is not shown, so the rim
    /// of the window stands in for them; one framed by the session has them in the picture.
    fn edge_at(&self, x: f64, y: f64) -> Option<DragEdge> {
        let meta = &self.meta;
        if self.is_popup() || !meta.undecorated || meta.maximized || meta.fullscreen {
            return None;
        }
        edge_at(
            (x, y),
            (f64::from(self.size.0), f64::from(self.size.1)),
            self.window.scale_factor(),
        )
    }

    /// Notes where the window stands; anywhere but where it was put is its user's doing.
    fn moved(&mut self, at: (i32, i32), origin: (i32, i32), now: Instant) {
        if self.at == at
            || self.is_popup()
            || !self.shown
            || self.meta.fullscreen
            || self.minimized
            || self.placed.is_some()
        {
            return;
        }
        self.found(at, origin);
        self.changed = Some(now);
        self.unsent = true;
    }

    /// Takes where the window stands as it is.
    fn found(&mut self, at: (i32, i32), origin: (i32, i32)) {
        self.at = at;
        self.offset = (
            at.0 - origin.0 - self.meta.rect.x,
            at.1 - origin.1 - self.meta.rect.y,
        );
    }

    /// Puts the window where it is to be.
    fn put(&mut self, now: Instant) {
        self.placed = Some(now);
        self.window
            .set_outer_position(PhysicalPosition::new(self.at.0, self.at.1));
        if !self.meta.fullscreen {
            let size = Rect::new(0, 0, self.size.0, self.size.1);
            let _ = self.window.request_inner_size(physical(size));
        }
    }

    /// Looks where the window stands once the desktop has had the time to put it there.
    fn check(&mut self, origin: (i32, i32), now: Instant) {
        if !self
            .placed
            .is_some_and(|at| now.saturating_duration_since(at) >= PLACING)
        {
            return;
        }
        self.placed = None;
        if self.is_popup() || !self.shown || self.minimized || self.meta.fullscreen {
            return;
        }
        let Ok(at) = self.window.outer_position() else {
            return;
        };
        let size = whole(self.window.inner_size());
        if (at.x, at.y) == self.at && size == self.size {
            return;
        }
        if !std::mem::replace(&mut self.again, true) {
            self.put(now);
            return;
        }
        // The desktop has it otherwise, which the session is told as any other place.
        self.found((at.x, at.y), origin);
        self.size = size;
        self.changed = Some(now);
        self.unsent = true;
    }

    /// Presents the window's pixels. While the window is larger than what is known of it, as it
    /// is while its user pulls it larger, the rest is plain.
    fn present(&mut self) {
        let size = self.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };
        if self.surface.resize(width, height).is_err() {
            return;
        }
        let Ok(mut buffer) = self.surface.buffer_mut() else {
            return;
        };
        let (w, _, pixels) = self.pixels.pixels();
        let (Ok(from), Ok(to)) = (usize::try_from(w), usize::try_from(size.width)) else {
            return;
        };
        let shared = from.min(to);
        let mut rows = pixels.chunks_exact(from.max(1));
        for line in buffer.chunks_exact_mut(to) {
            match rows.next() {
                Some(row) => {
                    line[..shared].copy_from_slice(&row[..shared]);
                    line[shared..].fill(0);
                }
                None => line.fill(0),
            }
        }
        self.window.pre_present_notify();
        if let Err(error) = buffer.present() {
            log::debug!(target: "desktop", "a window was not presented: {error}");
        }
    }
}

const fn is_popup(kind: SeamlessWindowKind) -> bool {
    !matches!(kind, SeamlessWindowKind::Toplevel)
}

/// The session's windows on the user's desktop, from the first list to the end of the mode.
pub struct SeamlessHost {
    context: softbuffer::Context<Arc<Window>>,
    windows: HashMap<u32, LocalWindow>,
    ids: HashMap<WindowId, u32>,
    /// The corner of the monitor the session is laid over.
    origin: (i32, i32),
    /// The list and the picture last carried out.
    revision: u64,
    pictures: u64,
    /// The window of ours with the keyboard, and the one the session has it on.
    focus: Option<u32>,
    remote_focus: Option<u32>,
    /// The window to be given the keyboard, and since when.
    focus_due: Option<(u32, Instant)>,
    /// When focus was last asked of the session, whose answer moves none here.
    focus_asked: Option<Instant>,
    /// The buttons held over our windows, and the pointer in the session.
    buttons: u32,
    pointer: (i32, i32),
    wheel: Wheel,
    /// Whether the drag the session tells of has been handed to the local window manager.
    drag_taken: bool,
    minimized_checked: Instant,
    /// The picture with its lossless tiles, reused.
    merged: Vec<u8>,
}

impl SeamlessHost {
    /// Lays the session over the monitor `primary` is on. The session is asked for that
    /// monitor's size, and the client's own window put away.
    pub fn new(primary: &Arc<Window>, front: &FrontController) -> Result<Self, String> {
        let context =
            softbuffer::Context::new(Arc::clone(primary)).map_err(|error| error.to_string())?;
        let monitor = primary
            .current_monitor()
            .or_else(|| primary.available_monitors().next())
            .ok_or("no monitor")?;
        let origin = monitor.position();
        let size = monitor.size();
        front.send_control(encoder::resize(size.width & !1, size.height & !1));
        primary.set_minimized(true);
        let now = Instant::now();
        Ok(Self {
            context,
            windows: HashMap::new(),
            ids: HashMap::new(),
            origin: (origin.x, origin.y),
            revision: front.seamless.revision.wrapping_sub(1),
            pictures: front.pictures.wrapping_sub(1),
            focus: None,
            remote_focus: None,
            focus_due: None,
            focus_asked: None,
            buttons: 0,
            pointer: (0, 0),
            wheel: Wheel::default(),
            drag_taken: false,
            minimized_checked: now,
            merged: Vec::new(),
        })
    }

    /// Whether one of the session's windows has the keyboard.
    pub fn has_focus(&self) -> bool {
        self.windows.values().any(|local| local.window.has_focus())
    }

    /// Whether `id` is a window of the session's.
    pub fn owns(&self, id: WindowId) -> bool {
        self.ids.contains_key(&id)
    }

    /// Notes that the session's pointer has another shape.
    pub fn cursor_changed(&mut self) {
        for local in self.windows.values_mut() {
            local.has_cursor = false;
        }
    }

    /// Has `apply` give the pointer's shape to every window that lacks it.
    pub fn set_cursor(&mut self, apply: impl Fn(&Window)) {
        for local in self
            .windows
            .values_mut()
            .filter(|w| !w.has_cursor && w.edge.is_none())
        {
            local.has_cursor = true;
            apply(&local.window);
        }
    }

    /// Carries out what has changed in the session and sends what has changed here.
    pub fn update(&mut self, event_loop: &ActiveEventLoop, front: &mut FrontController) {
        let now = Instant::now();
        if self.revision != front.seamless.revision {
            self.revision = front.seamless.revision;
            // The list is lent out of the controller, which `follow` needs for its answers.
            if let Some(desktop) = front.seamless.desktop.take() {
                self.follow(event_loop, front, &desktop, now);
                front.seamless.desktop = Some(desktop);
            }
        }
        if self.pictures != front.pictures || self.windows.values().any(|w| w.pixels.waits()) {
            self.pictures = front.pictures;
            self.cut(front, now);
        }
        self.settle(front, now);
        self.give_focus(now);
        if now.saturating_duration_since(self.minimized_checked) >= MINIMIZED_PERIOD {
            self.minimized_checked = now;
            self.report_minimized(front, now);
        }
    }

    /// Opens, changes, and closes windows as the list says.
    fn follow(
        &mut self,
        event_loop: &ActiveEventLoop,
        front: &FrontController,
        desktop: &RemoteDesktop,
        now: Instant,
    ) {
        self.windows.retain(|id, _| desktop.window(*id).is_some());
        self.ids.retain(|_, id| desktop.window(*id).is_some());
        if self.focus.is_some_and(|id| desktop.window(id).is_none()) {
            self.focus = None;
        }
        self.follow_drag(front, desktop, now);
        for meta in desktop.stacked() {
            if self.windows.contains_key(&meta.id) {
                self.change(meta, now);
            } else {
                self.open(event_loop, front, meta, now);
            }
        }
        self.follow_focus(desktop.focus(), now);
    }

    /// Where a popup's parent, or a window itself, stands apart from where the session has it.
    fn offset_of(&self, meta: &SeamlessWindowMeta) -> (i32, i32) {
        let from = if is_popup(meta.kind) {
            meta.parent
        } else {
            Some(meta.id)
        };
        from.and_then(|id| self.windows.get(&id))
            .map_or((0, 0), |w| w.offset)
    }

    fn place(&self, meta: &SeamlessWindowMeta) -> (i32, i32) {
        let offset = self.offset_of(meta);
        (
            self.origin.0 + meta.rect.x + offset.0,
            self.origin.1 + meta.rect.y + offset.1,
        )
    }

    fn open(
        &mut self,
        event_loop: &ActiveEventLoop,
        front: &FrontController,
        meta: &SeamlessWindowMeta,
        now: Instant,
    ) {
        if meta.minimized && is_popup(meta.kind) {
            return;
        }
        let at = self.place(meta);
        let attributes = attributes(meta)
            .with_position(PhysicalPosition::new(at.0, at.1))
            .with_inner_size(physical(meta.rect));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                log::warn!(target: "desktop", "no window for one of the session's: {error}");
                return;
            }
        };
        let surface = match softbuffer::Surface::new(&self.context, Arc::clone(&window)) {
            Ok(surface) => surface,
            Err(error) => {
                log::warn!(target: "desktop", "nothing to draw a window with: {error}");
                return;
            }
        };
        let picture = front
            .latest_video
            .as_ref()
            .and_then(|f| Picture::new(f.pixels(), f.width, f.height));
        self.ids.insert(window.id(), meta.id);
        self.windows.insert(
            meta.id,
            LocalWindow {
                window,
                surface,
                pixels: WindowPixels::new(meta.rect, picture, now),
                meta: meta.clone(),
                at,
                size: (meta.rect.w, meta.rect.h),
                offset: (0, 0),
                changed: None,
                placed: Some(now),
                again: true,
                unsent: false,
                sent: None,
                minimized: false,
                minimized_at: now,
                shown: false,
                has_cursor: false,
                edge: None,
            },
        );
    }

    fn change(&mut self, meta: &SeamlessWindowMeta, now: Instant) {
        let target = self.place(meta);
        let Some(local) = self.windows.get_mut(&meta.id) else {
            return;
        };
        if local.meta == *meta {
            return;
        }
        let before = std::mem::replace(&mut local.meta, meta.clone());
        if before.title != meta.title {
            local.window.set_title(&meta.title);
        }
        if before.minimized != meta.minimized && local.minimized != meta.minimized {
            local.minimized = meta.minimized;
            local.minimized_at = now;
            local.window.set_minimized(meta.minimized);
        }
        if before.fullscreen != meta.fullscreen {
            local
                .window
                .set_fullscreen(meta.fullscreen.then_some(Fullscreen::Borderless(None)));
        }
        if before.rect == meta.rect {
            return;
        }
        local.pixels.tell(meta.rect, now);
        if local.changed.is_some() {
            return;
        }
        // The session moved it by itself, so it stands where the session has it again.
        let target = if local.is_popup() {
            target
        } else {
            let offset = std::mem::take(&mut local.offset);
            (target.0 - offset.0, target.1 - offset.1)
        };
        let size = (meta.rect.w, meta.rect.h);
        if local.at != target || local.size != size {
            (local.at, local.size, local.again) = (target, size, false);
            local.put(now);
        }
    }

    /// Gives the keyboard to the window the session gave it to, unless the session is only
    /// answering what was asked from here, or the user is in another program.
    fn follow_focus(&mut self, focus: Option<u32>, now: Instant) {
        if self.remote_focus == focus {
            return;
        }
        self.remote_focus = focus;
        let asked = self
            .focus_asked
            .is_some_and(|at| now.saturating_duration_since(at) < SETTLE);
        if asked || self.focus.is_none() || self.focus == focus {
            return;
        }
        self.focus_due = focus.map(|id| (id, now));
    }

    /// Gives the keyboard to the window due for it, once it is there to take it.
    fn give_focus(&mut self, now: Instant) {
        let Some((id, since)) = self.focus_due else {
            return;
        };
        let due = self.focus != Some(id) && now.saturating_duration_since(since) < APPEARING;
        let Some(local) = self.windows.get(&id).filter(|_| due) else {
            self.focus_due = None;
            return;
        };
        if local.shown {
            local.window.focus_window();
        }
    }

    /// Hands a drag begun in the session to the local window manager. The session is told that
    /// the button is up first, which ends the drag there.
    fn follow_drag(&mut self, front: &FrontController, desktop: &RemoteDesktop, now: Instant) {
        let Some(drag) = desktop.drag() else {
            self.drag_taken = false;
            return;
        };
        if self.drag_taken || self.buttons & LEFT == 0 {
            return;
        }
        let Some(local) = self.windows.get_mut(&drag.id) else {
            return;
        };
        // From here on the window's place is its user's: what the session made of the drag so far
        // is no order to follow.
        local.placed = None;
        local.changed = Some(now);
        self.drag_taken = true;
        self.buttons &= !LEFT;
        let (x, y) = self.pointer;
        front.send_control(encoder::mouse_absolute(x, y, self.buttons, 0));
        let taken = match drag.edge {
            None => local.window.drag_window(),
            Some(edge) => local.window.drag_resize_window(direction(edge)),
        };
        if let Err(error) = taken {
            log::debug!(target: "desktop", "the desktop takes no drag: {error}");
        }
    }

    /// Takes every window's pixels from the newest picture and presents what changed.
    fn cut(&mut self, front: &FrontController, now: Instant) {
        let Some(frame) = front.latest_video.as_ref() else {
            return;
        };
        let overlaid = front.still_overlay.has_active_overlay() && {
            self.merged.clear();
            self.merged.extend_from_slice(frame.pixels());
            front
                .still_overlay
                .composite_onto(&mut self.merged, frame.width, frame.height)
                .is_ok()
        };
        let rgba = if overlaid {
            &self.merged
        } else {
            frame.pixels()
        };
        let Some(picture) = Picture::new(rgba, frame.width, frame.height) else {
            return;
        };
        let mut order: Vec<(u32, u32)> = self
            .windows
            .iter()
            .filter(|(_, w)| !w.meta.minimized)
            .map(|(id, w)| (w.meta.z_order, *id))
            .collect();
        order.sort_unstable_by(|a, b| b.cmp(a));
        // Top first: what lies over a window is where the picture holds it and where it is told.
        let mut covers: Vec<Rect> = Vec::with_capacity(order.len() * 2);
        for (_, id) in order {
            let Some(local) = self.windows.get_mut(&id) else {
                continue;
            };
            local.pixels.find(picture, now);
            let changed = local.pixels.take(picture, &covers);
            covers.push(local.pixels.cut());
            if local.pixels.waits() {
                covers.push(local.meta.rect);
            }
            if !local.shown && local.pixels.seen() {
                local.shown = true;
                local.window.set_visible(true);
                local.window.request_redraw();
            } else if changed && local.shown {
                local.window.request_redraw();
            }
        }
        // One that is minimized from the start has no picture to wait for.
        for local in self.windows.values_mut() {
            if local.meta.minimized && !local.shown {
                local.shown = true;
                local.minimized = true;
                local.minimized_at = now;
                local.window.set_visible(true);
                local.window.set_minimized(true);
            }
        }
    }

    /// Sends the places dragged windows have come to, and takes over what the session made of
    /// them once it has had the time to answer.
    fn settle(&mut self, front: &FrontController, now: Instant) {
        let origin = self.origin;
        for local in self.windows.values_mut() {
            local.check(origin, now);
            let Some(changed) = local.changed else {
                continue;
            };
            let due = local
                .sent
                .is_none_or(|sent| now.saturating_duration_since(sent) >= GEOMETRY_PERIOD);
            if local.unsent && due {
                local.unsent = false;
                local.sent = Some(now);
                front.send_wm_action(WmAction::Geometry {
                    id: local.meta.id,
                    rect: Rect::new(
                        local.at.0 - origin.0,
                        local.at.1 - origin.1,
                        local.size.0,
                        local.size.1,
                    ),
                });
            }
            if now.saturating_duration_since(changed) < SETTLE {
                continue;
            }
            local.changed = None;
            let rect = local.meta.rect;
            local.offset = (
                local.at.0 - origin.0 - rect.x,
                local.at.1 - origin.1 - rect.y,
            );
            if local.size != (rect.w, rect.h) && !local.meta.fullscreen {
                (local.size, local.again) = ((rect.w, rect.h), false);
                local.put(now);
            }
        }
    }

    /// Tells the session of windows their user minimized or brought back.
    fn report_minimized(&mut self, front: &FrontController, now: Instant) {
        for local in self.windows.values_mut() {
            if local.is_popup()
                || !local.shown
                || now.saturating_duration_since(local.minimized_at) < SETTLE
            {
                continue;
            }
            let Some(minimized) = local.window.is_minimized() else {
                continue;
            };
            if minimized == local.minimized {
                continue;
            }
            local.minimized = minimized;
            local.minimized_at = now;
            if minimized {
                front.send_wm_action(WmAction::Minimize(local.meta.id));
            } else {
                front.send_wm_action(WmAction::Activate(local.meta.id));
                self.focus_asked = Some(now);
            }
        }
    }

    /// Ends the mode: the session's windows go, and the client's own is brought back.
    pub fn end(self, primary: &Window) {
        drop(self.windows);
        primary.set_minimized(false);
        primary.focus_window();
    }

    /// Acts on an event of one of the session's windows. The keyboard's events are the caller's.
    pub fn event(&mut self, id: WindowId, event: &WindowEvent, front: &mut FrontController) {
        let Some(id) = self.ids.get(&id).copied() else {
            return;
        };
        let now = Instant::now();
        let origin = self.origin;
        let Some(local) = self.windows.get_mut(&id) else {
            return;
        };
        match event {
            WindowEvent::RedrawRequested => local.present(),
            WindowEvent::CloseRequested => front.send_wm_action(WmAction::Close(id)),
            WindowEvent::Moved(position) => local.moved((position.x, position.y), origin, now),
            WindowEvent::Resized(size) => {
                let size = whole(*size);
                local.window.request_redraw();
                if local.size != size
                    && size.0 > 0
                    && size.1 > 0
                    && !local.is_popup()
                    && local.shown
                    && !local.meta.fullscreen
                    && local.placed.is_none()
                {
                    local.size = size;
                    local.changed = Some(now);
                    local.unsent = true;
                }
                // A desktop that moves and sizes a window at once may report the size alone.
                if let Ok(position) = local.window.outer_position() {
                    local.moved((position.x, position.y), origin, now);
                }
            }
            WindowEvent::Focused(true) => {
                self.focus = Some(id);
                self.focus_due = None;
                if self.remote_focus != Some(id) || local.meta.minimized {
                    self.focus_asked = Some(now);
                    self.remote_focus = Some(id);
                    front.send_wm_action(WmAction::Activate(id));
                }
            }
            WindowEvent::Focused(false) => {
                if self.focus == Some(id) {
                    self.focus = None;
                }
                let release = front
                    .grab
                    .on_focus_lost()
                    .unwrap_or_else(encoder::key_release_all);
                front.send_control(release);
            }
            WindowEvent::CursorMoved { position, .. } => {
                let edge = local
                    .edge_at(position.x, position.y)
                    .filter(|_| self.buttons == 0);
                if edge != local.edge {
                    local.edge = edge;
                    match edge {
                        Some(edge) => {
                            local.window.set_cursor_visible(true);
                            local.window.set_cursor(CursorIcon::from(direction(edge)));
                        }
                        None => local.has_cursor = false,
                    }
                }
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a pointer's place on a desktop is far inside an i32"
                )]
                let (x, y) = (position.x.floor() as i32, position.y.floor() as i32);
                let (rect, limit) = (local.meta.rect, front.stream_size());
                self.pointer = (
                    rect.x.saturating_add(x).clamp(0, limit.0 - 1),
                    rect.y.saturating_add(y).clamp(0, limit.1 - 1),
                );
                self.send_pointer(front);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } if local.edge.is_some() => {
                local.placed = None;
                if let Some(edge) = local.edge
                    && let Err(error) = local.window.drag_resize_window(direction(edge))
                {
                    log::debug!(target: "desktop", "the desktop takes no drag: {error}");
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let bit = match button {
                    MouseButton::Left => LEFT,
                    MouseButton::Middle => MOUSE_BUTTON_MIDDLE,
                    MouseButton::Right => MOUSE_BUTTON_SECONDARY,
                    _ => return,
                };
                if *state == ElementState::Pressed {
                    self.buttons |= bit;
                } else {
                    self.buttons &= !bit;
                }
                self.send_pointer(front);
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                let (turned, fine) = (turned(*delta, *phase), front.host.finger_scroll);
                for verb in self.wheel.turn(turned, self.buttons, fine) {
                    front.send_control(verb);
                }
            }
            _ => {}
        }
    }

    fn send_pointer(&self, front: &FrontController) {
        let (x, y) = self.pointer;
        front.send_control(encoder::mouse_absolute(x, y, self.buttons, 0));
    }
}

/// A size of the window system's in the session's numbers.
fn whole(size: PhysicalSize<u32>) -> (i32, i32) {
    (
        i32::try_from(size.width).unwrap_or(i32::MAX),
        i32::try_from(size.height).unwrap_or(i32::MAX),
    )
}

fn physical(rect: Rect) -> PhysicalSize<u32> {
    PhysicalSize::new(
        u32::try_from(rect.w).unwrap_or(1).max(1),
        u32::try_from(rect.h).unwrap_or(1).max(1),
    )
}

/// The edge or corner of a window of `size` under a point, for a display of `scale`.
fn edge_at(at: (f64, f64), size: (f64, f64), scale: f64) -> Option<DragEdge> {
    let (rim, corner) = (EDGE * scale, CORNER * scale);
    let side = |at: f64, size: f64, reach: f64| (at < reach, at >= size - reach);
    let (left, right) = side(at.0, size.0, rim);
    let (top, bottom) = side(at.1, size.1, rim);
    if !(left || right || top || bottom) {
        return None;
    }
    let (left, right) = side(at.0, size.0, if top || bottom { corner } else { rim });
    let (top, bottom) = side(at.1, size.1, if left || right { corner } else { rim });
    Some(match (top, bottom, left, right) {
        (true, _, true, _) => DragEdge::TopLeft,
        (true, _, _, true) => DragEdge::TopRight,
        (_, true, true, _) => DragEdge::BottomLeft,
        (_, true, _, true) => DragEdge::BottomRight,
        (true, ..) => DragEdge::Top,
        (_, true, ..) => DragEdge::Bottom,
        (_, _, true, _) => DragEdge::Left,
        _ => DragEdge::Right,
    })
}

const fn direction(edge: DragEdge) -> ResizeDirection {
    match edge {
        DragEdge::Top => ResizeDirection::North,
        DragEdge::Bottom => ResizeDirection::South,
        DragEdge::Left => ResizeDirection::West,
        DragEdge::Right => ResizeDirection::East,
        DragEdge::TopLeft => ResizeDirection::NorthWest,
        DragEdge::TopRight => ResizeDirection::NorthEast,
        DragEdge::BottomLeft => ResizeDirection::SouthWest,
        DragEdge::BottomRight => ResizeDirection::SouthEast,
    }
}

/// A window as the user's desktop is to treat it: a program's own like any other but for its
/// frame, which is in the picture; the rest without a taskbar button, the keyboard, or a place of
/// the window manager's choosing.
fn attributes(meta: &SeamlessWindowMeta) -> WindowAttributes {
    let popup = is_popup(meta.kind);
    let attributes = Window::default_attributes()
        .with_title(if meta.title.is_empty() {
            &meta.app_id
        } else {
            &meta.title
        })
        .with_decorations(false)
        .with_resizable(true)
        .with_visible(false)
        .with_active(!popup)
        .with_window_level(if popup {
            WindowLevel::AlwaysOnTop
        } else {
            WindowLevel::Normal
        });
    platform(attributes, meta, popup)
}

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
fn platform(
    attributes: WindowAttributes,
    meta: &SeamlessWindowMeta,
    popup: bool,
) -> WindowAttributes {
    use winit::platform::x11::{WindowAttributesExtX11, WindowType};
    let kind = match meta.kind {
        SeamlessWindowKind::Toplevel => WindowType::Normal,
        SeamlessWindowKind::Popup | SeamlessWindowKind::OverrideRedirect => WindowType::PopupMenu,
        SeamlessWindowKind::Notification => WindowType::Notification,
    };
    attributes
        .with_name(meta.app_id.as_str(), meta.app_id.as_str())
        .with_x11_window_type(vec![kind])
        .with_override_redirect(popup)
}

#[cfg(windows)]
fn platform(
    attributes: WindowAttributes,
    _meta: &SeamlessWindowMeta,
    popup: bool,
) -> WindowAttributes {
    use winit::platform::windows::WindowAttributesExtWindows;
    attributes.with_skip_taskbar(popup)
}

/// A phone has no desktop to put the windows on, and its client offers no seamless mode.
#[cfg(any(target_os = "android", target_os = "ios"))]
fn platform(
    attributes: WindowAttributes,
    _meta: &SeamlessWindowMeta,
    _popup: bool,
) -> WindowAttributes {
    attributes
}

#[cfg(target_os = "macos")]
fn platform(
    attributes: WindowAttributes,
    _meta: &SeamlessWindowMeta,
    popup: bool,
) -> WindowAttributes {
    use winit::platform::macos::WindowAttributesExtMacOS;
    // The first press in a window of a program in the background acts in it, as it does in the
    // session, rather than only raising it.
    attributes
        .with_accepts_first_mouse(true)
        .with_has_shadow(popup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rim_of_a_window_pulls_it_and_the_rest_does_not() {
        let at = |x, y| edge_at((x, y), (200.0, 100.0), 1.0);
        assert_eq!(at(100.0, 50.0), None);
        assert_eq!(at(100.0, 1.0), Some(DragEdge::Top));
        assert_eq!(at(199.0, 50.0), Some(DragEdge::Right));
        assert_eq!(at(1.0, 50.0), Some(DragEdge::Left));
        assert_eq!(at(100.0, 98.0), Some(DragEdge::Bottom));
        assert_eq!(at(1.0, 10.0), Some(DragEdge::TopLeft));
        assert_eq!(at(190.0, 99.0), Some(DragEdge::BottomRight));
        assert_eq!(
            at(10.0, 10.0),
            None,
            "a corner reaches along the rim, not inward"
        );
        assert_eq!(
            edge_at((6.0, 50.0), (200.0, 100.0), 2.0),
            Some(DragEdge::Left)
        );
    }
}
