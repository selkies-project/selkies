//! The X11 backend: a dock window for the bar and a desktop window for the
//! wallpaper, shaped so only the drawn parts take input, an override-redirect
//! window above everything for the notification stack, mapped while it has
//! cards, ordinary windows for the file manager, and the window list read from the window manager's EWMH
//! properties.  A file drag rides the pointer grab of the press that started
//! it, and its target is found from the stacking order the window manager
//! publishes.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};

use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::Backend;
use crate::desktop::Frame;
use crate::event::{Button, Event, Modifiers, Request, SurfaceId, ToplevelState, WindowAction};
use crate::geom::Rect;
use crate::ui;
use crate::xkb::Keymap;

/// Largest output scale honored.
const MAX_SCALE: i32 = 4;
/// Window class of the file manager windows.
/// Longest `_NET_WM_ICON` property read, in 32-bit units.
const MAX_ICON_LENGTH: u32 = 1 << 20;
/// Pixels one wheel click scrolls.
const WHEEL_STEP: f64 = 15.0;
/// The `_NET_WM_DESKTOP` value of a window on every desktop.
const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        UTF8_STRING,
        WM_CHANGE_STATE,
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
        _NET_ACTIVE_WINDOW,
        _NET_CLOSE_WINDOW,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_ICON,
        _NET_WM_DESKTOP,
        _NET_NUMBER_OF_DESKTOPS,
        _NET_CURRENT_DESKTOP,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_STICKY,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
        _NET_WM_STRUT,
        _NET_WM_STRUT_PARTIAL,
        _NET_WM_ICON_GEOMETRY,
        _SELKIES_AGENT_SCREEN,
        TARGETS,
        XdndAware,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        XdndFinished,
        XdndSelection,
        XdndActionCopy,
        TEXT_URI_LIST: b"text/uri-list",
    }
}

/// The newest XDND version the drag speaks; a target names its own in `XdndAware`, and the
/// lower of the two is the one used.
const XDND_VERSION: u32 = 5;

/// A shared memory segment the server reads pixels from.
struct ShmSegment {
    seg: shm::Seg,
    map: memmap2::MmapMut,
    _fd: OwnedFd,
}

/// One of the desktop's windows with the pixels it shows.
///
/// The pixels are kept twice: in client memory, a shared memory segment where the server
/// takes one and a buffer where it does not, which the shell draws into, and in `image`, a
/// pixmap of the window's size in the server set as the window's background. A present
/// uploads only its damage into the image and copies from the image to the window, and the
/// server repaints an exposure (a window dragged across the desktop, a popup closed) from the
/// background on its own. On a GPU screen an upload straight into the window waits for the
/// GPU to finish with the screen, so repainting each exposed rectangle from client memory
/// stalled the server once per rectangle, hundreds of times a second under a drag, while the
/// image is an offscreen texture the copies read on the GPU.
struct X11Surface {
    window: xproto::Window,
    gc: xproto::Gcontext,
    width: i32,
    height: i32,
    shm: Option<ShmSegment>,
    pixels: Vec<u8>,
    /// The server's copy of the pixels, the window's background, made at the first present of
    /// a size it cannot hold.
    image: Option<xproto::Pixmap>,
    /// The size `image` was made at, which may exceed the window's.
    image_size: (i32, i32),
    /// Whether the surface outgrew its memory, so the next is made with room to spare.
    growing: bool,
    visible: Vec<Rect>,
    /// The input rectangles last presented, in logical pixels, which a reparent re-applies.
    input: Vec<Rect>,
    /// The bar's background in physical pixels and its corner radius, on the panel's window.
    bar: Option<(Rect, i32)>,
}

impl X11Surface {
    /// Takes a new pixel size, keeping the segment and the image while they hold it, so a
    /// resize maps and allocates nothing on either side of the connection.
    fn resize(&mut self, conn: &RustConnection, width: i32, height: i32) {
        self.width = width;
        self.height = height;
        let size = width.max(0) as usize * height.max(0) as usize * 4;
        if self.shm.as_ref().is_some_and(|segment| segment.map.len() < size)
            && let Some(segment) = self.shm.take()
        {
            let _ = conn.shm_detach(segment.seg);
            self.growing = true;
        }
        if self.image.is_some() && (self.image_size.0 < width || self.image_size.1 < height) {
            if let Some(image) = self.image.take() {
                let _ = conn.change_window_attributes(
                    self.window,
                    &xproto::ChangeWindowAttributesAux::new().background_pixmap(x11rb::NONE),
                );
                let _ = conn.free_pixmap(image);
            }
            self.growing = true;
        }
        self.pixels.clear();
    }

    /// Destroys the window and frees everything the server holds for it.
    fn destroy(mut self, conn: &RustConnection) {
        if let Some(image) = self.image.take() {
            let _ = conn.free_pixmap(image);
        }
        if let Some(segment) = self.shm.take() {
            let _ = conn.shm_detach(segment.seg);
        }
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.window);
    }
}

/// How a window's visible rectangles become its bounding shape.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// The bar first, rounded as the bar is, then its popups, rounded as
    /// popups are.
    Panel,
    /// Every rectangle rounded as popups are: the notification cards.
    Cards,
    /// Every rectangle square.
    Square,
}

/// A file manager window.
struct X11Window {
    id: u32,
    surface: X11Surface,
}

/// A file drag in progress.
struct X11Drag {
    origin: xproto::Window,
    /// The shell's own surface under the pointer, which the shell's drag events reach.
    target: Option<SurfaceId>,
    /// The files dragged, which another program's window takes as `text/uri-list`.
    uris: Vec<String>,
    /// Another program's XDND-aware window under the pointer, while there is one.
    foreign: Option<XdndTarget>,
}

/// Another program's window a drag is over, spoken to over XDND.
struct XdndTarget {
    window: xproto::Window,
    /// Whether the window's last `XdndStatus` said it would take a drop.
    accepted: bool,
    /// Whether an `XdndPosition` is still unanswered, which holds the next one back.
    awaiting_status: bool,
    /// The newest position held back while the window answered the last.
    pending: Option<(i32, i32)>,
}

/// The files a drop gave another program's window, served as the XDND selection until it
/// says it has them.
struct XdndOffer {
    origin: xproto::Window,
    target: xproto::Window,
    uris: Vec<String>,
}

/// The X11 backend.
pub struct X11Backend {
    conn: RustConnection,
    screen: usize,
    root: xproto::Window,
    depth: u8,
    atoms: Atoms,
    panel: X11Surface,
    /// The bars of the monitors other than the primary one, by monitor index.
    bars: Vec<(u32, X11Surface)>,
    /// Whether the monitors other than the primary one get bars.
    bars_enabled: bool,
    /// The monitor each listed window is on, by index, as last told to the desktop.
    toplevel_displays: HashMap<xproto::Window, u32>,
    /// The bar window holding the pointer and the keyboard while its popup is open.
    grab_window: xproto::Window,
    desktop: X11Surface,
    screen_w: i32,
    screen_h: i32,
    /// The monitors in physical root coordinates, the primary first.
    monitors: Vec<Rect>,
    scale: i32,
    shm_works: bool,
    toplevels: HashMap<xproto::Window, u64>,
    /// Where each bar shows its windows, kept so the geometry is set again when a bar moves.
    task_rects: Vec<(SurfaceId, Vec<(u64, Rect)>)>,
    next_id: u64,
    /// The virtual desktops the window manager publishes on the root, and
    /// the current one.
    desktops: u32,
    current_desktop: u32,
    last_time: xproto::Timestamp,
    grabbed: bool,
    popup_open: bool,
    keymap: Keymap,
    cursor_hand: Option<xproto::Cursor>,
    cursor_arrow: Option<xproto::Cursor>,
    cursor_drag: Option<xproto::Cursor>,
    pointer_shape: bool,
    panel_top: bool,
    panel_height: i32,
    panel_autohide: bool,
    events: Vec<Event>,
    windows: Vec<X11Window>,
    drag: Option<X11Drag>,
    /// The files dropped on another program's window, while it reads them.
    xdnd_offer: Option<XdndOffer>,
    /// The notification stack's window, once it was first needed.
    notifications: Option<X11Surface>,
    /// The stack's logical size and top offset while it is shown.
    notify_place: Option<(i32, i32, i32)>,
    /// Whether a validated `_SELKIES_AGENT_SCREEN` rectangle was active on the last monitor read.
    has_agent_screen: bool,
}

impl X11Backend {
    /// Connects to the X server and sets up the dock and desktop windows along
    /// with the window list tracking on the root window.
    ///
    /// # Errors
    /// Why the display cannot be used.
    pub fn connect() -> Result<X11Backend, String> {
        Self::connect_display(None)
    }

    fn connect_display(display: Option<&str>) -> Result<X11Backend, String> {
        let (conn, screen) = RustConnection::connect(display).map_err(|e| format!("{e}"))?;
        let setup = conn.setup().clone();
        let root_screen = &setup.roots[screen];
        let root = root_screen.root;
        let depth = root_screen.root_depth;
        if conn
            .extension_information(shape::X11_EXTENSION_NAME)
            .map_err(|e| format!("{e}"))?
            .is_none()
        {
            return Err("server lacks the shape extension".to_string());
        }
        let atoms = Atoms::new(&conn)
            .map_err(|e| format!("{e}"))?
            .reply()
            .map_err(|e| format!("{e}"))?;
        let shm_works = conn
            .extension_information(shm::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some()
            && conn
                .shm_query_version()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some();

        let screen_w = i32::from(root_screen.width_in_pixels);
        let screen_h = i32::from(root_screen.height_in_pixels);

        conn.change_window_attributes(
            root,
            &xproto::ChangeWindowAttributesAux::new()
                .event_mask(xproto::EventMask::PROPERTY_CHANGE | xproto::EventMask::STRUCTURE_NOTIFY),
        )
        .map_err(|e| format!("{e}"))?;

        let desktop = create_window(
            &conn,
            &atoms,
            root_screen,
            "selkies-desktop wallpaper",
            atoms._NET_WM_WINDOW_TYPE_DESKTOP,
            xproto::EventMask::EXPOSURE
                | xproto::EventMask::BUTTON_PRESS
                | xproto::EventMask::BUTTON_RELEASE
                | xproto::EventMask::POINTER_MOTION
                | xproto::EventMask::LEAVE_WINDOW
                | xproto::EventMask::STRUCTURE_NOTIFY,
        )?;
        let panel = create_window(
            &conn,
            &atoms,
            root_screen,
            "selkies-desktop panel",
            atoms._NET_WM_WINDOW_TYPE_DOCK,
            xproto::EventMask::EXPOSURE
                | xproto::EventMask::BUTTON_PRESS
                | xproto::EventMask::BUTTON_RELEASE
                | xproto::EventMask::POINTER_MOTION
                | xproto::EventMask::LEAVE_WINDOW
                | xproto::EventMask::KEY_PRESS
                | xproto::EventMask::STRUCTURE_NOTIFY,
        )?;

        let (cursor_arrow, cursor_hand, cursor_drag) = load_cursors(&conn, screen);

        let mut backend = X11Backend {
            conn,
            screen,
            root,
            depth,
            atoms,
            grab_window: panel.window,
            panel,
            bars: Vec::new(),
            bars_enabled: false,
            toplevel_displays: HashMap::new(),
            desktop,
            screen_w,
            screen_h,
            monitors: Vec::new(),
            scale: 1,
            shm_works,
            toplevels: HashMap::new(),
            task_rects: Vec::new(),
            next_id: 1,
            desktops: 1,
            current_desktop: 0,
            last_time: x11rb::CURRENT_TIME,
            grabbed: false,
            popup_open: false,
            keymap: Keymap::default(),
            cursor_hand,
            cursor_arrow,
            cursor_drag,
            pointer_shape: false,
            panel_top: false,
            panel_height: ui::PANEL_HEIGHT,
            panel_autohide: false,
            events: Vec::new(),
            windows: Vec::new(),
            drag: None,
            xdnd_offer: None,
            notifications: None,
            notify_place: None,
            has_agent_screen: false,
        };
        let _ = backend.conn.randr_select_input(
            root,
            randr::NotifyMask::SCREEN_CHANGE
                | randr::NotifyMask::CRTC_CHANGE
                | randr::NotifyMask::OUTPUT_CHANGE,
        );
        backend.scale = backend.read_scale();
        backend.monitors = backend.read_monitors();
        backend.load_keymap();
        backend.apply_geometry();
        backend.apply_cursor();
        backend
            .conn
            .map_window(backend.desktop.window)
            .map_err(|e| format!("{e}"))?;
        backend
            .conn
            .map_window(backend.panel.window)
            .map_err(|e| format!("{e}"))?;
        backend.sync_desktops();
        backend.sync_clients();
        backend.conn.flush().map_err(|e| format!("{e}"))?;
        Ok(backend)
    }

    /// Reads a cardinal property's first value.
    fn read_cardinal(&self, window: xproto::Window, property: xproto::Atom) -> Option<u32> {
        self.property(window, property, xproto::AtomEnum::CARDINAL.into(), 1)
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
    }

    /// Reads the desktop count and the current desktop from the root and
    /// reports them when they changed; a changed current desktop also
    /// refreshes every window's hidden flag, which is relative to it.
    fn sync_desktops(&mut self) {
        let count = self
            .read_cardinal(self.root, self.atoms._NET_NUMBER_OF_DESKTOPS)
            .unwrap_or(1)
            .max(1);
        let current = self
            .read_cardinal(self.root, self.atoms._NET_CURRENT_DESKTOP)
            .unwrap_or(0)
            .min(count - 1);
        if (count, current) == (self.desktops, self.current_desktop) {
            return;
        }
        let moved = current != self.current_desktop;
        self.desktops = count;
        self.current_desktop = current;
        self.events.push(Event::Desktops { count, current });
        if moved {
            self.sync_active();
        }
    }

    /// Derives the integer UI scale from the `Xft.dpi` resource, the value
    /// toolkits follow for HiDPI on X11 where outputs carry no scale of their own.
    fn read_scale(&self) -> i32 {
        let Ok(db) = x11rb::resource_manager::new_from_default(&self.conn) else {
            return 1;
        };
        let dpi: Option<f64> = db.get_value("Xft.dpi", "Xft.Dpi").ok().flatten();
        dpi.map(|d| ((d + 48.0) / 96.0) as i32)
            .unwrap_or(1)
            .clamp(1, MAX_SCALE)
    }

    /// Reads the keyboard mapping for the menu's search box.
    fn load_keymap(&mut self) {
        let setup = self.conn.setup();
        let first = setup.min_keycode;
        let count = setup.max_keycode.saturating_sub(first).saturating_add(1);
        if let Ok(cookie) = self.conn.get_keyboard_mapping(first, count)
            && let Ok(reply) = cookie.reply()
        {
            self.keymap = Keymap::from_x11(
                u32::from(first),
                reply.keysyms_per_keycode as usize,
                &reply.keysyms,
            );
        }
    }

    /// Reads `_SELKIES_AGENT_SCREEN` (`CARDINAL[4]` = `[x, y, w, h]`) from the root window,
    /// strictly holding it to valid root screen bounds so no untrusted X11 client can stretch
    /// or hide desktop surfaces outside what is physically possible.
    fn read_agent_screen(&self) -> Option<Rect> {
        let reply = self.property(
            self.root,
            self.atoms._SELKIES_AGENT_SCREEN,
            xproto::AtomEnum::CARDINAL.into(),
            4,
        )?;
        let vals: Vec<u32> = reply.value32()?.collect();
        validate_agent_screen_rect(&vals, self.screen_w, self.screen_h)
    }

    /// Reads the RandR monitors, the primary first, excluding the headless agent monitor
    /// matched by `_SELKIES_AGENT_SCREEN`, and falling back to the whole screen when the server
    /// reports none.
    fn read_monitors(&mut self) -> Vec<Rect> {
        let agent_rect = self.read_agent_screen();
        self.has_agent_screen = agent_rect.is_some();
        let mut monitors: Vec<(bool, Rect)> = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|reply| {
                reply
                    .monitors
                    .iter()
                    .filter(|m| m.width > 0 && m.height > 0)
                    .filter_map(|m| {
                        let rect = Rect::new(
                            i32::from(m.x),
                            i32::from(m.y),
                            i32::from(m.width),
                            i32::from(m.height),
                        );
                        let is_agent = is_agent_monitor(m.primary, rect, agent_rect);
                        (!is_agent).then_some((m.primary, rect))
                    })
                    .collect()
            })
            .unwrap_or_default();
        monitors.sort_by_key(|(primary, r)| (!primary, r.x, r.y));
        let mut rects: Vec<Rect> = monitors.into_iter().map(|(_, r)| r).collect();
        if rects.is_empty() {
            rects.push(Rect::new(0, 0, self.screen_w, self.screen_h));
        }
        rects
    }

    /// Recomputes monitor assignments for every tracked toplevel window.
    fn sync_all_displays(&mut self) {
        let windows: Vec<xproto::Window> = self.toplevels.keys().copied().collect();
        for window in windows {
            self.sync_display(window);
        }
    }

    /// Reads the monitors again after a RandR change and lays the windows out
    /// when they moved.
    fn sync_monitors(&mut self) {
        let monitors = self.read_monitors();
        if monitors != self.monitors {
            self.monitors = monitors;
            self.sync_all_displays();
            self.apply_geometry();
        }
    }

    /// Lays both windows out for the current screen size and scale and tells
    /// the desktop their sizes.  The panel covers the primary monitor, as the
    /// Wayland panel covers its output, so a popup opens anywhere on it: the
    /// desktop icons' menu opens where the icon was clicked.  Its shape keeps
    /// it to the bar and the open popup, and only the damage is uploaded, so
    /// the rest of the window costs memory and no drawing.  The bars of the
    /// other monitors span the bar plus the popup area, whose popups open
    /// above the bar.  The desktop window covers every monitor.  Runs at
    /// startup and whenever the screen or its monitors change.
    fn apply_geometry(&mut self) {
        let s = self.scale;
        let primary = self
            .monitors
            .first()
            .copied()
            .unwrap_or(Rect::new(0, 0, self.screen_w, self.screen_h));
        let (desk_w, desk_h) = if self.has_agent_screen && !self.monitors.is_empty() {
            let max_r = self
                .monitors
                .iter()
                .map(Rect::right)
                .max()
                .unwrap_or(self.screen_w)
                .clamp(1, self.screen_w);
            let max_b = self
                .monitors
                .iter()
                .map(Rect::bottom)
                .max()
                .unwrap_or(self.screen_h)
                .clamp(1, self.screen_h);
            (max_r, max_b)
        } else {
            (self.screen_w, self.screen_h)
        };
        let logical_w = (desk_w + s - 1) / s;
        let logical_h = (desk_h + s - 1) / s;
        let panel_h = (primary.h + s - 1) / s;

        let panel_y = if self.panel_top {
            primary.y
        } else {
            primary.bottom() - panel_h * s
        };
        set_fixed_geometry(
            &self.conn,
            self.panel.window,
            primary.x,
            panel_y,
            primary.w,
            panel_h * s,
        );
        set_fixed_geometry(&self.conn, self.desktop.window, 0, 0, desk_w, desk_h);
        self.update_struts(self.panel.window, primary);
        self.place_bars();
        for (surface, rects) in self.task_rects.clone() {
            self.publish_icon_geometry(surface, &rects);
        }
        self.events.push(Event::Displays(
            self.monitors
                .iter()
                .enumerate()
                .map(|(index, m)| (index as u32, (m.x / s, m.y / s)))
                .collect(),
        ));

        // A surface keeping its size keeps its pixels: the shell presents only a size that
        // changed, and an expose of a moved panel is drawn from them.
        for (surface, width, height) in [
            (&mut self.panel, primary.w, panel_h * s),
            (&mut self.desktop, desk_w, desk_h),
        ] {
            if surface.width != width || surface.height != height {
                surface.resize(&self.conn, width, height);
                surface.visible.clear();
            }
        }

        self.events.push(Event::Configured {
            surface: SurfaceId::Background(0),
            width: logical_w,
            height: logical_h,
            scale: s,
        });
        self.events.push(Event::BackgroundLayout {
            surface: 0,
            monitors: self.monitors.iter().map(|m| scale_down(*m, s)).collect(),
            primary: true,
        });
        self.events.push(Event::Configured {
            surface: SurfaceId::Panel,
            width: (primary.w + s - 1) / s,
            height: panel_h,
            scale: s,
        });
        if let Some((width, height, top)) = self.notify_place {
            self.place_notifications(width, height, top);
        }
    }

    /// Gives each monitor other than the primary one a bar while bars are on, laid along the
    /// same edge as the panel at the panel's height with struts of its own on that monitor,
    /// and takes away the bars of monitors that went or of all of them when bars go off.
    fn place_bars(&mut self) {
        let s = self.scale;
        let wanted: Vec<(u32, Rect)> = if self.bars_enabled {
            self.monitors
                .iter()
                .enumerate()
                .skip(1)
                .map(|(i, m)| (i as u32, *m))
                .collect()
        } else {
            Vec::new()
        };
        let gone: Vec<u32> = self
            .bars
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| !wanted.iter().any(|(w, _)| w == id))
            .collect();
        for id in gone {
            if let Some(index) = self.bars.iter().position(|(b, _)| *b == id) {
                let (_, surface) = self.bars.remove(index);
                surface.destroy(&self.conn);
                self.task_rects
                    .retain(|(surface, _)| *surface != SurfaceId::Bar(id));
                self.events.push(Event::BarRemoved { bar: id });
            }
        }
        for (id, monitor) in wanted {
            if !self.bars.iter().any(|(b, _)| *b == id) {
                let screen = &self.conn.setup().roots[self.screen];
                let Ok(surface) = create_window(
                    &self.conn,
                    &self.atoms,
                    screen,
                    "selkies-desktop panel",
                    self.atoms._NET_WM_WINDOW_TYPE_DOCK,
                    xproto::EventMask::EXPOSURE
                        | xproto::EventMask::BUTTON_PRESS
                        | xproto::EventMask::BUTTON_RELEASE
                        | xproto::EventMask::POINTER_MOTION
                        | xproto::EventMask::LEAVE_WINDOW
                        | xproto::EventMask::KEY_PRESS
                        | xproto::EventMask::STRUCTURE_NOTIFY,
                ) else {
                    continue;
                };
                let _ = self.conn.map_window(surface.window);
                self.bars.push((id, surface));
                self.apply_cursor();
            }
            let height = (monitor.h + s - 1) / s;
            let bar_h = (self.panel_height + ui::POPUP_AREA_HEIGHT).min(height);
            let y = if self.panel_top {
                monitor.y
            } else {
                monitor.bottom() - bar_h * s
            };
            let Some(window) = self.bars.iter().find(|(b, _)| *b == id).map(|(_, b)| b.window) else {
                continue;
            };
            set_fixed_geometry(&self.conn, window, monitor.x, y, monitor.w, bar_h * s);
            self.update_struts(window, monitor);
            if let Some((_, surface)) = self.bars.iter_mut().find(|(b, _)| *b == id)
                && (surface.width != monitor.w || surface.height != bar_h * s)
            {
                surface.resize(&self.conn, monitor.w, bar_h * s);
                surface.visible.clear();
            }
            self.events.push(Event::Configured {
                surface: SurfaceId::Bar(id),
                width: (monitor.w + s - 1) / s,
                height: bar_h,
                scale: s,
            });
        }
    }

    /// Places the notification stack's window at a logical size in the top
    /// right corner of the primary monitor, `top` pixels down, above every
    /// other window, creating it the first time; a zero size unmaps it.
    fn place_notifications(&mut self, width: i32, height: i32, top: i32) {
        if width <= 0 || height <= 0 {
            self.notify_place = None;
            if let Some(surface) = &self.notifications {
                let _ = self.conn.unmap_window(surface.window);
            }
            return;
        }
        if self.notifications.is_none() {
            let setup = self.conn.setup().clone();
            let Ok(surface) = create_window(
                &self.conn,
                &self.atoms,
                &setup.roots[self.screen],
                "selkies-desktop notifications",
                self.atoms._NET_WM_WINDOW_TYPE_NOTIFICATION,
                xproto::EventMask::EXPOSURE
                    | xproto::EventMask::BUTTON_PRESS
                    | xproto::EventMask::BUTTON_RELEASE
                    | xproto::EventMask::POINTER_MOTION
                    | xproto::EventMask::LEAVE_WINDOW,
            ) else {
                return;
            };
            let _ = self.conn.change_window_attributes(
                surface.window,
                &xproto::ChangeWindowAttributesAux::new().override_redirect(1),
            );
            self.notifications = Some(surface);
            self.apply_cursor();
        }
        self.notify_place = Some((width, height, top));
        let s = self.scale;
        let primary = self
            .monitors
            .first()
            .copied()
            .unwrap_or(Rect::new(0, 0, self.screen_w, self.screen_h));
        let (w, h) = (width * s, height * s);
        let Some(surface) = self.notifications.as_mut() else {
            return;
        };
        let _ = self.conn.configure_window(
            surface.window,
            &xproto::ConfigureWindowAux::new()
                .x(primary.right() - w)
                .y(primary.y + top * s)
                .width(w as u32)
                .height(h as u32)
                .stack_mode(xproto::StackMode::ABOVE),
        );
        if surface.width != w || surface.height != h {
            surface.resize(&self.conn, w, h);
            surface.visible.clear();
        }
        let _ = self.conn.map_window(surface.window);
        self.events.push(Event::Configured {
            surface: SurfaceId::Notifications,
            width,
            height,
            scale: s,
        });
    }

    /// Reserves the bar's strip at the bottom of the primary monitor so the
    /// window manager keeps maximized windows off it.
    ///
    /// # Arguments
    /// * `primary` - The primary monitor in physical root coordinates.
    fn update_struts(&self, window: xproto::Window, primary: Rect) {
        let bar = if self.panel_autohide {
            0
        } else {
            self.panel_height * self.scale
        };
        let (top, bottom) = if self.panel_top {
            ((primary.y + bar).max(0) as u32, 0)
        } else {
            (0, (self.screen_h - primary.bottom() + bar).max(0) as u32)
        };
        let strut = [0u32, 0, top, bottom];
        let (start, end) = (primary.x.max(0) as u32, (primary.right() - 1).max(0) as u32);
        let partial = [0u32, 0, top, bottom, 0, 0, 0, 0, start, end, start, end];
        let _ = self.conn.change_property32(
            xproto::PropMode::REPLACE,
            window,
            self.atoms._NET_WM_STRUT,
            xproto::AtomEnum::CARDINAL,
            &strut,
        );
        let _ = self.conn.change_property32(
            xproto::PropMode::REPLACE,
            window,
            self.atoms._NET_WM_STRUT_PARTIAL,
            xproto::AtomEnum::CARDINAL,
            &partial,
        );
    }

    /// Sets `_NET_WM_ICON_GEOMETRY` on each listed window: where the bar shows it, in root
    /// pixels, from the bar window's own position and scale.
    fn publish_icon_geometry(&self, surface: SurfaceId, rects: &[(u64, Rect)]) {
        let Some(window) = self.surface_ref(surface).map(|s| s.window) else {
            return;
        };
        let Some(geometry) = self
            .conn
            .get_geometry(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            return;
        };
        let s = self.scale;
        for (id, rect) in rects {
            let Some(window) = self.toplevels.iter().find(|(_, v)| **v == *id).map(|(w, _)| *w) else {
                continue;
            };
            let values = [
                (i32::from(geometry.x) + rect.x * s).max(0) as u32,
                (i32::from(geometry.y) + rect.y * s).max(0) as u32,
                (rect.w * s).max(0) as u32,
                (rect.h * s).max(0) as u32,
            ];
            let _ = self.conn.change_property32(
                xproto::PropMode::REPLACE,
                window,
                self.atoms._NET_WM_ICON_GEOMETRY,
                xproto::AtomEnum::CARDINAL,
                &values,
            );
        }
    }

    /// Fetches a property of a window.
    fn property(
        &self,
        window: xproto::Window,
        property: xproto::Atom,
        kind: xproto::Atom,
        max_len: u32,
    ) -> Option<xproto::GetPropertyReply> {
        let reply = self
            .conn
            .get_property(false, window, property, kind, 0, max_len)
            .ok()?
            .reply()
            .ok()?;
        if reply.value_len == 0 { None } else { Some(reply) }
    }

    /// Whether an atom list property on a window contains a value.
    fn property_has_atom(&self, window: xproto::Window, property: xproto::Atom, value: xproto::Atom) -> bool {
        self.property(window, property, xproto::AtomEnum::ATOM.into(), 1024)
            .and_then(|r| r.value32().map(|mut atoms| atoms.any(|a| a == value)))
            .unwrap_or(false)
    }

    /// Reads a window's title, preferring the UTF-8 EWMH name over the legacy one.
    fn read_title(&self, window: xproto::Window) -> String {
        let utf8 = self.property(window, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING, 1024);
        let reply = utf8.or_else(|| {
            self.property(
                window,
                xproto::AtomEnum::WM_NAME.into(),
                xproto::AtomEnum::ANY.into(),
                1024,
            )
        });
        reply
            .map(|r| String::from_utf8_lossy(&r.value).to_string())
            .unwrap_or_default()
    }

    /// Reads a window's `WM_CLASS` as `(instance, class)`. When only one string is present it
    /// is returned as `class` with an empty `instance`.
    fn read_class(&self, window: xproto::Window) -> (String, String) {
        let Some(reply) = self.property(
            window,
            xproto::AtomEnum::WM_CLASS.into(),
            xproto::AtomEnum::STRING.into(),
            1024,
        ) else {
            return (String::new(), String::new());
        };
        parse_wm_class(&reply.value)
    }

    /// Builds the icon a window publishes through `_NET_WM_ICON`, picking the
    /// smallest image that still covers twice the bar icon size or the largest
    /// available.
    fn read_icon(&self, window: xproto::Window) -> Option<tiny_skia::Pixmap> {
        let reply = self.property(
            window,
            self.atoms._NET_WM_ICON,
            xproto::AtomEnum::CARDINAL.into(),
            MAX_ICON_LENGTH,
        )?;
        let data: Vec<u32> = reply.value32()?.collect();
        let target = (ui::ICON_SIZE * 2) as usize;
        let mut best: Option<(usize, usize, usize)> = None;
        let mut pos = 0usize;
        while pos + 2 <= data.len() {
            let w = data[pos] as usize;
            let h = data[pos + 1] as usize;
            if w == 0 || h == 0 || w > 1024 || h > 1024 || pos + 2 + w * h > data.len() {
                break;
            }
            let better = match best {
                None => true,
                Some((bw, _, _)) if bw >= target => w >= target && w < bw,
                Some((bw, _, _)) => w > bw,
            };
            if better {
                best = Some((w, h, pos + 2));
            }
            pos += 2 + w * h;
        }
        let (w, h, start) = best?;
        let mut pix = tiny_skia::Pixmap::new(w as u32, h as u32)?;
        let pixels = pix.data_mut();
        for (i, argb) in data[start..start + w * h].iter().enumerate() {
            let a = argb >> 24;
            let r = ((argb >> 16) & 0xff) * a / 255;
            let g = ((argb >> 8) & 0xff) * a / 255;
            let b = (argb & 0xff) * a / 255;
            pixels[i * 4] = r as u8;
            pixels[i * 4 + 1] = g as u8;
            pixels[i * 4 + 2] = b as u8;
            pixels[i * 4 + 3] = a as u8;
        }
        Some(pix)
    }

    /// Reads a window's state flags.  A window is hidden when its
    /// `_NET_WM_DESKTOP` names another desktop than the current one; a
    /// window on all desktops (`0xFFFFFFFF`) or without the property never is.
    fn read_state(&self, window: xproto::Window) -> ToplevelState {
        let atoms: Vec<xproto::Atom> = self
            .property(
                window,
                self.atoms._NET_WM_STATE,
                xproto::AtomEnum::ATOM.into(),
                1024,
            )
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default();
        let active = self
            .property(
                self.root,
                self.atoms._NET_ACTIVE_WINDOW,
                xproto::AtomEnum::WINDOW.into(),
                1,
            )
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .unwrap_or(0);
        let hidden = self
            .read_cardinal(window, self.atoms._NET_WM_DESKTOP)
            .is_some_and(|desktop| desktop != ALL_DESKTOPS && desktop != self.current_desktop);
        ToplevelState {
            minimized: atoms.contains(&self.atoms._NET_WM_STATE_HIDDEN),
            active: active == window,
            maximized: atoms.contains(&self.atoms._NET_WM_STATE_MAXIMIZED_VERT)
                || atoms.contains(&self.atoms._NET_WM_STATE_MAXIMIZED_HORZ),
            fullscreen: atoms.contains(&self.atoms._NET_WM_STATE_FULLSCREEN),
            hidden,
        }
    }

    /// Decides whether a managed window belongs on the taskbar: docks,
    /// desktops and windows that opt out through their EWMH state do not.
    fn wants_button(&self, window: xproto::Window) -> bool {
        if self.property_has_atom(
            window,
            self.atoms._NET_WM_WINDOW_TYPE,
            self.atoms._NET_WM_WINDOW_TYPE_DOCK,
        ) || self.property_has_atom(
            window,
            self.atoms._NET_WM_WINDOW_TYPE,
            self.atoms._NET_WM_WINDOW_TYPE_DESKTOP,
        ) {
            return false;
        }
        !self.property_has_atom(
            window,
            self.atoms._NET_WM_STATE,
            self.atoms._NET_WM_STATE_SKIP_TASKBAR,
        )
    }

    /// Reconciles the taskbar with the window manager's client list and
    /// subscribes to property changes on every client.
    fn sync_clients(&mut self) {
        let list: Vec<xproto::Window> = self
            .property(
                self.root,
                self.atoms._NET_CLIENT_LIST,
                xproto::AtomEnum::WINDOW.into(),
                4096,
            )
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default();
        let mut eligible = Vec::new();
        for window in &list {
            if *window == self.panel.window
                || *window == self.desktop.window
                || self.bars.iter().any(|(_, b)| b.window == *window)
            {
                continue;
            }
            if self.windows.iter().any(|w| w.surface.window == *window) {
                eligible.push(*window);
                continue;
            }
            let _ = self.conn.change_window_attributes(
                *window,
                &xproto::ChangeWindowAttributesAux::new()
                    .event_mask(xproto::EventMask::PROPERTY_CHANGE | xproto::EventMask::STRUCTURE_NOTIFY),
            );
            if self.wants_button(*window) {
                eligible.push(*window);
            }
        }
        let gone: Vec<xproto::Window> = self
            .toplevels
            .keys()
            .filter(|w| !eligible.contains(w))
            .copied()
            .collect();
        for window in gone {
            self.toplevel_displays.remove(&window);
            if let Some(id) = self.toplevels.remove(&window) {
                self.events.push(Event::ToplevelClosed { id });
            }
        }
        for window in eligible {
            if self.toplevels.contains_key(&window) {
                continue;
            }
            let id = self.next_id;
            self.next_id += 1;
            self.toplevels.insert(window, id);
            self.events.push(Event::ToplevelAdded { id });
            self.events.push(Event::ToplevelTitle {
                id,
                title: self.read_title(window),
            });
            let (instance, app_id) = self.read_class(window);
            self.events.push(Event::ToplevelAppId { id, app_id, instance });
            if let Some(icon) = self.read_icon(window) {
                self.events.push(Event::ToplevelIcon {
                    id,
                    icon: Box::new(icon),
                });
            }
            self.events.push(Event::ToplevelState {
                id,
                state: self.read_state(window),
            });
            self.sync_display(window);
        }
        self.sync_active();
    }

    /// Tells the desktop which monitor a listed window is on when that changed: the one
    /// holding the window's center, the primary where none does.
    fn sync_display(&mut self, window: xproto::Window) {
        let Some(&id) = self.toplevels.get(&window) else {
            return;
        };
        let Some(geometry) = self.conn.get_geometry(window).ok().and_then(|c| c.reply().ok()) else {
            return;
        };
        let Some(origin) = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let center = (
            i32::from(origin.dst_x) + i32::from(geometry.width) / 2,
            i32::from(origin.dst_y) + i32::from(geometry.height) / 2,
        );
        let display = self
            .monitors
            .iter()
            .position(|m| m.contains(f64::from(center.0), f64::from(center.1)))
            .unwrap_or(0) as u32;
        if self.toplevel_displays.insert(window, display) != Some(display) {
            self.events.push(Event::ToplevelDisplay {
                id,
                display: Some(display),
            });
        }
    }

    /// Refreshes the active flag of every window.
    fn sync_active(&mut self) {
        let windows: Vec<(xproto::Window, u64)> = self.toplevels.iter().map(|(w, id)| (*w, *id)).collect();
        for (window, id) in windows {
            self.events.push(Event::ToplevelState {
                id,
                state: self.read_state(window),
            });
        }
    }

    /// Sends an EWMH client message about a window to the window manager.
    fn send_wm_message(&self, window: xproto::Window, kind: xproto::Atom, data: [u32; 5]) {
        let event = xproto::ClientMessageEvent::new(32, window, kind, data);
        let _ = self.conn.send_event(
            false,
            self.root,
            xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
    }

    /// Holds or releases the pointer and keyboard while a popup is open, so a
    /// click anywhere reaches the panel and can dismiss it and typed keys
    /// reach the search box.
    fn sync_grabs(&mut self) {
        if self.popup_open && !self.grabbed {
            let pointer = self
                .conn
                .grab_pointer(
                    false,
                    self.grab_window,
                    xproto::EventMask::BUTTON_PRESS
                        | xproto::EventMask::BUTTON_RELEASE
                        | xproto::EventMask::POINTER_MOTION,
                    xproto::GrabMode::ASYNC,
                    xproto::GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.status == xproto::GrabStatus::SUCCESS);
            let _ = self.conn.grab_keyboard(
                false,
                self.grab_window,
                x11rb::CURRENT_TIME,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
            );
            self.grabbed = pointer;
        } else if !self.popup_open && self.grabbed {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            self.grabbed = false;
        }
    }

    /// Sets the shape of a window to its visible rectangles, the popups and
    /// the notification cards with rounded corners and a bar narrower than
    /// the window with its two corners away from the screen edge rounded,
    /// and its input shape to the input rectangles.
    fn apply_shape(&self, surface: &X11Surface, input: &[Rect], scale: i32, shape: Shape) {
        let mut bounding: Vec<xproto::Rectangle> = Vec::new();
        let popup_radius = (ui::popup_radius() as i32) * scale;
        for (i, rect) in surface.visible.iter().enumerate() {
            let bar = i == 0 && shape == Shape::Panel;
            if bar && let Some((background, radius)) = surface.bar {
                add_rounded_shape(&mut bounding, background, radius);
            } else if bar || shape == Shape::Square {
                push_rect(&mut bounding, *rect);
            } else {
                add_rounded_shape(&mut bounding, *rect, popup_radius);
            }
        }
        let _ = self.conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::BOUNDING,
            xproto::ClipOrdering::UNSORTED,
            surface.window,
            0,
            0,
            &bounding,
        );
        let mut input_rects: Vec<xproto::Rectangle> = Vec::new();
        for rect in input {
            push_rect(&mut input_rects, rect.scaled(scale));
        }
        let _ = self.conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            xproto::ClipOrdering::UNSORTED,
            surface.window,
            0,
            0,
            &input_rects,
        );
    }

    /// Shows rectangles of a surface in its window: copied there on the server from its
    /// image, or uploaded from its client pixels where it has none.
    fn show(&self, surface: &X11Surface, rects: &[Rect]) {
        let Some(image) = surface.image else {
            self.upload(surface, surface.window, rects);
            return;
        };
        for rect in rects {
            let r = rect.intersect(&Rect::new(0, 0, surface.width, surface.height));
            if r.is_empty() {
                continue;
            }
            let _ = self.conn.copy_area(
                image,
                surface.window,
                surface.gc,
                r.x as i16,
                r.y as i16,
                r.x as i16,
                r.y as i16,
                r.w as u16,
                r.h as u16,
            );
        }
    }

    /// Uploads rectangles of a surface's client pixels to `target`, its image or its window.
    fn upload(&self, surface: &X11Surface, target: xproto::Drawable, rects: &[Rect]) {
        if surface.pixels.is_empty() && surface.shm.is_none() {
            return;
        }
        let (w, h) = (surface.width, surface.height);
        for rect in rects {
            let r = rect.intersect(&Rect::new(0, 0, w, h));
            if r.is_empty() {
                continue;
            }
            if let Some(seg) = &surface.shm {
                let _ = self.conn.shm_put_image(
                    target,
                    surface.gc,
                    w as u16,
                    h as u16,
                    r.x as u16,
                    r.y as u16,
                    r.w as u16,
                    r.h as u16,
                    r.x as i16,
                    r.y as i16,
                    self.depth,
                    xproto::ImageFormat::Z_PIXMAP.into(),
                    false,
                    seg.seg,
                    0,
                );
            } else {
                let max_bytes = self.conn.maximum_request_bytes().saturating_sub(64);
                let rows_per_request = (max_bytes / (r.w as usize * 4)).max(1) as i32;
                let stride = w as usize * 4;
                let mut y = r.y;
                while y < r.bottom() {
                    let rows = rows_per_request.min(r.bottom() - y);
                    let mut data = Vec::with_capacity(rows as usize * r.w as usize * 4);
                    for row in y..y + rows {
                        let start = row as usize * stride + r.x as usize * 4;
                        data.extend_from_slice(&surface.pixels[start..start + r.w as usize * 4]);
                    }
                    let _ = self.conn.put_image(
                        xproto::ImageFormat::Z_PIXMAP,
                        target,
                        surface.gc,
                        r.w as u16,
                        rows as u16,
                        r.x as i16,
                        y as i16,
                        0,
                        self.depth,
                        &data,
                    );
                    y += rows;
                }
            }
        }
    }

    /// Sets every window's cursor to the arrow or the hand, as last requested.
    fn apply_cursor(&self) {
        let cursor = if self.pointer_shape {
            self.cursor_hand
        } else {
            self.cursor_arrow
        };
        let cursor = cursor.unwrap_or(x11rb::NONE);
        let windows = [self.panel.window, self.desktop.window]
            .into_iter()
            .chain(self.bars.iter().map(|(_, b)| b.window))
            .chain(self.notifications.as_ref().map(|s| s.window))
            .chain(self.windows.iter().map(|w| w.surface.window));
        for window in windows {
            let _ = self
                .conn
                .change_window_attributes(window, &xproto::ChangeWindowAttributesAux::new().cursor(cursor));
        }
    }

    /// Mutable access to a surface by identifier.
    fn surface_mut(&mut self, id: SurfaceId) -> Option<&mut X11Surface> {
        match id {
            SurfaceId::Background(_) => Some(&mut self.desktop),
            SurfaceId::Panel => Some(&mut self.panel),
            SurfaceId::Bar(bar) => self.bars.iter_mut().find(|(b, _)| *b == bar).map(|(_, s)| s),
            SurfaceId::Notifications => self.notifications.as_mut(),
            SurfaceId::Window(w) => self
                .windows
                .iter_mut()
                .find(|x| x.id == w)
                .map(|x| &mut x.surface),
        }
    }

    /// Shared access to a surface by identifier.
    fn surface_ref(&self, id: SurfaceId) -> Option<&X11Surface> {
        match id {
            SurfaceId::Background(_) => Some(&self.desktop),
            SurfaceId::Panel => Some(&self.panel),
            SurfaceId::Bar(bar) => self.bars.iter().find(|(b, _)| *b == bar).map(|(_, s)| s),
            SurfaceId::Notifications => self.notifications.as_ref(),
            SurfaceId::Window(w) => self.windows.iter().find(|x| x.id == w).map(|x| &x.surface),
        }
    }

    /// Creates and maps a file manager window of a logical size, with an icon
    /// for the window manager's title bar.
    fn create_toplevel(
        &mut self,
        id: u32,
        title: &str,
        width: i32,
        height: i32,
        app_id: &str,
        icon: Option<&tiny_skia::Pixmap>,
    ) {
        if self.windows.iter().any(|w| w.id == id) {
            return;
        }
        let setup = self.conn.setup().clone();
        let screen = &setup.roots[self.screen];
        let Ok(mut surface) = create_window(
            &self.conn,
            &self.atoms,
            screen,
            title,
            self.atoms._NET_WM_WINDOW_TYPE_NORMAL,
            xproto::EventMask::EXPOSURE
                | xproto::EventMask::BUTTON_PRESS
                | xproto::EventMask::BUTTON_RELEASE
                | xproto::EventMask::POINTER_MOTION
                | xproto::EventMask::LEAVE_WINDOW
                | xproto::EventMask::KEY_PRESS
                | xproto::EventMask::KEY_RELEASE
                | xproto::EventMask::FOCUS_CHANGE
                | xproto::EventMask::STRUCTURE_NOTIFY,
        ) else {
            return;
        };
        let window = surface.window;
        let _ = self.conn.delete_property(window, self.atoms._NET_WM_STATE);
        let _ = self.conn.delete_property(window, self.atoms._NET_WM_DESKTOP);
        let _ = self.conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            xproto::AtomEnum::WM_CLASS,
            xproto::AtomEnum::STRING,
            format!("{app_id}\0{app_id}\0").as_bytes(),
        );
        let hints = x11rb::properties::WmHints {
            input: Some(true),
            ..x11rb::properties::WmHints::new()
        };
        let _ = hints.set(&self.conn, window);
        let _ = self.conn.change_property32(
            xproto::PropMode::REPLACE,
            window,
            self.atoms.WM_PROTOCOLS,
            xproto::AtomEnum::ATOM,
            &[self.atoms.WM_DELETE_WINDOW],
        );
        let _ = self.conn.change_property32(
            xproto::PropMode::REPLACE,
            window,
            self.atoms._NET_WM_PID,
            xproto::AtomEnum::CARDINAL,
            &[std::process::id()],
        );
        if let Some(icon) = icon {
            let mut data: Vec<u32> = vec![icon.width(), icon.height()];
            for px in icon.data().as_chunks::<4>().0 {
                let a = u32::from(px[3]);
                let unmul = |c: u8| (u32::from(c) * 255).checked_div(a).unwrap_or(0).min(255);
                data.push((a << 24) | (unmul(px[0]) << 16) | (unmul(px[1]) << 8) | unmul(px[2]));
            }
            let _ = self.conn.change_property32(
                xproto::PropMode::REPLACE,
                window,
                self.atoms._NET_WM_ICON,
                xproto::AtomEnum::CARDINAL,
                &data,
            );
        }
        let s = self.scale;
        let (w, h) = (width * s, height * s);
        let mut size_hints = x11rb::properties::WmSizeHints::new();
        size_hints.size = Some((
            x11rb::properties::WmSizeHintsSpecification::ProgramSpecified,
            w,
            h,
        ));
        size_hints.min_size = Some((ui::WINDOW_MIN_WIDTH * s, ui::WINDOW_MIN_HEIGHT * s));
        let _ = size_hints.set_normal_hints(&self.conn, window);
        let _ = self.conn.configure_window(
            window,
            &xproto::ConfigureWindowAux::new()
                .width(w.max(1) as u32)
                .height(h.max(1) as u32),
        );
        surface.width = w;
        surface.height = h;
        let _ = self.conn.map_window(window);
        self.windows.push(X11Window { id, surface });
        self.apply_cursor();
        self.events.push(Event::Configured {
            surface: SurfaceId::Window(id),
            width,
            height,
            scale: s,
        });
    }

    /// Keeps every file manager window its logical size across a scale change: the window is
    /// asked for the pixel size that is at the new scale, its hints follow, and the desktop is
    /// told to draw it again at that scale, since a window whose pixel size does not change (a
    /// maximized one) would otherwise never be told.
    fn rescale_windows(&mut self, was: i32) {
        let s = self.scale;
        let mut configured = Vec::new();
        for window in &mut self.windows {
            let width = (window.surface.width + was - 1) / was.max(1);
            let height = (window.surface.height + was - 1) / was.max(1);
            let (w, h) = (width * s, height * s);
            let mut size_hints = x11rb::properties::WmSizeHints::new();
            size_hints.min_size = Some((ui::WINDOW_MIN_WIDTH * s, ui::WINDOW_MIN_HEIGHT * s));
            let _ = size_hints.set_normal_hints(&self.conn, window.surface.window);
            let _ = self.conn.configure_window(
                window.surface.window,
                &xproto::ConfigureWindowAux::new()
                    .width(w.max(1) as u32)
                    .height(h.max(1) as u32),
            );
            window.surface.resize(&self.conn, w, h);
            window.surface.visible.clear();
            configured.push((window.id, width, height));
        }
        for (id, width, height) in configured {
            self.events.push(Event::Configured {
                surface: SurfaceId::Window(id),
                width,
                height,
                scale: s,
            });
        }
    }

    /// Destroys a file manager window.
    fn destroy_window(&mut self, id: u32) {
        if let Some(index) = self.windows.iter().position(|w| w.id == id) {
            self.windows.remove(index).surface.destroy(&self.conn);
        }
    }

    /// Takes the keyboard for one of the shell's windows, or gives it back.
    /// An active grab keeps the window manager's passive key grabs from
    /// activating, so a chord it binds reaches the window being taught a
    /// new one instead of running.
    fn grab_window_keyboard(&self, id: u32, grab: bool) {
        if !grab {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            return;
        }
        if let Some(window) = self.windows.iter().find(|w| w.id == id).map(|w| w.surface.window) {
            let _ = self.conn.grab_keyboard(
                false,
                window,
                x11rb::CURRENT_TIME,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
            );
        }
    }

    /// Queues the unshifted keysym of a key going down or up on one of the
    /// shell's windows.
    fn push_keysym(&mut self, surface: SurfaceId, keycode: u8, modifiers: Modifiers, pressed: bool) {
        if let SurfaceId::Window(_) = surface
            && let Some(keysym) = self.keymap.base_keysym(u32::from(keycode))
        {
            self.events.push(Event::KeySym {
                surface,
                keysym,
                modifiers,
                pressed,
            });
        }
    }

    /// Retitles a file manager window.
    fn set_title(&self, id: u32, title: &str) {
        let Some(window) = self.windows.iter().find(|w| w.id == id).map(|w| w.surface.window) else {
            return;
        };
        let _ = self.conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            xproto::AtomEnum::WM_NAME,
            xproto::AtomEnum::STRING,
            title.as_bytes(),
        );
        let _ = self.conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            self.atoms._NET_WM_NAME,
            self.atoms.UTF8_STRING,
            title.as_bytes(),
        );
    }

    /// The surface under a root position during a drag, with the position in
    /// its logical coordinates: the topmost client containing the point when
    /// it is one of the desktop's windows, the wallpaper when no client does.
    fn drag_target(&self, root_x: i32, root_y: i32) -> Option<(SurfaceId, f64, f64)> {
        let stacking: Vec<xproto::Window> = self
            .property(
                self.root,
                self.atoms._NET_CLIENT_LIST_STACKING,
                xproto::AtomEnum::WINDOW.into(),
                4096,
            )
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default();
        let s = f64::from(self.scale);
        for window in stacking.iter().rev() {
            if *window == self.desktop.window {
                continue;
            }
            let viewable = self
                .conn
                .get_window_attributes(*window)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == xproto::MapState::VIEWABLE);
            if !viewable {
                continue;
            }
            let Some(geometry) = self.conn.get_geometry(*window).ok().and_then(|c| c.reply().ok()) else {
                continue;
            };
            let Some(origin) = self
                .conn
                .translate_coordinates(*window, self.root, 0, 0)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            let rect = Rect::new(
                i32::from(origin.dst_x),
                i32::from(origin.dst_y),
                i32::from(geometry.width),
                i32::from(geometry.height),
            );
            if !rect.contains(f64::from(root_x), f64::from(root_y)) {
                continue;
            }
            let bar = if *window == self.panel.window {
                Some(&self.panel)
            } else {
                self.bars
                    .iter()
                    .find(|(_, b)| b.window == *window)
                    .map(|(_, b)| b)
            };
            if let Some(bar) = bar {
                let (px, py) = (f64::from(root_x - rect.x), f64::from(root_y - rect.y));
                if bar.visible.iter().any(|r| r.contains(px, py)) {
                    return None;
                }
                continue;
            }
            if let Some(ours) = self.windows.iter().find(|w| w.surface.window == *window) {
                return Some((
                    SurfaceId::Window(ours.id),
                    f64::from(root_x - rect.x) / s,
                    f64::from(root_y - rect.y) / s,
                ));
            }
            return None;
        }
        Some((
            SurfaceId::Background(0),
            f64::from(root_x) / s,
            f64::from(root_y) / s,
        ))
    }

    /// Follows the pointer during a drag, reporting the surface it is over.
    fn drag_motion(&mut self, root_x: i32, root_y: i32) {
        let Some(previous) = self.drag.as_ref().map(|d| d.target) else {
            return;
        };
        let target = self.drag_target(root_x, root_y);
        let current = target.map(|(surface, _, _)| surface);
        if previous != current
            && let Some(surface) = previous
        {
            self.events.push(Event::DragLeave { surface });
        }
        if let Some((surface, x, y)) = target {
            if previous == current {
                self.events.push(Event::DragMotion { surface, x, y });
            } else {
                self.events.push(Event::DragEnter { surface, x, y });
            }
        }
        if let Some(drag) = self.drag.as_mut() {
            drag.target = current;
        }
        let foreign = if current.is_none() {
            self.xdnd_target_at(root_x, root_y)
        } else {
            None
        };
        self.xdnd_track(foreign, root_x, root_y);
    }

    /// Another program's XDND-aware window at a root position, with the version it speaks:
    /// the first window down from the root toward the pointer that names one in `XdndAware`,
    /// which is a client's own window under its frame.
    fn xdnd_target_at(&self, root_x: i32, root_y: i32) -> Option<(xproto::Window, u32)> {
        let mut window = self.root;
        for _ in 0..16 {
            let child = self
                .conn
                .translate_coordinates(self.root, window, root_x as i16, root_y as i16)
                .ok()?
                .reply()
                .ok()?
                .child;
            if child == x11rb::NONE {
                return None;
            }
            let version = self
                .conn
                .get_property(false, child, self.atoms.XdndAware, xproto::AtomEnum::ATOM, 0, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().and_then(|mut v| v.next()));
            if let Some(version) = version {
                return Some((child, version.min(XDND_VERSION)));
            }
            window = child;
        }
        None
    }

    /// Sends an XDND client message to a window.
    fn xdnd_send(&self, window: xproto::Window, kind: xproto::Atom, data: [u32; 5]) {
        let event = xproto::ClientMessageEvent::new(32, window, kind, data);
        let _ = self
            .conn
            .send_event(false, window, xproto::EventMask::NO_EVENT, event);
        let _ = self.conn.flush();
    }

    /// Follows the drag over other programs' windows: leaves the one it was over, enters the
    /// one it is over now (one speaking XDND 3 or newer, offering `text/uri-list`), and tells
    /// it where the pointer is, one position at a time as its answers come back.
    fn xdnd_track(&mut self, foreign: Option<(xproto::Window, u32)>, root_x: i32, root_y: i32) {
        let Some(drag) = self.drag.as_ref() else {
            return;
        };
        let origin = drag.origin;
        let current = drag.foreign.as_ref().map(|f| f.window);
        let next = foreign.filter(|(_, version)| *version >= 3);
        if current != next.map(|(w, _)| w) {
            if let Some(window) = current {
                self.xdnd_send(window, self.atoms.XdndLeave, [origin, 0, 0, 0, 0]);
            }
            let entered = next.map(|(window, version)| {
                self.xdnd_send(
                    window,
                    self.atoms.XdndEnter,
                    [origin, version << 24, self.atoms.TEXT_URI_LIST, 0, 0],
                );
                XdndTarget {
                    window,
                    accepted: false,
                    awaiting_status: false,
                    pending: None,
                }
            });
            if let Some(drag) = self.drag.as_mut() {
                drag.foreign = entered;
            }
        }
        let waiting = self.drag.as_mut().and_then(|d| d.foreign.as_mut()).map(|f| {
            let waiting = f.awaiting_status;
            if waiting {
                f.pending = Some((root_x, root_y));
            } else {
                f.awaiting_status = true;
            }
            (f.window, waiting)
        });
        if let Some((window, false)) = waiting {
            self.xdnd_position(origin, window, root_x, root_y);
        }
    }

    /// Tells a window where the drag is, asking it to copy.
    fn xdnd_position(&self, origin: xproto::Window, window: xproto::Window, root_x: i32, root_y: i32) {
        let at = ((root_x.max(0) as u32) << 16) | (root_y.max(0) as u32 & 0xffff);
        self.xdnd_send(
            window,
            self.atoms.XdndPosition,
            [origin, 0, at, self.last_time, self.atoms.XdndActionCopy],
        );
    }

    /// Takes a window's answer to a position, sending the one held back meanwhile.
    fn xdnd_status(&mut self, from: xproto::Window, accepted: bool) {
        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        let origin = drag.origin;
        let Some(foreign) = drag.foreign.as_mut().filter(|f| f.window == from) else {
            return;
        };
        foreign.accepted = accepted;
        foreign.awaiting_status = false;
        if let Some((x, y)) = foreign.pending.take() {
            foreign.awaiting_status = true;
            self.xdnd_position(origin, from, x, y);
        }
    }

    /// Answers a request for the XDND selection the files were dropped with: `text/uri-list`,
    /// or the targets it offers, written to the requestor's property; anything else is refused.
    fn xdnd_selection_request(&self, e: xproto::SelectionRequestEvent) {
        let Some(offer) = self.xdnd_offer.as_ref().filter(|o| o.origin == e.owner) else {
            return;
        };
        let property = if e.property == x11rb::NONE {
            e.target
        } else {
            e.property
        };
        let served = if e.target == self.atoms.TEXT_URI_LIST {
            let text: String = offer.uris.iter().map(|u| format!("{u}\r\n")).collect();
            self.conn
                .change_property8(
                    xproto::PropMode::REPLACE,
                    e.requestor,
                    property,
                    self.atoms.TEXT_URI_LIST,
                    text.as_bytes(),
                )
                .is_ok()
        } else if e.target == self.atoms.TARGETS {
            self.conn
                .change_property32(
                    xproto::PropMode::REPLACE,
                    e.requestor,
                    property,
                    xproto::AtomEnum::ATOM,
                    &[self.atoms.TARGETS, self.atoms.TEXT_URI_LIST],
                )
                .is_ok()
        } else {
            false
        };
        let notify = xproto::SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: e.time,
            requestor: e.requestor,
            selection: e.selection,
            target: e.target,
            property: if served { property } else { x11rb::NONE },
        };
        let _ = self
            .conn
            .send_event(false, e.requestor, xproto::EventMask::NO_EVENT, notify);
        let _ = self.conn.flush();
    }

    /// Ends a drag at a root position, dropping when a surface is under it.
    fn drag_release(&mut self, root_x: i32, root_y: i32) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        if let Some(foreign) = drag.foreign {
            if foreign.accepted {
                self.xdnd_send(
                    foreign.window,
                    self.atoms.XdndDrop,
                    [drag.origin, 0, self.last_time, 0, 0],
                );
                self.xdnd_offer = Some(XdndOffer {
                    origin: drag.origin,
                    target: foreign.window,
                    uris: drag.uris,
                });
            } else {
                self.xdnd_send(foreign.window, self.atoms.XdndLeave, [drag.origin, 0, 0, 0, 0]);
            }
        } else if let Some((surface, x, y)) = self.drag_target(root_x, root_y) {
            self.events.push(Event::DragDrop { surface, x, y });
        }
        self.events.push(Event::DragEnd);
        self.apply_cursor();
    }

    /// Starts a drag from a file manager window or the desktop's icons: takes the pointer
    /// with the drag cursor until the button is released, and owns the XDND selection, which
    /// another program's window the files are dropped on reads them from.
    fn start_drag(&mut self, surface: SurfaceId, uris: Vec<String>) {
        let origin = match surface {
            SurfaceId::Window(window) => self
                .windows
                .iter()
                .find(|w| w.id == window)
                .map(|w| w.surface.window),
            SurfaceId::Background(_) => Some(self.desktop.window),
            _ => None,
        };
        let Some(origin) = origin else {
            self.events.push(Event::DragEnd);
            return;
        };
        let cursor = self.cursor_drag.unwrap_or(x11rb::NONE);
        let reply = self
            .conn
            .grab_pointer(
                false,
                origin,
                xproto::EventMask::BUTTON_RELEASE | xproto::EventMask::POINTER_MOTION,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                cursor,
                self.last_time,
            )
            .map_err(|e| format!("{e}"))
            .and_then(|c| c.reply().map_err(|e| format!("{e}")));
        let grabbed = match &reply {
            Ok(r) => r.status == xproto::GrabStatus::SUCCESS,
            Err(_) => false,
        };
        if !grabbed {
            if std::env::var_os("SELKIES_DESKTOP_DEBUG").is_some() {
                eprintln!("selkies-desktop: drag grab failed: {reply:?}");
            }
            self.events.push(Event::DragEnd);
            return;
        }
        let _ = self
            .conn
            .set_selection_owner(origin, self.atoms.XdndSelection, self.last_time);
        self.drag = Some(X11Drag {
            origin,
            target: None,
            uris,
            foreign: None,
        });
    }

    /// Handles a property change on the root window or a client.
    fn handle_property(&mut self, event: xproto::PropertyNotifyEvent) {
        if event.window == self.root {
            if event.atom == self.atoms._NET_CLIENT_LIST {
                self.sync_clients();
            } else if event.atom == self.atoms._NET_ACTIVE_WINDOW {
                self.sync_active();
            } else if event.atom == self.atoms._NET_NUMBER_OF_DESKTOPS
                || event.atom == self.atoms._NET_CURRENT_DESKTOP
            {
                self.sync_desktops();
            } else if event.atom == self.atoms._SELKIES_AGENT_SCREEN {
                self.monitors = self.read_monitors();
                self.sync_all_displays();
                self.apply_geometry();
            } else if event.atom == u32::from(xproto::AtomEnum::RESOURCE_MANAGER) {
                let (_arrow, hand, drag) = load_cursors(&self.conn, self.screen);
                let mut old = [None, None];
                if hand.is_some() {
                    old[0] = self.cursor_hand;
                    self.cursor_hand = hand;
                }
                if drag.is_some() {
                    old[1] = self.cursor_drag;
                    self.cursor_drag = drag;
                }
                self.apply_cursor();
                if self.drag.is_some() && drag.is_some() {
                    let _ = self.conn.change_active_pointer_grab(
                        self.cursor_drag.unwrap_or(x11rb::NONE),
                        self.last_time,
                        xproto::EventMask::BUTTON_RELEASE | xproto::EventMask::POINTER_MOTION,
                    );
                }
                for cursor in old.into_iter().flatten() {
                    let _ = self.conn.free_cursor(cursor);
                }
                let scale = self.read_scale();
                if scale != self.scale {
                    let was = self.scale;
                    self.scale = scale;
                    self.apply_geometry();
                    self.rescale_windows(was);
                }
            }
            return;
        }
        let Some(id) = self.toplevels.get(&event.window).copied() else {
            if event.atom == self.atoms._NET_WM_STATE || event.atom == self.atoms._NET_WM_WINDOW_TYPE {
                self.sync_clients();
            }
            return;
        };
        if event.atom == self.atoms._NET_WM_STATE || event.atom == self.atoms._NET_WM_WINDOW_TYPE {
            if !self.wants_button(event.window) {
                self.sync_clients();
            } else {
                self.events.push(Event::ToplevelState {
                    id,
                    state: self.read_state(event.window),
                });
            }
        } else if event.atom == self.atoms._NET_WM_DESKTOP {
            self.events.push(Event::ToplevelState {
                id,
                state: self.read_state(event.window),
            });
        } else if event.atom == self.atoms._NET_WM_NAME || event.atom == u32::from(xproto::AtomEnum::WM_NAME)
        {
            self.events.push(Event::ToplevelTitle {
                id,
                title: self.read_title(event.window),
            });
        } else if event.atom == u32::from(xproto::AtomEnum::WM_CLASS) {
            let (instance, app_id) = self.read_class(event.window);
            self.events.push(Event::ToplevelAppId { id, app_id, instance });
        } else if event.atom == self.atoms._NET_WM_ICON
            && let Some(icon) = self.read_icon(event.window)
        {
            self.events.push(Event::ToplevelIcon {
                id,
                icon: Box::new(icon),
            });
        }
    }

    /// The surface a window stands for.
    fn surface_of(&self, window: xproto::Window) -> SurfaceId {
        if window == self.desktop.window {
            SurfaceId::Background(0)
        } else if self.notifications.as_ref().is_some_and(|s| s.window == window) {
            SurfaceId::Notifications
        } else if let Some(ours) = self.windows.iter().find(|w| w.surface.window == window) {
            SurfaceId::Window(ours.id)
        } else if let Some((bar, _)) = self.bars.iter().find(|(_, b)| b.window == window) {
            SurfaceId::Bar(*bar)
        } else {
            SurfaceId::Panel
        }
    }

    /// Dispatches one X event.  Shapes are applied again whenever the window
    /// manager reparents one of the desktop's windows, because openbox only
    /// learns about a client's input shape from the change notification and
    /// never queries it when it starts managing a window.  An exposure of a
    /// surface with an image is already repainted by the server from the
    /// window's background when the event arrives; one without is uploaded for
    /// the rectangle the server names rather than the surface's visible
    /// rectangles: the desktop is presented as the wallpaper and then the
    /// launcher icons, so its visible list is the icon cells, and a window
    /// closing over it would leave the server's background between them.
    fn handle_event(&mut self, event: XEvent) {
        match event {
            XEvent::Expose(e) => {
                let id = self.surface_of(e.window);
                if let Some(surface) = self.surface_ref(id)
                    && surface.image.is_none()
                {
                    let exposed = Rect::new(
                        i32::from(e.x),
                        i32::from(e.y),
                        i32::from(e.width),
                        i32::from(e.height),
                    );
                    self.upload(surface, surface.window, &[exposed]);
                }
            }
            XEvent::ButtonPress(e) | XEvent::ButtonRelease(e) => {
                self.last_time = e.time;
                let pressed = e.response_type & 0x7f == xproto::BUTTON_PRESS_EVENT;
                if self.drag.is_some() && !pressed && e.detail == 1 {
                    self.drag_release(i32::from(e.root_x), i32::from(e.root_y));
                    return;
                }
                let surface = self.surface_of(e.event);
                let (x, y) = (
                    f64::from(e.event_x) / f64::from(self.scale),
                    f64::from(e.event_y) / f64::from(self.scale),
                );
                match e.detail {
                    4 if pressed => self.events.push(Event::PointerAxis {
                        surface,
                        x,
                        y,
                        delta: -WHEEL_STEP,
                    }),
                    5 if pressed => self.events.push(Event::PointerAxis {
                        surface,
                        x,
                        y,
                        delta: WHEEL_STEP,
                    }),
                    1..=3 => {
                        let button = match e.detail {
                            1 => Button::Left,
                            2 => Button::Middle,
                            _ => Button::Right,
                        };
                        self.events.push(Event::PointerButton {
                            surface,
                            x,
                            y,
                            button,
                            pressed,
                            time: e.time,
                            modifiers: modifiers_of(e.state),
                        });
                    }
                    _ => {}
                }
            }
            XEvent::MotionNotify(e) => {
                self.last_time = e.time;
                if self.drag.is_some() {
                    self.drag_motion(i32::from(e.root_x), i32::from(e.root_y));
                    return;
                }
                let surface = self.surface_of(e.event);
                let (x, y) = (
                    f64::from(e.event_x) / f64::from(self.scale),
                    f64::from(e.event_y) / f64::from(self.scale),
                );
                self.events.push(Event::PointerMotion { surface, x, y });
            }
            XEvent::LeaveNotify(e) => {
                if e.mode == xproto::NotifyMode::NORMAL {
                    self.events.push(Event::PointerLeave {
                        surface: self.surface_of(e.event),
                    });
                }
            }
            XEvent::KeyPress(e) => {
                self.last_time = e.time;
                let modifiers = modifiers_of(e.state);
                let caps = e.state.contains(xproto::KeyButMask::LOCK);
                let surface = self.surface_of(e.event);
                if let Some(key) = self.keymap.translate(u32::from(e.detail), modifiers.shift, caps) {
                    self.events.push(Event::Key {
                        surface,
                        key,
                        modifiers,
                    });
                }
                self.push_keysym(surface, e.detail, modifiers, true);
            }
            XEvent::KeyRelease(e) => {
                let surface = self.surface_of(e.event);
                self.push_keysym(surface, e.detail, modifiers_of(e.state), false);
            }
            XEvent::FocusIn(e) => {
                if e.mode == xproto::NotifyMode::NORMAL
                    && e.detail != xproto::NotifyDetail::POINTER
                    && let surface @ SurfaceId::Window(_) = self.surface_of(e.event)
                {
                    self.events.push(Event::KeyboardEnter { surface });
                }
            }
            XEvent::FocusOut(e) => {
                if e.mode == xproto::NotifyMode::NORMAL
                    && e.detail != xproto::NotifyDetail::POINTER
                    && let surface @ SurfaceId::Window(_) = self.surface_of(e.event)
                {
                    self.events.push(Event::KeyboardLeave { surface });
                }
            }
            XEvent::ClientMessage(e) if e.type_ == self.atoms.XdndStatus => {
                let data = e.data.as_data32();
                self.xdnd_status(data[0], data[1] & 1 != 0);
            }
            XEvent::ClientMessage(e) if e.type_ == self.atoms.XdndFinished => {
                if self
                    .xdnd_offer
                    .as_ref()
                    .is_some_and(|o| o.target == e.data.as_data32()[0])
                {
                    self.xdnd_offer = None;
                }
            }
            XEvent::SelectionRequest(e) if e.selection == self.atoms.XdndSelection => {
                self.xdnd_selection_request(e);
            }
            XEvent::ClientMessage(e) => {
                if e.type_ == self.atoms.WM_PROTOCOLS
                    && e.data.as_data32()[0] == self.atoms.WM_DELETE_WINDOW
                    && let SurfaceId::Window(window) = self.surface_of(e.window)
                {
                    self.events.push(Event::WindowCloseRequested { window });
                }
            }
            XEvent::MappingNotify(_) => self.load_keymap(),
            XEvent::ReparentNotify(e) => {
                if e.window == self.panel.window {
                    self.apply_shape(&self.panel, &self.panel.input, self.scale, Shape::Panel);
                } else if let Some((_, bar)) = self.bars.iter().find(|(_, b)| b.window == e.window) {
                    self.apply_shape(bar, &bar.input, self.scale, Shape::Panel);
                } else if e.window == self.desktop.window {
                    self.apply_shape(&self.desktop, &self.desktop.input, self.scale, Shape::Square);
                }
            }
            XEvent::ConfigureNotify(e) => {
                if e.window == self.root
                    && (i32::from(e.width) != self.screen_w || i32::from(e.height) != self.screen_h)
                {
                    self.screen_w = i32::from(e.width);
                    self.screen_h = i32::from(e.height);
                    let monitors = self.read_monitors();
                    if monitors != self.monitors {
                        self.monitors = monitors;
                        self.sync_all_displays();
                    }
                    self.apply_geometry();
                } else if let SurfaceId::Window(id) = self.surface_of(e.window)
                    && let Some(window) = self.windows.iter_mut().find(|w| w.id == id)
                    && (window.surface.width != i32::from(e.width)
                        || window.surface.height != i32::from(e.height))
                {
                    window
                        .surface
                        .resize(&self.conn, i32::from(e.width), i32::from(e.height));
                    let s = self.scale;
                    self.events.push(Event::Configured {
                        surface: SurfaceId::Window(id),
                        width: (i32::from(e.width) + s - 1) / s,
                        height: (i32::from(e.height) + s - 1) / s,
                        scale: s,
                    });
                } else if self.toplevels.contains_key(&e.window) {
                    self.sync_display(e.window);
                }
            }
            XEvent::RandrScreenChangeNotify(_) | XEvent::RandrNotify(_) => self.sync_monitors(),
            XEvent::PropertyNotify(e) => self.handle_property(e),
            XEvent::Error(_) => {}
            _ => {}
        }
    }
}

/// The modifier keys held in an event's state mask, Super as Mod4 where
/// the core keymaps put it.
fn modifiers_of(state: xproto::KeyButMask) -> Modifiers {
    Modifiers {
        shift: state.contains(xproto::KeyButMask::SHIFT),
        ctrl: state.contains(xproto::KeyButMask::CONTROL),
        alt: state.contains(xproto::KeyButMask::MOD1),
        logo: state.contains(xproto::KeyButMask::MOD4),
    }
}

/// Builds a rectangle for the shape extension.
fn push_rect(out: &mut Vec<xproto::Rectangle>, rect: Rect) {
    if rect.is_empty() {
        return;
    }
    out.push(xproto::Rectangle {
        x: rect.x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
        y: rect.y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
        width: rect.w.min(i32::from(u16::MAX)) as u16,
        height: rect.h.min(i32::from(u16::MAX)) as u16,
    });
}

/// Divides a physical rectangle back into logical pixels.
fn scale_down(rect: Rect, scale: i32) -> Rect {
    Rect::new(rect.x / scale, rect.y / scale, rect.w / scale, rect.h / scale)
}

/// Appends the rectangles approximating a rounded rectangle to a shape list.
/// Each corner row is inset to follow the circle the UI draws, since X11
/// shapes are one bit and cannot carry the antialiased edge.
fn add_rounded_shape(out: &mut Vec<xproto::Rectangle>, r: Rect, radius: i32) {
    if r.is_empty() {
        return;
    }
    let radius = radius.min(r.h / 2).min(r.w / 2).max(0);
    for i in 0..radius {
        let dy = f64::from(radius) - f64::from(i) - 0.5;
        let inset = (f64::from(radius) - (f64::from(radius * radius) - dy * dy).sqrt()).ceil() as i32;
        push_rect(out, Rect::new(r.x + inset, r.y + i, r.w - 2 * inset, 1));
        push_rect(
            out,
            Rect::new(r.x + inset, r.bottom() - 1 - i, r.w - 2 * inset, 1),
        );
    }
    push_rect(out, Rect::new(r.x, r.y + radius, r.w, r.h - 2 * radius));
}

/// Creates one of the desktop's windows and tags it with the EWMH type and
/// states that make the window manager treat it as part of the desktop shell.
/// The window never takes keyboard focus, so clicking the taskbar does not
/// change which window is active before the click is handled, and it starts
/// without a background, so the server paints nothing over it until the
/// first present of a size makes the surface's image its background.
fn create_window(
    conn: &RustConnection,
    atoms: &Atoms,
    screen: &xproto::Screen,
    title: &str,
    kind: xproto::Atom,
    events: xproto::EventMask,
) -> Result<X11Surface, String> {
    let window = conn.generate_id().map_err(|e| format!("{e}"))?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        screen.root,
        0,
        0,
        1,
        1,
        0,
        xproto::WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &xproto::CreateWindowAux::new()
            .background_pixmap(x11rb::NONE)
            .event_mask(events),
    )
    .map_err(|e| format!("{e}"))?;
    let gc = conn.generate_id().map_err(|e| format!("{e}"))?;
    conn.create_gc(gc, window, &xproto::CreateGCAux::new().graphics_exposures(0))
        .map_err(|e| format!("{e}"))?;

    let _ = conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        xproto::AtomEnum::WM_NAME,
        xproto::AtomEnum::STRING,
        title.as_bytes(),
    );
    let _ = conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_NAME,
        atoms.UTF8_STRING,
        title.as_bytes(),
    );
    let _ = conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        xproto::AtomEnum::WM_CLASS,
        xproto::AtomEnum::STRING,
        b"selkies-desktop\0Selkies-desktop\0",
    );
    let hints = x11rb::properties::WmHints {
        input: Some(false),
        ..x11rb::properties::WmHints::new()
    };
    let _ = hints.set(conn, window);
    let _ = conn.change_property32(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_WINDOW_TYPE,
        xproto::AtomEnum::ATOM,
        &[kind],
    );
    let _ = conn.change_property32(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_STATE,
        xproto::AtomEnum::ATOM,
        &[
            atoms._NET_WM_STATE_STICKY,
            atoms._NET_WM_STATE_SKIP_TASKBAR,
            atoms._NET_WM_STATE_SKIP_PAGER,
        ],
    );
    let _ = conn.change_property32(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_DESKTOP,
        xproto::AtomEnum::CARDINAL,
        &[0xFFFF_FFFF],
    );
    Ok(X11Surface {
        window,
        gc,
        width: 0,
        height: 0,
        shm: None,
        pixels: Vec::new(),
        image: None,
        image_size: (0, 0),
        growing: false,
        visible: Vec::new(),
        input: Vec::new(),
        bar: None,
    })
}

/// Pins a window's position and size through its normal hints so the window
/// manager places it exactly where requested.
fn set_fixed_geometry(conn: &RustConnection, window: xproto::Window, x: i32, y: i32, w: i32, h: i32) {
    let mut hints = x11rb::properties::WmSizeHints::new();
    hints.position = Some((x11rb::properties::WmSizeHintsSpecification::UserSpecified, x, y));
    hints.size = Some((x11rb::properties::WmSizeHintsSpecification::UserSpecified, w, h));
    hints.min_size = Some((w, h));
    hints.max_size = Some((w, h));
    let _ = hints.set_normal_hints(conn, window);
    let _ = conn.configure_window(
        window,
        &xproto::ConfigureWindowAux::new()
            .x(x)
            .y(y)
            .width(w.max(1) as u32)
            .height(h.max(1) as u32),
    );
}

/// Loads the hand and drag cursors from the cursor theme at the size the
/// session's resources name.  The arrow is never loaded: the windows inherit
/// the root window's cursor for it, so it is always the one the window manager
/// shows.
fn load_cursors(
    conn: &RustConnection,
    screen: usize,
) -> (
    Option<xproto::Cursor>,
    Option<xproto::Cursor>,
    Option<xproto::Cursor>,
) {
    let Ok(db) = x11rb::resource_manager::new_from_default(conn) else {
        return (None, None, None);
    };
    let Some(handle) = x11rb::cursor::Handle::new(conn, screen, &db)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return (None, None, None);
    };
    let load = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| handle.load_cursor(conn, n).ok().filter(|c| *c != x11rb::NONE))
    };
    (
        None,
        load(&["pointer", "hand2", "hand1"]),
        load(&["dnd-move", "grabbing", "fleur", "move"]),
    )
}

/// Allocates an anonymous shared memory file of a size.
fn create_memfd(size: usize) -> Option<OwnedFd> {
    let name = c"selkies-desktop-x11";
    let fd = super::memfd_create(name, libc::MFD_CLOEXEC);
    if fd < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } != 0 {
        return None;
    }
    Some(fd)
}

impl Backend for X11Backend {
    fn name(&self) -> &'static str {
        "x11"
    }

    fn fd(&self) -> RawFd {
        self.conn.stream().as_fd().as_raw_fd()
    }

    fn prepare(&mut self) -> Result<(), String> {
        while let Some(event) = self.conn.poll_for_event().map_err(|e| format!("{e}"))? {
            self.handle_event(event);
        }
        self.conn.flush().map_err(|e| format!("{e}"))
    }

    fn pending(&self) -> bool {
        !self.events.is_empty()
    }

    fn bar_origin(&self, bar: u32) -> (i32, i32, i32) {
        let Some(monitor) = self.monitors.get(bar as usize).copied() else {
            return (0, 0, self.scale);
        };
        let height = self
            .bars
            .iter()
            .find(|(b, _)| *b == bar)
            .map_or(0, |(_, s)| s.height);
        let y = if self.panel_top {
            monitor.y
        } else {
            monitor.bottom() - height
        };
        (monitor.x, y, self.scale)
    }

    fn surface_origin(&self, surface: SurfaceId) -> Option<(i32, i32)> {
        let (x, y, scale) = match surface {
            SurfaceId::Panel => self.panel_origin(),
            SurfaceId::Bar(bar) if self.monitors.get(bar as usize).is_some() => self.bar_origin(bar),
            _ => return None,
        };
        let scale = scale.max(1);
        Some((x / scale, y / scale))
    }

    fn panel_origin(&self) -> (i32, i32, i32) {
        let primary = self
            .monitors
            .first()
            .copied()
            .unwrap_or(Rect::new(0, 0, self.screen_w, self.screen_h));
        let y = if self.panel_top {
            primary.y
        } else {
            primary.bottom() - self.panel.height
        };
        (primary.x, y, self.scale)
    }

    fn tray_parent(&self) -> Option<u32> {
        Some(self.panel.window)
    }

    fn dispatch(&mut self, _readable: bool) -> Result<Vec<Event>, String> {
        while let Some(event) = self.conn.poll_for_event().map_err(|e| format!("{e}"))? {
            self.handle_event(event);
        }
        Ok(std::mem::take(&mut self.events))
    }

    fn present(&mut self, id: SurfaceId, frame: &Frame<'_>) {
        let scale = frame.scale;
        let shm_works = self.shm_works;
        let is_window = matches!(id, SurfaceId::Window(_));
        let Some((w, h)) = self.surface_ref(id).map(|s| (s.width, s.height)) else {
            return;
        };
        if frame.pixmap.width() as i32 != w || frame.pixmap.height() as i32 != h || w <= 0 || h <= 0 {
            return;
        }
        let size = w as usize * h as usize * 4;
        let growing = self.surface_ref(id).is_some_and(|s| s.growing);
        let (room_w, room_h) = if growing {
            (
                (w + w / 4).min(i32::from(i16::MAX)),
                (h + h / 4).min(i32::from(i16::MAX)),
            )
        } else {
            (w, h)
        };
        let mut new_segment = None;
        if shm_works && self.surface_ref(id).is_some_and(|s| s.shm.is_none()) {
            if let Some(fd) = create_memfd(room_w as usize * room_h as usize * 4)
                && let Ok(map) = unsafe { memmap2::MmapMut::map_mut(&fd) }
                && let Ok(seg) = self.conn.generate_id()
                && let Ok(server_fd) = fd.try_clone()
                && self.conn.shm_attach_fd(seg, server_fd, false).is_ok()
            {
                new_segment = Some(ShmSegment { seg, map, _fd: fd });
            } else {
                self.shm_works = false;
            }
        }
        let mut new_image = None;
        if let Some(window) = self
            .surface_ref(id)
            .filter(|s| s.image.is_none())
            .map(|s| s.window)
            && let Ok(image) = self.conn.generate_id()
            && self
                .conn
                .create_pixmap(self.depth, image, window, room_w as u16, room_h as u16)
                .is_ok()
        {
            let _ = self.conn.change_window_attributes(
                window,
                &xproto::ChangeWindowAttributesAux::new().background_pixmap(image),
            );
            new_image = Some(image);
        }
        let stride = w as usize * 4;
        let visible: Vec<Rect> = frame.visible.iter().map(|r| r.scaled(scale)).collect();
        let moved = self.surface_ref(id).is_some_and(|s| s.visible != visible);
        let damage: Vec<Rect> = frame.damage.iter().map(|r| r.scaled(scale)).collect();
        {
            let Some(surface) = self.surface_mut(id) else {
                return;
            };
            if let Some(segment) = new_segment {
                surface.shm = Some(segment);
            }
            if new_image.is_some() {
                surface.image = new_image;
                surface.image_size = (room_w, room_h);
            }
            surface.growing = false;
            let src = frame.pixmap.data();
            match &mut surface.shm {
                Some(segment) => {
                    for r in &damage {
                        let r = r.intersect(&Rect::new(0, 0, w, h));
                        super::copy_bgra(
                            src,
                            &mut segment.map,
                            stride,
                            r.x as usize,
                            r.y as usize,
                            r.w as usize,
                            r.h as usize,
                        );
                    }
                }
                None => {
                    if surface.pixels.len() != size {
                        surface.pixels = vec![0; size];
                    }
                    for r in &damage {
                        let r = r.intersect(&Rect::new(0, 0, w, h));
                        super::copy_bgra(
                            src,
                            &mut surface.pixels,
                            stride,
                            r.x as usize,
                            r.y as usize,
                            r.w as usize,
                            r.h as usize,
                        );
                    }
                }
            }
            surface.visible = visible;
            surface.bar = frame
                .bar
                .map(|(rect, radius)| (rect.scaled(scale), (radius * scale as f32).round() as i32));
            if !is_window {
                surface.input = if matches!(id, SurfaceId::Panel | SurfaceId::Bar(_)) && frame.grab {
                    vec![Rect::new(0, 0, w / scale, h / scale)]
                } else {
                    frame.input.clone()
                };
            }
        }
        let Some(surface) = self.surface_ref(id) else {
            return;
        };
        if !is_window {
            let shape = match id {
                SurfaceId::Panel | SurfaceId::Bar(_) => Shape::Panel,
                SurfaceId::Notifications => Shape::Cards,
                _ => Shape::Square,
            };
            self.apply_shape(surface, &surface.input, scale, shape);
        }
        // A window mapped later stacks above the stack, so it is raised again whenever its cards
        // change, though not for a countdown step.
        if id == SurfaceId::Notifications && moved {
            let _ = self.conn.configure_window(
                surface.window,
                &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
            );
        }
        if matches!(id, SurfaceId::Panel | SurfaceId::Bar(_))
            && let Some(window) = self.surface_ref(id).map(|s| s.window)
        {
            if frame.grab {
                self.grab_window = window;
                self.popup_open = true;
            } else if self.grab_window == window {
                self.popup_open = false;
            }
            self.sync_grabs();
        }
        let Some(surface) = self.surface_ref(id) else {
            return;
        };
        if let Some(image) = surface.image {
            if new_image.is_some() {
                self.upload(surface, image, &[Rect::new(0, 0, w, h)]);
            } else {
                self.upload(surface, image, &damage);
            }
        }
        let mut to_blit = damage;
        to_blit.extend(surface.visible.iter().copied());
        self.show(surface, &to_blit);
        let _ = self.conn.flush();
    }

    fn perform(&mut self, request: &Request) {
        match request {
            Request::Window { id, action } => {
                let Some(window) = self.toplevels.iter().find(|(_, v)| **v == *id).map(|(w, _)| *w) else {
                    return;
                };
                match action {
                    WindowAction::Activate => {
                        self.send_wm_message(
                            window,
                            self.atoms._NET_ACTIVE_WINDOW,
                            [2, self.last_time, 0, 0, 0],
                        );
                    }
                    WindowAction::Minimize => {
                        self.send_wm_message(window, self.atoms.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
                    }
                    WindowAction::Unminimize => {
                        let _ = self.conn.map_window(window);
                        self.send_wm_message(
                            window,
                            self.atoms._NET_ACTIVE_WINDOW,
                            [2, self.last_time, 0, 0, 0],
                        );
                    }
                    WindowAction::Maximize | WindowAction::Unmaximize => {
                        let add = if *action == WindowAction::Maximize { 1 } else { 0 };
                        self.send_wm_message(
                            window,
                            self.atoms._NET_WM_STATE,
                            [
                                add,
                                self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
                                self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                                2,
                                0,
                            ],
                        );
                    }
                    WindowAction::Close => {
                        self.send_wm_message(
                            window,
                            self.atoms._NET_CLOSE_WINDOW,
                            [self.last_time, 2, 0, 0, 0],
                        );
                    }
                }
                let _ = self.conn.flush();
            }
            Request::MenuOpen { open, surface } => {
                if *open && let Some(window) = self.surface_ref(*surface).map(|s| s.window) {
                    self.grab_window = window;
                }
                self.popup_open = *open;
                self.sync_grabs();
                let _ = self.conn.flush();
            }
            Request::Bars(enabled) => {
                if self.bars_enabled != *enabled {
                    self.bars_enabled = *enabled;
                    self.place_bars();
                    let _ = self.conn.flush();
                }
            }
            Request::Cursor { pointer } => {
                self.pointer_shape = *pointer;
                self.apply_cursor();
                let _ = self.conn.flush();
            }
            Request::Panel {
                top,
                height,
                autohide,
            } => {
                if self.panel_top != *top || self.panel_height != *height || self.panel_autohide != *autohide
                {
                    self.panel_top = *top;
                    self.panel_height = *height;
                    self.panel_autohide = *autohide;
                    self.apply_geometry();
                    let _ = self.conn.flush();
                }
            }
            Request::OpenWindow {
                id,
                title,
                width,
                height,
                app_id,
                icon,
                ..
            } => {
                self.create_toplevel(*id, title, *width, *height, app_id, icon.as_deref());
                let _ = self.conn.flush();
            }
            Request::CloseWindow { id } => {
                self.destroy_window(*id);
                let _ = self.conn.flush();
            }
            Request::SetTitle { id, title } => {
                self.set_title(*id, title);
                let _ = self.conn.flush();
            }
            Request::TaskbarRects { surface, rects } => {
                self.task_rects.retain(|(s, _)| s != surface);
                self.task_rects.push((*surface, rects.clone()));
                self.publish_icon_geometry(*surface, rects);
                let _ = self.conn.flush();
            }
            Request::GrabKeyboard { id, grab } => {
                self.grab_window_keyboard(*id, *grab);
                let _ = self.conn.flush();
            }
            Request::StartDrag { surface, uris, .. } => {
                self.start_drag(*surface, uris.clone());
                let _ = self.conn.flush();
            }
            Request::SwitchDesktop(index) => {
                self.send_wm_message(self.root, self.atoms._NET_CURRENT_DESKTOP, [*index, 0, 0, 0, 0]);
                let _ = self.conn.flush();
            }
            Request::Notifications { width, height, top } => {
                self.place_notifications(*width, *height, *top);
                let _ = self.conn.flush();
            }
            Request::SetVolume(_)
            | Request::ToggleMute
            | Request::NotificationClosed { .. }
            | Request::ActionInvoked { .. }
            | Request::Tray(_) => {}
        }
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        let _ = self.screen;
        let _ = self.conn.flush();
    }
}

/// Validates `_SELKIES_AGENT_SCREEN` (`CARDINAL[4]` = `[x, y, w, h]`) against the root
/// screen bounds `(screen_w, screen_h)`. Any X11 client on the display can write root properties,
/// so out-of-bounds, negative, zero-sized, or overflowing values are rejected.
fn validate_agent_screen_rect(vals: &[u32], screen_w: i32, screen_h: i32) -> Option<Rect> {
    if vals.len() < 4 || screen_w <= 0 || screen_h <= 0 {
        return None;
    }
    let x = i32::try_from(vals[0]).ok()?;
    let y = i32::try_from(vals[1]).ok()?;
    let w = i32::try_from(vals[2]).ok()?;
    let h = i32::try_from(vals[3]).ok()?;
    (w >= 2
        && h >= 2
        && x >= 0
        && y >= 0
        && x.saturating_add(w) <= screen_w
        && y.saturating_add(h) <= screen_h)
        .then_some(Rect::new(x, y, w, h))
}

/// Parses an X11 `WM_CLASS` property (`instance\0class\0`) into `(instance, class)`.
/// When only one non-empty string is present it is returned as `class` with an empty `instance`.
fn parse_wm_class(value: &[u8]) -> (String, String) {
    let mut parts = value.split(|b| *b == 0).filter(|p| !p.is_empty());
    let instance = parts
        .next()
        .map(|p| String::from_utf8_lossy(p).to_string())
        .unwrap_or_default();
    let class = parts
        .next()
        .map(|p| String::from_utf8_lossy(p).to_string())
        .unwrap_or_default();
    if class.is_empty() {
        (String::new(), instance)
    } else {
        (instance, class)
    }
}

/// Whether a RandR monitor `rect` matches the validated `_SELKIES_AGENT_SCREEN` rectangle and
/// should be excluded from desktop surfaces (never excluding the primary monitor or `(0, 0)`).
fn is_agent_monitor(primary: bool, rect: Rect, agent_rect: Option<Rect>) -> bool {
    !primary && agent_rect.is_some_and(|ar| ar == rect && (ar.x > 0 || ar.y > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn parses_wm_class_variants() {
        assert_eq!(
            parse_wm_class(b"crx_abc\0Google-chrome\0"),
            ("crx_abc".to_string(), "Google-chrome".to_string())
        );
        assert_eq!(
            parse_wm_class(b"OnlyClass\0"),
            (String::new(), "OnlyClass".to_string())
        );
        assert_eq!(
            parse_wm_class(b"\0ClassOnly\0"),
            (String::new(), "ClassOnly".to_string())
        );
        assert_eq!(parse_wm_class(b""), (String::new(), String::new()));
        assert_eq!(parse_wm_class(b"\0\0"), (String::new(), String::new()));
    }

    struct Xvfb(Child);

    impl Drop for Xvfb {
        fn drop(&mut self) {
            if let Ok(pid) = i32::try_from(self.0.id()) {
                // SAFETY: kill has no memory preconditions; the pid is our own unreaped child.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while matches!(self.0.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn lock_holder(number: u32) -> Option<i32> {
        std::fs::read_to_string(format!("/tmp/.X{number}-lock"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn xvfb() -> (Xvfb, String) {
        // SAFETY: kill with signal 0 only checks that the process exists.
        let held = |number| lock_holder(number).is_some_and(|pid| unsafe { libc::kill(pid, 0) } == 0);
        for number in (160..250).filter(|n| !held(*n)) {
            let display = format!(":{number}");
            let child = Command::new("Xvfb")
                .args([
                    display.as_str(),
                    "-screen",
                    "0",
                    "1024x768x24",
                    "-noreset",
                    "-nolisten",
                    "tcp",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("Xvfb on PATH");
            let mut server = Xvfb(child);
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline && matches!(server.0.try_wait(), Ok(None)) {
                if x11rb::connect(Some(&display)).is_ok() {
                    if lock_holder(number) == i32::try_from(server.0.id()).ok() {
                        return (server, display);
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        panic!("no display number from 160 yielded an Xvfb of this test's own");
    }

    #[test]
    fn inherits_root_cursor_and_reloads_cursors_on_resource_manager_without_scale_change() {
        use x11rb::protocol::xfixes;

        let (_server, display) = xvfb();
        let (ctrl, screen) = RustConnection::connect(Some(&display)).expect("connect");
        xfixes::query_version(&ctrl, 4, 0)
            .expect("xfixes")
            .reply()
            .expect("xfixes");
        let root = ctrl.setup().roots[screen].root;

        // Put a distinct core glyph cursor (crosshair = 34) on the root window so we can verify
        // desktop, panel, and shell windows keep `x11rb::NONE` and inherit the WM's root cursor.
        let font = ctrl.generate_id().expect("font id");
        let root_cursor = ctrl.generate_id().expect("cursor id");
        ctrl.open_font(font, b"cursor").expect("open cursor font");
        ctrl.create_glyph_cursor(
            root_cursor,
            font,
            font,
            34,
            35,
            0,
            0,
            0,
            u16::MAX,
            u16::MAX,
            u16::MAX,
        )
        .expect("glyph cursor");
        ctrl.close_font(font).expect("close font");
        ctrl.change_window_attributes(
            root,
            &xproto::ChangeWindowAttributesAux::new().cursor(root_cursor),
        )
        .expect("set root cursor")
        .check()
        .expect("set root cursor");

        let cursor_at = |win: xproto::Window, x: i16, y: i16| {
            ctrl.warp_pointer(x11rb::NONE, win, 0, 0, 0, 0, x, y)
                .expect("warp")
                .check()
                .expect("warp");
            let reply = xfixes::get_cursor_image(&ctrl)
                .expect("get_cursor_image")
                .reply()
                .expect("get_cursor_image");
            (reply.cursor_serial, reply.width, reply.height)
        };
        let (root_serial, _, _) = cursor_at(root, 10, 10);

        let set_resources = |dpi: u32, cursor_size: u32| {
            ctrl.change_property8(
                xproto::PropMode::REPLACE,
                root,
                xproto::AtomEnum::RESOURCE_MANAGER,
                xproto::AtomEnum::STRING,
                format!("Xft.dpi:\t{dpi}\nXcursor.size:\t{cursor_size}\n").as_bytes(),
            )
            .expect("resources")
            .check()
            .expect("resources");
        };

        set_resources(120, 24);
        let mut backend = X11Backend::connect_display(Some(&display)).expect("backend connect");
        // The server takes two connections' requests in no fixed order: it has to have answered the
        // backend before `ctrl` names one of its windows.
        backend.conn.sync().expect("sync");
        assert_eq!(backend.scale, 1);
        assert_eq!(backend.cursor_arrow, None);
        let Some(initial_hand) = backend.cursor_hand else {
            eprintln!("skipped: no cursor theme here");
            return;
        };
        let initial_drag = backend.cursor_drag.expect("drag cursor loaded");
        assert_ne!(initial_hand, x11rb::NONE);
        assert_ne!(initial_drag, x11rb::NONE);

        // Shape the panel to a top strip so `(200, 200)` on `desktop.window` and `(50, 50)` on
        // the opened shell window are not occluded by the full-screen panel window.
        let panel_strip = [xproto::Rectangle {
            x: 0,
            y: 0,
            width: 200,
            height: 40,
        }];
        for kind in [shape::SK::BOUNDING, shape::SK::INPUT] {
            ctrl.shape_rectangles(
                shape::SO::SET,
                kind,
                xproto::ClipOrdering::UNSORTED,
                backend.panel.window,
                0,
                0,
                &panel_strip,
            )
            .expect("shape panel")
            .check()
            .expect("shape panel");
        }

        // Both desktop and panel windows inherit the root window's cursor at startup.
        let (desktop_serial_24, _, _) = cursor_at(backend.desktop.window, 200, 200);
        let (panel_serial_24, _, _) = cursor_at(backend.panel.window, 100, 10);
        assert_eq!(desktop_serial_24, root_serial);
        assert_eq!(panel_serial_24, root_serial);

        // When pointer_shape is active, the hand cursor is applied.
        backend.pointer_shape = true;
        backend.apply_cursor();
        backend.conn.sync().expect("sync");
        let (hand_serial_24, width_hand_24, _) = cursor_at(backend.panel.window, 100, 10);
        assert_ne!(hand_serial_24, root_serial);

        // Updating `Xcursor.size` without a scale change reloads hand and drag cursors and
        // reapplies the active hand cursor onto live X11 windows.
        set_resources(120, 48);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let _ = backend.dispatch(true).expect("dispatch");
            if backend.cursor_hand != Some(initial_hand) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        backend.conn.sync().expect("sync");
        assert_eq!(backend.scale, 1);
        assert_eq!(backend.cursor_arrow, None);
        assert_ne!(backend.cursor_hand, Some(initial_hand));
        assert_ne!(backend.cursor_drag, Some(initial_drag));

        let (hand_serial_48, width_hand_48, height_hand_48) = cursor_at(backend.panel.window, 100, 10);
        assert_ne!(hand_serial_48, hand_serial_24);
        assert_ne!(hand_serial_48, root_serial);
        if std::env::var_os("XCURSOR_SIZE").is_none() && width_hand_24 == 24 {
            assert_eq!((width_hand_48, height_hand_48), (48, 48));
        }

        // Returning to arrow (`pointer_shape = false`) restores root-cursor inheritance on all
        // windows, including newly opened shell windows.
        backend.pointer_shape = false;
        backend.apply_cursor();
        backend.perform(&Request::OpenWindow {
            id: 1,
            title: "Files".to_string(),
            width: 300,
            height: 200,
            app_id: "files",
            icon_name: "folder",
            icon: None,
        });
        backend.conn.sync().expect("sync");
        let (desktop_serial_after, _, _) = cursor_at(backend.desktop.window, 200, 200);
        let (win_serial, _, _) = cursor_at(backend.windows[0].surface.window, 50, 50);
        assert_eq!(desktop_serial_after, root_serial);
        assert_eq!(win_serial, root_serial);
    }

    #[test]
    fn grab_keyboard_on_focused_window_emits_no_keyboard_focus_events() {
        let (_server, display) = xvfb();
        let mut backend = X11Backend::connect_display(Some(&display)).expect("backend connect");

        backend.perform(&Request::OpenWindow {
            id: 1,
            title: "Settings".to_string(),
            width: 300,
            height: 200,
            app_id: "settings",
            icon_name: "settings",
            icon: None,
        });
        let win = backend.windows[0].surface.window;
        backend
            .conn
            .set_input_focus(xproto::InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME)
            .expect("focus")
            .check()
            .expect("focus");
        let _ = backend.dispatch(true).expect("drain initial focus events");

        backend.perform(&Request::GrabKeyboard { id: 1, grab: true });
        backend.conn.sync().expect("sync grab");
        let grab_events = backend.dispatch(true).expect("dispatch grab");
        assert!(
            !grab_events
                .iter()
                .any(|e| matches!(e, Event::KeyboardLeave { .. } | Event::KeyboardEnter { .. })),
            "grabbing keyboard emitted focus events: {grab_events:?}"
        );

        backend.perform(&Request::GrabKeyboard { id: 1, grab: false });
        backend.conn.sync().expect("sync ungrab");
        let ungrab_events = backend.dispatch(true).expect("dispatch ungrab");
        assert!(
            !ungrab_events
                .iter()
                .any(|e| matches!(e, Event::KeyboardLeave { .. } | Event::KeyboardEnter { .. })),
            "ungrabbing keyboard emitted focus events: {ungrab_events:?}"
        );
    }

    #[test]
    fn validates_agent_screen_root_property_bounds() {
        assert_eq!(
            validate_agent_screen_rect(&[1928, 1088, 1920, 1080], 3848, 2168),
            Some(Rect::new(1928, 1088, 1920, 1080))
        );
        assert_eq!(validate_agent_screen_rect(&[0, 0, 1920], 3848, 2168), None);
        assert_eq!(
            validate_agent_screen_rect(&[1928, 1088, 1920, 1080], 0, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_rect(&[u32::MAX, 0, 1920, 1080], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_rect(&[0, u32::MAX, 1920, 1080], 3848, 2168),
            None
        );
        assert_eq!(validate_agent_screen_rect(&[0, 0, 0, 1080], 3848, 2168), None);
        assert_eq!(validate_agent_screen_rect(&[0, 0, 1, 1080], 3848, 2168), None);
        assert_eq!(validate_agent_screen_rect(&[0, 0, 1920, 0], 3848, 2168), None);
        assert_eq!(validate_agent_screen_rect(&[0, 0, 1920, 1], 3848, 2168), None);
        assert_eq!(
            validate_agent_screen_rect(&[i32::MAX as u32, 0, 100, 100], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_rect(&[1929, 1088, 1920, 1080], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_rect(&[1928, 1089, 1920, 1080], 3848, 2168),
            None
        );
    }

    #[test]
    fn agent_screen_property_bounds_enforced_on_x11_root() {
        let (_server, display) = xvfb();
        let (ctrl, screen) = RustConnection::connect(Some(&display)).expect("connect");
        let root = ctrl.setup().roots[screen].root;
        let prop_atom = ctrl
            .intern_atom(false, b"_SELKIES_AGENT_SCREEN")
            .expect("atom")
            .reply()
            .expect("atom")
            .atom;

        let stamp = |words: &[u32]| {
            ctrl.change_property32(
                xproto::PropMode::REPLACE,
                root,
                prop_atom,
                xproto::AtomEnum::CARDINAL,
                words,
            )
            .expect("stamp")
            .check()
            .expect("stamp");
        };

        // Malformed / out-of-bounds property on root before backend connects is ignored.
        stamp(&[600, 500, 900, 900]);
        let mut backend = X11Backend::connect_display(Some(&display)).expect("backend connect");
        assert_eq!(backend.read_agent_screen(), None);
        assert_eq!((backend.desktop.width, backend.desktop.height), (1024, 768));

        // Negative-when-cast and overflow properties are rejected on PropertyNotify too.
        stamp(&[u32::MAX, 0, 100, 100]);
        backend.conn.sync().expect("sync");
        let _ = backend.dispatch(true).expect("dispatch");
        assert_eq!(backend.read_agent_screen(), None);

        // In-bounds property is accepted and cleared again when deleted.
        stamp(&[512, 384, 512, 384]);
        backend.conn.sync().expect("sync");
        let _ = backend.dispatch(true).expect("dispatch");
        assert_eq!(backend.read_agent_screen(), Some(Rect::new(512, 384, 512, 384)));

        ctrl.delete_property(root, prop_atom)
            .expect("delete")
            .check()
            .expect("delete");
        backend.conn.sync().expect("sync");
        let _ = backend.dispatch(true).expect("dispatch");
        assert_eq!(backend.read_agent_screen(), None);
    }

    #[test]
    fn excludes_anchored_agent_monitor_at_zero_y() {
        let anchored = Rect::new(7688, 0, 1920, 1080);
        assert!(is_agent_monitor(false, anchored, Some(anchored)));
        assert!(!is_agent_monitor(true, anchored, Some(anchored)));

        let vertical = Rect::new(0, 1088, 1920, 1080);
        assert!(is_agent_monitor(false, vertical, Some(vertical)));

        let origin = Rect::new(0, 0, 1920, 1080);
        assert!(!is_agent_monitor(false, origin, Some(origin)));
        assert!(!is_agent_monitor(false, origin, Some(anchored)));
        assert!(!is_agent_monitor(false, anchored, None));
    }
}
