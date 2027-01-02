/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The window manager's engine: one window model and one set of decisions for both backends.
//!
//! The engine is a [`WindowPolicy`]: a backend hands it the compositor's events (a window added,
//! mapped, resized, or gone, a request, the pointer, a key, a tick) and applies the commands it
//! answers with (a configure, the stacking order, the focus, a frame, an overlay, an effect). It
//! holds every managed window with its geometry, states, and frame, the stacking order in
//! openbox's layers (desktop, below, normal, above, dock, and a focused fullscreen window over
//! all), the focus history Alt-Tab cycles and a closed window falls back through, the drag in
//! progress, the open menu, the running effects, and the virtual desktops: one set for the whole
//! layout, each window on one of them or on all, where a window on another desktop stays in the
//! stacking order but is hidden from the backend, the pointer, Alt-Tab, and placement the way a
//! minimized window is, and comes back where it stood when its desktop is current again. Geometry is in the compositor's logical
//! layout coordinates throughout; what differs per backend is only how a command is carried out.
//!
//! Decisions follow openbox where the images' configuration assumes it: a new window is focused
//! unless it declines focus or a rule says no, placed on the output under the pointer in the free
//! spot overlapping the least, framed unless it draws its own frame or asks for none; a click
//! focuses and raises; a modal dialog stays above its parent and takes the focus its parent is
//! given; a closed window's focus goes to the most recently focused one still shown; the bindings
//! are the ones `rc.xml` names over openbox's defaults. Every frame, menu, and on-screen display
//! is drawn through [`crate::frame`] and [`crate::menu`] from the desktop shell's own theme, so a
//! session looks the same whichever backend runs it.

pub mod effects;
pub mod grab;
pub mod memory;
pub mod pipes;
pub mod place;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pixelflux::wm::{
    Command, DesktopView, DragView, Event, Extents, Frame, KeyEvent, MenuEntryKind, MenuEntryView, MenuView,
    Modifiers, OutputId, OutputInfo, PointerEvent, PointerKind, Rect, Request, ResizeEdge, Size, States,
    Transform, Under, Verdict, WindowId, WindowInfo, WindowPolicy, WindowType, WindowView,
};

use self::effects::{EffectKind, Effects};
use self::grab::{Grab, GrabKind, Zone};
use self::memory::{Remembered, WindowMemory};
use self::pipes::PipeJob;
use crate::config::{
    Action, Backend, Config, Context, DesktopTarget, Direction, KeyBind, MenuItem, Menus, MouseEvent,
    PlacementMonitor, RuleLayer, lower_keysym,
};
use crate::frame::{self, Appearance, Renderer};
use crate::i18n::tr;
use crate::menu::{self, Entry, Level, Target};
use crate::theme::ThemeWatch;
use selkies_draw::apps::{self, Apps};
use selkies_draw::geom::Rect as DrawRect;
use selkies_draw::render::Canvas;
use selkies_draw::style::with_alpha;
use selkies_draw::tiny_skia::Pixmap;

/// What starts the programs the configuration names: `Execute` actions and pipe menus, run with
/// the display environment the backend knows.
pub trait Launcher: Send {
    /// Start a command line through the shell, detached.
    fn spawn(&mut self, command: &str);
    /// The environment a child is given, for the pipe menus' commands.
    fn env(&self) -> Vec<(String, String)>;
    /// The X server the compositor brought up for its X11 clients is on this display.
    fn set_x11_display(&mut self, _display: u32) {}
    /// The session's mode; a launcher that runs no session reports the desktop, fixed.
    fn session(&self) -> SessionMode {
        SessionMode {
            desktop: true,
            switchable: false,
            server_switch: false,
            maximize: false,
            keep_maximized: false,
            application: None,
        }
    }
    /// Switch the session to the desktop or to the application alone: from the menus
    /// (`by_server` false), asked only of a session that reports itself switchable, or for the
    /// server (`by_server`), asked only of one that reports [`SessionMode::server_switch`].
    fn set_desktop(&mut self, _on: bool, _by_server: bool) {}
    /// Run the session's application again, once everything it started has ended.
    fn relaunch(&mut self) {}
    /// What the image takes away from the window manager over its files.
    fn policy(&self) -> crate::config::Policy {
        crate::config::Policy::default()
    }
}

/// The session's mode as the window manager meets it: whether the desktop shell runs or the
/// application alone fills the screen, and what the user and the image allow of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionMode {
    /// The desktop shell runs; otherwise the session is the application alone.
    pub desktop: bool,
    /// The menus offer the switch between the two.
    pub switchable: bool,
    /// The server may switch between the two ([`Event::DesktopMode`]): the mode is not locked
    /// and the shell is installed, whether or not the menus offer the switch.
    pub server_switch: bool,
    /// The application alone has its windows maximized as they open, and tiled as the session
    /// switches to it.
    pub maximize: bool,
    /// The application alone keeps the windows it maximizes maximized, on every virtual
    /// desktop, for a kiosk ([`Engine::keeps_maximized`]).
    pub keep_maximized: bool,
    /// Whether what the session's autostart started runs; `None` where there is no autostart.
    pub application: Option<bool>,
}

/// Linux event codes of the pointer buttons.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// Overlay keys: the Alt-Tab list, the quick-tile zone a drag will land in and the title it
/// carries over its glide, and the menu levels from `MENU_KEY` up.
const CYCLE_KEY: u32 = 1;
const TILE_KEY: u32 = 2;
const TILE_TITLE_KEY: u32 = 3;
const MENU_KEY: u32 = 100;

/// The menu id the engine fills with the installed applications by category, whatever a menu
/// file says it executes, so the images' `menu.xml` names it for openbox and labwc and gets the
/// same menu here without a pipe.
pub const APPLICATIONS_MENU: &str = "selkies-applications";
/// The menu id of the window menu's desktops submenu, built here.
const SEND_TO_DESKTOP_MENU: &str = "client-send-to-desktop-menu";
/// The menu id of the window list's agent-screen submenu, built here.
const AGENT_LIST_MENU: &str = "client-list-agent-menu";

/// Stable output id reserved for the headless agent screen (`_SELKIES_AGENT_SCREEN`, `Seat 1`).
pub const AGENT_OUTPUT_ID: OutputId = 0xffff_fffe;

/// The icon the window list's submenu takes where its menu file gives it none, as the
/// applications' submenu takes its own.
const WINDOWS_ICON: &str = "preferences-system-windows";
/// The ids of the applications menu's category submenus: the prefix and the category's name.
const APPLICATIONS_CATEGORY_PREFIX: &str = "selkies-applications/";

/// The translation key of a category's name, a static the catalogs carry.
fn category_key(name: &str) -> &'static str {
    match name {
        "Multimedia" => "Multimedia",
        "Development" => "Development",
        "Education" => "Education",
        "Games" => "Games",
        "Graphics" => "Graphics",
        "Internet" => "Internet",
        "Office" => "Office",
        "Science" => "Science",
        "Settings" => "Settings",
        "System" => "System",
        "Utilities" => "Utilities",
        _ => "Other",
    }
}

/// How far a cascade steps.
const CASCADE_STEP: i32 = frame::TITLE_HEIGHT;

/// Virtual desktops unless the desktop's settings or `rc.xml` say otherwise, and the most either
/// may ask for.
const DEFAULT_DESKTOPS: u32 = 2;
const MAX_DESKTOPS: u32 = 16;

/// The X keysyms the engine reads itself.
mod keys {
    pub const ESCAPE: u32 = 0xff1b;
    pub const RETURN: u32 = 0xff0d;
    pub const KP_ENTER: u32 = 0xff8d;
    pub const SPACE: u32 = 0x20;
    pub const LEFT: u32 = 0xff51;
    pub const UP: u32 = 0xff52;
    pub const RIGHT: u32 = 0xff53;
    pub const DOWN: u32 = 0xff54;
    pub const ALT_L: u32 = 0xffe9;
    pub const ALT_R: u32 = 0xffea;
    pub const SUPER_L: u32 = 0xffeb;
    pub const SUPER_R: u32 = 0xffec;
    pub const CONTROL_L: u32 = 0xffe3;
    pub const CONTROL_R: u32 = 0xffe4;
    pub const SHIFT_L: u32 = 0xffe1;
    pub const SHIFT_R: u32 = 0xffe2;
    pub const META_L: u32 = 0xffe7;
    pub const META_R: u32 = 0xffe8;
}

/// The modifiers held with a key, less the one the key itself is: a compositor reports a
/// modifier's own bit set on its press, an X server not yet, and a bind on a bare modifier
/// (`Super_L`) has to match on both.
fn without_own_modifier(mut modifiers: Modifiers, keysym: u32) -> Modifiers {
    match keysym {
        keys::SUPER_L | keys::SUPER_R => modifiers.logo = false,
        keys::ALT_L | keys::ALT_R | keys::META_L | keys::META_R => modifiers.alt = false,
        keys::CONTROL_L | keys::CONTROL_R => modifiers.ctrl = false,
        keys::SHIFT_L | keys::SHIFT_R => modifiers.shift = false,
        _ => {}
    }
    modifiers
}

/// Whether a keysym is a modifier key.
fn is_modifier(keysym: u32) -> bool {
    matches!(
        keysym,
        keys::ALT_L
            | keys::ALT_R
            | keys::SUPER_L
            | keys::SUPER_R
            | keys::CONTROL_L
            | keys::CONTROL_R
            | keys::SHIFT_L
            | keys::SHIFT_R
            | keys::META_L
            | keys::META_R
    )
}

/// The modifiers that take part in matching a bind: the locks do not.
fn bind_modifiers(m: Modifiers) -> Modifiers {
    Modifiers {
        shift: m.shift,
        ctrl: m.ctrl,
        alt: m.alt,
        logo: m.logo,
        caps_lock: false,
        num_lock: false,
    }
}

/// The stacking layer of a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Desktop,
    Below,
    Normal,
    Above,
    Dock,
    Fullscreen,
}

/// What a frame was last drawn from; a frame is drawn again only when this changes.
#[derive(Clone, Debug, PartialEq)]
struct FrameKey {
    title: String,
    active: bool,
    maximized: bool,
    shaded: bool,
    shadow: bool,
    hover: Option<Context>,
    pressed: Option<Context>,
    width: i32,
    height: i32,
    scale: i32,
    look: u64,
    icon: bool,
}

/// One managed window.
struct Win {
    info: WindowInfo,
    mapped: bool,
    /// Whether the engine has chosen the window's place.
    placed: bool,
    /// The client area the engine wants, in layout coordinates; the committed one while a
    /// window that follows its commits ([`Engine::follows_commits`]) is resized.
    rect: Rect,
    /// The size the client last drew at.
    committed: Option<Size>,
    /// The edge the last resize drag held still, until the client answers the drag's last
    /// configure.
    resize_anchor: Option<ResizeEdge>,
    /// Native geometry and resize hints for a scaled X11 client.
    pixel_resize: Option<grab::PixelResize>,
    /// The geometry before a maximize, a quick tile, or fullscreen.
    saved: Option<Rect>,
    /// The quick-tile zone the window fills, exclusive with `maximized`.
    tile: Option<Zone>,
    /// The virtual desktop the window is on, `None` for every desktop.
    desktop: Option<u32>,
    /// Whether the window is on a desktop other than the current one.
    hidden: bool,
    maximized: bool,
    fullscreen: bool,
    minimized: bool,
    shaded: bool,
    above: bool,
    below: bool,
    decorated: bool,
    attention: bool,
    skip_taskbar: bool,
    focusable: bool,
    /// Whether X11 must ask the client to take focus and wait for it to do so.
    x11_focus_via_protocol: bool,
    /// The last configure sent, so an unchanged one is not sent again.
    sent: Option<(Rect, States)>,
    frame_key: Option<FrameKey>,
    output: OutputId,
    taskbar: Option<Rect>,
    hover: Option<Context>,
    pressed: Option<Context>,
    layer_rule: Option<RuleLayer>,
    /// Minimized by a show-desktop, to come back with the restore.
    by_show_desktop: bool,
    /// Parked on the headless agent screen (`Seat 1`), isolated from Seat 0 focus and taskbar.
    on_agent_screen: bool,
    /// The size a window too large for the agent screen was given there, and its own, which it
    /// gets back with the user unless it was resized meanwhile.
    fitted_to_agent: Option<(Size, Size)>,
}

impl Win {
    fn accepts_focus(info: &WindowInfo) -> bool {
        info.accepts_focus
            && !matches!(
                info.window_type,
                WindowType::Dock
                    | WindowType::Desktop
                    | WindowType::Notification
                    | WindowType::Tooltip
                    | WindowType::Splash
                    | WindowType::Dnd
            )
    }

    fn kind_layer(&self, focused: bool) -> Layer {
        if self.fullscreen && focused {
            return Layer::Fullscreen;
        }
        match self.info.window_type {
            WindowType::Desktop => Layer::Desktop,
            WindowType::Dock => Layer::Dock,
            WindowType::Notification => Layer::Above,
            _ => {
                if self.above || self.layer_rule == Some(RuleLayer::Above) {
                    Layer::Above
                } else if self.below || self.layer_rule == Some(RuleLayer::Below) {
                    Layer::Below
                } else {
                    Layer::Normal
                }
            }
        }
    }

    /// Whether the window is shown: mapped and not minimized.
    fn shown(&self) -> bool {
        self.mapped && !self.minimized && !self.hidden
    }

    /// Keep the window's geometry to return to from a maximize or fullscreen, where it has a
    /// size; one with none yet has nothing to return to.
    fn save_geometry(&mut self) {
        if self.rect.w > 0 && self.rect.h > 0 {
            self.save_rect();
        }
    }

    fn save_rect(&mut self) {
        self.saved = Some(self.rect);
        if let Some(grid) = &mut self.pixel_resize {
            grid.saved = Some(grid.place(self.rect));
        }
    }

    fn take_saved_rect(&mut self) -> Option<Rect> {
        let rect = self.saved.take()?;
        if let Some(grid) = &mut self.pixel_resize
            && let Some(pixels) = grid.saved.take()
        {
            grid.logical = rect;
            grid.pixels = pixels;
        }
        Some(rect)
    }

    /// Whether the window's type and flags allow it in a taskbar or window list.
    fn listed_type(&self) -> bool {
        !self.skip_taskbar
            && matches!(
                self.info.window_type,
                WindowType::Normal | WindowType::Dialog | WindowType::Utility
            )
    }

    /// Whether the window takes part in the taskbar and Alt-Tab.
    fn listed(&self) -> bool {
        !self.on_agent_screen && self.listed_type()
    }

    fn states(&self, focused: bool) -> States {
        States {
            activated: focused,
            maximized: self.maximized,
            fullscreen: self.fullscreen,
            resizing: false,
            minimized: self.minimized,
            hidden: self.hidden,
            ..States::default()
        }
    }
}

/// A button held down since its press, until it is released.
#[derive(Clone, Copy, Debug)]
struct Press {
    button: u32,
    modifiers: Modifiers,
    context: Context,
    window: Option<WindowId>,
    at: (f64, f64),
    dragged: bool,
    consumed: bool,
}

/// The open menu: its levels, root first, and what it is about.
struct MenuState {
    levels: Vec<Level>,
    /// The window a window menu or a window list acts on.
    window: Option<WindowId>,
    output: OutputId,
    /// A button held since the press that opened the menu, so its release does not pick.
    opening_button: Option<u32>,
}

/// An Alt-Tab in progress.
struct Cycle {
    windows: Vec<WindowId>,
    index: usize,
    /// The modifiers of the bind that started it; their release applies the choice.
    modifiers: Modifiers,
}

/// Whose pointer an event is: the user's, or the agent's on its own screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PointerSeat {
    #[default]
    User,
    Agent,
}

/// What the engine keeps of the agent's pointer; the user's is in the [`Engine`] itself.
#[derive(Default)]
struct SeatPointerState {
    pointer: (f64, f64),
    press: Option<Press>,
    last_click: Option<(u32, Context, Option<WindowId>, u32)>,
    grab: Option<Grab>,
    resized_at: Option<Instant>,
    paced_resize: Option<(f64, f64)>,
}

/// The engine; see the module documentation.
pub struct Engine {
    config: Config,
    menus: Menus,
    backend: Backend,
    theme: ThemeWatch,
    /// Counts theme changes, so a frame drawn under an older look is drawn again.
    look_generation: u64,
    renderer: Renderer,
    launcher: Box<dyn Launcher>,
    /// The session's mode as the launcher last reported it.
    session: SessionMode,
    /// A client shows each window as one of its own ([`Event::ShownApart`]).
    apart: bool,
    /// The file the desktop shell publishes its icons in ([`selkies_draw::desktop_icons`]).
    shell_icons_path: Option<std::path::PathBuf>,
    /// The shell's icons as last read, with the file's modification time.
    shell_icons: (Option<std::time::SystemTime>, Vec<selkies_draw::geom::Rect>),
    outputs: Vec<OutputInfo>,
    windows: HashMap<WindowId, Win>,
    /// Every shown window, bottom first, within and across layers.
    stack: Vec<WindowId>,
    /// Focus history, most recent first.
    mru: Vec<WindowId>,
    focus: Option<WindowId>,
    /// Last eligible client window under the pointer, for edge-triggered follow-mouse focus.
    hovered_window: Option<WindowId>,
    /// Whether pointer motion leaves the focus where it is ([`Engine::pause_follow_mouse`]).
    follow_paused: bool,
    /// Pending globally-active X11 focus offer (`(window, raise_on_confirm)`).
    pending_x11_focus: Option<(WindowId, bool)>,
    /// Logical bounding rectangle of `_SELKIES_AGENT_SCREEN` (`Seat 1`), when active.
    agent_screen: Option<Rect>,
    /// Separate keyboard focus and focus history for `Seat 1` (`Agent keyboard`).
    agent_focus: Option<WindowId>,
    agent_mru: Vec<WindowId>,
    /// Pending `Seat 1` focus target for the X11 backend to apply via `XISetFocus`.
    agent_focus_changed: Option<Option<WindowId>>,
    /// Active burst-pinned `Seat 1` window and its monotonic expiry (`<= 15s`), preventing
    /// unrelated-PID `screen_2` popups/splashes from stealing `Seat 1` focus or top Z-order.
    agent_pinned: Option<(WindowId, Instant)>,
    /// PIDs currently assigned to `Seat 1` (`screen_2`) mapped to their last activity timestamp,
    /// kept for 60s after a splash window closes so delayed main windows still open on `screen_2`
    /// instead of escaping to `Seat 0`.
    agent_pids: HashMap<u32, Instant>,
    pointer: (f64, f64),
    press: Option<Press>,
    last_click: Option<(u32, Context, Option<WindowId>, u32)>,
    grab: Option<Grab>,
    /// When a resize the engine drives last went out ([`Engine::grab_motion`]).
    resized_at: Option<Instant>,
    /// The pointer of a resize motion held for the next stream frame.
    paced_resize: Option<(f64, f64)>,
    /// Isolated pointer/press/grab state for `Seat 1` (`_SELKIES_AGENT_SCREEN`).
    agent_seat: SeatPointerState,
    menu: Option<MenuState>,
    cycle: Option<Cycle>,
    effects: Effects,
    pipes: Vec<PipeJob>,
    /// The quick-tile zone the move drag in progress would land in, on which output.
    tile_preview: Option<(Zone, OutputId)>,
    /// The ghost of the dragged window gliding into that zone, or back out of it.
    tile_ghost: Option<TileGhost>,
    /// The zone the pointer of a move drag rests in before it is shown, see [`TileDwell`].
    tile_dwell: Option<TileDwell>,
    /// The windows of the desktop just left that slide out before the compositor is told
    /// they are hidden.
    sliding_out: HashSet<WindowId>,
    /// What the desktop shell was last told about the bar's edge, see [`BarLink`].
    bar_link: Arc<Mutex<BarLink>>,
    /// How many virtual desktops there are, and which one is shown.
    desktop_count: u32,
    current_desktop: u32,
    /// Where each application's window last stood.
    memory: WindowMemory,
    /// The desktop entries the applications menu lists, read when it first opens and again
    /// once an applications directory changed or the configuration was reloaded.
    apps: Option<Apps>,
    /// Keycodes whose press was taken, so their release is taken too.
    consumed_keys: HashSet<u32>,
    /// A bind that runs on its key's release, armed by the press, disarmed by another key.
    release_bind: Option<KeyBind>,
    cursor: &'static str,
    showing_desktop: bool,
    unknown_logged: HashSet<String>,
    now: Instant,
    out: Vec<Command>,
    /// The next time the engine wants a tick for the theme watch.
    theme_poll: Instant,
}

impl Engine {
    /// An engine for a backend, its configuration and menus read from the files, its programs
    /// started through `launcher`.
    pub fn new(backend: Backend, launcher: Box<dyn Launcher>) -> Engine {
        let config = Config::load(backend, launcher.policy());
        let theme = ThemeWatch::new();
        Engine::build(backend, launcher, config, theme)
    }

    /// An engine built with an explicit configuration (for integration tests isolated from
    /// host user config files).
    pub fn with_config(backend: Backend, launcher: Box<dyn Launcher>, config: Config) -> Engine {
        Engine::build(backend, launcher, config, ThemeWatch::empty())
    }

    fn build(backend: Backend, launcher: Box<dyn Launcher>, config: Config, theme: ThemeWatch) -> Engine {
        let menus = Menus::load(&config);
        crate::i18n::select(
            selkies_draw::style::desktop_values()
                .get("language")
                .map(String::as_str),
        );
        let renderer = Renderer::new(theme.icon_theme.as_deref());
        let sources: Vec<String> = config
            .sources
            .iter()
            .chain(menus.sources.iter())
            .map(|p| p.display().to_string())
            .collect();
        log::info!(
            target: "wm",
            "window manager on {}: {} keybinds, {} mousebinds, {} menus, configuration from {}",
            match backend {
                Backend::Wayland => "Wayland",
                Backend::X11 => "X11",
            },
            config.keybinds.len(),
            config.mousebinds.len(),
            menus.menus.len(),
            if sources.is_empty() { "the defaults".to_string() } else { sources.join(", ") }
        );
        if let Some(name) = &config.theme_name {
            log::debug!(target: "wm", "rc.xml names the {name} theme; the frames follow the desktop's theme");
        }
        let now = Instant::now();
        let desktop_count = theme
            .desktops
            .or(config.desktops)
            .unwrap_or(DEFAULT_DESKTOPS)
            .clamp(1, MAX_DESKTOPS);
        let engine = Engine {
            theme_poll: now + Duration::from_secs(1),
            config,
            menus,
            backend,
            theme,
            look_generation: 0,
            renderer,
            session: launcher.session(),
            apart: false,
            shell_icons_path: selkies_draw::desktop_icons::path(),
            shell_icons: (None, Vec::new()),
            launcher,
            outputs: Vec::new(),
            windows: HashMap::new(),
            stack: Vec::new(),
            mru: Vec::new(),
            focus: None,
            hovered_window: None,
            follow_paused: false,
            pending_x11_focus: None,
            agent_screen: None,
            agent_focus: None,
            agent_mru: Vec::new(),
            agent_focus_changed: None,
            agent_pinned: None,
            agent_pids: HashMap::new(),
            pointer: (0.0, 0.0),
            press: None,
            last_click: None,
            grab: None,
            resized_at: None,
            paced_resize: None,
            agent_seat: SeatPointerState::default(),
            menu: None,
            cycle: None,
            effects: Effects::default(),
            pipes: Vec::new(),
            tile_preview: None,
            tile_dwell: None,
            sliding_out: HashSet::new(),
            bar_link: Arc::new(Mutex::new(BarLink::default())),
            tile_ghost: None,
            desktop_count,
            current_desktop: 0,
            memory: WindowMemory::load(),
            apps: None,
            consumed_keys: HashSet::new(),
            release_bind: None,
            cursor: "default",
            showing_desktop: false,
            unknown_logged: HashSet::new(),
            now,
            out: vec![Command::Desktops {
                count: desktop_count,
                current: 0,
            }],
        };
        engine.publish_keybinds();
        engine
    }

    /// Whether a bind that runs on its key's release is armed, for a backend that sees only
    /// the keys it grabbed and has to watch for the press that disarms it.
    pub fn release_bind_armed(&self) -> bool {
        self.release_bind.is_some()
    }

    /// A key the backend saw pressed outside the engine's own events: a key other than a
    /// modifier disarms the release bind, as it does when the engine sees the press itself.
    pub fn note_key_pressed(&mut self, keysym: u32) {
        if !is_modifier(keysym) {
            self.release_bind = None;
        }
    }

    /// The desktop a window is on, `None` for every desktop, for a backend that publishes it.
    pub fn desktop_of(&self, id: WindowId) -> Option<u32> {
        self.win(id).and_then(|w| w.desktop)
    }

    /// Move a window to a desktop at a client's or a pager's request, as a backend relays it
    /// outside the event stream; the commands that follow are pushed onto `out`.
    pub fn send_window_to_desktop(&mut self, id: WindowId, desktop: Option<u32>, out: &mut Vec<Command>) {
        self.send_to_desktop(id, desktop, false);
        out.append(&mut self.out);
    }

    /// The key bindings in force, for a backend that grabs them.
    pub fn keybinds(&self) -> &[KeyBind] {
        &self.config.keybinds
    }

    /// Write the shortcuts in force where the desktop shell reads them for its Shortcuts page:
    /// `selkies-wm/keybinds` under the runtime directory, a line a bind, tab-separated. A
    /// configured bind is its chord's canonical spelling (empty where an override disabled it),
    /// the spelling the configuration gave it, its label, and what it does in the session's
    /// language; a bind the user added is `execute`, its spelling, its label, and the command.
    /// The shell writes its overrides against the origin spellings. Written only when the text
    /// changed.
    fn publish_keybinds(&self) {
        let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
            return;
        };
        let dir = std::path::PathBuf::from(runtime).join("selkies-wm");
        let path = dir.join("keybinds");
        let mut text = String::new();
        for bind in &self.config.keybinds {
            let label = crate::config::chord_label(bind.modifiers, bind.keysym);
            if bind.custom() {
                if let Some(Action::Execute(command)) = bind.actions.first() {
                    text.push_str(&format!("execute\t{}\t{label}\t{command}\n", bind.spec()));
                }
                continue;
            }
            let description = bind
                .actions
                .iter()
                .map(|a| a.description())
                .collect::<Vec<_>>()
                .join(", ");
            if description.is_empty() {
                continue;
            }
            text.push_str(&format!(
                "{}\t{}\t{label}\t{description}\n",
                bind.spec(),
                bind.origin
            ));
        }
        if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            return;
        }
        if let Err(error) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, text)) {
            log::debug!(target: "wm", "shortcuts not published to {}: {error}", path.display());
        }
    }

    /// Update a scaled X11 client's native hints, preserving an in-progress drag.
    pub(crate) fn x11_size_hints(
        &mut self,
        id: WindowId,
        hints: pixelflux::wm::SizeHints,
        scale: i32,
        pixels: Rect,
    ) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if scale == 1 {
            win.pixel_resize = None;
        } else if let Some(grid) = win.pixel_resize.as_mut().filter(|g| g.scale == scale) {
            grid.hints = hints;
        } else {
            win.pixel_resize = Some(grab::PixelResize::new(scale, hints, pixels));
        }
    }

    /// Carry an X11 client's pixel rectangle over to another scale, before the outputs are
    /// published in its units: a rectangle placed from here on is in the new scale's pixels, and
    /// the window is configured again even where its logical rectangle comes out the same.
    pub(crate) fn x11_rescale(&mut self, id: WindowId, scale: i32, pixels: Rect) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let hints = win.pixel_resize.map(|grid| grid.hints).unwrap_or_default();
        win.pixel_resize = (scale != 1).then(|| grab::PixelResize::new(scale, hints, pixels));
        win.sent = None;
    }

    /// Whether a window's rectangle follows from its output: fullscreen, maximized, or tiled.
    pub(crate) fn fitted(&self, id: WindowId) -> bool {
        self.win(id)
            .is_some_and(|win| win.fullscreen || win.maximized || win.tile.is_some())
    }

    /// Place an X11 client's exact pixel rectangle when it carries a resize remainder.
    pub(crate) fn x11_place_pixels(&mut self, id: WindowId, rect: Rect) -> Option<Rect> {
        Some(self.windows.get_mut(&id)?.pixel_resize.as_mut()?.place(rect))
    }

    /// The pointer bindings in force, for a backend that grabs the ones acting inside clients.
    pub fn mousebinds(&self) -> &[crate::config::MouseBind] {
        &self.config.mousebinds
    }

    /// Whether a move or resize grab is in progress.
    pub fn grabbing(&self) -> bool {
        self.grab.is_some()
    }

    pub(crate) fn agent_grabbing(&self) -> bool {
        self.agent_seat.grab.is_some()
    }

    pub(crate) fn agent_grab_window(&self) -> Option<WindowId> {
        self.agent_seat.grab.as_ref().map(|g| g.window)
    }

    /// The window the user is moving or resizing.
    pub(crate) fn user_grab_window(&self) -> Option<WindowId> {
        self.grab.as_ref().map(|g| g.window)
    }

    pub(crate) fn agent_pointer(
        &mut self,
        event: PointerEvent,
        under: Under,
        out: &mut Vec<Command>,
    ) -> Verdict {
        let verdict = self.pointer_on_seat(PointerSeat::Agent, event, under);
        out.append(&mut self.out);
        verdict
    }

    fn seat_pointer(&self, seat: PointerSeat) -> (f64, f64) {
        match seat {
            PointerSeat::User => self.pointer,
            PointerSeat::Agent => self.agent_seat.pointer,
        }
    }

    fn set_seat_pointer(&mut self, seat: PointerSeat, pos: (f64, f64)) {
        match seat {
            PointerSeat::User => self.pointer = pos,
            PointerSeat::Agent => self.agent_seat.pointer = pos,
        }
    }

    fn seat_press(&self, seat: PointerSeat) -> Option<Press> {
        match seat {
            PointerSeat::User => self.press,
            PointerSeat::Agent => self.agent_seat.press,
        }
    }

    fn set_seat_press(&mut self, seat: PointerSeat, press: Option<Press>) {
        match seat {
            PointerSeat::User => self.press = press,
            PointerSeat::Agent => self.agent_seat.press = press,
        }
    }

    fn take_seat_press(&mut self, seat: PointerSeat) -> Option<Press> {
        match seat {
            PointerSeat::User => self.press.take(),
            PointerSeat::Agent => self.agent_seat.press.take(),
        }
    }

    fn set_seat_press_dragged(&mut self, seat: PointerSeat) {
        let press = match seat {
            PointerSeat::User => self.press.as_mut(),
            PointerSeat::Agent => self.agent_seat.press.as_mut(),
        };
        if let Some(p) = press {
            p.dragged = true;
        }
    }

    fn seat_grab(&self, seat: PointerSeat) -> Option<&Grab> {
        match seat {
            PointerSeat::User => self.grab.as_ref(),
            PointerSeat::Agent => self.agent_seat.grab.as_ref(),
        }
    }

    fn take_seat_grab(&mut self, seat: PointerSeat) -> Option<Grab> {
        match seat {
            PointerSeat::User => self.grab.take(),
            PointerSeat::Agent => self.agent_seat.grab.take(),
        }
    }

    fn set_seat_grab(&mut self, seat: PointerSeat, grab: Option<Grab>) {
        match seat {
            PointerSeat::User => self.grab = grab,
            PointerSeat::Agent => self.agent_seat.grab = grab,
        }
    }

    fn seat_last_click(&self, seat: PointerSeat) -> Option<(u32, Context, Option<WindowId>, u32)> {
        match seat {
            PointerSeat::User => self.last_click,
            PointerSeat::Agent => self.agent_seat.last_click,
        }
    }

    fn set_seat_last_click(
        &mut self,
        seat: PointerSeat,
        click: Option<(u32, Context, Option<WindowId>, u32)>,
    ) {
        match seat {
            PointerSeat::User => self.last_click = click,
            PointerSeat::Agent => self.agent_seat.last_click = click,
        }
    }

    fn seat_resized_at(&self, seat: PointerSeat) -> Option<Instant> {
        match seat {
            PointerSeat::User => self.resized_at,
            PointerSeat::Agent => self.agent_seat.resized_at,
        }
    }

    fn set_seat_resized_at(&mut self, seat: PointerSeat, at: Option<Instant>) {
        match seat {
            PointerSeat::User => self.resized_at = at,
            PointerSeat::Agent => self.agent_seat.resized_at = at,
        }
    }

    fn take_seat_paced_resize(&mut self, seat: PointerSeat) -> Option<(f64, f64)> {
        match seat {
            PointerSeat::User => self.paced_resize.take(),
            PointerSeat::Agent => self.agent_seat.paced_resize.take(),
        }
    }

    fn set_seat_paced_resize(&mut self, seat: PointerSeat, pos: Option<(f64, f64)>) {
        match seat {
            PointerSeat::User => self.paced_resize = pos,
            PointerSeat::Agent => self.agent_seat.paced_resize = pos,
        }
    }

    fn grab_for_window(&self, id: WindowId) -> Option<&Grab> {
        self.grab
            .as_ref()
            .filter(|g| g.window == id)
            .or_else(|| self.agent_seat.grab.as_ref().filter(|g| g.window == id))
    }

    fn cancel_grab_for_window(&mut self, id: WindowId) {
        if self.grab.as_ref().is_some_and(|g| g.window == id) {
            self.grab = None;
            self.tile_dwell = None;
            self.tile_preview = None;
            self.clear_tile_ghost();
            self.set_cursor("default");
        }
        if self.agent_seat.grab.as_ref().is_some_and(|g| g.window == id) {
            self.agent_seat.grab = None;
        }
    }

    /// The pointer cursor name the engine last asked for.
    pub fn cursor(&self) -> &'static str {
        self.cursor
    }

    /// The look the frames are drawn with.
    pub fn look(&self) -> &crate::theme::Look {
        &self.theme.look
    }

    /// Read the configuration and the menus again, as the `Reconfigure` action does.
    pub fn reconfigure(&mut self) {
        let config = Config::load(self.backend, self.config.policy);
        self.menus = Menus::load(&config);
        self.apps = None;
        self.config = config;
        if !self.follow_mouse() {
            self.hovered_window = None;
        }
        self.close_menu();
        let ids: Vec<_> = self.windows.keys().copied().collect();
        for id in ids {
            self.apply_decoration_choice(id);
            self.render_frame(id);
        }
        self.emit_stack();
        self.set_desktop_count(self.configured_desktops());
        log::info!(target: "wm", "configuration read again: {} keybinds, {} mousebinds, {} menus",
            self.config.keybinds.len(), self.config.mousebinds.len(), self.menus.menus.len());
        self.publish_keybinds();
    }

    // ---- outputs -------------------------------------------------------------------------

    fn is_agent_output(output: &OutputInfo) -> bool {
        output.agent || output.id == AGENT_OUTPUT_ID
    }

    /// Update the logical rectangle of `_SELKIES_AGENT_SCREEN` (`Seat 1`). When cleared, any
    /// windows parked on `Seat 1` return to the primary `Seat 0` output.
    pub(crate) fn set_agent_screen(&mut self, rect: Option<Rect>, out: &mut Vec<Command>) {
        let rect = rect.filter(|r| !r.is_empty());
        if self.agent_screen == rect {
            return;
        }
        let old = std::mem::replace(&mut self.agent_screen, rect);
        match rect {
            Some(new_area) => {
                let shift = old.map_or((0, 0), |prev| (new_area.x - prev.x, new_area.y - prev.y));
                if old.is_some() && !self.outputs.iter().any(Self::is_agent_output) {
                    let ids: Vec<WindowId> = self
                        .windows
                        .iter()
                        .filter(|(_, w)| w.on_agent_screen)
                        .map(|(&id, _)| id)
                        .collect();
                    for id in ids {
                        let Some(win) = self.windows.get(&id) else {
                            continue;
                        };
                        let (fullscreen, maximized, tile, placed, cur) =
                            (win.fullscreen, win.maximized, win.tile, win.placed, win.rect);
                        if fullscreen {
                            self.set_rect(id, new_area);
                        } else if maximized {
                            self.fit_maximized(id);
                        } else if let Some(zone) = tile {
                            self.fit_tile(id, zone);
                        } else if placed {
                            let extents = self.extents_of(id);
                            let moved = Rect::new(cur.x + shift.0, cur.y + shift.1, cur.w, cur.h);
                            let clamped = place::clamp(moved.grown(extents), new_area);
                            self.set_rect(id, grab::client_of(clamped, extents));
                        }
                        self.render_frame(id);
                    }
                }
            }
            None => {
                let primary = self.primary_output().map(|o| o.id).unwrap_or(0);
                let target_area = self.workarea(primary);
                let ids: Vec<WindowId> = self
                    .windows
                    .iter()
                    .filter(|(_, w)| w.on_agent_screen)
                    .map(|(&id, _)| id)
                    .collect();
                for id in ids {
                    if let Some(win) = self.windows.get_mut(&id) {
                        win.on_agent_screen = false;
                        win.output = primary;
                        win.desktop = Some(self.current_desktop);
                        win.hidden = false;
                        win.sent = None;
                        win.frame_key = None;
                    }
                    let Some(win) = self.windows.get(&id) else {
                        continue;
                    };
                    if win.fullscreen {
                        self.set_rect(id, self.output_rect(primary));
                    } else if win.maximized {
                        self.fit_maximized(id);
                    } else if let Some(zone) = win.tile {
                        self.fit_tile(id, zone);
                    } else {
                        let extents = self.extents_of(id);
                        let clamped = place::clamp(win.rect.grown(extents), target_area);
                        self.set_rect(id, grab::client_of(clamped, extents));
                    }
                    self.configure(id);
                    self.render_frame(id);
                }
                if self.agent_focus.is_some() {
                    self.agent_focus = None;
                    self.agent_focus_changed = Some(None);
                }
                self.agent_pinned = None;
                self.agent_pids.clear();
                let returned = std::mem::take(&mut self.agent_mru);
                self.mru.extend(returned);
                self.emit_stack();
            }
        }
        out.append(&mut self.out);
    }

    #[cfg(test)]
    pub(crate) fn agent_screen(&self) -> Option<Rect> {
        self.agent_screen
    }

    pub(crate) fn is_agent_window(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|w| w.on_agent_screen)
    }

    pub(crate) fn agent_focus(&self) -> Option<WindowId> {
        self.agent_focus
    }

    /// Return the currently pinned `Seat 1` window if its monotonic lease is still live and
    /// the window remains shown on `screen_2`.
    pub(crate) fn active_agent_pin(&self) -> Option<WindowId> {
        let (pin_id, until) = self.agent_pinned?;
        if Instant::now() > until {
            return None;
        }
        self.win(pin_id)
            .filter(|w| w.shown() && w.on_agent_screen)
            .map(|_| pin_id)
    }

    /// True if `id` is `pin_id` itself, a transient descendant of `pin_id`, or shares the same
    /// non-zero `_NET_WM_PID` as `pin_id`.
    fn belongs_to_pinned_family(&self, id: WindowId, pin_id: WindowId) -> bool {
        if id == pin_id {
            return true;
        }
        let mut cur = self.win(id).and_then(|w| w.info.parent);
        for _ in 0..8 {
            let Some(p) = cur else {
                break;
            };
            if p == pin_id {
                return true;
            }
            cur = self.win(p).and_then(|w| w.info.parent);
        }
        let pin_pid = self.win(pin_id).and_then(|w| w.info.pid).filter(|&p| p != 0);
        pin_pid.is_some() && self.win(id).and_then(|w| w.info.pid) == pin_pid
    }

    /// Pin or unpin a `Seat 1` window against unrelated-PID pop-over / focus theft for at most
    /// `15s` (`_SELKIES_AGENT_PINNED_WINDOW`).
    pub(crate) fn set_agent_pinned_window(
        &mut self,
        id: Option<WindowId>,
        ttl: Duration,
        out: &mut Vec<Command>,
    ) {
        let clamped = ttl.min(Duration::from_secs(15));
        let valid = id
            .filter(|_| !clamped.is_zero())
            .filter(|&i| self.win(i).is_some_and(|w| w.shown() && w.on_agent_screen));
        match valid {
            Some(pin_id) => {
                self.agent_pinned = Some((pin_id, Instant::now() + clamped));
                self.set_agent_focus(Some(pin_id));
                self.raise(pin_id);
            }
            None => {
                if self.agent_pinned.take().is_some() {
                    self.emit_stack();
                }
            }
        }
        out.append(&mut self.out);
    }

    pub(crate) fn take_agent_focus_change(&mut self) -> Option<Option<WindowId>> {
        self.agent_focus_changed.take()
    }

    /// Every mapped client window currently parked on `Seat 1`, bottom of stack first so the
    /// topmost / most recently active `Seat 1` window is last.
    pub(crate) fn agent_windows(&self) -> Vec<WindowId> {
        let mut out: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(id, w)| {
                w.on_agent_screen
                    && w.mapped
                    && !self.stack.contains(id)
                    && !matches!(w.info.window_type, WindowType::Desktop | WindowType::Dock)
            })
            .map(|(&id, _)| id)
            .collect();
        out.sort_unstable();
        for &id in &self.stack {
            if let Some(w) = self.win(id)
                && w.on_agent_screen
                && w.mapped
                && !matches!(w.info.window_type, WindowType::Desktop | WindowType::Dock)
            {
                out.push(id);
            }
        }
        out
    }

    fn is_focused_on_its_seat(&self, id: WindowId) -> bool {
        if self.is_agent_window(id) {
            self.agent_focus == Some(id)
        } else {
            self.focus == Some(id)
        }
    }

    fn rect_is_on_agent_screen(&self, rect: Rect) -> bool {
        let Some(agent) = self.agent_screen else {
            return false;
        };
        if rect.w > 0 && rect.h > 0 {
            agent.contains(rect.x + rect.w / 2, rect.y + rect.h / 2)
        } else {
            agent.contains(rect.x, rect.y)
        }
    }

    fn should_open_on_agent_screen(&self, info: &WindowInfo) -> bool {
        if self.agent_screen.is_none() || matches!(info.window_type, WindowType::Desktop | WindowType::Dock) {
            return false;
        }
        if info.output == AGENT_OUTPUT_ID || self.output(info.output).is_some_and(Self::is_agent_output) {
            return true;
        }
        let mut parent = info.parent;
        for _ in 0..8 {
            if let Some(p) = parent {
                if self.is_agent_window(p) {
                    return true;
                }
                parent = self.win(p).and_then(|w| w.info.parent);
            } else {
                break;
            }
        }
        if let Some(pid) = info.pid.filter(|&p| p != 0) {
            let mut mapped_count = 0usize;
            let mut any_seat0 = false;
            let mut any_agent = false;
            for w in self.windows.values() {
                if w.mapped
                    && w.info.pid == Some(pid)
                    && !matches!(w.info.window_type, WindowType::Desktop | WindowType::Dock)
                {
                    mapped_count += 1;
                    if w.on_agent_screen {
                        any_agent = true;
                    } else {
                        any_seat0 = true;
                    }
                }
            }
            if mapped_count > 0 && any_agent && !any_seat0 {
                return true;
            }
            if mapped_count == 0
                && let Some(&seen_at) = self.agent_pids.get(&pid)
                && Instant::now().saturating_duration_since(seen_at) <= Duration::from_secs(60)
            {
                return true;
            }
        }
        info.requested
            .filter(|_| info.positioned)
            .is_some_and(|r| self.rect_is_on_agent_screen(r))
    }

    fn output(&self, id: OutputId) -> Option<&OutputInfo> {
        self.outputs.iter().find(|o| o.id == id)
    }

    fn primary_output(&self) -> Option<&OutputInfo> {
        self.outputs
            .iter()
            .filter(|o| !Self::is_agent_output(o))
            .find(|o| o.primary)
            .or_else(|| self.outputs.iter().find(|o| !Self::is_agent_output(o)))
            .or_else(|| self.outputs.first())
    }

    /// Whether the pointer rests on one of the desktop shell's icons, which the shell
    /// publishes from its primary monitor's corner (the [`selkies_draw::desktop_icons`]
    /// module docblock) and the engine places on the primary output; the file is read again
    /// only once its modification time moved, and a file that cannot be read means no icons.
    fn over_shell_icon(&mut self) -> bool {
        let path = self.shell_icons_path.as_ref();
        let modified = path
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        if modified != self.shell_icons.0 {
            let text = path
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default();
            self.shell_icons = (modified, selkies_draw::desktop_icons::parse(&text));
        }
        let Some(origin) = self.primary_output().map(|o| (o.rect.x, o.rect.y)) else {
            return false;
        };
        let (x, y) = (
            self.pointer.0 - f64::from(origin.0),
            self.pointer.1 - f64::from(origin.1),
        );
        self.shell_icons.1.iter().any(|cell| cell.contains(x, y))
    }

    fn output_at(&self, x: f64, y: f64) -> Option<&OutputInfo> {
        self.outputs
            .iter()
            .filter(|o| !Self::is_agent_output(o))
            .find(|o| o.rect.contains_f64(x, y))
            .or_else(|| self.primary_output())
    }

    /// The output a window's frame mostly lies on, else the one it was placed on.
    fn output_of_rect(&self, rect: Rect) -> Option<&OutputInfo> {
        self.outputs
            .iter()
            .filter(|o| !Self::is_agent_output(o))
            .max_by_key(|o| o.rect.intersection(&rect).area())
            .filter(|o| o.rect.intersection(&rect).area() > 0)
    }

    fn workarea(&self, output: OutputId) -> Rect {
        if output == AGENT_OUTPUT_ID {
            if let Some(o) = self.output(AGENT_OUTPUT_ID) {
                return o.workarea;
            }
            if let Some(agent) = self.agent_screen {
                return agent;
            }
        }
        self.output(output)
            .map(|o| o.workarea)
            .or_else(|| self.primary_output().map(|o| o.workarea))
            .unwrap_or(Rect::new(0, 0, 1024, 768))
    }

    fn output_rect(&self, output: OutputId) -> Rect {
        if output == AGENT_OUTPUT_ID {
            if let Some(o) = self.output(AGENT_OUTPUT_ID) {
                return o.rect;
            }
            if let Some(agent) = self.agent_screen {
                return agent;
            }
        }
        self.output(output)
            .map(|o| o.rect)
            .or_else(|| self.primary_output().map(|o| o.rect))
            .unwrap_or(Rect::new(0, 0, 1024, 768))
    }

    fn scale_of(&self, output: OutputId) -> i32 {
        self.output(output)
            .map(|o| o.scale.ceil().max(1.0) as i32)
            .unwrap_or(1)
    }

    /// Takes the outputs a change of displays left, keeping every window where it stood on its
    /// own output: an output that stays moves its windows with it, as the primary does when a
    /// display left of it comes or goes and the layout shifts, so they keep their place on the
    /// screen; a window of an output that went takes the primary at the place it had from that
    /// output's corner. A fullscreen, maximized, or tiled window fills its output's area anew,
    /// and every window is kept inside its output's work area.
    fn outputs_changed(&mut self, outputs: Vec<OutputInfo>) {
        // A workarea that changed is a bar placed anew, as a shell starting does, which is told
        // where the edge stands again.
        if outputs
            .iter()
            .map(|o| o.workarea)
            .ne(self.outputs.iter().map(|o| o.workarea))
        {
            self.bar_link.lock().unwrap_or_else(|p| p.into_inner()).told = None;
        }
        if let Some(agent_out) = outputs.iter().find(|o| Self::is_agent_output(o)) {
            self.agent_screen = Some(agent_out.rect);
        }
        let gone: Vec<OutputId> = self
            .outputs
            .iter()
            .map(|o| o.id)
            .filter(|id| !outputs.iter().any(|o| o.id == *id))
            .collect();
        let before = std::mem::replace(&mut self.outputs, outputs);
        let origin_before = |id: OutputId| before.iter().find(|o| o.id == id).map(|o| (o.rect.x, o.rect.y));
        let primary = self.primary_output().map(|o| o.id).unwrap_or(0);
        let ids: Vec<WindowId> = self.windows.keys().copied().collect();
        for id in ids {
            let Some(win) = self.windows.get(&id) else {
                continue;
            };
            let from = win.output;
            let mut output = from;
            if win.on_agent_screen && self.agent_screen.is_some() {
                output = self
                    .outputs
                    .iter()
                    .find(|o| Self::is_agent_output(o))
                    .map_or(AGENT_OUTPUT_ID, |o| o.id);
            } else if gone.contains(&output) || self.output(output).is_none() {
                output = primary;
            }
            let new_origin = if output == AGENT_OUTPUT_ID {
                self.output(AGENT_OUTPUT_ID)
                    .map(|o| (o.rect.x, o.rect.y))
                    .or_else(|| self.agent_screen.map(|r| (r.x, r.y)))
            } else {
                self.output(output).map(|o| (o.rect.x, o.rect.y))
            };
            let shift = origin_before(from)
                .zip(new_origin)
                .map_or((0, 0), |((bx, by), (nx, ny))| (nx - bx, ny - by));
            let (maximized, tile, fullscreen, placed, rect) =
                (win.maximized, win.tile, win.fullscreen, win.placed, win.rect);
            let exact = places_itself(win.info.window_type);
            if let Some(win) = self.windows.get_mut(&id) {
                win.output = output;
            }
            if fullscreen {
                let area = self.output_rect(output);
                self.set_rect(id, area);
            } else if maximized {
                self.fit_maximized(id);
            } else if let Some(zone) = tile {
                self.fit_tile(id, zone);
            } else if placed && !exact {
                let extents = self.extents_of(id);
                let moved = Rect::new(rect.x + shift.0, rect.y + shift.1, rect.w, rect.h);
                let frame = moved.grown(extents);
                let area = self.workarea(output);
                let clamped = place::clamp(frame, area);
                if clamped != rect.grown(extents) {
                    let client = grab::client_of(clamped, extents);
                    self.set_rect(id, client);
                }
            }
            self.render_frame(id);
        }
        self.close_menu();
        self.emit_stack();
    }

    // ---- windows --------------------------------------------------------------------------

    fn win(&self, id: WindowId) -> Option<&Win> {
        self.windows.get(&id)
    }

    fn extents_of(&self, id: WindowId) -> Extents {
        let Some(win) = self.win(id) else {
            return Extents::default();
        };
        if !win.decorated || win.fullscreen {
            return Extents::default();
        }
        frame::extents(&self.theme.look.style, win.maximized, win.shaded)
    }

    fn frame_rect(&self, id: WindowId) -> Rect {
        let Some(win) = self.win(id) else {
            return Rect::default();
        };
        win.rect.grown(self.extents_of(id))
    }

    /// Whether a client area is drawn by the server: the style says frames are themed, the
    /// window is a kind that takes one, a rule or the client did not decline.
    fn apply_decoration_choice(&mut self, id: WindowId) {
        let Some(win) = self.windows.get(&id) else {
            return;
        };
        let by_type = matches!(
            win.info.window_type,
            WindowType::Normal | WindowType::Dialog | WindowType::Utility | WindowType::Toolbar
        );
        let by_client = match win.info.decoration {
            pixelflux::wm::Decoration::Server => true,
            pixelflux::wm::Decoration::Unspecified => self.config.decorate_by_default,
            pixelflux::wm::Decoration::Client | pixelflux::wm::Decoration::None => false,
        };
        let rule = self.rule_for(&win.info).and_then(|r| r.decor);
        let decorated = self.theme.look.style.decorate
            && self.config.policy.decorations
            && by_type
            && rule.unwrap_or(by_client);
        if let Some(win) = self.windows.get_mut(&id) {
            win.decorated = decorated;
        }
    }

    fn rule_for(&self, info: &WindowInfo) -> Option<&crate::config::Rule> {
        let type_name = match info.window_type {
            WindowType::Normal => "normal",
            WindowType::Dialog => "dialog",
            WindowType::Utility => "utility",
            WindowType::Toolbar => "toolbar",
            WindowType::Menu => "menu",
            WindowType::Splash => "splash",
            WindowType::Dock => "dock",
            WindowType::Desktop => "desktop",
            WindowType::Notification => "notification",
            _ => "normal",
        };
        let instance = if info.instance.is_empty() {
            info.app_id.as_str()
        } else {
            info.instance.as_str()
        };
        self.config
            .rules
            .iter()
            .find(|r| r.matches(instance, &info.app_id, &info.title, type_name))
    }

    fn added(&mut self, info: WindowInfo) {
        let id = info.id;
        let on_agent = self.should_open_on_agent_screen(&info);
        if on_agent
            && info.window_type == WindowType::Splash
            && let Some(pid) = info.pid.filter(|&p| p != 0)
        {
            self.record_agent_pid(pid);
        }
        let output = self
            .output(info.output)
            .filter(|o| !Self::is_agent_output(o))
            .map(|o| o.id)
            .unwrap_or_else(|| {
                self.output_at(self.pointer.0, self.pointer.1)
                    .map(|o| o.id)
                    .unwrap_or(0)
            });
        let rule = self.rule_for(&info).cloned();
        let placement_output = match self.config.placement_monitor {
            PlacementMonitor::Mouse => self
                .output_at(self.pointer.0, self.pointer.1)
                .map(|o| o.id)
                .unwrap_or(output),
            PlacementMonitor::Active => self
                .focus
                .and_then(|f| self.win(f))
                .filter(|w| !w.on_agent_screen)
                .map(|w| w.output)
                .unwrap_or(output),
            PlacementMonitor::Primary => self.primary_output().map(|o| o.id).unwrap_or(output),
        };
        let output = if on_agent {
            self.outputs
                .iter()
                .find(|o| Self::is_agent_output(o))
                .map_or(AGENT_OUTPUT_ID, |o| o.id)
        } else {
            rule.as_ref()
                .and_then(|r| r.monitor)
                .and_then(|n| {
                    self.outputs
                        .iter()
                        .filter(|o| !Self::is_agent_output(o))
                        .nth(n.saturating_sub(1) as usize)
                })
                .map(|o| o.id)
                .unwrap_or(placement_output)
        };
        let requested = info.requested;
        let mut win = Win {
            rect: requested.unwrap_or(Rect::new(0, 0, 0, 0)),
            mapped: false,
            placed: false,
            committed: None,
            resize_anchor: None,
            pixel_resize: None,
            saved: None,
            tile: None,
            desktop: if on_agent || self.keeps_maximized(&info) {
                None
            } else {
                self.desktop_for_new(&info)
            },
            hidden: false,
            maximized: info.wants_maximized
                || self.keeps_maximized(&info)
                || rule
                    .as_ref()
                    .and_then(|r| r.maximized)
                    .unwrap_or(self.application_fills(&info)),
            fullscreen: info.wants_fullscreen || rule.as_ref().and_then(|r| r.fullscreen).unwrap_or(false),
            minimized: false,
            shaded: rule.as_ref().and_then(|r| r.shade).unwrap_or(false),
            above: false,
            below: false,
            decorated: true,
            attention: false,
            skip_taskbar: info.skip_taskbar || rule.as_ref().and_then(|r| r.skip_taskbar).unwrap_or(false),
            focusable: Win::accepts_focus(&info),
            x11_focus_via_protocol: false,
            sent: None,
            frame_key: None,
            output,
            taskbar: None,
            hover: None,
            pressed: None,
            layer_rule: rule.as_ref().and_then(|r| r.layer),
            by_show_desktop: false,
            on_agent_screen: on_agent,
            fitted_to_agent: None,
            info,
        };
        let wants_minimized =
            win.info.wants_minimized || rule.as_ref().and_then(|r| r.iconic).unwrap_or(false);
        win.minimized = wants_minimized;
        win.hidden = win.desktop.is_some_and(|d| d != self.current_desktop);
        if !on_agent
            && remembers_place(&win.info)
            && rule.as_ref().and_then(|r| r.maximized).is_none()
            && self.memory.get(&win.info.app_id).is_some_and(|r| r.maximized)
        {
            win.maximized = true;
        }
        self.windows.insert(id, win);
        self.apply_decoration_choice(id);
        if let Some((w, h)) = rule.as_ref().and_then(|r| r.size)
            && let Some(win) = self.windows.get_mut(&id)
        {
            win.rect.w = w;
            win.rect.h = h;
        }
        let has_size = self.win(id).is_some_and(|w| w.rect.w > 0 && w.rect.h > 0);
        if has_size {
            self.place(id);
            if let Some(win) = self.windows.get_mut(&id)
                && (win.maximized || win.fullscreen)
            {
                win.save_geometry();
            }
        }
        self.fit_state(id);
        self.configure(id);
    }

    /// Choose a window's place from its size: a rule's position, the client's request where it
    /// made one, a dialog over its parent, else the placement policy on its output's workarea.
    fn place(&mut self, id: WindowId) {
        let Some(win) = self.win(id) else {
            return;
        };
        if win.placed {
            return;
        }
        let output = win.output;
        let on_agent = win.on_agent_screen;
        let extents = self.extents_of(id);
        let mut size = win.rect;
        let area = self.workarea(output);
        if on_agent && !win.fullscreen {
            let max_cw = (area.w - extents.left - extents.right).max(1);
            let max_ch = (area.h - extents.top - extents.bottom).max(1);
            if size.w > max_cw {
                size.w = max_cw;
            }
            if size.h > max_ch {
                size.h = max_ch;
            }
        }
        let frame_size = (
            size.w + extents.left + extents.right,
            size.h + extents.top + extents.bottom,
        );
        let rule = self.rule_for(&win.info).cloned();
        let parent_rect = win
            .info
            .parent
            .and_then(|p| self.win(p))
            .filter(|p| p.shown())
            .map(|p| p.rect);
        let frame = if let Some((x, y)) = rule.as_ref().and_then(|r| r.position) {
            Rect::new(
                x.resolve(area.x, area.w, frame_size.0),
                y.resolve(area.y, area.h, frame_size.1),
                frame_size.0,
                frame_size.1,
            )
        } else if let Some(requested) = win.info.requested.filter(|_| win.info.positioned) {
            // The client's own position, as openbox keeps a program- or user-specified one;
            // a window that places itself (a dock, a desktop, a notification) is not even kept
            // on screen, since where it lies is its own business.
            let frame = Rect::new(
                requested.x - extents.left,
                requested.y - extents.top,
                frame_size.0,
                frame_size.1,
            );
            if places_itself(win.info.window_type) && !on_agent {
                frame
            } else {
                place::clamp(frame, area)
            }
        } else if let Some(parent) = parent_rect
            && matches!(win.info.window_type, WindowType::Dialog | WindowType::Normal)
            && win.info.parent.is_some()
        {
            place::clamp(
                Rect::new(
                    parent.x + (parent.w - frame_size.0) / 2,
                    parent.y + (parent.h - frame_size.1) / 2,
                    frame_size.0,
                    frame_size.1,
                ),
                area,
            )
        } else if matches!(win.info.window_type, WindowType::Dock | WindowType::Desktop) {
            let requested = win.info.requested.unwrap_or(size);
            Rect::new(requested.x, requested.y, frame_size.0, frame_size.1)
        } else if let Some(remembered) = self.remembered_frame(id, frame_size, area) {
            remembered
        } else {
            let others: Vec<Rect> = self
                .stack
                .iter()
                .filter(|w| **w != id)
                .filter_map(|w| self.win(*w))
                .filter(|w| w.shown() && w.output == output && w.listed())
                .map(|w| {
                    w.rect
                        .grown(frame::extents(&self.theme.look.style, w.maximized, w.shaded))
                })
                .collect();
            let policy = if self.config.placement_center
                && others.is_empty()
                && self.config.placement == crate::config::PlacementPolicy::Smart
            {
                crate::config::PlacementPolicy::Center
            } else {
                self.config.placement
            };
            place::place(
                policy,
                frame_size,
                area,
                &others,
                (self.pointer.0 as i32, self.pointer.1 as i32),
                CASCADE_STEP,
            )
        };
        let client = grab::client_of(frame, extents);
        if let Some(win) = self.windows.get_mut(&id) {
            win.rect = client;
            win.placed = true;
        }
    }

    /// The frame a new window of an application opens at where its last window stood: the
    /// remembered position at the new window's own size, kept on the work area, or `None` where
    /// nothing is remembered or another window of the application already shows there.
    fn remembered_frame(&self, id: WindowId, frame_size: (i32, i32), area: Rect) -> Option<Rect> {
        let win = self.win(id)?;
        if win.on_agent_screen || !remembers_place(&win.info) {
            return None;
        }
        let remembered = self.memory.get(&win.info.app_id)?;
        let frame = place::clamp(
            Rect::new(remembered.frame.x, remembered.frame.y, frame_size.0, frame_size.1),
            area,
        );
        let app_id = win.info.app_id.to_ascii_lowercase();
        let taken = self.windows.iter().any(|(other, w)| {
            *other != id
                && w.shown()
                && w.info.app_id.eq_ignore_ascii_case(&app_id)
                && (self.frame_rect(*other).x - frame.x).abs() < CASCADE_STEP
                && (self.frame_rect(*other).y - frame.y).abs() < CASCADE_STEP
        });
        if taken {
            return None;
        }
        log::debug!(target: "wm", "window {id} of {app_id} placed where its last window stood");
        Some(frame)
    }

    /// Record where a window stood for the next window of its application.
    fn remember(&mut self, id: WindowId) {
        let Some(win) = self.win(id) else {
            return;
        };
        if win.on_agent_screen
            || !remembers_place(&win.info)
            || !win.placed
            || win.committed.is_none()
            || win.fullscreen
        {
            return;
        }
        let extents = frame::extents(&self.theme.look.style, false, false);
        let rect = if win.maximized || win.tile.is_some() {
            win.saved.unwrap_or(win.rect)
        } else {
            win.rect
        };
        let frame = rect.grown(if win.decorated {
            extents
        } else {
            Extents::default()
        });
        let remembered = Remembered {
            frame,
            maximized: win.maximized,
        };
        let app_id = win.info.app_id.clone();
        self.memory.remember(&app_id, remembered);
    }

    fn mapped(&mut self, id: WindowId, size: Size) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let first = !win.mapped;
        win.mapped = true;
        win.committed = Some(size);
        if !win.fullscreen && !win.maximized && size.w > 0 && size.h > 0 {
            win.rect.w = size.w;
            win.rect.h = size.h;
        }
        let (minimized, focusable) = (win.minimized, win.focusable);
        self.place(id);
        self.fit_state(id);
        if !self.stack.contains(&id) && !minimized {
            self.stack.push(id);
        }
        let focus_new = self.config.focus_new
            && self.rule_for(&self.windows[&id].info).and_then(|r| r.focus) != Some(false);
        if self.is_agent_window(id) {
            if first && !minimized && focusable && focus_new {
                self.set_agent_focus(Some(id));
            } else if first && !minimized {
                self.raise(id);
            }
        } else if first && !minimized && focusable && focus_new && self.menu.is_none() {
            self.set_focus(Some(id));
        } else if first && !minimized {
            self.raise(id);
        }
        if first && !minimized {
            let rect = self.windows[&id].rect;
            self.effects
                .start(id, EffectKind::Map, effects::shrunk(rect), rect, self.now);
            self.out.push(Command::WakeAt(self.now));
        }
        self.configure(id);
        self.render_frame(id);
        self.emit_stack();
    }

    /// A client committed a size; `answered` says whether it answers the newest configure.
    /// During a drag, and after a resize until its answer, the commit lands against the held
    /// edge and the frame follows it with no configure back; any other size is kept in the
    /// work area.
    fn resized(&mut self, id: WindowId, size: Size, answered: bool) {
        let grab = self.grab_for_window(id).map(|g| g.kind);
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        win.committed = Some(size);
        let held = match grab {
            Some(GrabKind::Resize(edge)) => Some(edge),
            Some(GrabKind::Move) => None,
            None => win.resize_anchor,
        };
        if grab.is_none() && answered {
            win.resize_anchor = None;
        }
        if grab.is_some() || held.is_some() {
            if size.w > 0 && size.h > 0 && (win.rect.w != size.w || win.rect.h != size.h) {
                let wanted = win.rect;
                if let Some(edge) = held {
                    if edge.left() {
                        win.rect.x = wanted.right() - size.w;
                    }
                    if edge.top() {
                        win.rect.y = wanted.bottom() - size.h;
                    }
                }
                win.rect.w = size.w;
                win.rect.h = size.h;
                self.render_frame(id);
            }
            return;
        }
        if size.w > 0 && size.h > 0 && (win.rect.w != size.w || win.rect.h != size.h) {
            if win.maximized || win.fullscreen {
                return;
            }
            let wanted = win.rect;
            win.rect.w = size.w;
            win.rect.h = size.h;
            let extents = self.extents_of(id);
            let area = self.workarea(self.windows[&id].output);
            let frame = place::clamp(self.windows[&id].rect.grown(extents), area);
            let client = grab::client_of(frame, extents);
            if let Some(win) = self.windows.get_mut(&id) {
                win.rect = client;
                // A size the client chose itself needs no configure back, but a position that
                // followed it (an anchored edge, a clamp) does.
                if client.x == wanted.x && client.y == wanted.y {
                    win.sent = win.sent.map(|(_, s)| (client, s));
                }
            }
            self.configure(id);
            self.render_frame(id);
        }
    }

    fn unmapped(&mut self, id: WindowId) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let (closing, unmapped_agent_pid) = (
            win.shown().then_some(win.rect),
            win.on_agent_screen
                .then_some((win.info.window_type, win.info.pid))
                .and_then(|(wtype, pid)| pid.filter(|&p| p != 0).map(|p| (wtype, p))),
        );
        win.mapped = false;
        win.frame_key = None;
        win.sent = None;
        // The close fade started at the unmap runs on through the removal that follows it.
        if self.effects.kind(id) != Some(EffectKind::Close) {
            self.effects.cancel(id);
        }
        if let Some(rect) = closing {
            self.effects
                .start(id, EffectKind::Close, rect, effects::shrunk(rect), self.now);
            self.out.push(Command::WakeAt(self.now));
        }
        self.stack.retain(|w| *w != id);
        self.out.push(Command::Frame { id, frame: None });
        if self.hovered_window == Some(id) {
            self.hovered_window = None;
        }
        if self.pending_x11_focus.is_some_and(|(w, _)| w == id) {
            self.pending_x11_focus = None;
        }
        if let Some((wtype, pid)) = unmapped_agent_pid {
            if wtype == WindowType::Splash {
                self.record_agent_pid(pid);
            } else if !self
                .windows
                .values()
                .any(|w| w.mapped && w.on_agent_screen && w.info.pid == Some(pid))
            {
                self.agent_pids.remove(&pid);
            }
        }
        if self.focus == Some(id) {
            self.focus_fallback();
        }
        if self.agent_pinned.is_some_and(|(p, _)| p == id) {
            self.agent_pinned = None;
        }
        if self.agent_focus == Some(id) {
            self.agent_focus_fallback_excluding(id);
        }
        if self.grab.as_ref().is_some_and(|g| g.window == id) {
            self.end_grab();
        }
        if self.agent_seat.grab.as_ref().is_some_and(|g| g.window == id) {
            self.end_grab_on_seat(PointerSeat::Agent);
        }
        self.emit_stack();
    }

    fn removed(&mut self, id: WindowId) {
        self.remember(id);
        self.unmapped(id);
        self.windows.remove(&id);
        self.mru.retain(|w| *w != id);
        self.agent_mru.retain(|w| *w != id);
        if self.menu.as_ref().is_some_and(|m| m.window == Some(id)) {
            self.close_menu();
        }
        if let Some(cycle) = self.cycle.as_mut() {
            cycle.windows.retain(|w| *w != id);
            if cycle.windows.is_empty() {
                self.cycle = None;
                self.out.push(Command::ClearOverlay(CYCLE_KEY));
            } else {
                cycle.index = cycle.index.min(cycle.windows.len() - 1);
                self.render_cycle();
            }
        }
    }

    fn changed(&mut self, info: WindowInfo) {
        let id = info.id;
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if self.backend == Backend::X11 {
            win.focusable = Win::accepts_focus(&info);
        }
        let was = std::mem::replace(&mut win.info, info);
        let (decoration_changed, parent_changed, type_changed) = {
            let win = &self.windows[&id];
            (
                was.decoration != win.info.decoration || was.window_type != win.info.window_type,
                was.parent != win.info.parent,
                was.window_type != win.info.window_type,
            )
        };
        if decoration_changed {
            self.apply_decoration_choice(id);
            self.fit_state(id);
            self.configure(id);
        }
        if parent_changed || type_changed {
            if parent_changed
                && !self.windows[&id].on_agent_screen
                && self.windows[&id]
                    .info
                    .parent
                    .is_some_and(|p| self.is_agent_window(p))
            {
                self.send_to_agent_screen(id);
                return;
            }
            self.emit_stack();
        }
        self.render_frame(id);
    }

    // ---- geometry and states ---------------------------------------------------------------

    /// The client area the engine wants; the configure follows when it changed.
    fn set_rect(&mut self, id: WindowId, rect: Rect) {
        if let Some(win) = self.windows.get_mut(&id) {
            win.rect = rect;
            win.placed = true;
            win.resize_anchor = None;
        }
        self.configure(id);
    }

    /// Send a window its rectangle and states where they changed since the last configure.
    fn configure(&mut self, id: WindowId) {
        if let Some(rect) = self.win(id).map(|w| w.rect) {
            self.configure_to(id, rect);
        }
    }

    /// Send a window `rect` and its states where they changed since the last configure. A
    /// resize marks it resizing and, until its answer, holds the edge opposite the dragged one.
    fn configure_to(&mut self, id: WindowId, rect: Rect) {
        let focused = self.is_focused_on_its_seat(id);
        let (resizing, held) = match self.grab_for_window(id) {
            Some(grab) => match grab.kind {
                GrabKind::Resize(edge) => (true, Some(edge)),
                GrabKind::Move => (false, None),
            },
            _ => (false, self.win(id).and_then(|w| w.resize_anchor)),
        };
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let mut states = win.states(focused);
        states.resizing = resizing;
        (states.holds_right, states.holds_bottom) = held.map_or((false, false), |e| (e.left(), e.top()));
        if win.sent == Some((rect, states)) {
            return;
        }
        let stack_relevant_changed = win.sent.is_none_or(|(prev_rect, prev_states)| {
            prev_rect != rect
                || prev_states.maximized != states.maximized
                || prev_states.fullscreen != states.fullscreen
                || prev_states.minimized != states.minimized
                || prev_states.hidden != states.hidden
        });
        win.sent = Some((rect, states));
        self.out.push(Command::Configure { id, rect, states });
        // A window's layer can follow its rectangle (`stands_in_for_fullscreen`) or its states.
        if stack_relevant_changed {
            self.emit_stack();
        }
    }

    /// Size a fullscreen window to its output and a maximized one to its output's work area.
    ///
    /// A window that opens in either state, or changes its decoration in it, is sized this way
    /// before the configure that follows, not only once it maps: xdg-shell binds a client to
    /// the size of a maximized configure and bounds it by a fullscreen one, and Chromium's
    /// Wayland backend aborts on a maximized configure that carries no size.
    fn fit_state(&mut self, id: WindowId) {
        let Some(win) = self.win(id) else {
            return;
        };
        if win.fullscreen {
            let area = self.output_rect(win.output);
            self.set_rect(id, area);
        } else if win.maximized {
            self.fit_maximized(id);
        }
    }

    fn fit_maximized(&mut self, id: WindowId) {
        let Some(win) = self.win(id) else {
            return;
        };
        let area = self.workarea(win.output);
        let extents = if win.decorated {
            frame::extents(&self.theme.look.style, true, false)
        } else {
            Extents::default()
        };
        let client = grab::client_of(area, extents);
        self.set_rect(id, client);
    }

    /// Glide a shown window from the client area it had to the one it was just configured to,
    /// so a maximize, its undoing, or a quick tile moves rather than jumps. A window with an
    /// effect other than a resize or its map running (a restore from the taskbar) keeps it.
    fn glide(&mut self, id: WindowId, from: Rect) {
        let Some(win) = self.win(id) else {
            return;
        };
        if !win.shown() || win.shaded || win.rect == from {
            return;
        }
        if self
            .effects
            .kind(id)
            .is_some_and(|k| !matches!(k, EffectKind::Resize | EffectKind::Map))
        {
            return;
        }
        let to = win.rect;
        self.effects.start(id, EffectKind::Resize, from, to, self.now);
        self.out.push(Command::WakeAt(self.now));
    }

    /// Whether a window opens maximized for the session being the application alone: a
    /// resizable top-level window, while the policy maximizes them. Where a client shows each
    /// window apart no screen is there to fill, so only a kiosk's windows still do.
    fn application_fills(&self, info: &WindowInfo) -> bool {
        !self.session.desktop && self.session.maximize && !self.apart && fills_application(info)
    }

    /// Take note that a client shows each window apart, or no longer does: the windows that were
    /// maximized to fill the application's screen are laid out over one another at sizes of their
    /// own, and fill it again once they are all behind one screen. Server-side frame shadows are
    /// dropped while shown apart so curved corners composite cleanly against the transparent
    /// seamless mask instead of blending dark shadow pixels into the video background.
    fn set_apart(&mut self, on: bool) {
        if self.apart == on {
            return;
        }
        let fill: Vec<WindowId> = if !self.session.keep_maximized {
            // Asked as it stands without a client that shows them apart.
            self.apart = false;
            self.windows
                .iter()
                .filter(|(_, w)| w.shown() && w.maximized == on && self.application_fills(&w.info))
                .map(|(&id, _)| id)
                .collect()
        } else {
            Vec::new()
        };
        self.apart = on;
        let ids: Vec<WindowId> = self.windows.keys().copied().collect();
        for id in ids {
            self.render_frame(id);
        }
        if fill.is_empty() {
            return;
        }
        if on {
            self.cascade_for_desktop();
        } else {
            for id in fill {
                self.set_maximized(id, true);
            }
        }
    }

    /// Whether the session keeps a window maximized: the application alone under a locked
    /// maximize (`SELKIES_WM_MAXIMIZE=true|locked`), for a window it maximizes as it opens.
    ///
    /// Such a window is a kiosk's: it opens maximized on every virtual desktop, whatever a
    /// window rule says, and the engine refuses every way out of it, from the client or from
    /// the user (unmaximizing, minimizing, tiling, shading, moving or resizing, sending it to
    /// another desktop), and draws no minimize or maximize button on its frame. Fullscreen
    /// still fills the screen and is let through, returning to maximized; dialogs and fixed-size
    /// windows keep their own size as they always do.
    fn keeps_maximized(&self, info: &WindowInfo) -> bool {
        self.session.keep_maximized && self.application_fills(info)
    }

    /// [`Engine::keeps_maximized`] for a managed window.
    fn kept_maximized(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|w| self.keeps_maximized(&w.info))
    }

    /// The title bar buttons a window's frame draws: the policy's, less minimize and maximize
    /// on a window the session keeps maximized.
    fn buttons_of(&self, id: WindowId) -> frame::Buttons {
        let mut buttons = self.config.policy.buttons;
        if self.kept_maximized(id) {
            buttons.minimize = false;
            buttons.maximize = false;
        }
        buttons
    }

    /// Switch the session to the desktop or to the application alone, where it is switchable:
    /// the launcher starts or stops the shell, and the application alone has its top-level
    /// windows on the current desktop shown again, since without the shell's taskbar a minimized
    /// window has no way back, and laid out as [`Engine::tile_application`] tiles them. The
    /// shell's own windows, a file manager's among them, are closed rather than laid out, since
    /// they leave with the shell and would leave their tiles empty. A switch to the desktop lays
    /// the application's windows out as [`Engine::cascade_for_desktop`] does. The menus switch
    /// where the session is switchable, the server (`by_server`) where
    /// [`SessionMode::server_switch`] allows it.
    fn set_desktop(&mut self, on: bool, by_server: bool) {
        let allowed = if by_server {
            self.session.server_switch
        } else {
            self.session.switchable
        };
        if !allowed || self.session.desktop == on {
            return;
        }
        self.launcher.set_desktop(on, by_server);
        self.session = self.launcher.session();
        if self.session.desktop {
            self.cascade_for_desktop();
            return;
        }
        if self.showing_desktop {
            self.show_desktop(false);
        }
        let shell: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| apps::shell_window(&w.info.app_id))
            .map(|(&id, _)| id)
            .collect();
        for &id in &shell {
            self.out.push(Command::Close(id));
        }
        let mut fill: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(id, w)| {
                !w.on_agent_screen
                    && w.mapped
                    && !w.hidden
                    && !shell.contains(id)
                    && self.application_fills(&w.info)
            })
            .map(|(&id, _)| id)
            .collect();
        for &id in &fill {
            self.set_minimized(id, false);
        }
        fill.sort_by_key(|id| self.stack.iter().position(|w| w == id));
        if self.session.keep_maximized {
            for &id in &fill {
                self.set_tile(id, None);
                self.set_maximized(id, true);
                if let Some(win) = self.windows.get_mut(&id) {
                    win.desktop = None;
                }
            }
        } else {
            self.tile_application(&fill);
        }
        for &id in &fill {
            self.configure(id);
            self.render_frame(id);
        }
        let top = self.stack.iter().rev().copied().find(|id| fill.contains(id));
        if top.is_some() {
            self.set_focus(top);
        }
    }

    /// Lays the application's windows out as the session switches to it alone, on each output
    /// its own: the [`APPLICATION_TILES`] used last fill the work area between them (one
    /// maximized, two side by side, three as a half and two quarters, four as quarters), and
    /// any more stack above the tiles as a [`cascade`], the one used last on top, so none hides
    /// behind the grid. An output too narrow for halves
    /// maximizes each, and a fullscreen window stays as it is.
    ///
    /// # Arguments
    /// * `fill` - The windows, bottom of the stack first.
    fn tile_application(&mut self, fill: &[WindowId]) {
        let mut outputs: Vec<OutputId> = Vec::new();
        for id in fill {
            if let Some(win) = self.win(*id)
                && !outputs.contains(&win.output)
            {
                outputs.push(win.output);
            }
        }
        for output in outputs {
            let recent: Vec<WindowId> = fill
                .iter()
                .rev()
                .copied()
                .filter(|id| self.win(*id).is_some_and(|w| w.output == output && !w.fullscreen))
                .collect();
            let (tiled, stacked) = recent.split_at(recent.len().min(APPLICATION_TILES));
            let narrow = self.workarea(output).w < grab::NARROW_OUTPUT;
            for (&id, zone) in tiled.iter().zip(application_zones(tiled.len())) {
                if narrow || *zone == Zone::Maximize {
                    self.set_tile(id, None);
                    self.set_maximized(id, true);
                } else {
                    self.set_tile(id, Some(*zone));
                }
            }
            let oldest_first: Vec<WindowId> = stacked.iter().rev().copied().collect();
            self.place_cascade(&oldest_first, output);
        }
    }

    /// Lays windows on an output out as a [`cascade`], the first at the back: each leaves any
    /// tile or maximize, takes its frame, glides there, and is raised over the one before.
    fn place_cascade(&mut self, oldest_first: &[WindowId], output: OutputId) {
        let area = self.workarea(output);
        for (&id, frame) in oldest_first.iter().zip(cascade(area, oldest_first.len())) {
            self.set_tile(id, None);
            self.set_maximized(id, false);
            let from = self.windows[&id].rect;
            let extents = self.extents_of(id);
            self.set_rect(id, grab::client_of(frame, extents));
            self.glide(id, from);
            self.render_frame(id);
            self.raise(id);
        }
    }

    /// Lays the application's windows out as a [`cascade`] on each output as the session
    /// switches back to the desktop, the one used last on top and focused, so the desktop shows
    /// around them rather than under a maximized window or a grid of tiles. A fullscreen window
    /// and one of a fixed size stay as they are.
    fn cascade_for_desktop(&mut self) {
        let mut windows: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| {
                !w.on_agent_screen
                    && w.shown()
                    && !w.fullscreen
                    && fills_application(&w.info)
                    && !apps::shell_window(&w.info.app_id)
            })
            .map(|(&id, _)| id)
            .collect();
        windows.sort_by_key(|id| self.stack.iter().position(|w| w == id));
        let mut outputs: Vec<OutputId> = Vec::new();
        for id in &windows {
            let output = self.windows[id].output;
            if !outputs.contains(&output) {
                outputs.push(output);
            }
        }
        for output in outputs {
            let on: Vec<WindowId> = windows
                .iter()
                .copied()
                .filter(|id| self.windows[id].output == output)
                .collect();
            self.place_cascade(&on, output);
        }
        let top = windows.last().copied();
        if top.is_some() {
            self.set_focus(top);
        }
    }

    /// The entry that runs the session's application again, at the foot of the root menu while
    /// the session is the application alone and what its autostart started has ended.
    fn relaunch_entries(&self) -> Vec<Entry> {
        if self.session.desktop || self.session.application != Some(false) {
            return Vec::new();
        }
        vec![
            Entry::Separator { label: None },
            Entry::Item {
                label: tr("Relaunch").to_string(),
                icon: None,
                actions: vec![Action::Relaunch],
                window: None,
                enabled: true,
                checked: false,
            },
        ]
    }

    /// The entry that switches the session between the desktop and the application alone, at
    /// the foot of the root menu and the window menu, where the session is switchable.
    fn desktop_mode_entries(&self, window: Option<WindowId>) -> Vec<Entry> {
        if !self.session.switchable {
            return Vec::new();
        }
        vec![
            Entry::Separator { label: None },
            Entry::Item {
                label: tr("Desktop mode").to_string(),
                icon: None,
                actions: vec![Action::SetDesktop(None)],
                window,
                enabled: true,
                checked: self.session.desktop,
            },
        ]
    }

    fn set_maximized(&mut self, id: WindowId, on: bool) {
        if !on && self.kept_maximized(id) {
            // A client that asked to leave is told again that it is maximized.
            self.configure(id);
            return;
        }
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if win.maximized == on {
            return;
        }
        if win.fullscreen {
            win.maximized = on;
            return;
        }
        let from = win.rect;
        if on {
            if win.tile.is_none() {
                win.save_geometry();
            }
            win.tile = None;
            win.maximized = true;
            win.shaded = false;
            self.fit_maximized(id);
        } else {
            win.maximized = false;
            self.restore_geometry(id);
        }
        self.glide(id, from);
        self.render_frame(id);
    }

    /// Return a window leaving maximized or fullscreen to the geometry it had before, kept on
    /// its work area.
    ///
    /// A window with none of its own goes, before it maps, back to having no size, so the
    /// client chooses one and the window is placed when it maps as any other; once mapped it
    /// takes [`Engine::first_restore_frame`].
    fn restore_geometry(&mut self, id: WindowId) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let (saved, output) = (win.take_saved_rect(), win.output);
        if saved.is_none() && !win.mapped {
            win.rect = win.info.requested.unwrap_or(Rect::new(0, 0, 0, 0));
            win.placed = false;
            self.configure(id);
            return;
        }
        let extents = self.extents_of(id);
        let area = self.workarea(output);
        let frame = match saved {
            Some(restored) => place::clamp(restored.grown(extents), area),
            None => self.first_restore_frame(id, area),
        };
        self.set_rect(id, grab::client_of(frame, extents));
    }

    /// Where a window restores to that was maximized from the moment it opened, as the
    /// application alone opens its windows, and so has no geometry of its own to go back to:
    /// two thirds of its output's work area, centered, and no smaller than the window allows.
    fn first_restore_frame(&self, id: WindowId, area: Rect) -> Rect {
        let extents = self.extents_of(id);
        let min = self.win(id).and_then(|w| w.info.hints.min);
        let w = (area.w * 2 / 3).max(min.map_or(0, |m| m.w + extents.left + extents.right));
        let h = (area.h * 2 / 3).max(min.map_or(0, |m| m.h + extents.top + extents.bottom));
        place::clamp(
            Rect::new(area.x + (area.w - w) / 2, area.y + (area.h - h) / 2, w, h),
            area,
        )
    }

    /// Size a tiled window to its zone on its output's work area.
    fn fit_tile(&mut self, id: WindowId, zone: Zone) {
        let Some(win) = self.win(id) else {
            return;
        };
        let area = self.workarea(win.output);
        let extents = self.extents_of(id);
        let client = grab::client_of(grab::zone_rect(zone, area), extents);
        self.set_rect(id, client);
    }

    /// Quick-tile a window into a zone, or take it out of its zone and back to the geometry it
    /// had before, as a maximize is undone. A tile saves the geometry only where no maximize or
    /// tile already did, so a window tiled from its maximized state restores to its own size.
    fn set_tile(&mut self, id: WindowId, zone: Option<Zone>) {
        if zone.is_some() && self.kept_maximized(id) {
            return;
        }
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if !win.mapped || win.fullscreen {
            return;
        }
        let from = win.rect;
        match zone {
            Some(zone) => {
                if win.tile.is_none() && !win.maximized {
                    win.save_rect();
                }
                win.maximized = false;
                win.shaded = false;
                win.tile = Some(zone);
                self.fit_tile(id, zone);
            }
            None => {
                if win.tile.take().is_none() {
                    return;
                }
                let restored = win.take_saved_rect().unwrap_or(win.rect);
                let extents = self.extents_of(id);
                let area = self.workarea(self.windows[&id].output);
                let frame = place::clamp(restored.grown(extents), area);
                self.set_rect(id, grab::client_of(frame, extents));
            }
        }
        self.glide(id, from);
        self.render_frame(id);
    }

    /// A keyboard snap toward an edge: the zone transitions of [`grab::snapped`], with a maximize
    /// for the top and, for a window with nothing to restore, a minimize for the bottom.
    fn snap(&mut self, id: WindowId, edge: ResizeEdge) {
        let Some(win) = self.win(id) else {
            return;
        };
        if !win.shown() || win.fullscreen {
            return;
        }
        let (maximized, tile) = (win.maximized, win.tile);
        let current = if maximized { Some(Zone::Maximize) } else { tile };
        match grab::snapped(current, edge) {
            Some(Zone::Maximize) => self.set_maximized(id, true),
            Some(zone) => self.set_tile(id, Some(zone)),
            None if maximized => self.set_maximized(id, false),
            None if tile.is_some() => self.set_tile(id, None),
            None => self.set_minimized(id, true),
        }
    }

    /// Show, move, or take back the ghost marking the zone a move drag would tile into: a
    /// translucent copy of the dragged window's frame that glides from where the window stands
    /// into the zone, and back to the window when the pointer leaves the zone's edge, while the
    /// window itself keeps following the pointer. An X server, which composites nothing, gets
    /// the ghost at the zone at once and takes it down at once: each step of a glide there is
    /// a window-sized overlay shaped and drawn anew.
    fn set_tile_preview(&mut self, preview: Option<(Zone, OutputId)>) {
        if self.tile_preview == preview {
            return;
        }
        self.tile_preview = preview;
        let Some(id) = self.grab.as_ref().map(|g| g.window) else {
            self.clear_tile_ghost();
            return;
        };
        if self.backend != Backend::Wayland {
            match preview {
                Some((zone, output)) => {
                    let to = grab::zone_rect(zone, self.workarea(output));
                    self.tile_ghost = Some(TileGhost {
                        window: id,
                        output,
                        from: to,
                        to,
                        start: self.now,
                        returning: false,
                        settled: true,
                        sliced: false,
                        title: None,
                    });
                    self.draw_tile_ghost();
                }
                None => self.clear_tile_ghost(),
            }
            return;
        }
        let standing = self
            .tile_ghost
            .as_ref()
            .map(|g| g.at(self.now).0)
            .unwrap_or_else(|| self.frame_rect(id));
        match preview {
            Some((zone, output)) => {
                let to = grab::zone_rect(zone, self.workarea(output));
                let title = self.tile_ghost.as_ref().and_then(|g| g.title);
                self.tile_ghost = Some(TileGhost {
                    window: id,
                    output,
                    from: standing,
                    to,
                    start: self.now,
                    returning: false,
                    settled: false,
                    sliced: false,
                    title,
                });
            }
            None => {
                let home = self.frame_rect(id);
                let Some(ghost) = self.tile_ghost.as_mut() else {
                    return;
                };
                ghost.from = standing;
                ghost.to = home;
                ghost.start = self.now;
                ghost.returning = true;
                ghost.settled = false;
                ghost.sliced = false;
            }
        }
        self.draw_tile_ghost();
        self.out.push(Command::WakeAt(self.now));
    }

    /// Follow the zone under the pointer of a move drag: the zone shown stays while the pointer
    /// is in it, leaving it takes the ghost back at once, and a new zone is shown only after
    /// the pointer has rested in it for [`TILE_DWELL`] within [`TILE_SETTLE`] of one spot.
    ///
    /// Without the wait a drag across the edge two monitors share, or one passing through a
    /// corner, would glide a ghost into each zone it crosses; the tick arms the zone, since a
    /// pointer at rest sends no motion.
    ///
    /// # Arguments
    /// * `zone` - The zone under the pointer and its output, if any.
    /// * `at` - The pointer position.
    fn dwell_on_zone(&mut self, zone: Option<(Zone, OutputId)>, at: (f64, f64)) {
        if zone.is_some() && zone == self.tile_preview {
            self.tile_dwell = None;
            return;
        }
        if self.tile_preview.is_some() {
            self.set_tile_preview(None);
        }
        let Some(zone) = zone else {
            self.tile_dwell = None;
            return;
        };
        let settled = self
            .tile_dwell
            .as_ref()
            .is_some_and(|d| d.zone == zone && (d.at.0 - at.0).hypot(d.at.1 - at.1) <= TILE_SETTLE);
        if !settled {
            self.tile_dwell = Some(TileDwell {
                zone,
                at,
                since: self.now,
            });
            self.out.push(Command::WakeAt(self.now + TILE_DWELL));
        }
    }

    /// Show the zone the pointer has rested in long enough, from the tick.
    fn arm_tile_dwell(&mut self, now: Instant) {
        let Some(dwell) = self.tile_dwell.as_ref() else {
            return;
        };
        if self.grab.is_none() {
            self.tile_dwell = None;
            return;
        }
        let due = dwell.since + TILE_DWELL;
        if now < due {
            self.out.push(Command::WakeAt(due));
            return;
        }
        let zone = dwell.zone;
        self.tile_dwell = None;
        self.set_tile_preview(Some(zone));
    }

    /// Each output with an edge something reserves, by where its top-left corner sits, and
    /// whether a window reaches that edge there: a shown window of the taskbar's on the
    /// output whose frame touches or crosses a reserved edge of the output's workarea, which
    /// is where a floating bar attaches to the edge to give it the space; a maximized, a
    /// tiled, a full-height, and a fullscreen window all do.
    fn bar_edges(&self) -> Vec<((i32, i32), bool)> {
        self.outputs
            .iter()
            .filter(|o| o.workarea.y > o.rect.y || o.workarea.bottom() < o.rect.bottom())
            .map(|output| {
                let (screen, area) = (output.rect, output.workarea);
                let reached = self.windows.iter().any(|(&id, win)| {
                    if !win.shown() || !win.listed() || win.output != output.id {
                        return false;
                    }
                    let frame = if win.fullscreen {
                        win.rect
                    } else {
                        self.frame_rect(id)
                    };
                    let across = frame.x < area.right() && frame.right() > area.x;
                    across
                        && ((area.bottom() < screen.bottom() && frame.bottom() >= area.bottom())
                            || (area.y > screen.y && frame.y <= area.y))
                });
                ((screen.x, screen.y), reached)
            })
            .collect()
    }

    /// Tells the desktop shell which outputs have a window at their bar's edge when that
    /// changed since it was last told, over the shell's command socket, which the window
    /// manager finds from the environment it starts the shell with.
    ///
    /// The word goes out on a thread of its own, so a shell that is not up or not answering
    /// holds no compositor work; one that was not reached is tried again a second later.
    fn tell_bar_edge(&mut self) {
        let edges = self.bar_edges();
        {
            let mut link = self.bar_link.lock().unwrap_or_else(|p| p.into_inner());
            if link.told.as_ref() == Some(&edges)
                || link.sending
                || link.failed_at.is_some_and(|at| self.now < at + BAR_RETRY)
            {
                return;
            }
            link.sending = true;
        }
        let env = self.launcher.env();
        let path = selkies_draw::style::desktop_socket(|name| {
            env.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        });
        let link = self.bar_link.clone();
        let now = self.now;
        let sent = std::thread::Builder::new()
            .name("wm-bar-edge".to_string())
            .spawn(move || {
                use std::io::Write;
                let words: Vec<String> = edges
                    .iter()
                    .map(|((x, y), attached)| format!("{x},{y}:{}", u8::from(*attached)))
                    .collect();
                let line = format!("bar-attached {}\n", words.join(" "));
                let delivered = path
                    .and_then(std::os::unix::net::UnixStream::connect)
                    .and_then(|mut stream| stream.write_all(line.as_bytes()))
                    .is_ok();
                let mut link = link.lock().unwrap_or_else(|p| p.into_inner());
                link.sending = false;
                if delivered {
                    link.told = Some(edges);
                    link.failed_at = None;
                } else {
                    link.failed_at = Some(now);
                }
            });
        if sent.is_err() {
            self.bar_link.lock().unwrap_or_else(|p| p.into_inner()).sending = false;
        }
    }

    /// Take the tile ghost down at once, as a drag's end does.
    fn clear_tile_ghost(&mut self) {
        if let Some(ghost) = self.tile_ghost.take() {
            self.out.push(Command::ClearOverlay(TILE_KEY));
            if ghost.title.is_some() {
                self.out.push(Command::ClearOverlay(TILE_TITLE_KEY));
            }
        }
    }

    /// Draw the tile ghost where it stands now; a ghost that has returned to its window is
    /// taken down.
    ///
    /// A ghost gliding on Wayland is drawn once a glide, as [`tile_ghost_slices`] lays it out:
    /// its frame and rim at the smallest size that holds their corners, sliced so the
    /// compositor stretches the uniform middle, and its title as a picture of its own. Every
    /// tick after only places the two, so a glide rasterizes and uploads nothing; the ghost is
    /// drawn exactly at its size once it arrives, with the title elided for that width.
    fn draw_tile_ghost(&mut self) {
        let Some(ghost) = self.tile_ghost.as_ref() else {
            return;
        };
        let (rect, done) = ghost.at(self.now);
        if done && ghost.returning {
            self.clear_tile_ghost();
            return;
        }
        let window = ghost.window;
        let Some(win) = self.win(window) else {
            self.clear_tile_ghost();
            return;
        };
        let decorated = win.decorated;
        let style = self.theme.look.style;
        let gliding = self.backend == Backend::Wayland && !done;
        if gliding && let Some(ghost) = self.tile_ghost.as_ref().filter(|g| g.sliced) {
            let title = ghost.title;
            self.out.push(Command::PlaceOverlay { key: TILE_KEY, rect });
            if let Some(drawn) = title {
                self.out.push(Command::PlaceOverlay {
                    key: TILE_TITLE_KEY,
                    rect: tile_title_rect(style, rect, self.config.policy.buttons, drawn),
                });
            }
            return;
        }
        let output = ghost.output;
        let (from, to) = (ghost.from, ghost.to);
        let had_title = ghost.title.is_some();
        let scale = self.scale_of(output);
        let look = self.theme.look;
        let title = win.info.title.clone();
        let app_id = win.info.app_id.clone();
        let icon_name = apps::icon_for_app_id(&self.apps().entries, &app_id).unwrap_or(app_id);
        let buttons = self.config.policy.buttons;
        let slices = gliding.then(|| tile_ghost_slices(&look, decorated, buttons));
        let size = slices.map_or(Size { w: rect.w, h: rect.h }, |(size, _)| size);
        let shows = TileGhostLook {
            look: &look,
            decorated,
            title: if gliding { "" } else { &title },
            icon_name: &icon_name,
            buttons,
            scale,
        };
        let Some(image) = shows.picture(&mut self.renderer, size) else {
            return;
        };
        self.out.push(Command::Overlay {
            key: TILE_KEY,
            rect,
            image,
            slice: slices.map(|(_, slice)| slice).unwrap_or_default(),
        });
        let mut shown = None;
        if gliding && decorated {
            let narrowest = [from, to]
                .iter()
                .map(|r| tile_title_slot(style, *r, buttons))
                .min_by_key(|slot| slot.w)
                .unwrap_or_default();
            let drawn = narrowest.w;
            if let Some(picture) = self.renderer.render_title(&look, &title, drawn, true, scale) {
                self.out.push(Command::Overlay {
                    key: TILE_TITLE_KEY,
                    rect: tile_title_rect(style, rect, buttons, drawn),
                    image: picture,
                    slice: Extents::default(),
                });
                shown = Some(drawn);
            }
        }
        if had_title && shown.is_none() {
            self.out.push(Command::ClearOverlay(TILE_TITLE_KEY));
        }
        if let Some(ghost) = self.tile_ghost.as_mut() {
            ghost.sliced = gliding;
            ghost.title = shown;
        }
    }

    // ---- virtual desktops -------------------------------------------------------------------

    /// The desktop count the desktop shell's `desktops` setting names, else `rc.xml`'s, else the
    /// default, within bounds.
    fn configured_desktops(&self) -> u32 {
        self.theme
            .desktops
            .or(self.config.desktops)
            .unwrap_or(DEFAULT_DESKTOPS)
            .clamp(1, MAX_DESKTOPS)
    }

    /// The desktop a new window opens on: its parent's, else the current one; a window of a
    /// type that belongs to the desktop itself (a dock, the wallpaper, a notification, a tooltip)
    /// is on every desktop.
    fn desktop_for_new(&self, info: &WindowInfo) -> Option<u32> {
        if matches!(
            info.window_type,
            WindowType::Dock
                | WindowType::Desktop
                | WindowType::Notification
                | WindowType::Tooltip
                | WindowType::Splash
                | WindowType::Dnd
        ) {
            return None;
        }
        match info.parent.and_then(|p| self.win(p)) {
            Some(parent) => parent.desktop,
            None => Some(self.current_desktop),
        }
    }

    fn publish_desktops(&mut self) {
        self.out.push(Command::Desktops {
            count: self.desktop_count,
            current: self.current_desktop,
        });
    }

    /// Bring a window's `hidden` in line with the current desktop; true when it changed. A
    /// window that hides leaves the hover, the pointer grab, and the Alt-Tab list; one that
    /// shows comes back where it stood in the stacking order, which it never left.
    fn refresh_hidden(&mut self, id: WindowId) -> bool {
        let current = self.current_desktop;
        let Some(win) = self.windows.get_mut(&id) else {
            return false;
        };
        let hidden = win.desktop.is_some_and(|d| d != current);
        if win.hidden == hidden {
            return false;
        }
        win.hidden = hidden;
        if hidden {
            win.hover = None;
            win.pressed = None;
            self.effects.cancel(id);
            if self.grab.as_ref().is_some_and(|g| g.window == id) {
                self.end_grab();
            }
            if self.agent_seat.grab.as_ref().is_some_and(|g| g.window == id) {
                self.end_grab_on_seat(PointerSeat::Agent);
            }
            if let Some(cycle) = self.cycle.as_mut() {
                cycle.windows.retain(|w| *w != id);
                if cycle.windows.is_empty() {
                    self.cycle = None;
                    self.out.push(Command::ClearOverlay(CYCLE_KEY));
                } else {
                    cycle.index = cycle.index.min(cycle.windows.len() - 1);
                }
            }
        }
        true
    }

    /// Show another desktop: the windows on the one left hide, the ones on the new one show,
    /// and the focus goes to the most recently focused window there.
    /// Show a virtual desktop. On Wayland the switch slides: the windows of the desktop left
    /// slide out to one side and those of the one shown in from the other, toward the left
    /// for a desktop further on, each across its own output. A window sliding out is hidden
    /// to the engine at once, so nothing focuses or hits it, and to the compositor once it
    /// has gone. An X server, which composites nothing, switches at once.
    fn switch_desktop(&mut self, index: u32) {
        let index = index.min(self.desktop_count.saturating_sub(1));
        if index == self.current_desktop {
            return;
        }
        self.close_menu();
        let forward = index > self.current_desktop;
        self.current_desktop = index;
        let slide = self.backend == Backend::Wayland;
        let ids: Vec<WindowId> = self.windows.keys().copied().collect();
        for id in ids {
            let was_shown = self.win(id).is_some_and(|w| w.shown());
            if !self.refresh_hidden(id) {
                continue;
            }
            let Some(win) = self.win(id) else {
                continue;
            };
            let (rect, shown) = (win.rect, win.shown());
            let width = self.output_rect(win.output).w;
            let away = if forward { -width } else { width };
            if slide && was_shown && !shown {
                self.effects.start(
                    id,
                    EffectKind::Slide,
                    rect,
                    rect.at(rect.x + away, rect.y),
                    self.now,
                );
                self.sliding_out.insert(id);
                continue;
            }
            self.sliding_out.remove(&id);
            if slide && shown {
                self.effects.start(
                    id,
                    EffectKind::Slide,
                    rect.at(rect.x - away, rect.y),
                    rect,
                    self.now,
                );
            }
            self.configure(id);
            self.render_frame(id);
        }
        if slide && self.effects.any() {
            self.out.push(Command::WakeAt(self.now));
        }
        if self.cycle.is_some() {
            self.render_cycle();
        }
        let focus_hidden = self.focus.and_then(|f| self.win(f)).is_some_and(|w| !w.shown());
        if self
            .hovered_window
            .and_then(|h| self.win(h))
            .is_some_and(|w| !w.shown())
        {
            self.hovered_window = None;
        }
        if focus_hidden || self.focus.is_none() {
            self.focus_fallback();
        }
        self.update_hover();
        self.emit_stack();
        self.publish_desktops();
        log::debug!(target: "wm", "desktop {} shown", index + 1);
    }

    /// Put a window on a desktop, or on every desktop with `None`, its transient children with
    /// it; `follow` switches there as well.
    fn send_to_desktop(&mut self, id: WindowId, desktop: Option<u32>, follow: bool) {
        if self.kept_maximized(id) {
            return;
        }
        let desktop = desktop.map(|d| d.min(self.desktop_count.saturating_sub(1)));
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if win.desktop == desktop {
            if follow && let Some(d) = desktop {
                self.switch_desktop(d);
            }
            return;
        }
        win.desktop = desktop;
        let children: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| w.info.parent == Some(id))
            .map(|(child, _)| *child)
            .collect();
        for child in children.iter().copied().chain(std::iter::once(id)) {
            if let Some(win) = self.windows.get_mut(&child) {
                win.desktop = desktop;
            }
            if self.refresh_hidden(child) {
                if self.hovered_window == Some(child) && !self.windows[&child].shown() {
                    self.hovered_window = None;
                }
                if self.focus == Some(child) && !self.windows[&child].shown() {
                    self.focus_fallback_excluding(child);
                }
                self.configure(child);
                self.render_frame(child);
            }
        }
        self.emit_stack();
        if follow && let Some(d) = desktop {
            self.switch_desktop(d);
        }
    }

    /// Change how many desktops there are: windows beyond the last move onto it, and so does
    /// the current desktop when it was beyond.
    fn set_desktop_count(&mut self, count: u32) {
        let count = count.clamp(1, MAX_DESKTOPS);
        if count == self.desktop_count {
            return;
        }
        self.desktop_count = count;
        let ids: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| w.desktop.is_some_and(|d| d >= count))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.send_to_desktop(id, Some(count - 1), false);
        }
        if self.current_desktop >= count {
            self.switch_desktop(count - 1);
        } else {
            self.publish_desktops();
        }
        log::info!(target: "wm", "{count} virtual desktops");
    }

    /// The desktop a target names from the current one.
    fn resolve_desktop(&self, target: DesktopTarget) -> u32 {
        let count = self.desktop_count.max(1);
        match target {
            DesktopTarget::Index(i) => i.min(count - 1),
            DesktopTarget::Next => (self.current_desktop + 1) % count,
            DesktopTarget::Previous => (self.current_desktop + count - 1) % count,
            DesktopTarget::Last => count - 1,
        }
    }

    fn set_fullscreen(&mut self, id: WindowId, on: bool, output: Option<OutputId>) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if let Some(output) = output.filter(|o| self.outputs.iter().any(|x| x.id == *o)) {
            win.output = output;
        }
        let (already, win_output, maximized) = (win.fullscreen, win.output, win.maximized);
        if already == on {
            if on {
                let area = self.output_rect(win_output);
                self.set_rect(id, area);
            }
            return;
        }
        if on {
            if let Some(win) = self.windows.get_mut(&id) {
                if !maximized {
                    win.save_geometry();
                }
                win.fullscreen = true;
                win.shaded = false;
                win.frame_key = None;
            }
            let area = self.output_rect(win_output);
            self.set_rect(id, area);
            self.out.push(Command::Frame { id, frame: None });
        } else {
            if let Some(win) = self.windows.get_mut(&id) {
                win.fullscreen = false;
            }
            if maximized {
                self.fit_maximized(id);
            } else {
                self.restore_geometry(id);
            }
            self.render_frame(id);
        }
        self.emit_stack();
    }

    fn set_minimized(&mut self, id: WindowId, on: bool) {
        if on && self.kept_maximized(id) {
            return;
        }
        let Some(win) = self.win(id) else {
            return;
        };
        if win.minimized == on || !win.mapped {
            if on && !win.mapped {
                if let Some(win) = self.windows.get_mut(&id) {
                    win.minimized = true;
                }
                self.configure(id);
            }
            return;
        }
        // An X server composites nothing, so the window would only be swapped for an empty
        // frame sliding to the bar; there it is hidden and shown at once.
        let animate = self.backend == Backend::Wayland;
        if on {
            let rect = win.rect;
            let target = Effects::minimize_target(win.taskbar, self.output_rect(win.output));
            if self.hovered_window == Some(id) {
                self.hovered_window = None;
            }
            if self.focus == Some(id) {
                self.focus_fallback_excluding(id);
            }
            if self.agent_focus == Some(id) {
                self.agent_focus_fallback_excluding(id);
            }
            if animate {
                self.effects
                    .start(id, EffectKind::Minimize, rect, target, self.now);
                self.out.push(Command::WakeAt(self.now));
            } else {
                self.finish_minimize(id);
            }
        } else {
            if let Some(win) = self.windows.get_mut(&id) {
                win.minimized = false;
                win.by_show_desktop = false;
            }
            if !self.stack.contains(&id) {
                self.stack.push(id);
            }
            self.configure(id);
            let win = &self.windows[&id];
            let rect = win.rect;
            let from = Effects::minimize_target(win.taskbar, self.output_rect(win.output));
            if animate {
                self.effects.start(id, EffectKind::Restore, from, rect, self.now);
                self.out.push(Command::WakeAt(self.now));
            }
            self.render_frame(id);
            self.emit_stack();
        }
    }

    /// Hide a window whose minimize effect ended.
    fn finish_minimize(&mut self, id: WindowId) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        win.minimized = true;
        win.hover = None;
        win.pressed = None;
        self.stack.retain(|w| *w != id);
        self.out.push(Command::Frame { id, frame: None });
        if let Some(win) = self.windows.get_mut(&id) {
            win.frame_key = None;
        }
        if self.hovered_window == Some(id) {
            self.hovered_window = None;
        }
        self.configure(id);
        self.emit_stack();
    }

    fn set_shaded(&mut self, id: WindowId, on: bool) {
        if on && self.kept_maximized(id) {
            return;
        }
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if win.shaded == on || !win.decorated || win.fullscreen {
            return;
        }
        win.shaded = on;
        let rect = win.rect;
        self.out.push(Command::Effect {
            id,
            transform: on.then_some(Transform {
                kind: EffectKind::Shade,
                rect: Rect::new(rect.x, rect.y, rect.w, 0),
                alpha: 0.0,
            }),
        });
        self.render_frame(id);
    }

    fn set_decorated(&mut self, id: WindowId, on: bool) {
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        if win.decorated == on {
            return;
        }
        win.decorated = on;
        if !on {
            win.shaded = false;
            self.out.push(Command::Frame { id, frame: None });
            if let Some(win) = self.windows.get_mut(&id) {
                win.frame_key = None;
            }
        }
        if self.windows[&id].maximized {
            self.fit_maximized(id);
        }
        self.render_frame(id);
    }

    // ---- stacking and focus ----------------------------------------------------------------

    /// Raise a window within its layer, its transient children over it.
    fn raise(&mut self, id: WindowId) {
        if !self.stack.contains(&id) {
            return;
        }
        self.stack.retain(|w| *w != id);
        self.stack.push(id);
        let children: Vec<WindowId> = self
            .stack
            .iter()
            .copied()
            .filter(|w| self.win(*w).is_some_and(|c| c.info.parent == Some(id)))
            .collect();
        for child in children {
            self.stack.retain(|w| *w != child);
            self.stack.push(child);
        }
        if self.is_agent_window(id)
            && let Some(pin_id) = self.active_agent_pin()
            && !self.belongs_to_pinned_family(id, pin_id)
        {
            let pinned_family: Vec<WindowId> = self
                .stack
                .iter()
                .copied()
                .filter(|&w| self.is_agent_window(w) && self.belongs_to_pinned_family(w, pin_id))
                .collect();
            for pw in pinned_family {
                self.stack.retain(|w| *w != pw);
                self.stack.push(pw);
            }
        }
        if let Some(win) = self.windows.get_mut(&id) {
            win.attention = false;
        }
        self.emit_stack();
    }

    fn lower(&mut self, id: WindowId) {
        if !self.stack.contains(&id) {
            return;
        }
        self.stack.retain(|w| *w != id);
        self.stack.insert(0, id);
        self.emit_stack();
    }

    /// Whether a window stands in for a fullscreen one on X11 without asking to be: a normal
    /// window the engine draws no frame on whose client area is exactly one output's. A game
    /// or an older toolkit can make the screen its own that way, a borderless window the size
    /// of the output, rather than through `_NET_WM_STATE_FULLSCREEN`, and like a fullscreen
    /// window it goes above the docks while it has the focus, or the bar would be drawn over
    /// it. Wayland's bar is a layer surface the compositor stacks itself, so the rule is X11's.
    fn stands_in_for_fullscreen(&self, win: &Win) -> bool {
        self.backend == Backend::X11
            && win.info.window_type == WindowType::Normal
            && !win.decorated
            && !win.maximized
            && win.tile.is_none()
            && self.outputs.iter().any(|o| o.rect == win.rect)
    }

    /// The stacking order in layers, bottom first.
    fn ordered_stack(&self) -> Vec<WindowId> {
        let active_pin = self.active_agent_pin();
        let pin_layer = active_pin
            .and_then(|pid| self.win(pid))
            .map(|pw| pw.kind_layer(false));
        let mut ordered: Vec<(Layer, usize, WindowId)> = self
            .stack
            .iter()
            .enumerate()
            .filter_map(|(i, id)| {
                self.win(*id).filter(|w| w.shown()).map(|w| {
                    let focused = self.is_focused_on_its_seat(*id);
                    let mut layer = if focused && self.stands_in_for_fullscreen(w) {
                        Layer::Fullscreen
                    } else {
                        w.kind_layer(focused)
                    };
                    if w.on_agent_screen
                        && let (Some(pin_id), Some(pl)) = (active_pin, pin_layer)
                        && !self.belongs_to_pinned_family(*id, pin_id)
                    {
                        layer = layer.min(pl);
                    }
                    (layer, i, *id)
                })
            })
            .collect();
        ordered.sort_by_key(|(layer, i, _)| (*layer, *i));
        ordered.into_iter().map(|(_, _, id)| id).collect()
    }

    fn emit_stack(&mut self) {
        let order = self.ordered_stack();
        if let Some(Command::Stack(last)) = self.out.iter().rev().find(|c| matches!(c, Command::Stack(_)))
            && *last == order
        {
            return;
        }
        self.out.push(Command::Stack(order));
    }

    /// The window to focus for `id` on its own seat: its modal child while it has one shown.
    fn focus_target_for_seat(&self, id: WindowId, agent_seat: bool) -> WindowId {
        let mut current = id;
        for _ in 0..8 {
            let modal = self.stack.iter().rev().copied().find(|w| {
                self.win(*w).is_some_and(|c| {
                    c.on_agent_screen == agent_seat
                        && c.info.parent == Some(current)
                        && c.info.modal
                        && c.shown()
                })
            });
            match modal {
                Some(m) => current = m,
                None => break,
            }
        }
        current
    }

    pub(crate) fn set_x11_focus_via_protocol(&mut self, id: WindowId, via_protocol: bool) {
        if let Some(win) = self.windows.get_mut(&id) {
            win.x11_focus_via_protocol = via_protocol;
        }
    }

    pub(crate) fn x11_focus_via_protocol(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|win| win.x11_focus_via_protocol)
    }

    /// Whether the focus follows the mouse: the desktop's setting, else `rc.xml`'s.
    pub(crate) fn follow_mouse(&self) -> bool {
        self.theme.follow_mouse.unwrap_or(self.config.follow_mouse)
    }

    pub(crate) fn raise_on_focus(&self) -> bool {
        self.config.raise_on_focus
    }

    /// Whether the pointer events that come now may move a focus that follows the mouse. An X11
    /// crossing is a motion to the engine, but one that leaves a window, or that a grab's begin
    /// or end makes under a pointer at rest, is not the user's going there.
    pub(crate) fn pause_follow_mouse(&mut self, paused: bool) {
        self.follow_paused = paused;
    }

    /// Commit a focus handoff observed by the X11 backend without issuing another request.
    pub(crate) fn confirm_x11_focus(&mut self, id: WindowId, out: &mut Vec<Command>) -> bool {
        if self.focus == Some(id)
            || self.is_agent_window(id)
            || !self.win(id).is_some_and(|win| win.shown() && win.focusable)
        {
            return false;
        }
        let raise = match self.pending_x11_focus.take() {
            Some((pending, r)) if pending == id => r,
            _ => true,
        };
        self.record_focus_with_raise(Some(id), raise);
        self.tell_bar_edge();
        out.append(&mut self.out);
        true
    }

    fn set_focus(&mut self, id: Option<WindowId>) {
        self.set_focus_with_raise(id, true);
    }

    fn set_focus_with_raise(&mut self, id: Option<WindowId>, raise: bool) {
        if let Some(i) = id
            && self.is_agent_window(i)
        {
            self.set_agent_focus(Some(i));
            return;
        }
        let id = id
            .map(|i| self.focus_target_for_seat(i, false))
            .filter(|i| self.win(*i).is_some_and(|w| w.shown() && !w.on_agent_screen));
        let id = match id {
            Some(i) if !self.windows[&i].focusable => {
                if raise {
                    self.raise(i);
                }
                return;
            }
            other => other,
        };
        if self.focus == id {
            if self.pending_x11_focus.take().is_some() {
                self.out.push(Command::Focus(id));
            }
            if raise && let Some(i) = id {
                self.raise(i);
            }
            return;
        }
        if let Some(id) = id.filter(|id| self.x11_focus_via_protocol(*id)) {
            if !raise && self.pending_x11_focus.is_some_and(|(w, _)| w == id) {
                return;
            }
            self.pending_x11_focus = self.follow_mouse().then_some((id, raise));
            if self.focus.is_none() {
                self.out.push(Command::Focus(None));
            }
            self.out.push(Command::Focus(Some(id)));
            if raise {
                self.raise(id);
            }
            return;
        }
        self.pending_x11_focus = None;
        self.out.push(Command::Focus(id));
        self.record_focus_with_raise(id, raise);
    }

    /// Focus a `Seat 1` window on `Agent keyboard` without disturbing `Seat 0` focus, MRU, or
    /// `_NET_ACTIVE_WINDOW`.
    pub(crate) fn set_agent_focus(&mut self, id: Option<WindowId>) {
        let id = match (self.active_agent_pin(), id) {
            (Some(pin_id), Some(req_id)) if !self.belongs_to_pinned_family(req_id, pin_id) => {
                self.raise(pin_id);
                Some(pin_id)
            }
            (_, other) => other,
        };
        let id = id
            .map(|i| self.focus_target_for_seat(i, true))
            .filter(|i| self.win(*i).is_some_and(|w| w.shown() && w.on_agent_screen));
        let id = match id {
            Some(i) if !self.windows[&i].focusable => {
                self.raise(i);
                return;
            }
            other => other,
        };
        let previous = self.agent_focus;
        self.agent_focus = id;
        self.agent_focus_changed = Some(id);
        if let Some(prev) = previous
            && prev != id.unwrap_or(0)
        {
            self.configure(prev);
            self.render_frame(prev);
        }
        if let Some(i) = id {
            self.agent_mru.retain(|w| *w != i);
            self.agent_mru.insert(0, i);
            if let Some(win) = self.windows.get_mut(&i) {
                win.attention = false;
            }
            self.configure(i);
            self.raise(i);
            self.render_frame(i);
        }
        self.emit_stack();
    }

    /// Focus a `Seat 1` window from an X11 `Seat 1` click or `EnterNotify`, pushing any frame
    /// or stacking commands to `out`.
    pub(crate) fn focus_agent_from_x11(&mut self, id: WindowId, raise: bool, out: &mut Vec<Command>) {
        if !self.is_agent_window(id) {
            return;
        }
        if let Some(pin_id) = self.active_agent_pin()
            && !self.belongs_to_pinned_family(id, pin_id)
        {
            self.raise(pin_id);
            out.append(&mut self.out);
            return;
        }
        if raise {
            self.set_agent_focus(Some(id));
        } else {
            let target = self.focus_target_for_seat(id, true);
            if !self
                .win(target)
                .is_some_and(|w| w.shown() && w.on_agent_screen && w.focusable)
            {
                return;
            }
            let previous = self.agent_focus;
            self.agent_focus = Some(target);
            self.agent_focus_changed = Some(Some(target));
            self.agent_mru.retain(|w| *w != target);
            self.agent_mru.insert(0, target);
            if let Some(prev) = previous
                && prev != target
            {
                self.configure(prev);
                self.render_frame(prev);
            }
            self.configure(target);
            self.render_frame(target);
        }
        out.append(&mut self.out);
    }

    /// The window a seat's focus falls back to: the last focused one still shown there. The
    /// agent's seat takes its topmost window where none was, as its windows arrive unfocused; the
    /// user's focus never goes to a window that did not have it before.
    fn next_focus_on_seat(&self, agent_seat: bool, excluded: Option<WindowId>) -> Option<WindowId> {
        let mru = if agent_seat { &self.agent_mru } else { &self.mru };
        let eligible = |w: &WindowId| {
            Some(*w) != excluded
                && self
                    .win(*w)
                    .is_some_and(|c| c.on_agent_screen == agent_seat && c.shown() && c.focusable)
        };
        mru.iter().copied().find(|w| eligible(w)).or_else(|| {
            agent_seat
                .then(|| self.ordered_stack().into_iter().rev().find(|w| eligible(w)))
                .flatten()
        })
    }

    fn next_seat0_focus(&self, excluded: Option<WindowId>) -> Option<WindowId> {
        self.next_focus_on_seat(false, excluded)
    }

    fn next_agent_focus(&self, excluded: Option<WindowId>) -> Option<WindowId> {
        self.next_focus_on_seat(true, excluded)
    }

    fn record_focus_with_raise(&mut self, id: Option<WindowId>, raise: bool) {
        let previous = self.focus;
        self.focus = id;
        if let Some(prev) = previous {
            self.configure(prev);
            self.render_frame(prev);
        }
        if let Some(i) = id {
            self.mru.retain(|w| *w != i);
            self.mru.insert(0, i);
            if let Some(win) = self.windows.get_mut(&i) {
                win.attention = false;
            }
            self.configure(i);
            if raise {
                self.raise(i);
            }
            self.render_frame(i);
        }
        let changes_layer = |w: Option<WindowId>| {
            w.and_then(|id| self.win(id))
                .is_some_and(|win| win.fullscreen || self.stands_in_for_fullscreen(win))
        };
        if raise || id.is_none() || changes_layer(previous) || changes_layer(id) {
            self.emit_stack();
        }
    }

    fn focus_fallback(&mut self) {
        let next = self.next_seat0_focus(None);
        self.focus = None;
        self.set_focus(next);
        if next.is_none() {
            self.out.push(Command::Focus(None));
        }
    }

    fn focus_fallback_excluding(&mut self, excluded: WindowId) {
        let next = self.next_seat0_focus(Some(excluded));
        self.focus = None;
        self.set_focus(next);
        if next.is_none() {
            self.out.push(Command::Focus(None));
        }
        if let Some(win) = self.windows.get_mut(&excluded) {
            win.sent = None;
        }
        self.configure(excluded);
        self.render_frame(excluded);
    }

    fn agent_focus_fallback_excluding(&mut self, excluded: WindowId) {
        let next = self.next_agent_focus(Some(excluded));
        self.agent_focus = None;
        self.set_agent_focus(next);
        if let Some(win) = self.windows.get_mut(&excluded) {
            win.sent = None;
        }
        self.configure(excluded);
        self.render_frame(excluded);
    }

    fn relative_clamp_frame(old_frame: Rect, old_area: Rect, target_area: Rect, extents: Extents) -> Rect {
        let offset_x = (old_frame.x - old_area.x).max(0);
        let offset_y = (old_frame.y - old_area.y).max(0);
        let min_w = extents.left + extents.right + 1;
        let min_h = extents.top + extents.bottom + 1;
        let fit_w = old_frame.w.min(target_area.w).max(min_w);
        let fit_h = old_frame.h.min(target_area.h).max(min_h);
        place::clamp(
            Rect::new(target_area.x + offset_x, target_area.y + offset_y, fit_w, fit_h),
            target_area,
        )
    }

    fn cancel_window_effect(&mut self, id: WindowId) {
        if self.effects.cancel(id).is_some() {
            self.out.push(Command::Effect { id, transform: None });
        }
    }

    fn record_agent_pid(&mut self, pid: u32) {
        if pid == 0 {
            return;
        }
        let now = Instant::now();
        self.agent_pids
            .retain(|_, seen| now.saturating_duration_since(*seen) <= Duration::from_secs(60));
        self.agent_pids.insert(pid, now);
    }

    /// Move `id` (and any direct transient children) onto `_SELKIES_AGENT_SCREEN` (`Seat 1`),
    /// focusing it on `Agent keyboard` and restoring `Seat 0` focus to the topmost remaining
    /// `Seat 0` window if `id` held `Seat 0` focus.
    pub(crate) fn send_to_agent_screen(&mut self, id: WindowId) -> bool {
        let Some(agent_area) = self.agent_screen else {
            return false;
        };
        let Some(win) = self.win(id) else {
            return false;
        };
        if matches!(win.info.window_type, WindowType::Desktop | WindowType::Dock) {
            return false;
        }
        if win.on_agent_screen {
            if win.minimized {
                self.set_minimized(id, false);
            }
            self.set_agent_focus(Some(id));
            return true;
        }
        self.cancel_grab_for_window(id);
        if self.menu.as_ref().is_some_and(|m| m.window == Some(id)) {
            self.close_menu();
        }
        if let Some(cycle) = self.cycle.as_mut() {
            cycle.windows.retain(|w| *w != id);
            if cycle.windows.is_empty() {
                self.cycle = None;
                self.out.push(Command::ClearOverlay(CYCLE_KEY));
            } else {
                cycle.index = cycle.index.min(cycle.windows.len() - 1);
            }
        }
        self.cancel_window_effect(id);
        if self.win(id).is_some_and(|w| w.minimized) {
            self.set_minimized(id, false);
        }

        let old_output = self.windows[&id].output;
        let old_area = self.workarea(old_output);
        let was_maximized = self.windows[&id].maximized;
        let was_fullscreen = self.windows[&id].fullscreen;
        let was_tiled = self.windows[&id].tile.is_some();

        if was_maximized {
            self.set_maximized(id, false);
            self.cancel_window_effect(id);
        } else if was_tiled {
            self.set_tile(id, None);
            self.cancel_window_effect(id);
        }

        let agent_output_id = self
            .outputs
            .iter()
            .find(|o| Self::is_agent_output(o))
            .map_or(AGENT_OUTPUT_ID, |o| o.id);
        if let Some(win) = self.windows.get_mut(&id) {
            win.on_agent_screen = true;
            win.output = agent_output_id;
            win.desktop = None;
            win.hidden = false;
            win.hover = None;
            win.pressed = None;
            win.sent = None;
            win.frame_key = None;
        }
        if self.windows[&id].info.window_type == WindowType::Splash
            && let Some(pid) = self.windows[&id].info.pid.filter(|&p| p != 0)
        {
            self.record_agent_pid(pid);
        }

        if was_fullscreen {
            self.set_rect(id, agent_area);
        } else {
            let extents = self.extents_of(id);
            let old_frame = self.windows[&id].rect.grown(extents);
            let target_frame = Self::relative_clamp_frame(old_frame, old_area, agent_area, extents);
            let (own, fitted) = (self.windows[&id].rect, grab::client_of(target_frame, extents));
            self.set_rect(id, fitted);
            if let Some(win) = self.windows.get_mut(&id) {
                let size = |r: Rect| Size { w: r.w, h: r.h };
                win.fitted_to_agent = (size(own) != size(fitted)).then(|| (size(fitted), size(own)));
            }
            if was_maximized {
                self.set_maximized(id, true);
                self.cancel_window_effect(id);
            }
        }

        self.mru.retain(|w| *w != id);
        if self.focus == Some(id) {
            self.focus_fallback_excluding(id);
        }
        self.set_agent_focus(Some(id));
        if let Some(win) = self.windows.get_mut(&id) {
            win.sent = None;
            win.frame_key = None;
        }
        self.configure(id);
        self.render_frame(id);

        let children: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| !w.on_agent_screen && w.info.parent == Some(id))
            .map(|(&child, _)| child)
            .collect();
        for child in children {
            self.send_to_agent_screen(child);
        }
        self.emit_stack();
        true
    }

    pub(crate) fn send_window_to_agent_screen(&mut self, id: WindowId, out: &mut Vec<Command>) -> bool {
        let moved = self.send_to_agent_screen(id);
        out.append(&mut self.out);
        moved
    }

    /// Move `id` (and any direct transient children) from `_SELKIES_AGENT_SCREEN` (`Seat 1`)
    /// back onto `target_output`, detaching `Seat 1` focus and activating it on `Seat 0`.
    /// When `keep_rect` is true (user drag onto a user output), the current position is kept and
    /// clamped to `target_output`'s workarea instead of being re-offset from the agent output.
    fn move_off_agent_screen(&mut self, id: WindowId, target_output: OutputId, keep_rect: bool) -> bool {
        let Some(win) = self.win(id) else {
            return false;
        };
        if matches!(win.info.window_type, WindowType::Desktop | WindowType::Dock) {
            return false;
        }
        if !win.on_agent_screen {
            self.activate(id);
            return true;
        }
        self.cancel_window_effect(id);
        if self.win(id).is_some_and(|w| w.minimized) {
            self.set_minimized(id, false);
        }

        let target_area = self.workarea(target_output);
        let target_output_rect = self.output_rect(target_output);
        let old_area = self.agent_screen.unwrap_or(target_area);
        let was_maximized = self.windows[&id].maximized;
        let was_fullscreen = self.windows[&id].fullscreen;
        let was_tile = self.windows[&id].tile;

        if !keep_rect {
            if was_maximized {
                self.set_maximized(id, false);
                self.cancel_window_effect(id);
            } else if was_tile.is_some() {
                self.set_tile(id, None);
                self.cancel_window_effect(id);
            }
        }

        if let Some(win) = self.windows.get_mut(&id) {
            if let Some((fitted, own)) = win.fitted_to_agent.take()
                && !keep_rect
                && !was_fullscreen
                && (fitted.w, fitted.h) == (win.rect.w, win.rect.h)
            {
                (win.rect.w, win.rect.h) = (own.w, own.h);
            }
            win.on_agent_screen = false;
            win.output = target_output;
            win.desktop = Some(self.current_desktop);
            win.hidden = false;
            win.sent = None;
            win.frame_key = None;
        }
        if let Some(pid) = self.windows[&id].info.pid.filter(|&p| p != 0) {
            let still_has_agent_win = self
                .windows
                .values()
                .any(|w| w.mapped && w.on_agent_screen && w.info.pid == Some(pid));
            if !still_has_agent_win {
                self.agent_pids.remove(&pid);
            }
        }

        if was_fullscreen {
            self.set_rect(id, target_output_rect);
        } else if keep_rect {
            let extents = self.extents_of(id);
            let clamped = place::clamp(self.windows[&id].rect.grown(extents), target_area);
            self.set_rect(id, grab::client_of(clamped, extents));
        } else {
            let extents = self.extents_of(id);
            let old_frame = self.windows[&id].rect.grown(extents);
            let target_frame = Self::relative_clamp_frame(old_frame, old_area, target_area, extents);
            self.set_rect(id, grab::client_of(target_frame, extents));
            if was_maximized {
                self.set_maximized(id, true);
                self.cancel_window_effect(id);
            } else if let Some(zone) = was_tile {
                self.set_tile(id, Some(zone));
                self.cancel_window_effect(id);
            }
        }

        self.agent_mru.retain(|w| *w != id);
        if self.agent_pinned.is_some_and(|(p, _)| p == id) {
            self.agent_pinned = None;
        }
        if self.agent_focus == Some(id) {
            let next_agent = self.next_agent_focus(Some(id));
            self.set_agent_focus(next_agent);
        }
        if let Some(win) = self.windows.get_mut(&id) {
            win.sent = None;
            win.frame_key = None;
        }
        self.configure(id);
        self.render_frame(id);
        self.set_focus(Some(id));

        let children: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| w.on_agent_screen && w.info.parent == Some(id))
            .map(|(&child, _)| child)
            .collect();
        for child in children {
            self.move_off_agent_screen(child, target_output, false);
        }
        self.emit_stack();
        true
    }

    /// Pull `id` (and any direct transient children) from `_SELKIES_AGENT_SCREEN` (`Seat 1`)
    /// back onto the primary `Seat 0` output workarea, detaching `Seat 1` focus and activating
    /// the pulled window on `Seat 0`.
    pub(crate) fn pull_from_agent_screen(&mut self, id: WindowId) -> bool {
        let primary_id = self.primary_output().map(|o| o.id).unwrap_or(0);
        self.move_off_agent_screen(id, primary_id, false)
    }

    fn detach_from_agent_screen_to(&mut self, id: WindowId, target_output: OutputId) -> bool {
        self.move_off_agent_screen(id, target_output, true)
    }

    pub(crate) fn pull_window_from_agent_screen(&mut self, id: WindowId, out: &mut Vec<Command>) -> bool {
        let moved = self.pull_from_agent_screen(id);
        out.append(&mut self.out);
        moved
    }

    // ---- frames ------------------------------------------------------------------------------

    fn render_frame(&mut self, id: WindowId) {
        let Some(win) = self.win(id) else {
            return;
        };
        if !win.shown() || !win.decorated || win.fullscreen {
            if win.frame_key.is_some() {
                self.out.push(Command::Frame { id, frame: None });
                if let Some(win) = self.windows.get_mut(&id) {
                    win.frame_key = None;
                }
            }
            return;
        }
        let scale = self.scale_of(win.output);
        let active = self.is_focused_on_its_seat(id);
        let shadow = self.backend == Backend::Wayland && !win.maximized && !self.apart;
        let key = FrameKey {
            title: win.info.title.clone(),
            active,
            maximized: win.maximized,
            shaded: win.shaded,
            shadow,
            hover: win.hover,
            pressed: win.pressed,
            width: win.rect.w,
            height: win.rect.h,
            scale,
            look: self.look_generation,
            icon: false,
        };
        if win.frame_key.as_ref() == Some(&key) {
            return;
        }
        let client = Size {
            w: win.rect.w,
            h: win.rect.h,
        };
        let (title, app_id, maximized, shaded, hover, pressed) = (
            win.info.title.clone(),
            win.info.app_id.clone(),
            win.maximized,
            win.shaded,
            win.hover,
            win.pressed,
        );
        // A class that is no icon name is drawn with its desktop entry's icon.
        let icon_name =
            apps::icon_for_app_id(&self.apps().entries, &app_id).unwrap_or_else(|| app_id.clone());
        let appearance = Appearance {
            title: &title,
            icon: None,
            app_id: &icon_name,
            active,
            maximized,
            shaded,
            hover,
            pressed,
            scale,
            shadow,
            buttons: self.buttons_of(id),
            sliced: self.backend == Backend::Wayland,
        };
        let look = self.theme.look;
        let frame: Frame = self.renderer.render(&look, client, &appearance);
        if let Some(win) = self.windows.get_mut(&id) {
            win.frame_key = Some(key);
        }
        self.out.push(Command::Frame {
            id,
            frame: Some(frame),
        });
    }

    fn set_cursor(&mut self, name: &'static str) {
        if self.cursor != name {
            self.cursor = name;
            self.out.push(Command::Cursor(name));
        }
    }

    // ---- requests ----------------------------------------------------------------------------

    fn request(&mut self, id: WindowId, request: Request) {
        if self.win(id).is_none() {
            return;
        }
        match request {
            Request::Maximize => self.set_maximized(id, true),
            Request::Unmaximize => self.set_maximized(id, false),
            Request::Fullscreen(output) => self.set_fullscreen(id, true, output),
            Request::Unfullscreen => self.set_fullscreen(id, false, None),
            Request::Minimize => self.set_minimized(id, true),
            Request::Unminimize => self.set_minimized(id, false),
            Request::Move => {
                let button = self.press.map(|p| p.button);
                self.begin_grab(id, GrabKind::Move, button);
            }
            Request::Resize(edge) => {
                let button = self.press.map(|p| p.button);
                let edge = if edge == ResizeEdge::None {
                    grab::edge_for(self.windows[&id].rect, self.pointer.0, self.pointer.1)
                } else {
                    edge
                };
                self.begin_grab(id, GrabKind::Resize(edge), button);
            }
            Request::Activate => self.activate(id),
            Request::Close => self.out.push(Command::Close(id)),
            Request::ShowMenu { x, y } => {
                let rect = self.windows[&id].rect;
                self.open_menu("client-menu", (rect.x + x, rect.y + y), Some(id));
            }
            Request::Geometry(rect) => {
                let win = &self.windows[&id];
                if win.maximized || win.fullscreen {
                    return;
                }
                // A window that places itself gets exactly what it asks: a panel laying itself
                // along an edge or a desktop window growing over a new screen is never clamped
                // into the workarea its own strut shrank.
                let on_agent = win.on_agent_screen;
                let exact = places_itself(win.info.window_type) && !on_agent;
                let extents = self.extents_of(id);
                let area = self.workarea(win.output);
                let mut wanted = win.rect;
                if rect.w > 0 && rect.h > 0 {
                    wanted.w = rect.w;
                    wanted.h = rect.h;
                }
                if on_agent {
                    let max_cw = (area.w - extents.left - extents.right).max(1);
                    let max_ch = (area.h - extents.top - extents.bottom).max(1);
                    wanted.w = wanted.w.min(max_cw);
                    wanted.h = wanted.h.min(max_ch);
                }
                if exact || (win.placed && (rect.x != win.rect.x || rect.y != win.rect.y)) {
                    wanted.x = rect.x;
                    wanted.y = rect.y;
                }
                let client = if exact {
                    wanted
                } else {
                    grab::client_of(place::clamp(wanted.grown(extents), area), extents)
                };
                if !win.placed {
                    if let Some(w) = self.windows.get_mut(&id) {
                        w.rect = client;
                        w.info.requested = Some(rect);
                        w.info.positioned = exact;
                    }
                    self.configure(id);
                } else {
                    self.set_rect(id, client);
                    self.render_frame(id);
                }
            }
            Request::Raise => self.raise(id),
            Request::Lower => self.lower(id),
            Request::Attention(on) => {
                let already_focused = self.is_focused_on_its_seat(id);
                if let Some(win) = self.windows.get_mut(&id) {
                    win.attention = on && !already_focused;
                }
            }
            Request::Above(on) => {
                if let Some(win) = self.windows.get_mut(&id) {
                    win.above = on;
                    if on {
                        win.below = false;
                    }
                }
                self.emit_stack();
            }
            Request::Below(on) => {
                if let Some(win) = self.windows.get_mut(&id) {
                    win.below = on;
                    if on {
                        win.above = false;
                    }
                }
                self.emit_stack();
            }
            Request::Shade(on) => self.set_shaded(id, on),
            Request::AgentScreen(on) => {
                if on {
                    self.send_to_agent_screen(id);
                } else {
                    self.pull_from_agent_screen(id);
                }
            }
        }
    }

    // ---- grabs -------------------------------------------------------------------------------

    fn begin_grab(&mut self, id: WindowId, kind: GrabKind, button: Option<u32>) {
        self.begin_grab_on_seat(PointerSeat::User, id, kind, button);
    }

    fn begin_grab_on_seat(&mut self, seat: PointerSeat, id: WindowId, kind: GrabKind, button: Option<u32>) {
        if self.kept_maximized(id) {
            return;
        }
        let Some(win) = self.win(id) else {
            return;
        };
        if !win.shown() || win.fullscreen {
            return;
        }
        let (maximized, tiled) = (win.maximized, win.tile.is_some());
        if matches!(kind, GrabKind::Resize(_)) {
            if maximized {
                return;
            }
            // A resized tile is the user's own size from here on, so nothing restores it.
            if let Some(win) = self.windows.get_mut(&id) {
                win.tile = None;
                win.saved = None;
            }
        } else if maximized || tiled {
            let pointer_x = self.seat_pointer(seat).0;
            let rect = win.rect;
            let ratio = ((pointer_x - f64::from(rect.x)) / f64::from(rect.w.max(1))).clamp(0.0, 1.0);
            if maximized {
                self.set_maximized(id, false);
            } else {
                self.set_tile(id, None);
            }
            let restored = self.windows[&id].rect;
            let x = (pointer_x - ratio * f64::from(restored.w)).round() as i32;
            self.set_rect(id, Rect::new(x, rect.y, restored.w, restored.h));
            // The restore glides toward the saved place, which the drag has left behind.
            if self.effects.cancel(id).is_some() {
                self.out.push(Command::Effect { id, transform: None });
            }
        }
        if let Some(grid) = self.windows.get_mut(&id).and_then(|w| w.pixel_resize.as_mut()) {
            grid.start = grid.pixels;
        }
        let rect = self.windows[&id].rect;
        let press = self.seat_press(seat);
        let client_held = press.is_some_and(|p| !p.consumed && p.context == Context::Client);
        let origin = press.map(|p| p.at).unwrap_or_else(|| self.seat_pointer(seat));
        self.set_seat_grab(
            seat,
            Some(Grab {
                window: id,
                kind,
                origin,
                start: rect,
                button,
                client_held,
            }),
        );
        if seat == PointerSeat::User {
            self.set_cursor(match kind {
                GrabKind::Move => "grabbing",
                GrabKind::Resize(edge) => edge.cursor(),
            });
        }
    }

    /// Follow a drag's pointer; a resize the engine drives itself goes out at most once a
    /// stream frame, a motion inside the frame held for the next tick.
    fn grab_motion(&mut self, x: f64, y: f64) {
        self.grab_motion_on_seat(PointerSeat::User, x, y);
    }

    fn grab_motion_on_seat(&mut self, seat: PointerSeat, x: f64, y: f64) {
        let Some(grab) = self.seat_grab(seat).cloned() else {
            return;
        };
        let id = grab.window;
        if self.win(id).is_none() {
            self.set_seat_grab(seat, None);
            return;
        }
        if matches!(grab.kind, GrabKind::Resize(_)) && !self.follows_commits(id) {
            let period = Duration::from_secs_f64(1.0 / f64::from(self.config.policy.frame_rate.max(1)));
            if let Some(due) = self.seat_resized_at(seat).map(|at| at + period)
                && self.now < due
            {
                self.set_seat_paced_resize(seat, Some((x, y)));
                self.out.push(Command::WakeAt(due));
                return;
            }
            self.set_seat_resized_at(seat, Some(self.now));
            self.set_seat_paced_resize(seat, None);
        }
        let Some(win) = self.win(id) else {
            return;
        };
        let extents = self.extents_of(id);
        let hints = win.info.hints;
        let output = win.output;
        let wanted = grab::dragged(&grab, x, y);
        let rect = match grab.kind {
            GrabKind::Move => {
                let onto = self.outputs.iter().find(|o| o.rect.contains_f64(x, y));
                let onto = onto.filter(|o| self.is_agent_window(id) || Self::is_agent_output(o));
                let area = self.workarea(onto.map_or(output, |o| o.id));
                let others: Vec<Rect> = self
                    .stack
                    .iter()
                    .filter(|w| **w != id)
                    .filter_map(|w| self.win(*w).filter(|c| c.shown() && c.listed()).map(|c| (*w, c)))
                    .map(|(w, _)| self.frame_rect(w))
                    .collect();
                let frame = grab::resist_move(
                    wanted.grown(extents),
                    area,
                    &others,
                    self.config.resistance,
                    self.config.screen_edge_resistance,
                );
                let frame = if frame.y < area.y {
                    frame.at(frame.x, area.y)
                } else {
                    frame
                };
                if seat == PointerSeat::User {
                    let zone = self
                        .output_at(x, y)
                        .filter(|o| !Self::is_agent_output(o))
                        .and_then(|o| grab::zone_at(o.rect, x, y).map(|zone| (zone, o.id)));
                    self.dwell_on_zone(zone, (x, y));
                }
                grab::client_of(frame, extents)
            }
            GrabKind::Resize(edge) => {
                let win = self.windows.get_mut(&id).unwrap();
                if let Some(grid) = win
                    .pixel_resize
                    .as_mut()
                    .filter(|g| g.hints != Default::default())
                {
                    let before = grid.pixels;
                    let logical = grid.resize(&grab, x, y, edge);
                    if logical == win.rect && grid.pixels != before {
                        // Two distinct X11 pixel sizes can share one logical rectangle.
                        win.sent = None;
                    }
                    logical
                } else {
                    grab::constrain(wanted, &hints, edge)
                }
            }
        };
        let follows = matches!(grab.kind, GrabKind::Resize(_)) && self.follows_commits(id);
        if let Some(win) = self.windows.get_mut(&id) {
            if !follows {
                win.rect = rect;
            }
            win.resize_anchor = None;
            if let Some(o) = self
                .outputs
                .iter()
                .max_by_key(|o| o.rect.intersection(&rect).area())
                && o.rect.intersection(&rect).area() > 0
            {
                win.output = o.id;
            }
        }
        if follows {
            self.configure_to(id, rect);
        } else {
            self.configure(id);
            self.render_frame(id);
        }
    }

    /// Whether the window's frame follows its commits in a resize rather than the pointer: an
    /// xdg toplevel answers late and at a size of its choosing; an X11 window takes the size set.
    fn follows_commits(&self, id: WindowId) -> bool {
        self.backend == Backend::Wayland
            && self
                .win(id)
                .is_some_and(|w| w.info.kind == Some(pixelflux::wm::WindowKind::Xdg))
    }

    /// End the drag; a window that follows its commits is sent the last size without the
    /// resizing state, its edge held until the answer.
    fn end_grab(&mut self) {
        self.end_grab_on_seat(PointerSeat::User);
    }

    fn end_grab_on_seat(&mut self, seat: PointerSeat) {
        let preview = if seat == PointerSeat::User {
            self.tile_dwell = None;
            let preview = self.tile_preview.take();
            self.clear_tile_ghost();
            preview
        } else {
            None
        };
        if let Some((x, y)) = self.take_seat_paced_resize(seat) {
            self.set_seat_resized_at(seat, None);
            self.grab_motion_on_seat(seat, x, y);
        }
        if let Some(grab) = self.take_seat_grab(seat) {
            let id = grab.window;
            if let GrabKind::Resize(edge) = grab.kind
                && self.follows_commits(id)
                && let Some(win) = self.windows.get_mut(&id)
            {
                win.resize_anchor = Some(edge);
                if let Some((rect, _)) = win.sent {
                    self.configure_to(id, rect);
                }
            }
            if let Some((zone, output)) = preview {
                let pulled_off_agent = self.win(id).is_some_and(|w| w.on_agent_screen)
                    && !self.output(output).is_some_and(Self::is_agent_output);
                if pulled_off_agent {
                    self.detach_from_agent_screen_to(id, output);
                } else if let Some(win) = self.windows.get_mut(&id) {
                    win.output = output;
                }
                match zone {
                    Zone::Maximize => self.set_maximized(id, true),
                    zone => self.set_tile(id, Some(zone)),
                }
                self.update_hover_on_seat(seat);
                return;
            }
            if let Some(rect) = self.win(id).map(|w| w.rect) {
                if self.win(id).is_some_and(|w| !w.on_agent_screen) && self.rect_is_on_agent_screen(rect) {
                    self.send_to_agent_screen(id);
                    self.update_hover_on_seat(seat);
                    return;
                }
                let output = self.output_of_rect(rect).map(|o| o.id);
                if let Some(output) = output {
                    let pulled_off_agent = self.win(id).is_some_and(|w| w.on_agent_screen)
                        && !self.output(output).is_some_and(Self::is_agent_output)
                        && !self.rect_is_on_agent_screen(rect);
                    if pulled_off_agent {
                        self.detach_from_agent_screen_to(id, output);
                    } else if let Some(win) = self.windows.get_mut(&id) {
                        win.output = output;
                    }
                }
            }
            self.render_frame(id);
        }
        self.update_hover_on_seat(seat);
    }

    // ---- pointer -----------------------------------------------------------------------------

    /// What lies under the pointer from the engine's side: a frame part of the topmost window
    /// whose frame holds the point, else the client the compositor named.
    /// What lies under a point: the topmost window whose frame or client area holds it, walked
    /// down the stack. A window drawing its own frame (a browser) holds the point where the
    /// compositor or the server found it under the pointer, which follows the window's input
    /// region, so it covers the framed windows below it as it does on screen while a desktop
    /// window taking input on its icons alone leaves the rest of the screen to the root. Past
    /// every window, what the compositor found there.
    fn hit(&self, x: f64, y: f64, under: &Under) -> (Context, Option<WindowId>) {
        for id in self.ordered_stack().into_iter().rev() {
            let Some(win) = self.win(id) else {
                continue;
            };
            if !win.decorated || win.fullscreen {
                if under.window == Some(id)
                    && win.info.window_type != WindowType::Desktop
                    && win.rect.contains_f64(x, y)
                {
                    return (Context::Client, Some(id));
                }
                continue;
            }
            let frame = self.frame_rect(id);
            if !frame.contains_f64(x, y) {
                continue;
            }
            let layout = frame::layout(
                &self.theme.look.style,
                Size {
                    w: win.rect.w,
                    h: win.rect.h,
                },
                win.maximized,
                win.shaded,
                self.buttons_of(id),
            );
            let lx = x as i32 - frame.x;
            let ly = y as i32 - frame.y;
            if let Some(context) = frame::hit(&layout, lx, ly, win.shaded) {
                return (context, Some(id));
            }
            if win.rect.contains_f64(x, y) {
                return (Context::Client, Some(id));
            }
        }
        match under
            .window
            .filter(|w| self.win(*w).is_some_and(|c| c.shown() && !c.shaded))
        {
            Some(id) => {
                if self.windows[&id].info.window_type == WindowType::Desktop {
                    (Context::Desktop, Some(id))
                } else {
                    (Context::Client, Some(id))
                }
            }
            None if under.desktop => (Context::Desktop, None),
            None => (Context::Root, None),
        }
    }

    fn pointer(&mut self, event: PointerEvent, under: Under) -> Verdict {
        self.pointer_on_seat(PointerSeat::User, event, under)
    }

    fn pointer_on_seat(&mut self, seat: PointerSeat, event: PointerEvent, under: Under) -> Verdict {
        self.set_seat_pointer(seat, (event.x, event.y));
        let button_number = |button: u32| match button {
            BTN_LEFT => 1,
            BTN_MIDDLE => 2,
            BTN_RIGHT => 3,
            other => other.saturating_sub(0x110) + 1,
        };
        if seat == PointerSeat::User && self.menu.is_some() {
            if matches!(event.kind, PointerKind::Motion) {
                self.maybe_follow_mouse(under.window);
            }
            return self.menu_pointer(event, button_number);
        }
        if let Some(grab) = self.seat_grab(seat).cloned() {
            match event.kind {
                PointerKind::Motion => self.grab_motion_on_seat(seat, event.x, event.y),
                PointerKind::Button {
                    button,
                    pressed: false,
                } if grab.button.is_none_or(|b| b == button_number(button)) => {
                    self.end_grab_on_seat(seat);
                    self.set_seat_press(seat, None);
                    if grab.client_held {
                        return Verdict::Pass;
                    }
                }
                PointerKind::Button { pressed: true, .. } if grab.button.is_none() => {
                    self.end_grab_on_seat(seat);
                }
                _ => {}
            }
            return Verdict::Consumed;
        }
        match event.kind {
            PointerKind::Motion => {
                if let Some(press) = self.seat_press(seat) {
                    let dx = event.x - press.at.0;
                    let dy = event.y - press.at.1;
                    let threshold = f64::from(self.config.drag_threshold.max(1));
                    if !press.dragged && (dx.abs() >= threshold || dy.abs() >= threshold) {
                        self.set_seat_press_dragged(seat);
                        let ran = self.run_mousebinds_on_seat(
                            seat,
                            press.context,
                            press.button,
                            press.modifiers,
                            MouseEvent::Drag,
                            press.window,
                        );
                        if ran && self.seat_grab(seat).is_some() {
                            self.grab_motion_on_seat(seat, event.x, event.y);
                        }
                        return if press.consumed || ran {
                            Verdict::Consumed
                        } else {
                            Verdict::Pass
                        };
                    }
                    return if press.consumed {
                        Verdict::Consumed
                    } else {
                        Verdict::Pass
                    };
                }
                if under.top_layer {
                    self.clear_hover_on_seat(seat);
                    if seat == PointerSeat::User {
                        if let Some(id) = self.hovered_window
                            && !self.frame_rect(id).contains_f64(event.x, event.y)
                        {
                            self.hovered_window = None;
                        }
                        self.set_cursor("default");
                    }
                    return Verdict::Pass;
                }
                let (context, window) = self.hit(event.x, event.y, &under);
                self.set_hover_on_seat(seat, context, window);
                if seat == PointerSeat::User {
                    self.maybe_follow_mouse(window);
                }
                if matches!(context, Context::Client | Context::Root | Context::Desktop) {
                    Verdict::Pass
                } else {
                    Verdict::Consumed
                }
            }
            PointerKind::Button {
                button,
                pressed: true,
            } => {
                if under.top_layer {
                    return Verdict::Pass;
                }
                let (context, window) = self.hit(event.x, event.y, &under);
                let number = button_number(button);
                if let Some(id) = window
                    && !matches!(context, Context::Client | Context::Desktop)
                    && let Some(win) = self.windows.get_mut(&id)
                {
                    win.pressed = Some(context);
                }
                let modifiers = bind_modifiers(event.modifiers);
                let ran =
                    self.run_mousebinds_on_seat(seat, context, number, modifiers, MouseEvent::Press, window);
                // A press that opened a menu is the menu's: the client under it would otherwise
                // hold an implicit grab whose release the menu takes, and keep every later click.
                let consumed = match context {
                    Context::Client | Context::Desktop => {
                        (modifiers != Modifiers::default() && self.has_mousebind(context, number, modifiers))
                            || (seat == PointerSeat::User && self.menu.is_some())
                    }
                    Context::Root => ran,
                    _ => true,
                };
                self.set_seat_press(
                    seat,
                    Some(Press {
                        button: number,
                        modifiers,
                        context,
                        window,
                        at: (event.x, event.y),
                        dragged: false,
                        consumed,
                    }),
                );
                if let Some(id) = window {
                    self.render_frame(id);
                }
                if consumed {
                    Verdict::Consumed
                } else {
                    Verdict::Pass
                }
            }
            PointerKind::Button {
                button,
                pressed: false,
            } => {
                let number = button_number(button);
                let Some(press) = self.take_seat_press(seat).filter(|p| p.button == number) else {
                    return Verdict::Pass;
                };
                if let Some(id) = press.window
                    && let Some(win) = self.windows.get_mut(&id)
                {
                    win.pressed = None;
                }
                let (context, window) = self.hit(event.x, event.y, &under);
                // A frame button pressed completes on its release wherever the pointer ends up:
                // a click a few pixels off a small button through a stream still counts.
                let button = matches!(
                    press.context,
                    Context::Iconify | Context::Maximize | Context::Close | Context::Shade
                );
                let same = button || (context == press.context && window == press.window);
                self.run_mousebinds_on_seat(
                    seat,
                    press.context,
                    number,
                    press.modifiers,
                    MouseEvent::Release,
                    press.window,
                );
                if (!press.dragged || button) && same {
                    self.run_mousebinds_on_seat(
                        seat,
                        press.context,
                        number,
                        press.modifiers,
                        MouseEvent::Click,
                        press.window,
                    );
                    let double = self.seat_last_click(seat).is_some_and(|(b, c, w, t)| {
                        b == number
                            && c == press.context
                            && w == press.window
                            && event.time.wrapping_sub(t) <= self.config.double_click_ms
                    });
                    if double {
                        self.run_mousebinds_on_seat(
                            seat,
                            press.context,
                            number,
                            press.modifiers,
                            MouseEvent::DoubleClick,
                            press.window,
                        );
                        self.set_seat_last_click(seat, None);
                    } else {
                        self.set_seat_last_click(
                            seat,
                            Some((number, press.context, press.window, event.time)),
                        );
                    }
                }
                if let Some(id) = press.window {
                    self.render_frame(id);
                }
                self.update_hover_on_seat(seat);
                if press.consumed {
                    Verdict::Consumed
                } else {
                    Verdict::Pass
                }
            }
            PointerKind::Axis { .. } => {
                let (context, _) = self.hit(event.x, event.y, &under);
                if matches!(context, Context::Client | Context::Root | Context::Desktop) || under.top_layer {
                    Verdict::Pass
                } else {
                    Verdict::Consumed
                }
            }
        }
    }

    fn set_hover_on_seat(&mut self, seat: PointerSeat, context: Context, window: Option<WindowId>) {
        let on_agent = seat == PointerSeat::Agent;
        let button = matches!(
            context,
            Context::Iconify | Context::Maximize | Context::Close | Context::Shade | Context::Icon
        );
        let hovered = if button { window } else { None };
        let ids: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| w.on_agent_screen == on_agent)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let want = if hovered == Some(id) { Some(context) } else { None };
            if self.windows[&id].hover != want {
                if let Some(win) = self.windows.get_mut(&id) {
                    win.hover = want;
                }
                self.render_frame(id);
            }
        }
        if seat == PointerSeat::User {
            let cursor = match context {
                Context::Top => ResizeEdge::Top.cursor(),
                Context::Bottom => ResizeEdge::Bottom.cursor(),
                Context::Left => ResizeEdge::Left.cursor(),
                Context::Right => ResizeEdge::Right.cursor(),
                Context::TLCorner => ResizeEdge::TopLeft.cursor(),
                Context::TRCorner => ResizeEdge::TopRight.cursor(),
                Context::BLCorner => ResizeEdge::BottomLeft.cursor(),
                Context::BRCorner => ResizeEdge::BottomRight.cursor(),
                _ => "default",
            };
            self.set_cursor(cursor);
        }
    }

    fn clear_hover_on_seat(&mut self, seat: PointerSeat) {
        let on_agent = seat == PointerSeat::Agent;
        let ids: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| w.on_agent_screen == on_agent && w.hover.is_some())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(win) = self.windows.get_mut(&id) {
                win.hover = None;
            }
            self.render_frame(id);
        }
    }

    /// Filter `window` to an eligible sloppy-focus client, excluding hidden, unfocusable,
    /// desktop, and dock windows.
    fn eligible_hover_target(&self, window: Option<WindowId>) -> Option<WindowId> {
        let id = window?;
        let win = self.win(id)?;
        (win.shown()
            && win.focusable
            && !matches!(win.info.window_type, WindowType::Desktop | WindowType::Dock))
        .then_some(id)
    }

    /// Focus the window the pointer has come to, where the focus follows the mouse. Only the
    /// coming counts (`hovered_window`): a pointer moved within a window leaves the focus where a
    /// key, a click, or a new window put it. A menu, a window switch, a drag, or a held button
    /// keeps the focus until it ends.
    fn maybe_follow_mouse(&mut self, window: Option<WindowId>) {
        if !self.follow_mouse() {
            self.hovered_window = None;
            return;
        }
        let target = self.eligible_hover_target(window);
        if target == self.hovered_window {
            return;
        }
        if self.follow_paused
            || self.menu.is_some()
            || self.cycle.is_some()
            || self.grab.is_some()
            || self.press.is_some()
        {
            // The pointer has left the window it was in, which may have the focus again when it
            // comes back.
            if target.is_some() {
                self.hovered_window = None;
            }
            return;
        }
        self.hovered_window = target;
        if let Some(id) = target {
            self.set_focus_with_raise(Some(id), self.raise_on_focus());
        }
    }

    fn update_hover(&mut self) {
        self.update_hover_on_seat(PointerSeat::User);
    }

    fn update_hover_on_seat(&mut self, seat: PointerSeat) {
        let (x, y) = self.seat_pointer(seat);
        let (context, window) = self.hit(x, y, &Under::default());
        self.set_hover_on_seat(seat, context, window);
    }

    /// Return the primary hit `context` and its fallback (`Frame`, or `Root` for non-icon
    /// `Desktop` hits) in mousebind dispatch order.
    fn mousebind_contexts(&mut self, context: Context) -> [Option<Context>; 2] {
        match context {
            Context::Client
            | Context::Titlebar
            | Context::Top
            | Context::Bottom
            | Context::Left
            | Context::Right
            | Context::TLCorner
            | Context::TRCorner
            | Context::BLCorner
            | Context::BRCorner
            | Context::Icon
            | Context::Iconify
            | Context::Maximize
            | Context::Close
            | Context::Shade
            | Context::AllDesktops => [Some(context), Some(Context::Frame)],
            // The desktop stands in for the root it covers: a click on the shell's wallpaper
            // runs the root's bindings (the desktop menu) after any of its own, so the menu
            // opens wherever the desktop is clicked while the shell still sees the click; a
            // click on one of its icons is the shell's alone.
            Context::Desktop if self.over_shell_icon() => [Some(Context::Desktop), None],
            Context::Desktop => [Some(Context::Desktop), Some(Context::Root)],
            other => [Some(other), None],
        }
    }

    /// Return whether any configured mousebind at any `MouseEvent` stage matches the resolved
    /// `mousebind_contexts(context)`, `button`, and normalized `bind_modifiers(modifiers)`.
    ///
    /// Broader than the stage-specific `run_mousebinds`: used to decide whether a modified
    /// `Client` or `Desktop` press is consumed rather than replayed.
    fn has_mousebind(&mut self, context: Context, button: u32, modifiers: Modifiers) -> bool {
        let modifiers = bind_modifiers(modifiers);
        let contexts = self.mousebind_contexts(context);
        self.config.mousebinds.iter().any(|bind| {
            contexts.contains(&Some(bind.context)) && bind.button == button && bind.modifiers == modifiers
        })
    }

    /// Run the bindings of a context for a button event; whether any matched.
    fn run_mousebinds_on_seat(
        &mut self,
        seat: PointerSeat,
        context: Context,
        button: u32,
        modifiers: Modifiers,
        event: MouseEvent,
        window: Option<WindowId>,
    ) -> bool {
        let modifiers = bind_modifiers(modifiers);
        let mut matched = Vec::new();
        for ctx in self.mousebind_contexts(context).into_iter().flatten() {
            let target = if ctx == Context::Root { None } else { window };
            for bind in &self.config.mousebinds {
                if bind.context == ctx
                    && bind.button == button
                    && bind.modifiers == modifiers
                    && bind.event == event
                {
                    matched.push((bind.actions.clone(), target));
                }
            }
            if !matched.is_empty() && !matches!(ctx, Context::Frame | Context::Desktop) {
                break;
            }
        }
        if matched.is_empty() {
            return false;
        }
        let at = self.seat_pointer(seat);
        for (actions, target) in matched {
            self.run_actions_on_seat(seat, &actions, target, at);
        }
        true
    }

    // ---- keyboard -----------------------------------------------------------------------------

    fn key(&mut self, event: KeyEvent) -> Verdict {
        if !event.pressed {
            if self.consumed_keys.remove(&event.keycode) {
                self.after_modifier_release(&event);
                return Verdict::Consumed;
            }
            if let Some(bind) = self.release_bind.take()
                && lower_keysym(event.base_keysym) == bind.keysym
            {
                let focus = self.focus;
                self.run_actions(&bind.actions, focus, self.pointer);
                return Verdict::Pass;
            }
            self.after_modifier_release(&event);
            return Verdict::Pass;
        }
        if self.release_bind.is_some() && !is_modifier(event.keysym) {
            self.release_bind = None;
        }
        if self.menu.is_some() {
            self.consumed_keys.insert(event.keycode);
            self.menu_key(&event);
            return Verdict::Consumed;
        }
        if self.cycle.is_some() {
            self.consumed_keys.insert(event.keycode);
            self.cycle_key(&event);
            return Verdict::Consumed;
        }
        if self.grab.is_some() && event.keysym == keys::ESCAPE {
            let grab = self.grab.take();
            self.tile_preview = None;
            self.tile_dwell = None;
            self.clear_tile_ghost();
            if let Some(grab) = grab {
                if let Some(grid) = self
                    .windows
                    .get_mut(&grab.window)
                    .and_then(|w| w.pixel_resize.as_mut())
                {
                    grid.logical = grab.start;
                    grid.pixels = grid.start;
                }
                self.set_rect(grab.window, grab.start);
                self.render_frame(grab.window);
            }
            self.set_cursor("default");
            self.consumed_keys.insert(event.keycode);
            return Verdict::Consumed;
        }
        let modifiers = without_own_modifier(bind_modifiers(event.modifiers), event.keysym);
        let keysym = lower_keysym(event.base_keysym);
        let bind = self
            .config
            .keybinds
            .iter()
            .find(|b| !b.disabled && b.keysym == keysym && b.modifiers == modifiers)
            .cloned();
        let Some(bind) = bind else {
            return Verdict::Pass;
        };
        if bind.on_release {
            self.release_bind = Some(bind);
            return Verdict::Pass;
        }
        self.consumed_keys.insert(event.keycode);
        let focus = self.focus;
        self.run_actions(&bind.actions, focus, self.pointer);
        Verdict::Consumed
    }

    /// A modifier's release ends a cycle whose modifiers are no longer held. X11 reports them as
    /// they were before the release, the released one among them.
    fn after_modifier_release(&mut self, event: &KeyEvent) {
        if let Some(cycle) = &self.cycle {
            let held = without_own_modifier(bind_modifiers(event.modifiers), event.keysym);
            let needed = cycle.modifiers;
            let still = (!needed.alt || held.alt)
                && (!needed.logo || held.logo)
                && (!needed.ctrl || held.ctrl)
                && (!needed.shift
                    || held.shift
                    || is_modifier(event.keysym)
                        && event.keysym != keys::SHIFT_L
                        && event.keysym != keys::SHIFT_R);
            if !still || needed == Modifiers::default() {
                self.finish_cycle(true);
            }
        }
    }

    // ---- actions --------------------------------------------------------------------------------

    /// Run actions on a window (the focused one for a key bind, the one under the pointer for a
    /// mouse bind), the pointer at `at`.
    fn run_actions(&mut self, actions: &[Action], window: Option<WindowId>, at: (f64, f64)) {
        self.run_actions_on_seat(PointerSeat::User, actions, window, at);
    }

    fn run_actions_on_seat(
        &mut self,
        seat: PointerSeat,
        actions: &[Action],
        window: Option<WindowId>,
        at: (f64, f64),
    ) {
        for action in actions {
            self.run_action_on_seat(seat, action, window, at);
        }
    }

    #[cfg(test)]
    fn run_action(&mut self, action: &Action, window: Option<WindowId>, at: (f64, f64)) {
        self.run_action_on_seat(PointerSeat::User, action, window, at);
    }

    fn run_action_on_seat(
        &mut self,
        seat: PointerSeat,
        action: &Action,
        window: Option<WindowId>,
        at: (f64, f64),
    ) {
        let target = window.filter(|w| self.win(*w).is_some());
        match action {
            Action::ShowMenu(id) => {
                if seat == PointerSeat::User {
                    let id = id.clone();
                    self.open_menu(&id, (at.0 as i32, at.1 as i32), target);
                }
            }
            Action::Move => {
                if let Some(id) = target {
                    let button = self.seat_press(seat).map(|p| p.button);
                    self.begin_grab_on_seat(seat, id, GrabKind::Move, button);
                }
            }
            Action::Resize(edge) => {
                if let Some(id) = target {
                    let button = self.seat_press(seat).map(|p| p.button);
                    let edge = edge.unwrap_or_else(|| grab::edge_for(self.windows[&id].rect, at.0, at.1));
                    self.begin_grab_on_seat(seat, id, GrabKind::Resize(edge), button);
                }
            }
            _ => self.run_action_common(action, target),
        }
    }

    fn run_action_common(&mut self, action: &Action, target: Option<WindowId>) {
        match action {
            Action::ShowMenu(_) | Action::Move | Action::Resize(_) => unreachable!(),
            Action::Execute(command) => self.launcher.spawn(command),
            Action::Close | Action::Kill => {
                if let Some(id) = target {
                    self.out.push(Command::Close(id));
                }
            }
            Action::Iconify => {
                if let Some(id) = target {
                    self.set_minimized(id, true);
                }
            }
            Action::Focus => {
                if let Some(id) = target
                    && self.windows[&id].focusable
                {
                    self.set_focus(Some(id));
                }
            }
            Action::Activate => {
                if let Some(id) = target {
                    self.activate(id);
                }
            }
            Action::Unfocus => {
                if self.focus == target && target.is_some() {
                    self.focus = None;
                    self.out.push(Command::Focus(None));
                    if let Some(id) = target {
                        self.configure(id);
                        self.render_frame(id);
                    }
                    self.emit_stack();
                }
            }
            Action::Raise => {
                if let Some(id) = target {
                    self.raise(id);
                }
            }
            Action::Lower => {
                if let Some(id) = target {
                    self.lower(id);
                }
            }
            Action::RaiseLower => {
                if let Some(id) = target {
                    if self.ordered_stack().last() == Some(&id) {
                        self.lower(id);
                    } else {
                        self.raise(id);
                    }
                }
            }
            Action::FocusToBottom => {
                if let Some(id) = target {
                    self.mru.retain(|w| *w != id);
                    self.mru.push(id);
                }
            }
            Action::Maximize(_) => {
                if let Some(id) = target {
                    self.set_maximized(id, true);
                }
            }
            Action::Unmaximize(_) => {
                if let Some(id) = target {
                    self.set_maximized(id, false);
                }
            }
            Action::ToggleMaximize(_) => {
                if let Some(id) = target {
                    let on = !self.windows[&id].maximized;
                    self.set_maximized(id, on);
                }
            }
            Action::Fullscreen => {
                if let Some(id) = target {
                    self.set_fullscreen(id, true, None);
                }
            }
            Action::Unfullscreen => {
                if let Some(id) = target {
                    self.set_fullscreen(id, false, None);
                }
            }
            Action::ToggleFullscreen => {
                if let Some(id) = target {
                    let on = !self.windows[&id].fullscreen;
                    self.set_fullscreen(id, on, None);
                }
            }
            Action::Shade => {
                if let Some(id) = target {
                    self.set_shaded(id, true);
                }
            }
            Action::Unshade => {
                if let Some(id) = target {
                    self.set_shaded(id, false);
                }
            }
            Action::ToggleShade => {
                if let Some(id) = target {
                    let on = !self.windows[&id].shaded;
                    self.set_shaded(id, on);
                }
            }
            Action::Decorate => {
                if let Some(id) = target {
                    self.set_decorated(id, true);
                }
            }
            Action::Undecorate => {
                if let Some(id) = target {
                    self.set_decorated(id, false);
                }
            }
            Action::ToggleDecorations => {
                if let Some(id) = target {
                    let on = !self.windows[&id].decorated;
                    self.set_decorated(id, on);
                }
            }
            Action::ToggleAlwaysOnTop => {
                if let Some(id) = target {
                    let on = !self.windows[&id].above;
                    self.request(id, Request::Above(on));
                }
            }
            Action::ToggleAlwaysOnBottom => {
                if let Some(id) = target {
                    let on = !self.windows[&id].below;
                    self.request(id, Request::Below(on));
                }
            }
            Action::MoveResizeTo { x, y, width, height } => {
                if let Some(id) = target.filter(|id| !self.kept_maximized(*id)) {
                    let win = &self.windows[&id];
                    let extents = self.extents_of(id);
                    let area = self.workarea(win.output);
                    let mut frame = win.rect.grown(extents);
                    if let Some(w) = width {
                        frame.w = *w + extents.left + extents.right;
                    }
                    if let Some(h) = height {
                        frame.h = *h + extents.top + extents.bottom;
                    }
                    if let Some(x) = x {
                        frame.x = x.resolve(area.x, area.w, frame.w);
                    }
                    if let Some(y) = y {
                        frame.y = y.resolve(area.y, area.h, frame.h);
                    }
                    self.set_rect(id, grab::client_of(frame, extents));
                    self.render_frame(id);
                }
            }
            Action::MoveToEdge(edge) => {
                if let Some(id) = target.filter(|id| !self.kept_maximized(*id)) {
                    let extents = self.extents_of(id);
                    let area = self.workarea(self.windows[&id].output);
                    let mut frame = self.windows[&id].rect.grown(extents);
                    if edge.left() {
                        frame.x = area.x;
                    }
                    if edge.right() {
                        frame.x = area.right() - frame.w;
                    }
                    if edge.top() {
                        frame.y = area.y;
                    }
                    if edge.bottom() {
                        frame.y = area.bottom() - frame.h;
                    }
                    self.set_rect(id, grab::client_of(frame, extents));
                    self.render_frame(id);
                }
            }
            Action::SnapToEdge(edge) => {
                if let Some(id) = target {
                    self.snap(id, *edge);
                }
            }
            Action::SendToAgentScreen => {
                if let Some(id) = target {
                    self.send_to_agent_screen(id);
                }
            }
            Action::PullFromAgentScreen => {
                if let Some(id) = target {
                    self.pull_from_agent_screen(id);
                }
            }
            Action::GoToDesktop(to) => {
                let index = self.resolve_desktop(*to);
                self.switch_desktop(index);
            }
            Action::SendToDesktop { to, follow } => {
                if let Some(id) = target {
                    let index = self.resolve_desktop(*to);
                    self.send_to_desktop(id, Some(index), *follow);
                }
            }
            Action::ToggleOmnipresent => {
                if let Some(id) = target {
                    let desktop = if self.windows[&id].desktop.is_none() {
                        Some(self.current_desktop)
                    } else {
                        None
                    };
                    self.send_to_desktop(id, desktop, false);
                }
            }
            Action::NextWindow => self.cycle_step(1),
            Action::PreviousWindow => self.cycle_step(-1),
            Action::ShowDesktop => self.show_desktop(true),
            Action::ToggleShowDesktop => {
                let on = !self.showing_desktop;
                self.show_desktop(on);
            }
            Action::Reconfigure => self.reconfigure(),
            Action::SetDesktop(on) => {
                let on = on.unwrap_or(!self.session.desktop);
                self.set_desktop(on, false);
            }
            Action::Relaunch => self.launcher.relaunch(),
            Action::Unknown(name) => {
                if self.unknown_logged.insert(name.clone()) {
                    log::warn!(target: "wm", "action {name:?} is not implemented");
                }
            }
        }
    }

    fn show_desktop(&mut self, on: bool) {
        if self.showing_desktop == on {
            return;
        }
        self.showing_desktop = on;
        let ids: Vec<WindowId> = self.stack.clone();
        if on {
            for id in ids {
                if self.win(id).is_some_and(|w| w.shown() && w.listed()) {
                    if let Some(win) = self.windows.get_mut(&id) {
                        win.by_show_desktop = true;
                    }
                    self.set_minimized(id, true);
                }
            }
        } else {
            let restore: Vec<WindowId> = self
                .windows
                .iter()
                .filter(|(_, w)| w.minimized && w.by_show_desktop)
                .map(|(id, _)| *id)
                .collect();
            for id in restore {
                self.set_minimized(id, false);
            }
        }
    }

    // ---- Alt-Tab -------------------------------------------------------------------------------

    fn cycle_step(&mut self, step: i32) {
        if self.cycle.is_none() {
            let mut windows: Vec<WindowId> = self
                .mru
                .iter()
                .copied()
                .filter(|w| {
                    self.win(*w)
                        .is_some_and(|c| c.mapped && !c.hidden && c.listed() && c.focusable)
                })
                .collect();
            for id in self.stack.clone() {
                if !windows.contains(&id)
                    && self
                        .win(id)
                        .is_some_and(|c| c.mapped && !c.hidden && c.listed() && c.focusable)
                {
                    windows.push(id);
                }
            }
            for (id, win) in &self.windows {
                if win.minimized
                    && win.mapped
                    && !win.hidden
                    && win.listed()
                    && win.focusable
                    && !windows.contains(id)
                {
                    windows.push(*id);
                }
            }
            if windows.is_empty() {
                return;
            }
            let modifiers = self
                .config
                .keybinds
                .iter()
                .find(|b| {
                    matches!(
                        b.actions.first(),
                        Some(Action::NextWindow | Action::PreviousWindow)
                    )
                })
                .map(|b| Modifiers {
                    shift: false,
                    ..b.modifiers
                })
                .unwrap_or(Modifiers {
                    alt: true,
                    ..Modifiers::default()
                });
            self.cycle = Some(Cycle {
                windows,
                index: 0,
                modifiers,
            });
        }
        if let Some(cycle) = self.cycle.as_mut() {
            let n = cycle.windows.len() as i32;
            cycle.index = ((cycle.index as i32 + step).rem_euclid(n)) as usize;
        }
        self.render_cycle();
    }

    fn cycle_key(&mut self, event: &KeyEvent) {
        match event.keysym {
            keys::ESCAPE => self.finish_cycle(false),
            keys::RETURN | keys::KP_ENTER | keys::SPACE => self.finish_cycle(true),
            _ => {
                let keysym = lower_keysym(event.base_keysym);
                let modifiers = bind_modifiers(event.modifiers);
                let bind = self
                    .config
                    .keybinds
                    .iter()
                    .find(|b| b.keysym == keysym && b.modifiers == modifiers)
                    .cloned();
                match bind.as_ref().and_then(|b| b.actions.first()) {
                    Some(Action::NextWindow) => self.cycle_step(1),
                    Some(Action::PreviousWindow) => self.cycle_step(-1),
                    _ => {
                        if event.keysym == keys::DOWN || event.keysym == keys::RIGHT {
                            self.cycle_step(1);
                        } else if event.keysym == keys::UP || event.keysym == keys::LEFT {
                            self.cycle_step(-1);
                        }
                    }
                }
            }
        }
    }

    fn finish_cycle(&mut self, apply: bool) {
        let Some(cycle) = self.cycle.take() else {
            return;
        };
        self.out.push(Command::ClearOverlay(CYCLE_KEY));
        if apply && let Some(id) = cycle.windows.get(cycle.index).copied() {
            if self.win(id).is_some_and(|w| w.minimized) {
                self.set_minimized(id, false);
            }
            self.set_focus(Some(id));
        }
    }

    fn render_cycle(&mut self) {
        let Some(cycle) = &self.cycle else {
            return;
        };
        let output = self
            .focus
            .and_then(|f| self.win(f))
            .map(|w| w.output)
            .unwrap_or_else(|| {
                self.output_at(self.pointer.0, self.pointer.1)
                    .map(|o| o.id)
                    .unwrap_or(0)
            });
        let area = self.workarea(output);
        let scale = self.scale_of(output);
        let entries: Vec<Entry> = cycle
            .windows
            .iter()
            .map(|id| {
                let win = &self.windows[id];
                Entry::Item {
                    label: if win.info.title.is_empty() {
                        win.info.app_id.clone()
                    } else {
                        win.info.title.clone()
                    },
                    icon: Some(icon_name(&win.info.app_id)),
                    actions: Vec::new(),
                    window: Some(*id),
                    enabled: true,
                    checked: false,
                }
            })
            .collect();
        let index = cycle.index;
        let hint = menu::size_hint(&entries);
        let mut level = Level::new(
            &mut self.renderer,
            "cycle".to_string(),
            entries,
            (area.x + (area.w - hint.w) / 2, area.y + (area.h - hint.h) / 2),
            area,
            scale,
            CYCLE_KEY,
        );
        level.rect.x = area.x + (area.w - level.rect.w) / 2;
        level.rect.y = area.y + (area.h - level.rect.h) / 2;
        level.selected = Some(index);
        let look = self.theme.look;
        if let Some(image) = level.render(&mut self.renderer, &look, scale) {
            self.out.push(Command::Overlay {
                key: CYCLE_KEY,
                rect: level.rect,
                image,
                slice: Extents::default(),
            });
        }
    }

    // ---- menus ----------------------------------------------------------------------------------

    /// The entries of a menu by id, with the switch between the desktop and the application
    /// alone at the foot of the root menu and the window menu, whatever the files give them.
    fn entries_for(&mut self, id: &str, window: Option<WindowId>) -> (Vec<Entry>, bool) {
        self.session = self.launcher.session();
        let (mut entries, pending) = self.menu_entries(id, window);
        if id == "root-menu" {
            entries.extend(self.relaunch_entries());
        }
        if id == "root-menu" || (id == "client-menu" && !entries.is_empty()) {
            entries.extend(self.desktop_mode_entries(window));
        }
        (entries, pending)
    }

    /// The entries of a menu by id: the window menu and the window list built here, the others
    /// from the files, a pipe menu's from its command once it answered. While the application
    /// runs alone, a file's items that only command the desktop shell are left out
    /// ([`commands_shell`]) and the separators around them tidied.
    fn menu_entries(&mut self, id: &str, window: Option<WindowId>) -> (Vec<Entry>, bool) {
        match id {
            "client-menu" => (self.client_menu(window), false),
            SEND_TO_DESKTOP_MENU => (self.send_to_desktop_menu(window), false),
            AGENT_LIST_MENU => (self.agent_client_list(), false),
            "client-list-combined-menu" | "client-list-menu" => (self.client_list(), false),
            APPLICATIONS_MENU => (self.applications_categories(), false),
            _ if id.starts_with(APPLICATIONS_CATEGORY_PREFIX) => {
                let category = id[APPLICATIONS_CATEGORY_PREFIX.len()..].to_string();
                (self.applications_in(&category), false)
            }
            "root-menu" if !self.menus.menus.contains_key(id) => (self.default_root_menu(), false),
            _ => {
                let Some(menu) = self.menus.menus.get(id).cloned() else {
                    return (
                        vec![Entry::Item {
                            label: id.to_string(),
                            icon: None,
                            actions: Vec::new(),
                            window: None,
                            enabled: false,
                            checked: false,
                        }],
                        false,
                    );
                };
                if let Some(command) = &menu.execute {
                    if !self.pipes.iter().any(|p| p.menu_id == id) {
                        self.pipes.push(PipeJob::spawn(
                            id.to_string(),
                            command.clone(),
                            self.launcher.env(),
                        ));
                    }
                    if menu.items.is_empty() {
                        return (
                            vec![Entry::Item {
                                label: tr("Loading…").to_string(),
                                icon: None,
                                actions: Vec::new(),
                                window: None,
                                enabled: false,
                                checked: false,
                            }],
                            true,
                        );
                    }
                }
                let show_icons = self.config.show_menu_icons;
                let wants_icon = show_icons
                    && menu.items.iter().any(|item| {
                        matches!(item, MenuItem::Item { icon: None, actions, .. }
                            if actions.iter().any(|a| matches!(a, Action::Execute(_))))
                    });
                if wants_icon {
                    self.apps();
                }
                let desktop = self.session.desktop;
                let entries = menu
                    .items
                    .iter()
                    .filter(|item| desktop || !commands_shell(item))
                    .map(|item| match item {
                        MenuItem::Item { label, icon, actions } => Entry::Item {
                            label: label.clone(),
                            icon: icon
                                .clone()
                                .or_else(|| {
                                    let command = actions.iter().find_map(|a| match a {
                                        Action::Execute(command) => Some(command.as_str()),
                                        _ => None,
                                    })?;
                                    let apps = self.apps.as_ref()?;
                                    apps::icon_for_command(&apps.entries, command)
                                })
                                .filter(|_| show_icons),
                            actions: actions.clone(),
                            window,
                            enabled: true,
                            checked: false,
                        },
                        MenuItem::Separator { label } => Entry::Separator { label: label.clone() },
                        MenuItem::Submenu { id, label, icon } => Entry::Submenu {
                            label: label
                                .clone()
                                .or_else(|| {
                                    self.menus
                                        .menus
                                        .get(id)
                                        .map(|m| m.label.clone())
                                        .filter(|l| !l.is_empty())
                                })
                                .unwrap_or_else(|| match id.as_str() {
                                    "client-list-combined-menu" | "client-list-menu" => {
                                        tr("Windows").to_string()
                                    }
                                    APPLICATIONS_MENU => tr("Applications").to_string(),
                                    other => other.to_string(),
                                }),
                            icon: icon
                                .clone()
                                .or_else(|| self.menus.menus.get(id).and_then(|m| m.icon.clone()))
                                .or_else(|| match id.as_str() {
                                    "client-list-combined-menu" | "client-list-menu" => {
                                        Some(WINDOWS_ICON.to_string())
                                    }
                                    _ => None,
                                })
                                .filter(|_| self.config.show_menu_icons),
                            target: Target::Menu(id.clone()),
                        },
                    })
                    .collect();
                (
                    tidy_separators(entries),
                    menu.execute.is_some() && menu.items.is_empty(),
                )
            }
        }
    }

    /// The desktop entries, read on first use and again when an applications directory changed
    /// since, so an application installed in the session is listed the next time the menu opens;
    /// without terminals, or the entries that run in one, where the desktop's `terminals` setting
    /// is off, and without the shell's settings window where its `settings` setting is.
    fn apps(&mut self) -> &Apps {
        if self.apps.as_ref().is_none_or(Apps::stale) {
            let values = selkies_draw::style::desktop_values();
            let terminals = selkies_draw::style::truthy(&values, "terminals", true);
            let mut loaded = Apps::load(terminals && apps::find_terminal(None).is_some());
            if !terminals {
                loaded.without_terminals();
            }
            if !selkies_draw::style::truthy(&values, "settings", true) {
                loaded.without_shell_settings();
            }
            self.apps = Some(loaded);
        }
        self.apps.as_ref().expect("the desktop entries were just read")
    }

    /// The applications menu's top level: one submenu per category, the miscellaneous one last.
    fn applications_categories(&mut self) -> Vec<Entry> {
        let show_icons = self.config.show_menu_icons;
        let entries: Vec<Entry> = self
            .apps()
            .categories
            .iter()
            .map(|category| Entry::Submenu {
                label: tr(category_key(&category.name)).to_string(),
                icon: show_icons.then(|| apps::category_icon(&category.name).to_string()),
                target: Target::Menu(format!("{APPLICATIONS_CATEGORY_PREFIX}{}", category.name)),
            })
            .collect();
        if entries.is_empty() {
            return vec![Entry::Item {
                label: tr("Applications").to_string(),
                icon: None,
                actions: Vec::new(),
                window: None,
                enabled: false,
                checked: false,
            }];
        }
        entries
    }

    /// The applications of one category, each started through its Exec line with the field
    /// codes expanded, in the session's terminal where it asks for one, in its working directory
    /// where it names one.
    fn applications_in(&mut self, category: &str) -> Vec<Entry> {
        let show_icons = self.config.show_menu_icons;
        let terminal = apps::find_terminal(None);
        let apps = self.apps();
        let Some(category) = apps.categories.iter().find(|c| c.name == category) else {
            return Vec::new();
        };
        category
            .entries
            .iter()
            .filter_map(|index| apps.entries.get(*index))
            .map(|entry| {
                let mut argv = apps::exec_argv(&entry.exec, entry.icon.as_deref(), &entry.name, &entry.path);
                if entry.terminal
                    && let Some(terminal) = &terminal
                {
                    let mut wrapped = terminal.clone();
                    wrapped.append(&mut argv);
                    argv = wrapped;
                }
                let mut command = apps::shell_command(&argv);
                if let Some(dir) = &entry.working_dir {
                    command = format!(
                        "cd {} && {command}",
                        apps::shell_command(std::slice::from_ref(dir))
                    );
                }
                Entry::Item {
                    label: entry.name.clone(),
                    icon: entry.icon.clone().filter(|_| show_icons),
                    actions: vec![Action::Execute(command)],
                    window: None,
                    enabled: !argv.is_empty(),
                    checked: false,
                }
            })
            .collect()
    }

    /// The desktop's menu where no menu file defines one: the applications and the windows.
    fn default_root_menu(&self) -> Vec<Entry> {
        let show_icons = self.config.show_menu_icons;
        vec![
            Entry::Submenu {
                label: tr("Applications").to_string(),
                icon: show_icons.then(|| "applications-all".to_string()),
                target: Target::Menu(APPLICATIONS_MENU.to_string()),
            },
            Entry::Submenu {
                label: tr("Windows").to_string(),
                icon: show_icons.then(|| WINDOWS_ICON.to_string()),
                target: Target::Menu("client-list-combined-menu".to_string()),
            },
        ]
    }

    fn client_menu(&self, window: Option<WindowId>) -> Vec<Entry> {
        let Some(id) = window else {
            return Vec::new();
        };
        let Some(win) = self.win(id) else {
            return Vec::new();
        };
        let item = |label: &'static str, actions: Vec<Action>, enabled: bool, checked: bool| Entry::Item {
            label: tr(label).to_string(),
            icon: None,
            actions,
            window: Some(id),
            enabled,
            checked,
        };
        let mut entries = Vec::new();
        if win.maximized {
            entries.push(item(
                "Restore",
                vec![Action::Unmaximize(Direction::Both)],
                true,
                false,
            ));
        } else {
            entries.push(item(
                "Maximize",
                vec![Action::Maximize(Direction::Both)],
                !win.fullscreen,
                false,
            ));
        }
        entries.push(item("Minimize", vec![Action::Iconify], true, false));
        entries.push(item("Move", vec![Action::Move], !win.fullscreen, false));
        entries.push(item(
            "Resize",
            vec![Action::Resize(None)],
            !win.fullscreen && !win.maximized,
            false,
        ));
        entries.push(Entry::Separator { label: None });
        if self.agent_screen.is_some() && !win.on_agent_screen {
            entries.push(item(
                "Send to Agent Screen",
                vec![Action::SendToAgentScreen],
                true,
                false,
            ));
        }
        if self.desktop_count > 1 {
            entries.push(Entry::Submenu {
                label: tr("Send to desktop").to_string(),
                icon: None,
                target: Target::Menu(SEND_TO_DESKTOP_MENU.to_string()),
            });
        }
        entries.push(item(
            "Always on top",
            vec![Action::ToggleAlwaysOnTop],
            true,
            win.above,
        ));
        if win.decorated {
            entries.push(item(
                if win.shaded { "Unshade" } else { "Shade" },
                vec![Action::ToggleShade],
                !win.fullscreen,
                false,
            ));
        }
        entries.push(item(
            "Decorations",
            vec![Action::ToggleDecorations],
            !win.fullscreen,
            win.decorated,
        ));
        entries.push(Entry::Separator { label: None });
        entries.push(item("Close", vec![Action::Close], true, false));
        entries
    }

    /// The window menu's desktops: one entry a desktop, the window's own marked, and every
    /// desktop at once.
    fn send_to_desktop_menu(&self, window: Option<WindowId>) -> Vec<Entry> {
        let Some(id) = window else {
            return Vec::new();
        };
        let Some(win) = self.win(id) else {
            return Vec::new();
        };
        let mut entries: Vec<Entry> = (0..self.desktop_count)
            .map(|i| Entry::Item {
                label: format!("{} {}", tr("Desktop"), i + 1),
                icon: None,
                actions: vec![Action::SendToDesktop {
                    to: DesktopTarget::Index(i),
                    follow: false,
                }],
                window: Some(id),
                enabled: true,
                checked: win.desktop == Some(i),
            })
            .collect();
        entries.push(Entry::Separator { label: None });
        entries.push(Entry::Item {
            label: tr("All desktops").to_string(),
            icon: None,
            actions: vec![Action::ToggleOmnipresent],
            window: Some(id),
            enabled: true,
            checked: win.desktop.is_none(),
        });
        entries
    }

    /// Shows a window and focuses it, bringing it back first where it is minimized: a client's
    /// or a taskbar's activation, and a pick from the window list, in either session mode.
    fn activate(&mut self, id: WindowId) {
        if self.windows.get(&id).is_some_and(|w| w.minimized) {
            self.set_minimized(id, false);
        }
        if self.is_agent_window(id) {
            self.set_agent_focus(Some(id));
        } else {
            self.set_focus(Some(id));
        }
    }

    /// The window list: every listed window, the stack's top first and the minimized ones, in
    /// parentheses, after; picking one activates it ([`Engine::activate`]). When windows exist on
    /// the agent screen, appends an `"Agent Screen"` submenu so the user can fetch them back.
    fn client_list(&self) -> Vec<Entry> {
        let mut entries = vec![Entry::Separator {
            label: Some(tr("Windows").to_string()),
        }];
        let mut listed: Vec<&WindowId> = self.stack.iter().rev().collect();
        for (id, win) in &self.windows {
            if win.minimized && win.mapped && !listed.contains(&id) {
                listed.push(id);
            }
        }
        let mut any = false;
        for id in listed {
            let win = &self.windows[id];
            if !win.listed() || !win.mapped {
                continue;
            }
            any = true;
            let label = if win.info.title.is_empty() {
                win.info.app_id.clone()
            } else {
                win.info.title.clone()
            };
            entries.push(Entry::Item {
                label: if win.minimized {
                    format!("({label})")
                } else {
                    label
                },
                icon: self.config.show_menu_icons.then(|| icon_name(&win.info.app_id)),
                actions: vec![Action::Activate],
                window: Some(*id),
                enabled: true,
                checked: self.focus == Some(*id),
            });
        }
        if !any {
            entries.pop();
        }
        if !self.agent_client_list().is_empty() {
            if any {
                entries.push(Entry::Separator { label: None });
            }
            entries.push(Entry::Submenu {
                label: tr("Agent Screen").to_string(),
                icon: None,
                target: Target::Menu(AGENT_LIST_MENU.to_string()),
            });
        }
        entries
    }

    /// Windows currently on `_SELKIES_AGENT_SCREEN`, listed so the user can fetch one back.
    fn agent_client_list(&self) -> Vec<Entry> {
        let mut listed: Vec<&WindowId> = self.stack.iter().rev().collect();
        for (id, win) in &self.windows {
            if win.minimized && win.mapped && !listed.contains(&id) {
                listed.push(id);
            }
        }
        let mut entries = Vec::new();
        for id in listed {
            let win = &self.windows[id];
            if !win.on_agent_screen
                || !win.mapped
                || matches!(win.info.window_type, WindowType::Desktop | WindowType::Dock)
            {
                continue;
            }
            let label = if win.info.title.is_empty() {
                win.info.app_id.clone()
            } else {
                win.info.title.clone()
            };
            entries.push(Entry::Item {
                label: if win.minimized {
                    format!("({label})")
                } else {
                    label
                },
                icon: self.config.show_menu_icons.then(|| icon_name(&win.info.app_id)),
                actions: vec![Action::PullFromAgentScreen],
                window: Some(*id),
                enabled: true,
                checked: self.agent_focus == Some(*id),
            });
        }
        entries
    }

    fn open_menu(&mut self, id: &str, at: (i32, i32), window: Option<WindowId>) {
        self.close_menu();
        let output = self
            .output_at(f64::from(at.0), f64::from(at.1))
            .map(|o| o.id)
            .unwrap_or(0);
        let area = self.workarea(output);
        let scale = self.scale_of(output);
        let (entries, loading) = self.entries_for(id, window);
        if entries.is_empty() {
            return;
        }
        let mut level = Level::new(
            &mut self.renderer,
            id.to_string(),
            entries,
            at,
            area,
            scale,
            MENU_KEY,
        );
        level.loading = loading;
        let look = self.theme.look;
        if let Some(image) = level.render(&mut self.renderer, &look, scale) {
            self.out.push(Command::Overlay {
                key: level.key,
                rect: level.rect,
                image,
                slice: Extents::default(),
            });
        }
        self.menu = Some(MenuState {
            levels: vec![level],
            window,
            output,
            opening_button: self.press.map(|p| p.button),
        });
        if loading {
            self.out
                .push(Command::WakeAt(self.now + Duration::from_millis(50)));
        }
    }

    fn close_menu(&mut self) {
        if let Some(menu) = self.menu.take() {
            for level in &menu.levels {
                self.out.push(Command::ClearOverlay(level.key));
            }
        }
        self.pipes.clear();
    }

    fn redraw_level(&mut self, depth: usize) {
        let Some(menu) = &self.menu else {
            return;
        };
        let Some(level) = menu.levels.get(depth) else {
            return;
        };
        let scale = self.scale_of(menu.output);
        let look = self.theme.look;
        let level = level.clone();
        if let Some(image) = level.render(&mut self.renderer, &look, scale) {
            self.out.push(Command::Overlay {
                key: level.key,
                rect: level.rect,
                image,
                slice: Extents::default(),
            });
        }
    }

    /// Close the levels deeper than `depth`.
    fn truncate_menu(&mut self, depth: usize) {
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        let removed: Vec<u32> = menu.levels.drain(depth + 1..).map(|l| l.key).collect();
        if let Some(level) = menu.levels.get_mut(depth) {
            level.open = None;
        }
        for key in removed {
            self.out.push(Command::ClearOverlay(key));
        }
    }

    fn open_submenu(&mut self, depth: usize, index: usize) {
        let Some(menu) = &self.menu else {
            return;
        };
        if menu.levels.get(depth).and_then(|l| l.open) == Some(index) {
            return;
        }
        self.truncate_menu(depth);
        let menu = self.menu.as_ref().unwrap();
        let level = &menu.levels[depth];
        let Entry::Submenu {
            target: Target::Menu(id),
            ..
        } = &level.entries[index]
        else {
            return;
        };
        let id = id.clone();
        let window = menu.window;
        let output = menu.output;
        let area = self.workarea(output);
        let scale = self.scale_of(output);
        let (entries, loading) = self.entries_for(&id, window);
        if entries.is_empty() {
            return;
        }
        let menu = self.menu.as_ref().unwrap();
        let parent = &menu.levels[depth];
        let hint = menu::size_hint(&entries);
        let at = menu::submenu_position(parent, index, hint.w, area);
        let key = MENU_KEY + depth as u32 + 1;
        let mut level = Level::new(&mut self.renderer, id, entries, at, area, scale, key);
        level.loading = loading;
        let look = self.theme.look;
        if let Some(image) = level.render(&mut self.renderer, &look, scale) {
            self.out.push(Command::Overlay {
                key,
                rect: level.rect,
                image,
                slice: Extents::default(),
            });
        }
        if let Some(menu) = self.menu.as_mut() {
            if let Some(parent) = menu.levels.get_mut(depth) {
                parent.open = Some(index);
                parent.selected = Some(index);
            }
            menu.levels.push(level);
        }
        self.redraw_level(depth);
        if loading {
            self.out
                .push(Command::WakeAt(self.now + Duration::from_millis(50)));
        }
    }

    fn activate_entry(&mut self, depth: usize, index: usize) {
        let Some(menu) = &self.menu else {
            return;
        };
        let Some(level) = menu.levels.get(depth) else {
            return;
        };
        match &level.entries[index] {
            Entry::Item {
                actions,
                window,
                enabled,
                ..
            } if *enabled => {
                let actions = actions.clone();
                let window = window.or(menu.window);
                let at = self.pointer;
                self.close_menu();
                self.run_actions(&actions, window, at);
            }
            Entry::Submenu { .. } => self.open_submenu(depth, index),
            _ => {}
        }
    }

    fn menu_pointer(&mut self, event: PointerEvent, button_number: impl Fn(u32) -> u32) -> Verdict {
        let Some(menu) = &self.menu else {
            return Verdict::Pass;
        };
        let hit = menu.levels.iter().enumerate().rev().find_map(|(depth, level)| {
            level
                .entry_at(event.x, event.y)
                .map(|i| (depth, Some(i)))
                .or_else(|| level.rect.contains_f64(event.x, event.y).then_some((depth, None)))
        });
        match event.kind {
            PointerKind::Motion => {
                if let Some((depth, Some(index))) = hit {
                    let selectable = menu.levels[depth].entries[index].selectable();
                    let current = menu.levels[depth].selected;
                    if current != Some(index) {
                        if let Some(menu) = self.menu.as_mut() {
                            menu.levels[depth].selected = selectable.then_some(index);
                        }
                        if matches!(menu_entry(self, depth, index), Some(Entry::Submenu { .. })) {
                            self.open_submenu(depth, index);
                        } else if self.menu.as_ref().is_some_and(|m| m.levels.len() > depth + 1) {
                            self.truncate_menu(depth);
                        }
                        self.redraw_level(depth);
                    }
                } else if let Some((depth, None)) = hit {
                    let _ = depth;
                } else if let Some(menu) = self.menu.as_mut() {
                    let last = menu.levels.len() - 1;
                    if menu.levels[last].selected.is_some() && menu.levels[last].open.is_none() {
                        menu.levels[last].selected = None;
                        self.redraw_level(last);
                    }
                }
                Verdict::Consumed
            }
            PointerKind::Button {
                button,
                pressed: true,
            } => {
                match hit {
                    Some((depth, Some(index))) => {
                        self.press = Some(Press {
                            button: button_number(button),
                            modifiers: bind_modifiers(event.modifiers),
                            context: Context::Root,
                            window: None,
                            at: (event.x, event.y),
                            dragged: false,
                            consumed: true,
                        });
                        if matches!(menu_entry(self, depth, index), Some(Entry::Submenu { .. })) {
                            self.open_submenu(depth, index);
                        }
                    }
                    Some((_, None)) => {}
                    None => {
                        self.close_menu();
                        self.press = None;
                    }
                }
                Verdict::Consumed
            }
            PointerKind::Button {
                button,
                pressed: false,
            } => {
                let number = button_number(button);
                if let Some(menu) = self.menu.as_mut()
                    && menu.opening_button == Some(number)
                {
                    menu.opening_button = None;
                    if hit.is_none_or(|(_, i)| i.is_none()) {
                        return Verdict::Consumed;
                    }
                }
                if let Some((depth, Some(index))) = hit {
                    self.activate_entry(depth, index);
                }
                self.press = None;
                Verdict::Consumed
            }
            PointerKind::Axis { .. } => Verdict::Consumed,
        }
    }

    fn menu_key(&mut self, event: &KeyEvent) {
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        let depth = menu.levels.len() - 1;
        let level = &mut menu.levels[depth];
        match event.keysym {
            keys::ESCAPE => self.close_menu(),
            keys::DOWN => {
                level.selected = level.step_selection(level.selected, 1);
                self.redraw_level(depth);
            }
            keys::UP => {
                level.selected = level.step_selection(level.selected, -1);
                self.redraw_level(depth);
            }
            keys::LEFT => {
                if depth > 0 {
                    self.truncate_menu(depth - 1);
                    self.redraw_level(depth - 1);
                }
            }
            keys::RIGHT => {
                if let Some(index) = level.selected
                    && matches!(level.entries[index], Entry::Submenu { .. })
                {
                    self.open_submenu(depth, index);
                    if let Some(menu) = self.menu.as_mut()
                        && let Some(child) = menu.levels.get_mut(depth + 1)
                    {
                        child.selected = child.step_selection(None, 1);
                    }
                    self.redraw_level(depth + 1);
                }
            }
            keys::RETURN | keys::KP_ENTER | keys::SPACE => {
                if let Some(index) = level.selected {
                    self.activate_entry(depth, index);
                }
            }
            _ => {}
        }
    }

    /// Pick up the pipe menus that answered, filling the level that waits for each.
    fn poll_pipes(&mut self) {
        if self.pipes.is_empty() {
            return;
        }
        let mut finished = Vec::new();
        for (i, job) in self.pipes.iter().enumerate() {
            if let Some(result) = job.poll() {
                finished.push((i, job.menu_id.clone(), result));
            }
        }
        for (i, menu_id, result) in finished.into_iter().rev() {
            self.pipes.remove(i);
            match result {
                Ok(text) => match self.menus.parse_pipe(&text) {
                    Ok(items) => {
                        if let Some(menu) = self.menus.menus.get_mut(&menu_id) {
                            menu.items = items;
                        }
                    }
                    Err(e) => log::warn!(target: "wm", "pipe menu {menu_id}: {e}"),
                },
                Err(e) => log::warn!(target: "wm", "pipe menu {menu_id}: {e}"),
            }
            let depth = self
                .menu
                .as_ref()
                .and_then(|m| m.levels.iter().position(|l| l.id == menu_id && l.loading));
            if let Some(depth) = depth {
                let (window, output, at) = {
                    let menu = self.menu.as_ref().unwrap();
                    let level = &menu.levels[depth];
                    (menu.window, menu.output, (level.rect.x, level.rect.y))
                };
                let area = self.workarea(output);
                let scale = self.scale_of(output);
                let (entries, loading) = self.entries_for(&menu_id, window);
                let key = MENU_KEY + depth as u32;
                let mut level =
                    Level::new(&mut self.renderer, menu_id.clone(), entries, at, area, scale, key);
                level.loading = loading;
                let look = self.theme.look;
                if let Some(image) = level.render(&mut self.renderer, &look, scale) {
                    self.out.push(Command::Overlay {
                        key,
                        rect: level.rect,
                        image,
                        slice: Extents::default(),
                    });
                }
                if let Some(menu) = self.menu.as_mut() {
                    menu.levels.truncate(depth);
                    menu.levels.push(level);
                }
            }
        }
        if !self.pipes.is_empty() {
            self.out
                .push(Command::WakeAt(self.now + Duration::from_millis(50)));
        }
    }

    // ---- ticks -----------------------------------------------------------------------------------

    fn tick(&mut self, now: Instant) {
        self.now = now;
        if let Some((x, y)) = self.paced_resize.take() {
            self.grab_motion(x, y);
        }
        if let Some((x, y)) = self.agent_seat.paced_resize.take() {
            self.grab_motion_on_seat(PointerSeat::Agent, x, y);
        }
        self.arm_tile_dwell(now);
        let (frames, done) = self.effects.tick(now);
        for (id, transform) in frames {
            self.out.push(Command::Effect {
                id,
                transform: Some(transform),
            });
        }
        for (id, kind) in done {
            let shaded = self.win(id).is_some_and(|w| w.shaded);
            if !shaded {
                self.out.push(Command::Effect { id, transform: None });
            }
            if kind == EffectKind::Minimize {
                self.finish_minimize(id);
            }
            if kind == EffectKind::Slide && self.sliding_out.remove(&id) {
                self.configure(id);
            }
        }
        if let Some(ghost) = self.tile_ghost.as_ref()
            && !ghost.settled
        {
            let arrived = ghost.at(now).1;
            self.draw_tile_ghost();
            if let Some(ghost) = self.tile_ghost.as_mut() {
                ghost.settled = arrived;
            }
            if !arrived {
                self.out.push(Command::WakeAt(now + pixelflux::wm::EFFECT_FRAME));
            }
        }
        if self.effects.any() {
            self.out.push(Command::WakeAt(now + pixelflux::wm::EFFECT_FRAME));
        }
        self.poll_pipes();
        if now >= self.theme_poll {
            self.theme_poll = now + Duration::from_secs(1);
            self.session = self.launcher.session();
            if self.config.overrides_changed() {
                self.reconfigure();
            }
            if self.theme.poll(now) {
                self.look_generation += 1;
                if !self.follow_mouse() {
                    self.hovered_window = None;
                }
                crate::i18n::select(
                    selkies_draw::style::desktop_values()
                        .get("language")
                        .map(String::as_str),
                );
                self.publish_keybinds();
                self.renderer.set_icon_theme(self.theme.icon_theme.as_deref());
                let ids: Vec<WindowId> = self.windows.keys().copied().collect();
                for id in ids {
                    self.apply_decoration_choice(id);
                    if self.windows[&id].maximized {
                        self.fit_maximized(id);
                    } else if let Some(zone) = self.windows[&id].tile {
                        self.fit_tile(id, zone);
                    }
                    self.configure(id);
                    self.render_frame(id);
                }
                for depth in 0..self.menu.as_ref().map(|m| m.levels.len()).unwrap_or(0) {
                    self.redraw_level(depth);
                }
                self.out.push(Command::Redraw);
                self.set_desktop_count(self.configured_desktops());
                log::info!(target: "wm", "desktop theme changed; frames drawn again");
            }
        }
        self.out.push(Command::WakeAt(self.theme_poll));
    }
}

/// Whether a window's place is worth remembering for its application: a top-level normal window
/// with an app id, not a dialog over a parent and not one that places itself.
/// Whether a window is one the application alone fills the screen with: a top-level normal
/// window that can be resized.
/// How many windows the switch to the application alone tiles on an output.
const APPLICATION_TILES: usize = 4;

/// How far, in logical pixels, a cascade keeps from its work area's edges.
const STACK_PADDING: i32 = 100;
/// The most a cascade steps from one window's top-left corner to the next's, across and down.
const STACK_STEP: i32 = 60;

/// The frames of windows stacked as a cascade across a work area, the first at the back: every
/// window the same size, a little over half the area, each stepped down and across at 45
/// degrees from the one before by [`STACK_STEP`] or less, as little as it takes for the
/// stack to fit inside [`STACK_PADDING`] of the edges, and the stack centered in the area so
/// every title bar shows. A window alone sits at the padded top-left corner, the start of a
/// cascade, leaving the desktop around it in view.
fn cascade(area: Rect, count: usize) -> Vec<Rect> {
    let inner = Rect::new(
        area.x + STACK_PADDING,
        area.y + STACK_PADDING,
        (area.w - 2 * STACK_PADDING).max(1),
        (area.h - 2 * STACK_PADDING).max(1),
    );
    let (w, h) = ((area.w * 11 / 20).min(inner.w), (area.h * 11 / 20).min(inner.h));
    if count <= 1 {
        return (0..count).map(|_| Rect::new(inner.x, inner.y, w, h)).collect();
    }
    let gaps = count as i32 - 1;
    let travel = (inner.w - w).min(inner.h - h).max(0);
    let step = (travel / gaps).min(STACK_STEP);
    let extent = step * gaps;
    let x0 = area.x + (area.w - w - extent) / 2;
    let y0 = area.y + (area.h - h - extent) / 2;
    (0..count as i32)
        .map(|i| Rect::new(x0 + i * step, y0 + i * step, w, h))
        .collect()
}

/// The zones [`Engine::tile_application`] gives a number of windows, the one used last first.
fn application_zones(count: usize) -> &'static [Zone] {
    match count {
        0 => &[],
        1 => &[Zone::Maximize],
        2 => &[Zone::Left, Zone::Right],
        3 => &[Zone::Left, Zone::TopRight, Zone::BottomRight],
        _ => &[Zone::TopLeft, Zone::TopRight, Zone::BottomLeft, Zone::BottomRight],
    }
}

fn fills_application(info: &WindowInfo) -> bool {
    let fixed = matches!((info.hints.min, info.hints.max), (Some(min), Some(max)) if min == max);
    info.window_type == WindowType::Normal && info.parent.is_none() && !fixed
}

fn remembers_place(info: &WindowInfo) -> bool {
    info.window_type == WindowType::Normal
        && info.parent.is_none()
        && !info.app_id.trim().is_empty()
        && !places_itself(info.window_type)
}

/// The ghost of a dragged window gliding into a quick-tile zone, or back to the window.
struct TileGhost {
    window: WindowId,
    output: OutputId,
    /// The frame rectangle the glide started from.
    from: Rect,
    /// The zone, or the window's own frame rectangle on the way back.
    to: Rect,
    start: Instant,
    /// Whether the ghost is on its way back to the window, to be taken down on arrival.
    returning: bool,
    /// Whether the ghost has been drawn where it arrived, so no tick redraws it.
    settled: bool,
    /// Whether the glide's sliced pictures are up, so a tick only places them.
    sliced: bool,
    /// The width the title picture was drawn at while the glide carries it over the frame.
    title: Option<i32>,
}

/// How long the ghost takes to reach a zone.
const TILE_GHOST: Duration = Duration::from_millis(180);

/// How long a shell that could not be told about the bar's edge waits before it is tried
/// again.
const BAR_RETRY: Duration = Duration::from_secs(1);

/// What the desktop shell knows about the bar's edge, shared with the thread that tells it.
#[derive(Debug, Default)]
struct BarLink {
    /// Each output's corner and whether a window reaches its bar's edge, as the shell was last
    /// told; `None` before it was.
    told: Option<Vec<((i32, i32), bool)>>,
    /// Whether a word is on its way.
    sending: bool,
    /// When the shell last could not be reached.
    failed_at: Option<Instant>,
}

/// How long the pointer of a move drag rests in a zone before the zone is shown.
const TILE_DWELL: Duration = Duration::from_millis(100);

/// How far, in logical pixels, the pointer may wander from where it entered a zone and still
/// count as resting there.
const TILE_SETTLE: f64 = 24.0;

/// The zone a move drag's pointer has entered and not yet rested in long enough to show.
struct TileDwell {
    zone: (Zone, OutputId),
    /// Where the pointer was when the rest began.
    at: (f64, f64),
    since: Instant,
}

impl TileGhost {
    /// Where the ghost stands at `now`, and whether it has arrived.
    fn at(&self, now: Instant) -> (Rect, bool) {
        let t = now.saturating_duration_since(self.start).as_secs_f32() / TILE_GHOST.as_secs_f32();
        (
            effects::between(self.from, self.to, effects::ease_out(t)),
            t >= 1.0,
        )
    }
}

/// What a tile ghost shows of its window.
struct TileGhostLook<'a> {
    look: &'a crate::theme::Look,
    decorated: bool,
    /// The title the frame carries; empty for a glide, which presents it as its own picture.
    title: &'a str,
    icon_name: &'a str,
    buttons: frame::Buttons,
    scale: i32,
}

impl TileGhostLook<'_> {
    /// The ghost drawn at a frame size: the window's frame, when it has one, around the rim.
    fn picture(&self, renderer: &mut Renderer, size: Size) -> Option<pixelflux::wm::Image> {
        let frame = self.decorated.then(|| {
            let extents = frame::extents(&self.look.style, false, false);
            let client = Size {
                w: (size.w - extents.left - extents.right).max(1),
                h: (size.h - extents.top - extents.bottom).max(1),
            };
            let appearance = Appearance {
                title: self.title,
                icon: None,
                app_id: self.icon_name,
                active: true,
                maximized: false,
                shaded: false,
                hover: None,
                pressed: None,
                scale: self.scale,
                shadow: false,
                buttons: self.buttons,
                sliced: false,
            };
            renderer.render(self.look, client, &appearance)
        });
        tile_ghost_image(
            Rect::new(0, 0, size.w, size.h),
            self.scale,
            self.look,
            frame.as_ref(),
        )
    }
}

/// The picture of a tile ghost at `rect`: the dragged window's frame rendered at that size
/// around a client area filled with the translucent accent inside a rim, so the user sees the
/// window it is about to become. The rim is 4 px because the stream reaches the user at 4:2:0,
/// where a thinner colored line arrives smeared across chroma rows. An X server shows the frame
/// and the rim alone, since the manager shapes an overlay to its opaque pixels there.
fn tile_ghost_image(
    rect: Rect,
    scale: i32,
    look: &crate::theme::Look,
    frame: Option<&pixelflux::wm::Frame>,
) -> Option<pixelflux::wm::Image> {
    let scale = scale.max(1);
    let mut pixmap = Pixmap::new((rect.w * scale).max(1) as u32, (rect.h * scale).max(1) as u32)?;
    {
        let mut canvas = Canvas::new(pixmap.as_mut(), scale);
        let extents = frame.map(|f| f.extents).unwrap_or_default();
        let client = DrawRect::new(
            extents.left,
            extents.top,
            rect.w - extents.left - extents.right,
            rect.h - extents.top - extents.bottom,
        );
        let inner = DrawRect::new(client.x + 2, client.y + 2, client.w - 4, client.h - 4);
        let radius = if frame.is_some() {
            0.0
        } else {
            look.style.corners as f32
        };
        canvas.fill_rounded(inner, radius, with_alpha(look.palette.accent, 0x40));
        canvas.stroke_rounded(inner, radius, 4.0, with_alpha(look.palette.accent, 0xe0));
        if let Some(frame) = frame {
            for part in &frame.parts {
                if let Some(image) = frame::pixmap_of(&part.image) {
                    canvas.draw_image_stretch(
                        &image,
                        DrawRect::new(
                            extents.left + part.rect.x,
                            extents.top + part.rect.y,
                            part.rect.w,
                            part.rect.h,
                        ),
                    );
                }
            }
        }
    }
    Some(frame::image_of(pixmap, scale))
}

/// How far the tile ghost's rim and its rounded corners reach in from the client area's edge:
/// the rim's inset and its 4 px stroke, and a pixel to spare.
const TILE_RIM_REACH: i32 = 7;

/// The smallest tile ghost picture that holds every corner of its frame and rim, and the slice
/// that stretches it to any size: the title bar's ends (the icon, the buttons, and its rounded
/// corners), the borders, and the rim keep their size, while everything between them is
/// uniform across the middle, so the stretched picture is the ghost drawn at that size, its
/// title left for a picture of its own.
fn tile_ghost_slices(look: &crate::theme::Look, decorated: bool, buttons: frame::Buttons) -> (Size, Extents) {
    const MIDDLE: i32 = 4;
    let corner = look.style.corners.max(0) + TILE_RIM_REACH;
    let slice = if decorated {
        let e = frame::extents(&look.style, false, false);
        let probe = Size { w: 400, h: 100 };
        let layout = frame::layout(&look.style, probe, false, false, buttons);
        let (title_left, title_right) = (layout.title.x, layout.size.w - layout.title.right());
        Extents {
            top: e.top + TILE_RIM_REACH,
            left: (e.left + TILE_RIM_REACH).max(title_left).max(corner),
            right: (e.right + TILE_RIM_REACH).max(title_right).max(corner),
            bottom: e.bottom + TILE_RIM_REACH,
        }
    } else {
        Extents {
            top: corner,
            left: corner,
            right: corner,
            bottom: corner,
        }
    };
    let size = Size {
        w: slice.left + MIDDLE + slice.right,
        h: slice.top + MIDDLE + slice.bottom,
    };
    (size, slice)
}

/// The title's slot in the frame of a tile ghost standing at `rect`, in layout coordinates.
fn tile_title_slot(style: selkies_draw::style::WindowStyle, rect: Rect, buttons: frame::Buttons) -> Rect {
    let e = frame::extents(&style, false, false);
    let client = Size {
        w: (rect.w - e.left - e.right).max(1),
        h: (rect.h - e.top - e.bottom).max(1),
    };
    let slot = frame::layout(&style, client, false, false, buttons).title;
    Rect::new(rect.x + slot.x, rect.y + slot.y, slot.w, slot.h)
}

/// Where a title picture drawn `drawn` wide lies over a tile ghost standing at `rect`.
fn tile_title_rect(
    style: selkies_draw::style::WindowStyle,
    rect: Rect,
    buttons: frame::Buttons,
    drawn: i32,
) -> Rect {
    let slot = tile_title_slot(style, rect, buttons);
    Rect::new(
        slot.x + frame::title_offset(style, slot.w, drawn),
        slot.y,
        drawn,
        slot.h,
    )
}

/// Whether a menu file's item only commands the desktop shell: every action it takes runs the
/// shell's program with a command word, which reaches nothing while the application runs alone,
/// so the engine leaves such an item out of that session's menus.
fn commands_shell(item: &MenuItem) -> bool {
    match item {
        MenuItem::Item { actions, .. } => {
            !actions.is_empty()
                && actions.iter().all(|action| match action {
                    Action::Execute(command) => apps::commands_shell(command),
                    _ => false,
                })
        }
        _ => false,
    }
}

/// Drops the plain separators a menu left leading, trailing, or doubled, as one does once the
/// items between them are left out; a labeled heading stays where the file put it.
fn tidy_separators(entries: Vec<Entry>) -> Vec<Entry> {
    let mut tidy: Vec<Entry> = Vec::with_capacity(entries.len());
    for entry in entries {
        let plain = matches!(entry, Entry::Separator { label: None });
        if plain && tidy.last().is_none_or(|e| matches!(e, Entry::Separator { .. })) {
            continue;
        }
        tidy.push(entry);
    }
    while matches!(tidy.last(), Some(Entry::Separator { label: None })) {
        tidy.pop();
    }
    tidy
}

/// The icon name an app id resolves to in an icon theme.
fn icon_name(app_id: &str) -> String {
    app_id.to_string()
}

/// Whether a window of this type lays itself out (a dock, a desktop, a splash, a menu, a
/// notification, a tooltip, a drag icon) and so keeps the geometry it asks for, as opposed to
/// the kinds the policy places and keeps on screen.
fn places_itself(window_type: WindowType) -> bool {
    !matches!(
        window_type,
        WindowType::Normal | WindowType::Dialog | WindowType::Utility | WindowType::Toolbar
    )
}

fn menu_entry(engine: &Engine, depth: usize, index: usize) -> Option<&Entry> {
    engine.menu.as_ref()?.levels.get(depth)?.entries.get(index)
}

impl WindowPolicy for Engine {
    fn handle(&mut self, event: Event, out: &mut Vec<Command>) -> Verdict {
        self.now = Instant::now();
        let verdict = match event {
            Event::Outputs(outputs) => {
                self.outputs_changed(outputs);
                Verdict::Pass
            }
            Event::Added(info) => {
                self.added(info);
                Verdict::Pass
            }
            Event::Changed(info) => {
                self.changed(info);
                Verdict::Pass
            }
            Event::Mapped { id, size } => {
                self.mapped(id, size);
                Verdict::Pass
            }
            Event::Resized { id, size, answered } => {
                self.resized(id, size, answered);
                Verdict::Pass
            }
            Event::Unmapped { id } => {
                self.unmapped(id);
                Verdict::Pass
            }
            Event::Removed { id } => {
                self.removed(id);
                Verdict::Pass
            }
            Event::Request { id, request } => {
                self.request(id, request);
                Verdict::Pass
            }
            Event::TaskbarRect { id, rect } => {
                if let Some(win) = self.windows.get_mut(&id) {
                    win.taskbar = rect;
                }
                Verdict::Pass
            }
            Event::ShowDesktop(on) => {
                self.show_desktop(on);
                Verdict::Pass
            }
            Event::Pointer(event, under) => self.pointer(event, under),
            Event::Key(event) => self.key(event),
            Event::Tick(now) => {
                self.tick(now);
                Verdict::Pass
            }
            Event::X11Display(display) => {
                self.launcher.set_x11_display(display);
                Verdict::Pass
            }
            Event::ActivateDesktop(index) => {
                self.switch_desktop(index);
                Verdict::Pass
            }
            Event::DesktopMode(on) => {
                self.set_desktop(on, true);
                Verdict::Pass
            }
            Event::ShownApart(on) => {
                self.set_apart(on);
                Verdict::Pass
            }
        };
        self.tell_bar_edge();
        if !self.out.iter().any(|c| matches!(c, Command::WakeAt(_))) {
            self.out.push(Command::WakeAt(self.theme_poll));
        }
        out.append(&mut self.out);
        verdict
    }

    fn view(&self) -> DesktopView {
        let view_of = |id: &WindowId| {
            let win = self.windows.get(id)?;
            Some(WindowView {
                info: win.info.clone(),
                rect: win.rect,
                frame: self.extents_of(*id),
                origin: (win.rect.x, win.rect.y),
                shape: None,
                states: win.states(self.is_focused_on_its_seat(*id)),
                shaded: win.shaded,
                mapped: win.mapped,
                desktop: win.desktop,
                listed: win.listed(),
                on_agent_screen: win.on_agent_screen,
            })
        };
        let mut unshown: Vec<&WindowId> = self
            .windows
            .keys()
            .filter(|id| !self.stack.contains(id))
            .collect();
        unshown.sort_unstable();
        DesktopView {
            outputs: self.outputs.clone(),
            windows: unshown
                .into_iter()
                .chain(self.stack.iter())
                .filter_map(view_of)
                .collect(),
            focus: self.focus,
            desktop_count: self.desktop_count,
            current_desktop: self.current_desktop,
            menus: self.menu.as_ref().map(menu_views).unwrap_or_default(),
            popups: Vec::new(),
            drag: self.grab.as_ref().map(|grab| DragView {
                window: grab.window,
                edge: match grab.kind {
                    GrabKind::Move => ResizeEdge::None,
                    GrabKind::Resize(edge) => edge,
                },
            }),
        }
    }
}

/// The levels of an open menu as a consumer that describes the desktop reads them.
fn menu_views(menu: &MenuState) -> Vec<MenuView> {
    menu.levels
        .iter()
        .map(|level| MenuView {
            id: level.id.clone(),
            rect: level.rect,
            entries: level
                .entries
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let rect = level.row_rect(index);
                    match entry {
                        Entry::Item {
                            label,
                            enabled,
                            checked,
                            ..
                        } => MenuEntryView {
                            label: label.clone(),
                            kind: MenuEntryKind::Item,
                            rect,
                            enabled: *enabled,
                            checked: *checked,
                            open: false,
                        },
                        Entry::Submenu { label, .. } => MenuEntryView {
                            label: label.clone(),
                            kind: MenuEntryKind::Submenu,
                            rect,
                            enabled: true,
                            checked: false,
                            open: level.open == Some(index),
                        },
                        Entry::Separator { label } => MenuEntryView {
                            label: label.clone().unwrap_or_default(),
                            kind: MenuEntryKind::Separator,
                            rect,
                            enabled: false,
                            checked: false,
                            open: false,
                        },
                    }
                })
                .collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl Launcher for Recorder {
        fn spawn(&mut self, command: &str) {
            self.0.lock().unwrap().push(command.to_string());
        }
        fn env(&self) -> Vec<(String, String)> {
            Vec::new()
        }
    }

    /// An engine on the defaults, whatever the host it runs on carries: what `Engine::new` read
    /// from the system's `rc.xml` and the desktop shell's settings (openbox's stock `rc.xml`
    /// names four desktops) is put back to the defaults, the desktop count it set included.
    fn engine() -> (Engine, Arc<Mutex<Vec<String>>>) {
        let spawned = Arc::new(Mutex::new(Vec::new()));
        let mut engine = Engine::new(Backend::Wayland, Box::new(Recorder(spawned.clone())));
        engine.config = Config::default();
        engine.config.overrides_seen = crate::config::modified(&crate::config::overrides_path());
        engine.menus = Menus::default();
        engine.memory = WindowMemory::transient();
        engine.theme.desktops = None;
        engine.theme.follow_mouse = None;
        engine.desktop_count = engine.configured_desktops();
        let mut out = Vec::new();
        engine.handle(
            Event::Outputs(vec![OutputInfo {
                id: 0,
                rect: Rect::new(0, 0, 1280, 800),
                workarea: Rect::new(0, 0, 1280, 768),
                scale: 1.0,
                primary: true,
                agent: false,
            }]),
            &mut out,
        );
        (engine, spawned)
    }

    /// A launcher whose session can be switched, starting in the mode given.
    struct Switchable(Arc<Mutex<SessionMode>>);

    impl Launcher for Switchable {
        fn spawn(&mut self, _command: &str) {}
        fn env(&self) -> Vec<(String, String)> {
            Vec::new()
        }
        fn session(&self) -> SessionMode {
            *self.0.lock().unwrap()
        }
        fn set_desktop(&mut self, on: bool, _by_server: bool) {
            self.0.lock().unwrap().desktop = on;
        }
    }

    /// An engine like [`engine`] whose session starts as the desktop or the application alone
    /// and can be switched.
    fn session_engine(desktop: bool) -> (Engine, Arc<Mutex<SessionMode>>) {
        let mode = Arc::new(Mutex::new(SessionMode {
            desktop,
            switchable: true,
            server_switch: true,
            maximize: true,
            keep_maximized: false,
            application: None,
        }));
        let (mut engine, _) = engine();
        engine.launcher = Box::new(Switchable(mode.clone()));
        engine.session = engine.launcher.session();
        (engine, mode)
    }

    /// A policy without decorations frames no window.
    #[test]
    fn a_policy_without_decorations_frames_nothing() {
        let (mut engine, _) = engine();
        engine.config.policy.decorations = false;
        open(&mut engine, 1, 400, 300);
        assert!(!engine.win(1).unwrap().decorated);
    }

    /// The application alone fills the screen with its top-level windows as they open, and
    /// leaves a dialog its own size.
    #[test]
    fn the_application_alone_maximizes_its_windows_but_not_its_dialogs() {
        let (mut engine, _) = session_engine(false);
        open(&mut engine, 1, 400, 300);
        assert!(engine.win(1).unwrap().maximized);
        let mut out = Vec::new();
        engine.handle(
            Event::Added(WindowInfo {
                parent: Some(1),
                window_type: WindowType::Dialog,
                ..info(2)
            }),
            &mut out,
        );
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 200, h: 100 },
            },
            &mut out,
        );
        assert!(!engine.win(2).unwrap().maximized);
    }

    /// Shown apart by a client, the application's windows take a size of their own, as they open
    /// too, and fill the screen again after; a kiosk's stay as they are.
    #[test]
    fn windows_shown_apart_do_not_fill_the_screen() {
        let (mut engine, _) = session_engine(false);
        let mut out = Vec::new();
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        engine.handle(Event::ShownApart(true), &mut out);
        open(&mut engine, 3, 400, 300);
        for id in 1..=3 {
            assert!(!engine.win(id).unwrap().maximized);
        }
        assert_ne!(engine.win(1).unwrap().rect, engine.win(2).unwrap().rect);
        engine.handle(Event::ShownApart(false), &mut out);
        for id in 1..=3 {
            assert!(engine.win(id).unwrap().maximized);
        }

        let (mut kiosk, _) = session_engine(false);
        kiosk.session.keep_maximized = true;
        open(&mut kiosk, 1, 400, 300);
        kiosk.handle(Event::ShownApart(true), &mut out);
        assert!(kiosk.win(1).unwrap().maximized);
    }

    /// The configures sent a window, oldest first.
    fn configures(out: &[Command], id: WindowId) -> Vec<(Rect, States)> {
        out.iter()
            .filter_map(|c| match c {
                Command::Configure { id: i, rect, states } if *i == id => Some((*rect, *states)),
                _ => None,
            })
            .collect()
    }

    /// The client area a maximized window fills on the test output's work area, framed or not.
    fn maximized_client(engine: &Engine, decorated: bool) -> Rect {
        let extents = if decorated {
            frame::extents(&engine.theme.look.style, true, false)
        } else {
            Extents::default()
        };
        grab::client_of(Rect::new(0, 0, 1280, 768), extents)
    }

    /// A window that opens maximized or fullscreen, before it has a size of its own, is first
    /// configured to its work area or its output, never to an empty size in that state.
    #[test]
    fn a_window_opening_maximized_or_fullscreen_is_configured_with_a_size() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        engine.handle(
            Event::Added(WindowInfo {
                wants_maximized: true,
                ..info(1)
            }),
            &mut out,
        );
        engine.handle(
            Event::Added(WindowInfo {
                wants_fullscreen: true,
                ..info(2)
            }),
            &mut out,
        );
        assert!(engine.win(1).unwrap().decorated);
        let (rect, states) = configures(&out, 1)[0];
        assert!(states.maximized);
        assert_eq!(rect, maximized_client(&engine, true));
        let (rect, states) = configures(&out, 2)[0];
        assert!(states.fullscreen);
        assert_eq!(rect, Rect::new(0, 0, 1280, 800));
    }

    /// A maximized window that changes its decoration before it maps is configured again to
    /// fill its work area with the frame it now has.
    #[test]
    fn a_maximized_window_changing_its_decoration_is_fitted_again() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        engine.handle(
            Event::Added(WindowInfo {
                wants_maximized: true,
                ..info(1)
            }),
            &mut out,
        );
        out.clear();
        engine.handle(
            Event::Changed(WindowInfo {
                wants_maximized: true,
                decoration: pixelflux::wm::Decoration::Client,
                ..info(1)
            }),
            &mut out,
        );
        assert!(!engine.win(1).unwrap().decorated);
        let (rect, states) = *configures(&out, 1).last().expect("configured again");
        assert!(states.maximized);
        assert_eq!(rect, maximized_client(&engine, false));
    }

    /// A client's maximize before its first commit is taken and configured with the work area;
    /// its unmaximize before it maps leaves it to choose its own size and be placed on map.
    #[test]
    fn a_maximize_asked_before_mapping_is_taken() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        engine.handle(Event::Added(info(1)), &mut out);
        out.clear();
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Maximize,
            },
            &mut out,
        );
        assert!(engine.win(1).unwrap().maximized);
        let (rect, states) = *configures(&out, 1).last().expect("configured maximized");
        assert!(states.maximized);
        assert_eq!(rect, maximized_client(&engine, true));
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Unmaximize,
            },
            &mut out,
        );
        let (rect, states) = *configures(&out, 1).last().unwrap();
        assert!(!states.maximized);
        assert_eq!((rect.w, rect.h), (0, 0));
        engine.handle(
            Event::Mapped {
                id: 1,
                size: Size { w: 400, h: 300 },
            },
            &mut out,
        );
        let win = engine.win(1).unwrap();
        assert!(win.placed && !win.maximized);
        assert_eq!((win.rect.w, win.rect.h), (400, 300));
    }

    /// A window that goes fullscreen before it maps and leaves it is not left without a size:
    /// before mapping it chooses its own, after mapping it takes the first restore frame.
    #[test]
    fn a_window_leaving_a_fullscreen_it_opened_in_keeps_a_size() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        engine.handle(Event::Added(info(1)), &mut out);
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Fullscreen(None),
            },
            &mut out,
        );
        assert_eq!(engine.win(1).unwrap().saved, None);
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Unfullscreen,
            },
            &mut out,
        );
        assert!(!engine.win(1).unwrap().placed);
        engine.handle(
            Event::Added(WindowInfo {
                wants_fullscreen: true,
                ..info(2)
            }),
            &mut out,
        );
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 1280, h: 800 },
            },
            &mut out,
        );
        engine.handle(
            Event::Request {
                id: 2,
                request: Request::Unfullscreen,
            },
            &mut out,
        );
        let win = engine.win(2).unwrap();
        assert!(!win.fullscreen);
        let frame = engine.frame_rect(2);
        assert_eq!((frame.w, frame.h), (1280 * 2 / 3, 768 * 2 / 3));
    }

    /// A window that opens maximized at a geometry of its own, as an X11 client maps one,
    /// returns to that geometry when it is unmaximized.
    #[test]
    fn a_window_opening_maximized_at_its_own_geometry_restores_to_it() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        engine.handle(
            Event::Added(WindowInfo {
                wants_maximized: true,
                requested: Some(Rect::new(100, 100, 600, 400)),
                ..info(1)
            }),
            &mut out,
        );
        engine.handle(
            Event::Mapped {
                id: 1,
                size: Size { w: 600, h: 400 },
            },
            &mut out,
        );
        assert_eq!(engine.win(1).unwrap().rect, maximized_client(&engine, true));
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Unmaximize,
            },
            &mut out,
        );
        let rect = engine.win(1).unwrap().rect;
        assert_eq!((rect.w, rect.h), (600, 400));
    }

    /// Switching to the application alone tells the launcher and maximizes the windows already
    /// open; switching back lays them out as a cascade, a window alone at its padded corner.
    #[test]
    fn switching_to_the_application_alone_maximizes_open_windows() {
        let (mut engine, mode) = session_engine(true);
        open(&mut engine, 1, 400, 300);
        assert!(!engine.win(1).unwrap().maximized);
        engine.run_action(&Action::SetDesktop(None), None, (0.0, 0.0));
        assert!(!mode.lock().unwrap().desktop);
        assert!(engine.win(1).unwrap().maximized);
        engine.run_action(&Action::SetDesktop(None), None, (0.0, 0.0));
        assert!(mode.lock().unwrap().desktop);
        assert!(!engine.win(1).unwrap().maximized);
        let frame = engine.frame_rect(1);
        assert_eq!((frame.x, frame.y), (STACK_PADDING, STACK_PADDING));
    }

    /// The server switches a session whose menus do not offer the switch, laying its windows
    /// out as a switch from the menus does, and never one whose mode is locked.
    #[test]
    fn the_server_switches_the_session_where_only_a_lock_forbids_it() {
        let (mut engine, mode) = session_engine(true);
        mode.lock().unwrap().switchable = false;
        engine.session = engine.launcher.session();
        open(&mut engine, 1, 400, 300);
        engine.run_action(&Action::SetDesktop(Some(false)), None, (0.0, 0.0));
        assert!(mode.lock().unwrap().desktop, "the menus cannot switch it");
        engine.handle(Event::DesktopMode(false), &mut Vec::new());
        assert!(!mode.lock().unwrap().desktop);
        assert!(engine.win(1).unwrap().maximized);
        mode.lock().unwrap().server_switch = false;
        engine.session = engine.launcher.session();
        engine.handle(Event::DesktopMode(true), &mut Vec::new());
        assert!(!mode.lock().unwrap().desktop, "a locked mode stays");
    }

    /// The application alone whose autostart ended opens no menu of its own: its root menu
    /// offers to run it again, above the switch to the desktop.
    #[test]
    fn an_ended_application_offers_relaunch_in_the_root_menu() {
        let (mut engine, mode) = session_engine(false);
        mode.lock().unwrap().application = Some(false);
        let later = engine.now + Duration::from_secs(2);
        engine.handle(Event::Tick(later), &mut Vec::new());
        assert!(engine.menu.is_none(), "nothing opens by itself");
        let (entries, _) = engine.entries_for("root-menu", None);
        let actions: Vec<&Action> = entries
            .iter()
            .filter_map(|e| match e {
                Entry::Item { actions, .. } => actions.first(),
                _ => None,
            })
            .collect();
        assert_eq!(actions, [&Action::Relaunch, &Action::SetDesktop(None)]);
    }

    /// Switching to the application alone tiles the four windows used last, the latest at the
    /// top left, and stacks the rest above them on a slanted line of equal windows.
    #[test]
    fn switching_to_the_application_alone_tiles_four_windows_and_stacks_the_rest() {
        let (mut engine, _) = session_engine(true);
        for id in 0..=5 {
            open(&mut engine, id, 400, 300);
        }
        engine.run_action(&Action::SetDesktop(Some(false)), None, (0.0, 0.0));
        let zones: Vec<Option<Zone>> = (2..=5).map(|id| engine.win(id).unwrap().tile).collect();
        assert_eq!(
            zones,
            [
                Some(Zone::BottomRight),
                Some(Zone::BottomLeft),
                Some(Zone::TopRight),
                Some(Zone::TopLeft)
            ]
        );
        let (older, newer) = (engine.win(0).unwrap().rect, engine.win(1).unwrap().rect);
        assert!(engine.win(1).unwrap().tile.is_none() && !engine.win(1).unwrap().maximized);
        assert_eq!(
            (older.w, older.h),
            (newer.w, newer.h),
            "the stacked windows are one size"
        );
        assert_eq!(
            (newer.x - older.x, newer.y - older.y),
            (STACK_STEP, STACK_STEP),
            "they step down at 45 degrees"
        );
        assert_eq!(engine.stack.last(), Some(&1), "the one used last is on top");
        let stacked = engine.stack.iter().position(|w| *w == 0).unwrap();
        let tiled = engine.stack.iter().position(|w| *w == 5).unwrap();
        assert!(stacked > tiled, "the rest stack above the tiles");
    }

    /// An engine whose session is the application alone, keeping its windows maximized.
    fn kiosk_engine() -> Engine {
        let (mut engine, mode) = session_engine(false);
        mode.lock().unwrap().keep_maximized = true;
        engine.session = engine.launcher.session();
        engine
    }

    /// A kiosk's window opens maximized on every desktop and nothing the client or the user
    /// asks takes it out of that: not unmaximizing, minimizing, tiling, moving, sending it to a
    /// desktop, or showing the desktop; its frame has no minimize or maximize button.
    #[test]
    fn a_kiosk_keeps_its_window_maximized_whatever_is_asked() {
        let mut engine = kiosk_engine();
        open(&mut engine, 1, 400, 300);
        let maximized = engine.win(1).unwrap().rect;
        assert!(engine.win(1).unwrap().maximized);
        assert_eq!(engine.win(1).unwrap().desktop, None);
        let mut out = Vec::new();
        for request in [Request::Unmaximize, Request::Minimize, Request::Move] {
            engine.handle(Event::Request { id: 1, request }, &mut out);
        }
        for action in [
            Action::ToggleMaximize(Direction::Both),
            Action::Iconify,
            Action::SnapToEdge(ResizeEdge::Left),
            Action::MoveToEdge(ResizeEdge::Right),
            Action::ToggleOmnipresent,
            Action::ShowDesktop,
            Action::Move,
        ] {
            engine.run_action(&action, Some(1), (10.0, 10.0));
        }
        let win = engine.win(1).unwrap();
        assert!(win.maximized && !win.minimized && win.tile.is_none());
        assert!(engine.grab.is_none(), "no move starts");
        assert_eq!(win.desktop, None);
        assert_eq!(win.rect, maximized);
        let buttons = engine.buttons_of(1);
        assert!(!buttons.minimize && !buttons.maximize && buttons.close);
    }

    /// Switching a kiosk from the desktop to the application alone maximizes every window
    /// rather than tiling them.
    #[test]
    fn a_kiosk_switch_maximizes_every_window_instead_of_tiling() {
        let (mut engine, mode) = session_engine(true);
        mode.lock().unwrap().keep_maximized = true;
        engine.session = engine.launcher.session();
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        engine.run_action(&Action::SetDesktop(Some(false)), None, (0.0, 0.0));
        for id in [1, 2] {
            let win = engine.win(id).unwrap();
            assert!(win.maximized && win.tile.is_none() && win.desktop.is_none());
        }
    }

    /// The shell's own windows are closed by the switch to the application alone, not tiled,
    /// so the application's windows share the screen among themselves.
    #[test]
    fn switching_to_the_application_alone_closes_the_shells_windows() {
        let (mut engine, _) = session_engine(true);
        open(&mut engine, 1, 400, 300);
        let mut out = Vec::new();
        engine.handle(
            Event::Added(WindowInfo {
                app_id: "selkies-desktop-files".to_string(),
                ..info(2)
            }),
            &mut out,
        );
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 400, h: 300 },
            },
            &mut out,
        );
        engine.out.clear();
        engine.run_action(&Action::SetDesktop(Some(false)), None, (0.0, 0.0));
        assert!(engine.out.iter().any(|c| matches!(c, Command::Close(2))));
        let app = engine.win(1).unwrap();
        assert!(
            app.maximized && app.tile.is_none(),
            "the application alone fills the screen"
        );
        assert!(engine.win(2).unwrap().tile.is_none());
    }

    /// A cascade keeps its windows one size, steps at 45 degrees no more than its step and less
    /// as it grows so it stays inside the padding, is centered, and puts a window alone at the
    /// padded top-left corner.
    #[test]
    fn a_cascade_steps_evenly_shrinks_its_steps_and_stays_centered() {
        let area = Rect::new(0, 0, 1920, 1040);
        assert_eq!(
            cascade(area, 1),
            [Rect::new(STACK_PADDING, STACK_PADDING, 1056, 572)]
        );
        for count in [2, 3, 8, 30] {
            let frames = cascade(area, count);
            let step = frames[1].x - frames[0].x;
            assert!(step > 0 && step <= STACK_STEP, "{count}: step {step}");
            assert!(
                frames
                    .windows(2)
                    .all(|p| p[1].x - p[0].x == step && p[1].y - p[0].y == step)
            );
            assert!(frames.iter().all(|f| (f.w, f.h) == (frames[0].w, frames[0].h)));
            let (first, last) = (frames[0], frames[count - 1]);
            assert!(first.x >= STACK_PADDING && first.y >= STACK_PADDING, "{count}");
            assert!(last.right() <= area.w - STACK_PADDING && last.bottom() <= area.h - STACK_PADDING);
            let (left, right) = (first.x, area.w - last.right());
            assert!(
                (left - right).abs() <= 1,
                "{count}: centered across, {left} and {right}"
            );
        }
        assert!(cascade(area, 30)[1].x - cascade(area, 30)[0].x < STACK_STEP);
    }

    /// Switching back to the desktop lays the application's tiles out as a cascade, the one
    /// used last on top.
    #[test]
    fn switching_back_to_the_desktop_cascades_the_windows() {
        let (mut engine, _) = session_engine(false);
        for id in 1..=3 {
            open(&mut engine, id, 400, 300);
        }
        engine.run_action(&Action::SetDesktop(Some(true)), None, (0.0, 0.0));
        let rects: Vec<Rect> = (1..=3).map(|id| engine.win(id).unwrap().rect).collect();
        for id in 1..=3 {
            let win = engine.win(id).unwrap();
            assert!(!win.maximized && win.tile.is_none());
        }
        assert!(
            rects
                .windows(2)
                .all(|p| p[1].x > p[0].x && p[1].y > p[0].y && p[1].w == p[0].w)
        );
        assert_eq!(engine.stack.last(), Some(&3));
        assert_eq!(engine.focus, Some(3));
    }

    /// Picking a minimized window from the window list brings it back and focuses it, on the
    /// desktop and for the application alone alike.
    #[test]
    fn the_window_list_brings_a_minimized_window_back() {
        for desktop in [true, false] {
            let (mut engine, _) = session_engine(desktop);
            open(&mut engine, 1, 400, 300);
            open(&mut engine, 2, 400, 300);
            engine.run_action(&Action::Iconify, Some(1), (0.0, 0.0));
            engine.handle(Event::Tick(engine.now + Duration::from_secs(1)), &mut Vec::new());
            assert!(engine.win(1).unwrap().minimized);
            let entries = engine.client_list();
            let pick = entries
                .iter()
                .find_map(|e| match e {
                    Entry::Item {
                        actions,
                        window: Some(1),
                        ..
                    } => Some(actions.clone()),
                    _ => None,
                })
                .expect("the minimized window is listed");
            for action in &pick {
                engine.run_action(action, Some(1), (0.0, 0.0));
            }
            assert!(!engine.win(1).unwrap().minimized, "desktop {desktop}");
            assert_eq!(engine.focus, Some(1));
        }
    }

    /// A display added left of the primary and taken away again leaves the primary's windows
    /// where they stood on it, and brings the left display's windows onto the primary at the
    /// place they had on theirs.
    #[test]
    fn windows_keep_their_place_on_their_output_as_displays_come_and_go() {
        let (mut engine, _) = engine();
        let output = |id: OutputId, x: i32, primary: bool| OutputInfo {
            id,
            rect: Rect::new(x, 0, 1280, 800),
            workarea: Rect::new(x, 0, 1280, 768),
            scale: 1.0,
            primary,
            agent: false,
        };
        open(&mut engine, 1, 400, 300);
        engine.set_rect(1, Rect::new(600, 200, 400, 300));
        let mut out = Vec::new();
        engine.handle(
            Event::Outputs(vec![output(1, 0, false), output(0, 1280, true)]),
            &mut out,
        );
        assert_eq!(engine.win(1).unwrap().rect.x, 1880, "it moves with the primary");
        open(&mut engine, 2, 400, 300);
        if let Some(win) = engine.windows.get_mut(&2) {
            win.output = 1;
        }
        engine.set_rect(2, Rect::new(100, 150, 400, 300));
        engine.handle(Event::Outputs(vec![output(0, 0, true)]), &mut out);
        let (kept, brought) = (engine.win(1).unwrap().rect, engine.win(2).unwrap().rect);
        assert_eq!(
            (kept.x, kept.y),
            (600, 200),
            "the primary's window stays where it was"
        );
        assert_eq!(
            (brought.x, brought.y),
            (100, 150),
            "the left display's window lands alike"
        );
        assert_eq!(engine.win(2).unwrap().output, 0);
    }

    /// A drag out of a tile takes the window under the pointer at once, with no glide toward
    /// the place it had before it was tiled.
    #[test]
    fn a_window_dragged_out_of_a_tile_does_not_glide_away() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 400, 300);
        engine.set_rect(1, Rect::new(20, 100, 400, 300));
        engine.set_tile(1, Some(Zone::Right));
        engine.handle(Event::Tick(engine.now + Duration::from_secs(1)), &mut Vec::new());
        let tile = engine.win(1).unwrap().rect;
        engine.pointer = (f64::from(tile.x + tile.w / 2), f64::from(tile.y - 10));
        engine.begin_grab(1, GrabKind::Move, Some(BTN_LEFT));
        assert!(!engine.effects.running(1), "no glide toward the saved place");
        let rect = engine.win(1).unwrap().rect;
        assert!(f64::from(rect.x) <= engine.pointer.0 && engine.pointer.0 <= f64::from(rect.right()));
    }

    /// Two windows go side by side.
    #[test]
    fn two_windows_of_the_application_alone_go_side_by_side() {
        let (mut engine, _) = session_engine(true);
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        engine.run_action(&Action::SetDesktop(Some(false)), None, (0.0, 0.0));
        assert_eq!(engine.win(2).unwrap().tile, Some(Zone::Left));
        assert_eq!(engine.win(1).unwrap().tile, Some(Zone::Right));
    }

    /// The application alone has no shell to take the desktop's commands, so its root menu opens
    /// on the applications and keeps no separator the dropped items leave; the desktop's keeps
    /// every item.
    #[test]
    fn the_application_alone_leaves_the_shells_commands_out_of_the_root_menu() {
        let menu = r#"<openbox_menu>
  <menu id="root-menu">
    <item label="New Folder"><action name="Execute"><command>selkies-desktop --new-folder</command></action></item>
    <item label="Desktop Settings"><action name="Execute"><command>/usr/local/bin/selkies-desktop --settings</command></action></item>
    <separator />
    <menu id="selkies-applications" />
    <menu id="client-list-combined-menu" />
    <separator />
    <item label="Show Desktop"><action name="Execute"><command>selkies-desktop --show-desktop</command></action></item>
  </menu>
</openbox_menu>"#;
        let labels = |entries: &[Entry]| -> Vec<String> {
            entries
                .iter()
                .map(|e| match e {
                    Entry::Item { label, .. } | Entry::Submenu { label, .. } => label.clone(),
                    Entry::Separator { .. } => "-".to_string(),
                })
                .collect()
        };
        let (mut engine, mode) = session_engine(false);
        mode.lock().unwrap().switchable = false;
        engine.menus.apply(menu).unwrap();
        let (entries, _) = engine.entries_for("root-menu", None);
        assert_eq!(labels(&entries), ["Applications", "Windows"]);
        mode.lock().unwrap().desktop = true;
        let (entries, _) = engine.entries_for("root-menu", None);
        assert_eq!(
            labels(&entries),
            [
                "New Folder",
                "Desktop Settings",
                "-",
                "Applications",
                "Windows",
                "-",
                "Show Desktop"
            ]
        );
    }

    /// An image's menu entries head the root menu in both session modes, the application alone
    /// keeping the applications and the window list beneath them and the desktop its commands.
    #[test]
    fn an_images_menu_entries_head_the_root_menu_in_both_modes() {
        let own = r#"<openbox_menu>
  <menu id="root-menu">
    <item label="New Folder"><action name="Execute"><command>selkies-desktop --new-folder</command></action></item>
    <separator />
    <menu id="selkies-applications" />
    <menu id="client-list-combined-menu" />
  </menu>
</openbox_menu>"#;
        let image = r#"<openbox_menu>
  <menu id="root-menu" label="MENU">
    <item label="WebCord"><action name="Execute"><command>/usr/bin/webcord</command></action></item>
  </menu>
</openbox_menu>"#;
        let labels = |entries: &[Entry]| -> Vec<String> {
            entries
                .iter()
                .map(|e| match e {
                    Entry::Item { label, .. } | Entry::Submenu { label, .. } => label.clone(),
                    Entry::Separator { .. } => "-".to_string(),
                })
                .collect()
        };
        let (mut engine, mode) = session_engine(false);
        mode.lock().unwrap().switchable = false;
        engine.menus = Menus::default();
        engine.menus.apply(own).unwrap();
        engine.menus.add(image).unwrap();
        let (entries, _) = engine.entries_for("root-menu", None);
        assert_eq!(labels(&entries), ["WebCord", "-", "Applications", "Windows"]);
        mode.lock().unwrap().desktop = true;
        let (entries, _) = engine.entries_for("root-menu", None);
        assert_eq!(
            labels(&entries),
            ["WebCord", "-", "New Folder", "-", "Applications", "Windows"]
        );
    }

    /// A right click on the desktop opens the root menu, and one on an icon the shell publishes
    /// is left to the shell; the icons stand from the primary output's corner.
    #[test]
    fn a_right_click_on_a_shell_icon_leaves_the_root_menu_closed() {
        let (mut engine, _) = engine();
        let scratch = tempfile::Builder::new()
            .prefix("selkies-wm-icons-")
            .tempdir()
            .unwrap();
        let path = scratch.path().join("icons");
        std::fs::write(&path, "10 10 96 104\n").unwrap();
        engine.shell_icons_path = Some(path);
        let origin = engine
            .primary_output()
            .map(|o| (f64::from(o.rect.x), f64::from(o.rect.y)))
            .unwrap();
        let desktop = Under {
            desktop: true,
            ..Under::default()
        };
        let right = |x: f64, y: f64, pressed: bool| PointerEvent {
            x: origin.0 + x,
            y: origin.1 + y,
            modifiers: Modifiers::default(),
            kind: PointerKind::Button {
                button: BTN_RIGHT,
                pressed,
            },
            time: 0,
        };
        assert_eq!(engine.pointer(right(40.0, 40.0, true), desktop), Verdict::Pass);
        engine.pointer(right(40.0, 40.0, false), desktop);
        assert!(engine.menu.is_none(), "the icon's click is the shell's");
        engine.pointer(right(400.0, 400.0, true), desktop);
        assert!(engine.menu.is_some(), "the desktop around it opens the root menu");
    }

    /// Switching to the application alone shows a minimized window again, since no taskbar is
    /// left to bring it back from.
    #[test]
    fn switching_to_the_application_alone_shows_a_minimized_window() {
        let (mut engine, _) = session_engine(true);
        open(&mut engine, 1, 400, 300);
        engine.run_action(&Action::Iconify, Some(1), (0.0, 0.0));
        engine.handle(Event::Tick(engine.now + Duration::from_secs(1)), &mut Vec::new());
        assert!(engine.win(1).unwrap().minimized);
        engine.run_action(&Action::SetDesktop(Some(false)), None, (0.0, 0.0));
        let win = engine.win(1).unwrap();
        assert!(!win.minimized && win.maximized);
        assert_eq!(engine.focus, Some(1));
    }

    /// A window the application alone opened maximized restores to two thirds of the work area
    /// centered rather than to the whole of it.
    #[test]
    fn a_window_opened_maximized_restores_to_a_size_of_its_own() {
        let (mut engine, _) = session_engine(false);
        open(&mut engine, 1, 400, 300);
        engine.run_action(&Action::Unmaximize(Direction::Both), Some(1), (0.0, 0.0));
        let frame = engine.frame_rect(1);
        assert_eq!((frame.w, frame.h), (1280 * 2 / 3, 768 * 2 / 3));
        assert_eq!(frame.x, (1280 - frame.w) / 2);
    }

    /// The root menu ends with the switch, checked while the session is the desktop, only where
    /// the session is switchable.
    #[test]
    fn the_root_menu_offers_the_switch_only_where_the_session_is_switchable() {
        let (mut fixed, _) = engine();
        let (entries, _) = fixed.entries_for("root-menu", None);
        assert!(!entries.iter().any(
            |e| matches!(e, Entry::Item { actions, .. } if actions.contains(&Action::SetDesktop(None)))
        ));
        let (mut switchable, _) = session_engine(true);
        let (entries, _) = switchable.entries_for("root-menu", None);
        assert!(matches!(
            entries.last(),
            Some(Entry::Item { actions, checked: true, .. }) if actions == &vec![Action::SetDesktop(None)]
        ));
    }

    fn info(id: WindowId) -> WindowInfo {
        WindowInfo {
            id,
            kind: Some(pixelflux::wm::WindowKind::Xdg),
            title: format!("Window {id}"),
            app_id: "foot".to_string(),
            accepts_focus: true,
            ..WindowInfo::default()
        }
    }

    fn open(engine: &mut Engine, id: WindowId, w: i32, h: i32) -> Vec<Command> {
        let mut out = Vec::new();
        engine.handle(Event::Added(info(id)), &mut out);
        engine.handle(
            Event::Mapped {
                id,
                size: Size { w, h },
            },
            &mut out,
        );
        out
    }

    #[test]
    fn x11_focus_offer_preserves_the_active_window_until_the_client_takes_focus() {
        let (mut engine, _) = engine();
        engine.backend = Backend::X11;
        open(&mut engine, 1, 600, 400);
        let mut out = Vec::new();
        engine.handle(Event::Added(info(2)), &mut out);
        engine.set_x11_focus_via_protocol(2, true);
        out.clear();
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 300, h: 200 },
            },
            &mut out,
        );
        assert!(out.iter().any(|c| matches!(c, Command::Focus(Some(2)))));
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.mru, [1]);

        out.clear();
        assert!(engine.confirm_x11_focus(2, &mut out));
        assert_eq!(engine.focus, Some(2));
        assert_eq!(engine.mru, [2, 1]);
        assert!(out.iter().any(|c| matches!(
            c,
            Command::Configure { id: 2, states, .. } if states.activated
        )));
        assert!(!out.iter().any(|c| matches!(c, Command::Focus(_))));
    }

    /// A new window is placed in the workarea below its frame, framed, focused, and stacked on
    /// top; a second one lands beside it.
    #[test]
    fn a_new_window_is_placed_framed_and_focused() {
        let (mut engine, _) = engine();
        let out = open(&mut engine, 1, 600, 400);
        let configure = out.iter().rev().find_map(|c| match c {
            Command::Configure { id: 1, rect, states } => Some((*rect, *states)),
            _ => None,
        });
        let (rect, states) = configure.unwrap();
        assert!(rect.y >= frame::TITLE_HEIGHT && rect.x >= frame::BORDER);
        assert!(states.activated);
        assert!(out.iter().any(
            |c| matches!(c, Command::Frame { id: 1, frame: Some(f) } if f.extents.top == frame::TITLE_HEIGHT)
        ));
        assert!(out.iter().any(|c| matches!(c, Command::Focus(Some(1)))));
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::Stack(s) if s == &vec![1]))
        );
        let out = open(&mut engine, 2, 300, 200);
        let second = out
            .iter()
            .rev()
            .find_map(|c| match c {
                Command::Configure { id: 2, rect, .. } => Some(*rect),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            second
                .grown(engine.extents_of(2))
                .intersection(&rect.grown(engine.extents_of(1)))
                .area(),
            0
        );
        assert_eq!(engine.focus, Some(2));
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::Stack(s) if s == &vec![1, 2]))
        );
    }

    /// A click on the title bar focuses and raises the window and is not passed on; a drag on it
    /// moves the window; a click on the close button asks it to close.
    #[test]
    fn the_title_bar_takes_clicks_and_drags() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 600, 400);
        open(&mut engine, 2, 300, 200);
        let rect1 = engine.windows[&1].rect;
        let mut out = Vec::new();
        let title = (f64::from(rect1.x) + 200.0, f64::from(rect1.y) - 10.0);
        let press = |x: f64, y: f64, pressed: bool| {
            Event::Pointer(
                PointerEvent {
                    x,
                    y,
                    kind: PointerKind::Button {
                        button: BTN_LEFT,
                        pressed,
                    },
                    modifiers: Modifiers::default(),
                    time: 1000,
                },
                Under::default(),
            )
        };
        let motion = |x: f64, y: f64| {
            Event::Pointer(
                PointerEvent {
                    x,
                    y,
                    kind: PointerKind::Motion,
                    modifiers: Modifiers::default(),
                    time: 1001,
                },
                Under::default(),
            )
        };
        assert_eq!(
            engine.handle(motion(title.0, title.1), &mut out),
            Verdict::Consumed
        );
        assert_eq!(
            engine.handle(press(title.0, title.1, true), &mut out),
            Verdict::Consumed
        );
        assert_eq!(engine.focus, Some(1));
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::Stack(s) if s == &vec![2, 1]))
        );
        assert_eq!(
            engine.handle(motion(title.0 + 50.0, title.1 + 30.0), &mut out),
            Verdict::Consumed
        );
        assert_eq!(
            engine.handle(press(title.0 + 50.0, title.1 + 30.0, false), &mut out),
            Verdict::Consumed
        );
        let moved = engine.windows[&1].rect;
        assert_eq!((moved.x, moved.y), (rect1.x + 50, rect1.y + 30));
        let layout = frame::layout(
            &engine.theme.look.style,
            Size { w: 600, h: 400 },
            false,
            false,
            frame::Buttons::ALL,
        );
        let (_, close) = layout.buttons.last().copied().unwrap();
        let frame = engine.frame_rect(1);
        let at = (f64::from(frame.x + close.x + 5), f64::from(frame.y + close.y + 5));
        out.clear();
        engine.handle(press(at.0, at.1, true), &mut out);
        engine.handle(press(at.0, at.1, false), &mut out);
        assert!(out.iter().any(|c| matches!(c, Command::Close(1))));
    }

    /// Super and an arrow quick-tile the focused window to a half, then a quarter, and back; a
    /// title bar drag passing the screen's edge shows nothing, and one resting there shows the
    /// zone and tiles the window there on release.
    #[test]
    fn quick_tiles_by_key_and_by_drag() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 600, 400);
        let before = engine.windows[&1].rect;
        let e = frame::extents(&engine.theme.look.style, false, false);
        let snap = |engine: &mut Engine, edge: ResizeEdge| {
            engine.run_action(&Action::SnapToEdge(edge), Some(1), (0.0, 0.0));
        };
        snap(&mut engine, ResizeEdge::Left);
        assert_eq!(engine.windows[&1].tile, Some(Zone::Left));
        assert_eq!(
            engine.windows[&1].rect,
            grab::client_of(Rect::new(0, 0, 640, 768), e)
        );
        snap(&mut engine, ResizeEdge::Top);
        assert_eq!(engine.windows[&1].tile, Some(Zone::TopLeft));
        assert_eq!(
            engine.windows[&1].rect,
            grab::client_of(Rect::new(0, 0, 640, 384), e)
        );
        snap(&mut engine, ResizeEdge::Bottom);
        assert_eq!(engine.windows[&1].tile, Some(Zone::Left));
        snap(&mut engine, ResizeEdge::Bottom);
        assert_eq!(engine.windows[&1].tile, Some(Zone::BottomLeft));
        snap(&mut engine, ResizeEdge::Bottom);
        assert_eq!(engine.windows[&1].tile, None);
        assert_eq!(engine.windows[&1].rect, before);
        snap(&mut engine, ResizeEdge::Top);
        assert!(engine.windows[&1].maximized);
        snap(&mut engine, ResizeEdge::Right);
        assert!(!engine.windows[&1].maximized);
        assert_eq!(engine.windows[&1].tile, Some(Zone::Right));
        snap(&mut engine, ResizeEdge::Bottom);
        snap(&mut engine, ResizeEdge::Bottom);
        assert_eq!(engine.windows[&1].tile, None);
        assert_eq!(engine.windows[&1].rect, before);

        let mut out = Vec::new();
        let title = (f64::from(before.x) + 200.0, f64::from(before.y) - 10.0);
        let press = |x: f64, y: f64, pressed: bool| {
            Event::Pointer(
                PointerEvent {
                    x,
                    y,
                    kind: PointerKind::Button {
                        button: BTN_LEFT,
                        pressed,
                    },
                    modifiers: Modifiers::default(),
                    time: 2000,
                },
                Under::default(),
            )
        };
        let motion = |x: f64, y: f64| {
            Event::Pointer(
                PointerEvent {
                    x,
                    y,
                    kind: PointerKind::Motion,
                    modifiers: Modifiers::default(),
                    time: 2001,
                },
                Under::default(),
            )
        };
        let zone = Rect::new(640, 0, 640, 768);
        let ghost_rect = |out: &[Command]| {
            out.iter().rev().find_map(|c| match c {
                Command::Overlay { key, rect, .. } | Command::PlaceOverlay { key, rect }
                    if *key == TILE_KEY =>
                {
                    Some(*rect)
                }
                _ => None,
            })
        };
        engine.handle(press(title.0, title.1, true), &mut out);
        engine.handle(motion(1279.0, 400.0), &mut out);
        engine.handle(motion(title.0, title.1), &mut out);
        engine.now += TILE_DWELL;
        engine.tick(engine.now);
        out.append(&mut engine.out);
        engine.handle(press(title.0, title.1, false), &mut out);
        assert_eq!(ghost_rect(&out), None, "a drag passing the edge shows no zone");
        assert_eq!(engine.windows[&1].tile, None);
        assert_eq!(engine.windows[&1].rect, before);
        engine.handle(press(title.0, title.1, true), &mut out);
        out.clear();
        engine.handle(motion(1279.0, 400.0), &mut out);
        assert_eq!(ghost_rect(&out), None, "the zone waits for the pointer to rest");
        assert!(out.iter().any(|c| matches!(c, Command::WakeAt(_))));
        engine.handle(motion(1275.0, 410.0), &mut out);
        engine.now += TILE_DWELL;
        engine.tick(engine.now);
        out.append(&mut engine.out);
        let first = ghost_rect(&out).expect("the ghost appears once the pointer has rested at the edge");
        assert_ne!(
            first, zone,
            "the ghost starts at the window and glides into the zone"
        );
        assert!(out.iter().any(|c| matches!(c, Command::WakeAt(_))));
        let drawn = |out: &[Command], wanted: u32| {
            out.iter().rev().find_map(|c| match c {
                Command::Overlay { key, slice, .. } if *key == wanted => Some(*slice),
                _ => None,
            })
        };
        assert!(
            drawn(&out, TILE_KEY).is_some_and(|slice| slice != Extents::default()),
            "the glide's picture is sliced for the compositor to stretch"
        );
        assert!(
            drawn(&out, TILE_TITLE_KEY).is_some(),
            "the title glides as a picture of its own"
        );
        out.clear();
        engine.now += Duration::from_millis(40);
        engine.tick(engine.now);
        out.append(&mut engine.out);
        let placed = ghost_rect(&out).expect("a tick of the glide places the ghost");
        assert!(placed != first && placed != zone);
        assert!(
            drawn(&out, TILE_KEY).is_none() && drawn(&out, TILE_TITLE_KEY).is_none(),
            "a tick of the glide draws no picture"
        );
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::PlaceOverlay { key, .. } if *key == TILE_TITLE_KEY))
        );
        out.clear();
        engine.now += Duration::from_millis(500);
        engine.tick(engine.now);
        out.append(&mut engine.out);
        assert_eq!(ghost_rect(&out), Some(zone));
        assert_eq!(
            drawn(&out, TILE_KEY),
            Some(Extents::default()),
            "the ghost that arrived is drawn exactly at its size"
        );
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::ClearOverlay(k) if *k == TILE_TITLE_KEY))
        );
        out.clear();
        engine.handle(press(1279.0, 400.0, false), &mut out);
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::ClearOverlay(k) if *k == TILE_KEY))
        );
        assert_eq!(engine.windows[&1].tile, Some(Zone::Right));
        assert_eq!(engine.windows[&1].rect, grab::client_of(zone, e));
        assert_eq!(engine.effects.kind(1), Some(EffectKind::Resize));
        assert_eq!(engine.windows[&1].saved.map(|r| (r.w, r.h)), Some((600, 400)));
    }

    /// The picture a glide slices, stretched as the compositor stretches it (each border at
    /// its size, the middle from its own pixels), is the tile ghost drawn at that size without
    /// its title, framed or not, at either scale, but for an anti-aliased pixel of a corner,
    /// which the rasterizer covers a little differently along a longer edge.
    #[test]
    fn a_sliced_tile_ghost_stretches_into_the_ghost_drawn_at_its_size() {
        let (mut engine, _) = engine();
        let look = engine.theme.look;
        let buttons = engine.config.policy.buttons;
        let stretch = |image: &pixelflux::wm::Image, slice: Extents, w: i32, h: i32| {
            let s = image.scale;
            let (iw, ih) = (image.width as i32, image.height as i32);
            let source = |p: i32, out: i32, len: i32, start: i32, end: i32| {
                if p < start * s {
                    p
                } else if p >= out - end * s {
                    p - (out - len)
                } else {
                    start * s + (len - (start + end) * s) / 2
                }
            };
            let (ow, oh) = (w * s, h * s);
            let mut rgba = Vec::with_capacity((ow * oh * 4) as usize);
            for y in 0..oh {
                let sy = source(y, oh, ih, slice.top, slice.bottom);
                for x in 0..ow {
                    let sx = source(x, ow, iw, slice.left, slice.right);
                    let at = ((sy * iw + sx) * 4) as usize;
                    rgba.extend_from_slice(&image.rgba[at..at + 4]);
                }
            }
            rgba
        };
        for decorated in [true, false] {
            for scale in [1, 2] {
                let shows = TileGhostLook {
                    look: &look,
                    decorated,
                    title: "",
                    icon_name: "foot",
                    buttons,
                    scale,
                };
                let (size, slice) = tile_ghost_slices(&look, decorated, buttons);
                let sliced = shows.picture(&mut engine.renderer, size).unwrap();
                for (w, h) in [(640, 768), (333, 211), (size.w + 1, size.h + 3)] {
                    let exact = shows.picture(&mut engine.renderer, Size { w, h }).unwrap();
                    let stretched = stretch(&sliced, slice, w, h);
                    let (pw, ph) = (w * scale, h * scale);
                    let in_corner = |x: i32, y: i32| {
                        (x < slice.left * scale || x >= pw - slice.right * scale)
                            && (y < slice.top * scale || y >= ph - slice.bottom * scale)
                    };
                    let differs: Vec<(i32, i32)> = stretched
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(exact.rgba.as_chunks::<4>().0)
                        .enumerate()
                        .filter(|(_, (a, b))| a != b)
                        .map(|(i, (a, b))| {
                            let (x, y) = (i as i32 % pw, i as i32 / pw);
                            let off = a.iter().zip(b.iter()).map(|(p, q)| p.abs_diff(*q)).max();
                            assert!(
                                in_corner(x, y) && off <= Some(16),
                                "decorated {decorated}, scale {scale}, {w}x{h}: ({x}, {y}) off by {off:?}"
                            );
                            (x, y)
                        })
                        .collect();
                    assert!(
                        differs.len() <= 4,
                        "decorated {decorated}, scale {scale}, {w}x{h}: {differs:?}"
                    );
                }
            }
        }
    }

    /// A floating bar attaches while a window reaches the workarea's reserved edge: a
    /// maximized or a half-tiled window does, a window placed clear of it does not.
    #[test]
    fn a_maximized_or_tiled_window_reaches_the_bar_edge() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 600, 400);
        let reached = |engine: &Engine| engine.bar_edges().iter().any(|(_, r)| *r);
        assert_eq!(engine.bar_edges().len(), 1);
        assert!(!reached(&engine));
        engine.set_maximized(1, true);
        assert!(reached(&engine));
        engine.set_maximized(1, false);
        assert!(!reached(&engine));
        engine.run_action(&Action::SnapToEdge(ResizeEdge::Left), Some(1), (0.0, 0.0));
        assert!(reached(&engine));
    }

    /// A desktop switch on Wayland slides the window left behind out and the one shown in, the
    /// one left told it is hidden only once its slide ends.
    #[test]
    fn a_desktop_switch_slides_the_windows_out_and_in() {
        let (mut engine, _) = engine();
        engine.set_desktop_count(2);
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        engine.send_to_desktop(2, Some(1), false);
        engine.now += Duration::from_secs(1);
        engine.tick(engine.now);
        engine.out.clear();
        engine.switch_desktop(1);
        let hidden = |out: &[Command], id: WindowId| {
            out.iter()
                .any(|c| matches!(c, Command::Configure { id: i, states, .. } if *i == id && states.hidden))
        };
        let out = std::mem::take(&mut engine.out);
        assert!(
            !hidden(&out, 1),
            "the window left keeps showing while it slides out"
        );
        assert_eq!(engine.effects.kind(1), Some(EffectKind::Slide));
        assert_eq!(engine.effects.kind(2), Some(EffectKind::Slide));
        assert!(!engine.windows[&1].shown());
        engine.now += Duration::from_secs(1);
        engine.tick(engine.now);
        let out = std::mem::take(&mut engine.out);
        assert!(hidden(&out, 1), "the slide's end hides the window left");
        assert!(!engine.effects.running(2));
    }

    /// A resize from the left edge configures with the right edge held, and a size the client
    /// commits on the way keeps that edge in place without a configure asking for it back.
    #[test]
    fn a_left_edge_resize_holds_the_right_edge_through_the_commits() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 600, 400);
        let start = engine.windows[&1].rect;
        let at = (f64::from(start.x), f64::from(start.y) + 200.0);
        engine.pointer = at;
        engine.run_action(&Action::Resize(Some(ResizeEdge::Left)), Some(1), at);
        engine.out.clear();
        let mut out = Vec::new();
        engine.handle(
            Event::Pointer(
                PointerEvent {
                    x: at.0 - 50.0,
                    y: at.1,
                    kind: PointerKind::Motion,
                    modifiers: Modifiers::default(),
                    time: 10,
                },
                Under::default(),
            ),
            &mut out,
        );
        let (rect, states) = out
            .iter()
            .find_map(|c| match c {
                Command::Configure { id: 1, rect, states } => Some((*rect, *states)),
                _ => None,
            })
            .expect("the drag configures the window");
        assert_eq!((rect.w, rect.right()), (650, start.right()));
        assert!(states.holds_right && !states.holds_bottom && states.resizing);
        out.clear();
        engine.handle(
            Event::Resized {
                id: 1,
                size: Size { w: 620, h: 400 },
                answered: false,
            },
            &mut out,
        );
        assert!(!out.iter().any(|c| matches!(c, Command::Configure { id: 1, .. })));
        assert_eq!(
            (engine.windows[&1].rect.w, engine.windows[&1].rect.right()),
            (620, start.right())
        );
    }

    /// A resize of an xdg toplevel configures from the pointer and frames what the client
    /// commits; the release resends the last size unresizing with the edge held until answered.
    #[test]
    fn a_resize_of_a_client_snapping_its_size_follows_its_commits() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 600, 400);
        let start = engine.windows[&1].rect;
        let at = (f64::from(start.x), f64::from(start.y) + 200.0);
        engine.pointer = at;
        engine.run_action(&Action::Resize(Some(ResizeEdge::Left)), Some(1), at);
        let motion = |engine: &mut Engine, x: f64| {
            let mut out = Vec::new();
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x,
                        y: at.1,
                        kind: PointerKind::Motion,
                        modifiers: Modifiers::default(),
                        time: 10,
                    },
                    Under::default(),
                ),
                &mut out,
            );
            out.iter().find_map(|c| match c {
                Command::Configure { id: 1, rect, states } => Some((*rect, *states)),
                _ => None,
            })
        };
        let configured = motion(&mut engine, at.0 - 50.0).expect("the drag configures the window");
        assert_eq!(engine.windows[&1].rect, start, "the frame waits for the client");
        let mut out = Vec::new();
        engine.handle(
            Event::Resized {
                id: 1,
                size: Size { w: 642, h: 396 },
                answered: true,
            },
            &mut out,
        );
        let snapped = Rect::new(start.right() - 642, start.y, 642, 396);
        assert_eq!(engine.windows[&1].rect, snapped);
        assert!(motion(&mut engine, at.0 - 50.0).is_none());
        assert_eq!(engine.windows[&1].rect, snapped);
        engine.end_grab();
        let out = std::mem::take(&mut engine.out);
        let (rect, states) = out
            .iter()
            .find_map(|c| match c {
                Command::Configure { id: 1, rect, states } => Some((*rect, *states)),
                _ => None,
            })
            .expect("the release configures the window");
        assert_eq!(rect, configured.0);
        assert!(!states.resizing && states.holds_right);
        engine.handle(
            Event::Resized {
                id: 1,
                size: Size { w: 642, h: 396 },
                answered: true,
            },
            &mut Vec::new(),
        );
        assert_eq!(engine.windows[&1].rect, snapped);
        assert_eq!(engine.windows[&1].resize_anchor, None);
    }

    /// A bind on the bare Super key runs on its release whether the press reports the key's own
    /// modifier bit (a compositor) or not (an X server), and a key pressed in between disarms it.
    #[test]
    fn a_release_bind_matches_the_modifier_key_itself() {
        let (mut engine, spawned) = engine();
        engine
            .config
            .apply_rc(
                r#"<openbox_config><keyboard><keybind key="Super_L" onRelease="yes"><action name="Execute"><command>launcher</command></action></keybind></keyboard></openbox_config>"#,
            )
            .unwrap();
        let mut out = Vec::new();
        let super_l = |pressed: bool, logo: bool| {
            Event::Key(KeyEvent {
                keysym: keys::SUPER_L,
                base_keysym: keys::SUPER_L,
                keycode: 133,
                pressed,
                modifiers: Modifiers {
                    logo,
                    ..Modifiers::default()
                },
            })
        };
        engine.handle(super_l(true, true), &mut out);
        engine.handle(super_l(false, false), &mut out);
        assert_eq!(spawned.lock().unwrap().as_slice(), ["launcher"]);
        engine.handle(super_l(true, false), &mut out);
        engine.note_key_pressed(0x7a);
        engine.handle(super_l(false, false), &mut out);
        assert_eq!(spawned.lock().unwrap().len(), 1);
        engine.handle(super_l(true, true), &mut out);
        engine.note_key_pressed(keys::SHIFT_L);
        engine.handle(super_l(false, false), &mut out);
        assert_eq!(spawned.lock().unwrap().len(), 2);
    }

    /// A window on another desktop is hidden and out of the focus and the stacking the backend
    /// sees, comes back when its desktop is shown, and a window sent to a desktop takes its
    /// dialogs along; the desktops are published to the backend on every change.
    #[test]
    fn virtual_desktops_hide_and_show_windows() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        assert!(out.is_empty());
        open(&mut engine, 1, 600, 400);
        open(&mut engine, 2, 300, 200);
        assert_eq!(engine.focus, Some(2));
        assert_eq!(engine.windows[&1].desktop, Some(0));
        engine.run_action(&Action::GoToDesktop(DesktopTarget::Next), None, (0.0, 0.0));
        assert_eq!(engine.current_desktop, 1);
        assert!(engine.windows[&1].hidden && engine.windows[&2].hidden);
        assert_eq!(engine.focus, None);
        out.clear();
        engine.handle(Event::Tick(engine.now + Duration::from_secs(1)), &mut out);
        let hidden_configures = engine
            .windows
            .values()
            .all(|w| w.sent.is_some_and(|(_, s)| s.hidden));
        assert!(hidden_configures);
        open(&mut engine, 3, 200, 200);
        assert_eq!(engine.windows[&3].desktop, Some(1));
        assert!(!engine.windows[&3].hidden);
        assert_eq!(engine.focus, Some(3));
        engine.run_action(
            &Action::SendToDesktop {
                to: DesktopTarget::Index(0),
                follow: false,
            },
            Some(3),
            (0.0, 0.0),
        );
        assert!(engine.windows[&3].hidden);
        assert_eq!(engine.focus, None);
        engine.run_action(&Action::GoToDesktop(DesktopTarget::Previous), None, (0.0, 0.0));
        assert_eq!(engine.current_desktop, 0);
        assert!(!engine.windows[&1].hidden && !engine.windows[&3].hidden);
        assert_eq!(engine.focus, Some(3));
        let stack = engine.ordered_stack();
        assert_eq!(stack.last(), Some(&3));
        assert!(stack.contains(&1) && stack.contains(&2));
        engine.run_action(&Action::ToggleOmnipresent, Some(1), (0.0, 0.0));
        assert_eq!(engine.windows[&1].desktop, None);
        engine.handle(Event::ActivateDesktop(1), &mut out);
        assert!(!engine.windows[&1].hidden && engine.windows[&3].hidden);
        assert_eq!(engine.focus, Some(1));
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::Desktops { count: 2, current: 1 }))
        );
        engine.set_desktop_count(1);
        assert_eq!(engine.current_desktop, 0);
        assert!(engine.windows.values().all(|w| !w.hidden));
    }

    /// A maximize glides the window from its geometry to the work area and its undoing glides
    /// it back; a window that goes away while shown fades out as a close effect on its id, and
    /// the end of that effect clears it so the compositor drops the ghost.
    #[test]
    fn maximize_glides_and_a_close_fades() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 600, 400);
        let mut out = Vec::new();
        let small = engine.windows[&1].rect;
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Maximize,
            },
            &mut out,
        );
        assert!(engine.windows[&1].maximized);
        assert_eq!(engine.effects.kind(1), Some(EffectKind::Resize));
        out.clear();
        engine.now += Duration::from_millis(16);
        engine.tick(engine.now);
        out.append(&mut engine.out);
        let transform = out
            .iter()
            .find_map(|c| match c {
                Command::Effect {
                    id: 1,
                    transform: Some(t),
                } => Some(*t),
                _ => None,
            })
            .expect("a resize frame is presented");
        assert_eq!(transform.kind, EffectKind::Resize);
        assert!(transform.rect.w > small.w && transform.rect.w < engine.windows[&1].rect.w);
        assert_eq!(transform.alpha, 1.0);
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Unmaximize,
            },
            &mut out,
        );
        assert_eq!(engine.effects.kind(1), Some(EffectKind::Resize));
        engine.now += Duration::from_secs(1);
        engine.tick(engine.now);
        assert!(!engine.effects.any());
        out.clear();
        engine.handle(Event::Removed { id: 1 }, &mut out);
        assert!(!engine.windows.contains_key(&1));
        assert_eq!(engine.effects.kind(1), Some(EffectKind::Close));
        engine.now += Duration::from_millis(16);
        engine.tick(engine.now);
        out.append(&mut engine.out);
        assert!(out.iter().any(|c| matches!(
            c,
            Command::Effect {
                id: 1,
                transform: Some(t)
            } if t.kind == EffectKind::Close && t.alpha < 1.0
        )));
        engine.now += Duration::from_secs(1);
        engine.tick(engine.now);
        out.clear();
        out.append(&mut engine.out);
        assert!(out.iter().any(|c| matches!(
            c,
            Command::Effect {
                id: 1,
                transform: None
            }
        )));
    }

    /// ICCCM sizes and the edge opposite a drag are exact in X11 pixels at 2x. Releasing and
    /// starting another resize, or cancelling it, must preserve the last native rectangle.
    #[test]
    fn a_scaled_x11_resize_preserves_the_native_grid_and_the_opposite_edge() {
        let (mut engine, _) = engine();
        engine.backend = Backend::X11;
        open(&mut engine, 1, 116, 90);
        let start = Rect::new(100, 60, 232, 180);
        engine.set_rect(1, Rect::new(50, 30, 116, 90));
        let hints = pixelflux::wm::SizeHints {
            base: Some(Size { w: 7, h: 5 }),
            increment: Some(Size { w: 9, h: 7 }),
            max: Some(Size { w: 304, h: 208 }),
            ..Default::default()
        };
        engine.x11_size_hints(1, hints, 2, start);
        let pixels = |engine: &mut Engine| {
            let rect = engine.windows[&1].rect;
            engine.x11_place_pixels(1, rect).unwrap()
        };
        engine.pointer = (100.0, 100.0);
        engine.begin_grab(1, GrabKind::Resize(ResizeEdge::BottomRight), Some(1));
        engine.grab_motion(136.0, 114.0);
        assert_eq!(pixels(&mut engine), Rect::new(100, 60, 304, 208));
        engine.now += Duration::from_millis(100);
        engine.grab_motion(131.5, 110.5);
        engine.end_grab();
        let odd = Rect::new(100, 60, 295, 201);
        assert_eq!(pixels(&mut engine), odd);
        engine.begin_grab(1, GrabKind::Resize(ResizeEdge::TopLeft), Some(1));
        engine.now += Duration::from_millis(100);
        engine.grab_motion(90.0, 90.0);
        assert_eq!(pixels(&mut engine), Rect::new(91, 53, 304, 208));
        engine.key(KeyEvent {
            keysym: keys::ESCAPE,
            base_keysym: keys::ESCAPE,
            keycode: 9,
            pressed: true,
            modifiers: Modifiers::default(),
        });
        assert_eq!(pixels(&mut engine), odd);
        engine.set_maximized(1, true);
        pixels(&mut engine);
        engine.set_maximized(1, false);
        assert_eq!(pixels(&mut engine), odd);
    }

    /// A maximized window follows its output into another scale: the fit is placed in the new
    /// scale's pixels, and configured though its logical rectangle stays the same.
    #[test]
    fn a_maximized_x11_window_is_placed_in_the_pixels_of_a_new_scale() {
        for (logical, area) in [((1280, 720), "a wider output"), ((640, 360), "the same output")] {
            let (mut engine, _) = engine();
            engine.backend = Backend::X11;
            let outputs = |w, h, scale| {
                vec![OutputInfo {
                    id: 0,
                    rect: Rect::new(0, 0, w, h),
                    workarea: Rect::new(0, 0, w, h),
                    scale,
                    primary: true,
                    agent: false,
                }]
            };
            let mut out = Vec::new();
            engine.handle(Event::Outputs(outputs(640, 360, 2.0)), &mut out);
            open(&mut engine, 1, 300, 200);
            engine.x11_size_hints(1, Default::default(), 2, Rect::new(20, 60, 600, 400));
            engine.set_maximized(1, true);
            let at_two = engine.windows[&1].rect;
            let pixels = engine.x11_place_pixels(1, at_two).unwrap();
            assert_eq!(pixels.w, 1280, "{area}");
            assert!(engine.fitted(1));

            engine.out.clear();
            out.clear();
            engine.x11_rescale(1, 1, pixels);
            engine.handle(Event::Outputs(outputs(logical.0, logical.1, 1.0)), &mut out);
            let fitted = engine.windows[&1].rect;
            assert_eq!((fitted.w, fitted.bottom()), logical, "{area}");
            assert!(
                out.iter()
                    .any(|c| matches!(c, Command::Configure { id: 1, rect, .. } if *rect == fitted)),
                "{area}: configured again"
            );
            assert_eq!(
                engine.x11_place_pixels(1, fitted),
                None,
                "{area}: a pixel is a logical unit"
            );
        }
    }

    /// A resize the engine drives itself configures once a stream frame: a motion inside the
    /// frame is held for the next tick, which applies it.
    #[test]
    fn a_resize_the_engine_drives_is_paced_to_the_stream() {
        let mut engine = Engine::new(Backend::X11, Box::new(Recorder(Arc::new(Mutex::new(Vec::new())))));
        engine.config = Config::default();
        // A frame of a second: the second motion comes within it on a busy machine too.
        engine.config.policy.frame_rate = 1;
        engine.menus = Menus::default();
        engine.memory = WindowMemory::transient();
        let mut out = Vec::new();
        engine.handle(
            Event::Outputs(vec![OutputInfo {
                id: 0,
                rect: Rect::new(0, 0, 1920, 1080),
                workarea: Rect::new(0, 0, 1920, 1080),
                scale: 1.0,
                primary: true,
                agent: false,
            }]),
            &mut out,
        );
        open(&mut engine, 1, 600, 400);
        let start = engine.windows[&1].rect;
        let at = (f64::from(start.right()), f64::from(start.y) + 200.0);
        engine.pointer = at;
        engine.run_action(&Action::Resize(Some(ResizeEdge::Right)), Some(1), at);
        let motion = |engine: &mut Engine, x: f64| {
            let mut out = Vec::new();
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x,
                        y: at.1,
                        kind: PointerKind::Motion,
                        modifiers: Modifiers::default(),
                        time: 10,
                    },
                    Under::default(),
                ),
                &mut out,
            );
            out
        };
        let configures = |out: &[Command]| {
            out.iter()
                .filter(|c| matches!(c, Command::Configure { id: 1, .. }))
                .count()
        };
        assert_eq!(configures(&motion(&mut engine, at.0 + 10.0)), 1);
        let held = motion(&mut engine, at.0 + 20.0);
        assert_eq!(configures(&held), 0, "a second motion in the frame waits");
        assert!(held.iter().any(|c| matches!(c, Command::WakeAt(_))));
        let mut out = Vec::new();
        engine.handle(Event::Tick(Instant::now() + Duration::from_secs(1)), &mut out);
        assert!(out.iter().any(
            |c| matches!(c, Command::Configure { id: 1, rect, .. } if rect.right() == start.right() + 20)
        ));
    }

    /// On X11 a borderless window the size of its output that never asked for fullscreen goes
    /// above the bar while it has the focus, as a fullscreen one does, and back under it once
    /// another window takes the focus.
    #[test]
    fn a_borderless_window_the_size_of_its_output_covers_the_bar_while_focused() {
        let mut engine = Engine::new(Backend::X11, Box::new(Recorder(Arc::new(Mutex::new(Vec::new())))));
        engine.config = Config::default();
        engine.config.overrides_seen = crate::config::modified(&crate::config::overrides_path());
        engine.menus = Menus::default();
        engine.memory = WindowMemory::transient();
        let mut out = Vec::new();
        engine.handle(
            Event::Outputs(vec![OutputInfo {
                id: 0,
                rect: Rect::new(0, 0, 1280, 800),
                workarea: Rect::new(0, 0, 1280, 768),
                scale: 1.0,
                primary: true,
                agent: false,
            }]),
            &mut out,
        );
        let mut dock = info(1);
        dock.window_type = WindowType::Dock;
        engine.handle(Event::Added(dock), &mut out);
        engine.handle(
            Event::Mapped {
                id: 1,
                size: Size { w: 1280, h: 32 },
            },
            &mut out,
        );
        let mut game = info(2);
        game.decoration = pixelflux::wm::Decoration::None;
        engine.handle(Event::Added(game), &mut out);
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 1280, h: 800 },
            },
            &mut out,
        );
        engine.handle(
            Event::Request {
                id: 2,
                request: Request::Geometry(Rect::new(0, 0, 1280, 800)),
            },
            &mut out,
        );
        assert_eq!(engine.windows[&2].rect, Rect::new(0, 0, 1280, 800));
        assert_eq!(engine.focus, Some(2));
        assert_eq!(engine.ordered_stack(), vec![1, 2]);
        open(&mut engine, 3, 400, 300);
        assert_eq!(engine.focus, Some(3));
        let order = engine.ordered_stack();
        let position = |id| order.iter().position(|w| *w == id).unwrap();
        assert!(
            position(2) < position(1),
            "the game goes back under the bar: {order:?}"
        );
    }

    /// A window drawing its own frame covers the framed window under it: a click inside the
    /// overlap focuses and raises the one on top, and a click beside it reaches the framed one.
    #[test]
    fn a_client_decorated_window_covers_the_framed_window_below() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 800, 600);
        let mut out = Vec::new();
        let mut csd = info(2);
        csd.decoration = pixelflux::wm::Decoration::Client;
        engine.handle(Event::Added(csd), &mut out);
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 800, h: 600 },
            },
            &mut out,
        );
        assert!(!engine.windows[&2].decorated);
        let framed = engine.windows[&1].rect;
        let csd = engine.windows[&2].rect;
        let overlap = framed.intersection(&csd);
        assert!(!overlap.is_empty(), "the windows share a region on the work area");
        let (x, y) = (
            f64::from(overlap.x) + f64::from(overlap.w) / 2.0,
            f64::from(overlap.y) + f64::from(overlap.h) / 2.0,
        );
        let under = Under {
            window: Some(2),
            top_layer: false,
            desktop: false,
        };
        assert_eq!(engine.hit(x, y, &under), (Context::Client, Some(2)));
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Activate,
            },
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
        assert_eq!(
            engine.hit(x, y, &under),
            (Context::Client, Some(1)),
            "the framed window raised over the other one takes the point"
        );
    }

    /// A right click on the desktop runs the root's binding as well as the desktop's own and
    /// passes on to the shell, and a full-screen desktop window taking the click is not taken
    /// for a client covering the root.
    #[test]
    fn a_desktop_click_runs_the_root_bindings_and_reaches_the_shell() {
        let (mut engine, spawned) = engine();
        engine
            .config
            .apply_rc(
                r#"<openbox_config><mouse><context name="Desktop"><mousebind button="Right" action="Press"><action name="Focus"/></mousebind></context><context name="Root"><mousebind button="Right" action="Press"><action name="Execute"><command>root-menu</command></action></mousebind></context></mouse></openbox_config>"#,
            )
            .unwrap();
        let mut out = Vec::new();
        let mut desktop = info(9);
        desktop.window_type = WindowType::Desktop;
        engine.handle(Event::Added(desktop), &mut out);
        engine.handle(
            Event::Mapped {
                id: 9,
                size: Size { w: 1280, h: 800 },
            },
            &mut out,
        );
        let under = Under {
            window: Some(9),
            top_layer: false,
            desktop: false,
        };
        assert_eq!(engine.hit(600.0, 400.0, &under), (Context::Desktop, Some(9)));
        let verdict = engine.handle(
            Event::Pointer(
                PointerEvent {
                    x: 600.0,
                    y: 400.0,
                    kind: PointerKind::Button {
                        button: 0x111,
                        pressed: true,
                    },
                    modifiers: Modifiers::default(),
                    time: 1,
                },
                under,
            ),
            &mut out,
        );
        assert_eq!(verdict, Verdict::Pass, "the shell sees the click too");
        assert_eq!(spawned.lock().unwrap().as_slice(), ["root-menu"]);
    }

    /// A desktop press that opens the root menu is the menu's, so the shell under it never
    /// starts a pointer grab whose release the menu would take.
    #[test]
    fn a_desktop_press_opening_a_menu_is_consumed() {
        let (mut engine, _) = engine();
        engine
            .config
            .apply_rc(
                r#"<openbox_config><mouse><context name="Root"><mousebind button="Right" action="Press"><action name="ShowMenu"><menu>root-menu</menu></action></mousebind></context></mouse></openbox_config>"#,
            )
            .unwrap();
        let mut out = Vec::new();
        let verdict = engine.handle(
            Event::Pointer(
                PointerEvent {
                    x: 600.0,
                    y: 400.0,
                    kind: PointerKind::Button {
                        button: 0x111,
                        pressed: true,
                    },
                    modifiers: Modifiers::default(),
                    time: 1,
                },
                Under {
                    window: None,
                    top_layer: false,
                    desktop: true,
                },
            ),
            &mut out,
        );
        assert!(engine.menu.is_some());
        assert_eq!(verdict, Verdict::Consumed);
    }

    /// A click inside a client focuses it and passes through; Alt-F4 is taken and closes the
    /// focused window; a minimize hides the window after its effect and the focus falls back.
    #[test]
    fn clients_keys_and_minimize() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 600, 400);
        open(&mut engine, 2, 300, 200);
        let mut out = Vec::new();
        let rect1 = engine.windows[&1].rect;
        let verdict = engine.handle(
            Event::Pointer(
                PointerEvent {
                    x: f64::from(rect1.x) + 10.0,
                    y: f64::from(rect1.y) + 10.0,
                    kind: PointerKind::Button {
                        button: BTN_LEFT,
                        pressed: true,
                    },
                    modifiers: Modifiers::default(),
                    time: 5,
                },
                Under {
                    window: Some(1),
                    top_layer: false,
                    desktop: false,
                },
            ),
            &mut out,
        );
        assert_eq!(verdict, Verdict::Pass);
        assert_eq!(engine.focus, Some(1));
        let f4 = KeyEvent {
            keysym: 0xffc1,
            base_keysym: 0xffc1,
            keycode: 70,
            pressed: true,
            modifiers: Modifiers {
                alt: true,
                ..Modifiers::default()
            },
        };
        out.clear();
        assert_eq!(engine.handle(Event::Key(f4), &mut out), Verdict::Consumed);
        assert!(out.iter().any(|c| matches!(c, Command::Close(1))));
        assert_eq!(
            engine.handle(Event::Key(KeyEvent { pressed: false, ..f4 }), &mut out),
            Verdict::Consumed
        );
        out.clear();
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Minimize,
            },
            &mut out,
        );
        assert_eq!(engine.focus, Some(2));
        assert!(out.iter().any(|c| matches!(c, Command::WakeAt(_))));
        engine.handle(Event::Tick(Instant::now() + Duration::from_secs(1)), &mut out);
        assert!(engine.windows[&1].minimized);
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::Configure { id: 1, states, .. } if states.minimized))
        );
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::Stack(s) if s == &vec![2]))
        );
        out.clear();
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Activate,
            },
            &mut out,
        );
        assert!(!engine.windows[&1].minimized);
        assert_eq!(engine.focus, Some(1));
    }

    /// A drag a client's own title bar asked for gives the client the release that ends it,
    /// so the client lets go of the button and the next press on its title bar drags again.
    #[test]
    fn a_client_drag_hands_its_release_to_the_client() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 600, 400);
        let rect = engine.windows[&1].rect;
        let under = Under {
            window: Some(1),
            ..Under::default()
        };
        let pointer = |x: f64, y: f64, kind: PointerKind| {
            Event::Pointer(
                PointerEvent {
                    x,
                    y,
                    kind,
                    modifiers: Modifiers::default(),
                    time: 1,
                },
                under,
            )
        };
        let button = |pressed: bool| PointerKind::Button {
            button: BTN_LEFT,
            pressed,
        };
        let mut out = Vec::new();
        for _ in 0..2 {
            let at = engine.windows[&1].rect;
            let (x, y) = (f64::from(at.x) + 100.0, f64::from(at.y) + 10.0);
            assert_eq!(
                engine.handle(pointer(x, y, button(true)), &mut out),
                Verdict::Pass
            );
            engine.handle(
                Event::Request {
                    id: 1,
                    request: Request::Move,
                },
                &mut out,
            );
            assert!(engine.grab.is_some());
            engine.handle(pointer(x + 50.0, y + 30.0, PointerKind::Motion), &mut out);
            assert_eq!(
                engine.handle(pointer(x + 50.0, y + 30.0, button(false)), &mut out),
                Verdict::Pass
            );
            assert!(engine.grab.is_none());
        }
        assert_eq!(engine.windows[&1].rect.x, rect.x + 100);
    }

    /// Maximize fills the workarea under the title bar and restore brings the geometry back;
    /// the root menu opens on a right click of the bare screen and runs an entry's command.
    #[test]
    fn maximize_and_the_root_menu() {
        let (mut engine, spawned) = engine();
        engine
            .menus
            .apply(r#"<openbox_menu><menu id="root-menu"><item label="Terminal"><action name="Execute"><command>xterm</command></action></item></menu></openbox_menu>"#)
            .unwrap();
        open(&mut engine, 1, 600, 400);
        let before = engine.windows[&1].rect;
        let mut out = Vec::new();
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Maximize,
            },
            &mut out,
        );
        let rect = engine.windows[&1].rect;
        assert_eq!(
            rect,
            Rect::new(0, frame::TITLE_HEIGHT, 1280, 768 - frame::TITLE_HEIGHT)
        );
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Unmaximize,
            },
            &mut out,
        );
        assert_eq!(engine.windows[&1].rect, before);
        out.clear();
        let right = |pressed: bool| {
            Event::Pointer(
                PointerEvent {
                    x: 1200.0,
                    y: 700.0,
                    kind: PointerKind::Button {
                        button: BTN_RIGHT,
                        pressed,
                    },
                    modifiers: Modifiers::default(),
                    time: 9,
                },
                Under::default(),
            )
        };
        assert_eq!(engine.handle(right(true), &mut out), Verdict::Consumed);
        let overlay = out
            .iter()
            .find_map(|c| match c {
                Command::Overlay { key, rect, .. } if *key == MENU_KEY => Some(*rect),
                _ => None,
            })
            .unwrap();
        assert!(overlay.right() <= 1280 && overlay.bottom() <= 768);
        engine.handle(right(false), &mut out);
        assert!(engine.menu.is_some());
        let row = engine.menu.as_ref().unwrap().levels[0].row_rect(0);
        let click = |pressed: bool| {
            Event::Pointer(
                PointerEvent {
                    x: f64::from(row.x) + 20.0,
                    y: f64::from(row.y) + 5.0,
                    kind: PointerKind::Button {
                        button: BTN_LEFT,
                        pressed,
                    },
                    modifiers: Modifiers::default(),
                    time: 20,
                },
                Under::default(),
            )
        };
        engine.handle(click(true), &mut out);
        engine.handle(click(false), &mut out);
        assert!(engine.menu.is_none());
        assert_eq!(spawned.lock().unwrap().as_slice(), ["xterm"]);
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::ClearOverlay(k) if *k == MENU_KEY))
        );
    }

    #[test]
    fn a_client_alt_drag_survives_releasing_alt_before_the_drag_threshold() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 400, 300);
        let before = engine.windows[&1].rect;
        let under = Under {
            window: Some(1),
            ..Under::default()
        };
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        let start = (f64::from(before.x) + 40.0, f64::from(before.y) + 40.0);
        let mut out = Vec::new();
        assert_eq!(
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x: start.0,
                        y: start.1,
                        kind: PointerKind::Button {
                            button: BTN_LEFT,
                            pressed: true,
                        },
                        modifiers: alt,
                        time: 10,
                    },
                    under,
                ),
                &mut out,
            ),
            Verdict::Consumed
        );
        // Release Alt before crossing the 8px drag threshold.
        assert_eq!(
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x: start.0 + 16.0,
                        y: start.1 + 12.0,
                        kind: PointerKind::Motion,
                        modifiers: Modifiers::default(),
                        time: 11,
                    },
                    under,
                ),
                &mut out,
            ),
            Verdict::Consumed
        );
        assert!(
            engine.grab.is_some(),
            "A-Left Drag must start despite Alt release"
        );
        assert_eq!(
            engine.windows[&1].rect,
            Rect::new(before.x + 16, before.y + 12, before.w, before.h)
        );
        assert_eq!(
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x: start.0 + 16.0,
                        y: start.1 + 12.0,
                        kind: PointerKind::Button {
                            button: BTN_LEFT,
                            pressed: false,
                        },
                        modifiers: Modifiers::default(),
                        time: 12,
                    },
                    under,
                ),
                &mut out,
            ),
            Verdict::Consumed
        );
        assert!(engine.grab.is_none());
    }

    #[test]
    fn a_drag_only_modified_client_bind_consumes_its_press() {
        let (mut engine, _) = engine();
        engine
            .config
            .apply_rc(
                r#"<openbox_config><mouse><context name="Frame"><mousebind button="A-Left" action="Drag"><action name="Move"/></mousebind></context></mouse></openbox_config>"#,
            )
            .unwrap();
        open(&mut engine, 1, 400, 300);
        let before = engine.windows[&1].rect;
        let under = Under {
            window: Some(1),
            ..Under::default()
        };
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        let start = (f64::from(before.x) + 40.0, f64::from(before.y) + 40.0);
        let mut out = Vec::new();
        // Plain and unbound modified clicks still pass through to the client.
        assert_eq!(
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x: start.0,
                        y: start.1,
                        kind: PointerKind::Button {
                            button: BTN_LEFT,
                            pressed: true,
                        },
                        modifiers: ctrl,
                        time: 1,
                    },
                    under,
                ),
                &mut out,
            ),
            Verdict::Pass
        );
        assert_eq!(
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x: start.0,
                        y: start.1,
                        kind: PointerKind::Button {
                            button: BTN_LEFT,
                            pressed: false,
                        },
                        modifiers: ctrl,
                        time: 2,
                    },
                    under,
                ),
                &mut out,
            ),
            Verdict::Pass
        );
        // Drag-only A-Left must still consume the press so the drag is not lost to the client.
        assert_eq!(
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x: start.0,
                        y: start.1,
                        kind: PointerKind::Button {
                            button: BTN_LEFT,
                            pressed: true,
                        },
                        modifiers: alt,
                        time: 3,
                    },
                    under,
                ),
                &mut out,
            ),
            Verdict::Consumed
        );
        assert_eq!(
            engine.handle(
                Event::Pointer(
                    PointerEvent {
                        x: start.0 + 20.0,
                        y: start.1 + 10.0,
                        kind: PointerKind::Motion,
                        modifiers: Modifiers::default(),
                        time: 4,
                    },
                    under,
                ),
                &mut out,
            ),
            Verdict::Consumed
        );
        assert_eq!(
            engine.windows[&1].rect,
            Rect::new(before.x + 20, before.y + 10, before.w, before.h)
        );
    }

    fn motion_at(x: f64, y: f64, under: Under, time: u32) -> Event {
        Event::Pointer(
            PointerEvent {
                x,
                y,
                kind: PointerKind::Motion,
                modifiers: Modifiers::default(),
                time,
            },
            under,
        )
    }

    #[test]
    fn follow_mouse_disabled_preserves_click_to_focus() {
        let (mut engine, _) = engine();
        assert!(!engine.follow_mouse());
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        assert_eq!(engine.focus, Some(2));

        let rect1 = engine.windows[&1].rect;
        let mut out = Vec::new();
        engine.handle(
            motion_at(
                f64::from(rect1.x) + 40.0,
                f64::from(rect1.y) + 40.0,
                Under {
                    window: Some(1),
                    ..Under::default()
                },
                10,
            ),
            &mut out,
        );
        assert_eq!(engine.focus, Some(2));
        assert!(!out.iter().any(|c| matches!(c, Command::Focus(_))));
    }

    #[test]
    fn follow_mouse_cross_monitor_and_same_monitor_respects_raise_on_focus() {
        let (mut engine, _) = engine();
        engine.config.follow_mouse = true;
        engine.config.raise_on_focus = false;
        let mut out = Vec::new();
        engine.handle(
            Event::Outputs(vec![
                OutputInfo {
                    id: 0,
                    rect: Rect::new(0, 0, 1280, 800),
                    workarea: Rect::new(0, 0, 1280, 768),
                    scale: 1.0,
                    primary: true,
                    agent: false,
                },
                OutputInfo {
                    id: 1,
                    rect: Rect::new(1280, 0, 1280, 800),
                    workarea: Rect::new(1280, 0, 1280, 768),
                    scale: 1.0,
                    primary: false,
                    agent: false,
                },
            ]),
            &mut out,
        );
        open(&mut engine, 1, 500, 400);
        engine.handle(Event::Added(WindowInfo { output: 1, ..info(2) }), &mut out);
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 500, h: 400 },
            },
            &mut out,
        );
        engine.set_rect(2, Rect::new(1320, 60, 500, 400));
        open(&mut engine, 3, 250, 200);
        let rect1 = engine.windows[&1].rect;
        let rect2 = engine.windows[&2].rect;
        engine.set_rect(3, Rect::new(rect1.x + 150, rect1.y + 80, 250, 200));
        engine.out.clear();
        assert_eq!(engine.focus, Some(3));
        assert_eq!(engine.stack, [1, 2, 3]);

        // Cross-monitor hover to window 2 focuses it without raising.
        out.clear();
        engine.handle(
            motion_at(
                f64::from(rect2.x) + 40.0,
                f64::from(rect2.y) + 40.0,
                Under {
                    window: Some(2),
                    ..Under::default()
                },
                20,
            ),
            &mut out,
        );
        assert_eq!(engine.focus, Some(2));
        assert_eq!(engine.stack, [1, 2, 3]);
        assert!(!out.iter().any(|c| matches!(c, Command::Stack(_))));

        // Same-monitor hover to exposed region of window 1 focuses 1 while keeping 3 on top.
        out.clear();
        engine.handle(
            motion_at(
                f64::from(rect1.x) + 20.0,
                f64::from(rect1.y) + 20.0,
                Under {
                    window: Some(1),
                    ..Under::default()
                },
                21,
            ),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.stack, [1, 2, 3]);
        assert!(!out.iter().any(|c| matches!(c, Command::Stack(_))));

        // With raise_on_focus enabled, hovering window 2 and then window 1 raises it.
        engine.config.raise_on_focus = true;
        engine.handle(
            motion_at(
                f64::from(rect2.x) + 40.0,
                f64::from(rect2.y) + 40.0,
                Under {
                    window: Some(2),
                    ..Under::default()
                },
                22,
            ),
            &mut out,
        );
        assert_eq!(engine.focus, Some(2));
        assert_eq!(engine.stack, [1, 3, 2]);
    }

    #[test]
    fn follow_mouse_sloppy_focus_ignores_desktop_dock_root_and_unfocusable() {
        let (mut engine, _) = engine();
        engine.config.follow_mouse = true;
        open(&mut engine, 1, 400, 300);
        let mut out = Vec::new();
        engine.handle(
            Event::Added(WindowInfo {
                window_type: WindowType::Dock,
                accepts_focus: false,
                requested: Some(Rect::new(0, 0, 1280, 40)),
                positioned: true,
                ..info(2)
            }),
            &mut out,
        );
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 1280, h: 40 },
            },
            &mut out,
        );
        engine.handle(
            Event::Added(WindowInfo {
                window_type: WindowType::Desktop,
                accepts_focus: false,
                requested: Some(Rect::new(0, 0, 1280, 800)),
                positioned: true,
                ..info(3)
            }),
            &mut out,
        );
        engine.handle(
            Event::Mapped {
                id: 3,
                size: Size { w: 1280, h: 800 },
            },
            &mut out,
        );
        engine.handle(
            Event::Added(WindowInfo {
                window_type: WindowType::Notification,
                accepts_focus: false,
                requested: Some(Rect::new(900, 60, 200, 80)),
                positioned: true,
                ..info(4)
            }),
            &mut out,
        );
        engine.handle(
            Event::Mapped {
                id: 4,
                size: Size { w: 200, h: 80 },
            },
            &mut out,
        );

        let rect1 = engine.windows[&1].rect;
        engine.handle(
            motion_at(
                f64::from(rect1.x) + 40.0,
                f64::from(rect1.y) + 40.0,
                Under {
                    window: Some(1),
                    ..Under::default()
                },
                10,
            ),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));

        for (x, y, under) in [
            (
                100.0,
                10.0,
                Under {
                    window: Some(2),
                    ..Under::default()
                },
            ),
            (
                1200.0,
                700.0,
                Under {
                    window: Some(3),
                    desktop: true,
                    ..Under::default()
                },
            ),
            (1200.0, 720.0, Under::default()),
            (
                950.0,
                80.0,
                Under {
                    window: Some(4),
                    ..Under::default()
                },
            ),
        ] {
            out.clear();
            engine.handle(motion_at(x, y, under, 11), &mut out);
            assert_eq!(engine.focus, Some(1));
            assert!(!out.iter().any(|c| matches!(c, Command::Focus(_))));
        }

        // Entering window 1 again after leaving to root still triggers focus-follows-mouse.
        open(&mut engine, 5, 300, 200);
        assert_eq!(engine.focus, Some(5));
        engine.handle(
            motion_at(
                f64::from(rect1.x) + 40.0,
                f64::from(rect1.y) + 40.0,
                Under {
                    window: Some(1),
                    ..Under::default()
                },
                12,
            ),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
    }

    #[test]
    fn follow_mouse_edge_trigger_preserves_alt_tab_and_top_layer_popups() {
        let (mut engine, _) = engine();
        engine.config.follow_mouse = true;
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        let rect1 = engine.windows[&1].rect;
        let under1 = Under {
            window: Some(1),
            ..Under::default()
        };
        let mut out = Vec::new();
        engine.handle(
            motion_at(f64::from(rect1.x) + 30.0, f64::from(rect1.y) + 30.0, under1, 10),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));

        // Alt-Tab switches focus to window 2 while the pointer stays inside window 1.
        engine.cycle_step(1);
        engine.finish_cycle(true);
        engine.out.clear();
        assert_eq!(engine.focus, Some(2));

        // Moving 1px inside window 1 must not undo Alt-Tab.
        out.clear();
        engine.handle(
            motion_at(f64::from(rect1.x) + 31.0, f64::from(rect1.y) + 31.0, under1, 11),
            &mut out,
        );
        assert_eq!(engine.focus, Some(2));
        assert!(!out.iter().any(|c| matches!(c, Command::Focus(_))));

        // Hovering a top-layer popup and then dismissing it back onto window 1 must not reset
        // `hovered_window` and bounce focus back to window 1.
        engine.handle(
            motion_at(
                f64::from(rect1.x) + 35.0,
                f64::from(rect1.y) + 35.0,
                Under {
                    window: None,
                    top_layer: true,
                    desktop: false,
                },
                12,
            ),
            &mut out,
        );
        engine.handle(
            motion_at(f64::from(rect1.x) + 35.0, f64::from(rect1.y) + 35.0, under1, 13),
            &mut out,
        );
        assert_eq!(engine.focus, Some(2));

        // Leaving window 1 to root and re-entering window 1 moves focus back to window 1.
        engine.handle(motion_at(1200.0, 700.0, Under::default(), 14), &mut out);
        assert_eq!(engine.focus, Some(2));
        engine.handle(
            motion_at(f64::from(rect1.x) + 35.0, f64::from(rect1.y) + 35.0, under1, 15),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
    }

    #[test]
    fn follow_mouse_x11_take_focus_deduplicates_and_preserves_stack() {
        let (mut engine, _) = engine();
        engine.backend = Backend::X11;
        engine.config.follow_mouse = true;
        engine.config.raise_on_focus = false;
        open(&mut engine, 1, 500, 400);
        let mut out = Vec::new();
        engine.handle(Event::Added(info(2)), &mut out);
        engine.set_x11_focus_via_protocol(2, true);
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 300, h: 200 },
            },
            &mut out,
        );
        // Put window 1 on top of window 2.
        engine.set_focus(Some(1));
        engine.out.clear();
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.stack, [2, 1]);

        let rect2 = engine.windows[&2].rect;
        out.clear();
        engine.handle(
            motion_at(
                f64::from(rect2.x) + 20.0,
                f64::from(rect2.y) + 20.0,
                Under {
                    window: Some(2),
                    ..Under::default()
                },
                20,
            ),
            &mut out,
        );
        assert_eq!(
            out.iter()
                .filter(|c| matches!(c, Command::Focus(Some(2))))
                .count(),
            1
        );
        assert!(!out.iter().any(|c| matches!(c, Command::Stack(_))));

        // Leaving to root and re-entering window 2 while the offer is still pending must not
        // spam another WM_TAKE_FOCUS offer.
        out.clear();
        engine.handle(motion_at(1200.0, 700.0, Under::default(), 21), &mut out);
        engine.handle(
            motion_at(
                f64::from(rect2.x) + 20.0,
                f64::from(rect2.y) + 20.0,
                Under {
                    window: Some(2),
                    ..Under::default()
                },
                22,
            ),
            &mut out,
        );
        assert!(!out.iter().any(|c| matches!(c, Command::Focus(_))));

        // Confirming the hover-triggered offer commits focus without raising window 2 over 1.
        out.clear();
        assert!(engine.confirm_x11_focus(2, &mut out));
        assert_eq!(engine.focus, Some(2));
        assert_eq!(engine.stack, [2, 1]);
        assert!(!out.iter().any(|c| matches!(c, Command::Stack(_))));
    }

    #[test]
    fn follow_mouse_live_reload_toggles_and_clears_hover_tracking() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        let rect1 = engine.windows[&1].rect;
        let rect2 = engine.windows[&2].rect;
        let mut out = Vec::new();

        let mut values = HashMap::new();
        values.insert("follow_mouse".to_string(), "true".to_string());
        assert!(engine.theme.apply_values(&values));
        assert!(engine.follow_mouse());

        engine.handle(
            motion_at(
                f64::from(rect1.x) + 20.0,
                f64::from(rect1.y) + 20.0,
                Under {
                    window: Some(1),
                    ..Under::default()
                },
                30,
            ),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.hovered_window, Some(1));

        values.insert("follow_mouse".to_string(), "false".to_string());
        assert!(engine.theme.apply_values(&values));
        assert!(!engine.follow_mouse());
        engine.handle(
            motion_at(
                f64::from(rect2.x) + 20.0,
                f64::from(rect2.y) + 20.0,
                Under {
                    window: Some(2),
                    ..Under::default()
                },
                31,
            ),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.hovered_window, None);
    }

    #[test]
    fn follow_mouse_top_layer_panel_excursion_clears_hover_for_refocus() {
        let (mut engine, _) = engine();
        engine.config.follow_mouse = true;
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        let rect1 = engine.windows[&1].rect;
        let under1 = Under {
            window: Some(1),
            ..Under::default()
        };
        let mut out = Vec::new();
        engine.handle(
            motion_at(f64::from(rect1.x) + 30.0, f64::from(rect1.y) + 30.0, under1, 40),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.hovered_window, Some(1));

        // Moving onto a top-layer panel outside window 1's frame clears `hovered_window` so
        // activating window 2 from the taskbar and moving back onto window 1 refocuses window 1.
        engine.handle(
            motion_at(
                100.0,
                780.0,
                Under {
                    window: None,
                    top_layer: true,
                    desktop: false,
                },
                41,
            ),
            &mut out,
        );
        assert_eq!(engine.hovered_window, None);

        engine.handle(
            Event::Request {
                id: 2,
                request: Request::Activate,
            },
            &mut out,
        );
        assert_eq!(engine.focus, Some(2));

        engine.handle(
            motion_at(f64::from(rect1.x) + 30.0, f64::from(rect1.y) + 30.0, under1, 42),
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
    }

    #[test]
    fn configure_to_emits_stack_when_maximized_changes_without_rect_change() {
        let (mut engine, _) = engine();
        engine.backend = Backend::X11;
        let mut out = Vec::new();
        engine.handle(
            Event::Outputs(vec![OutputInfo {
                id: 0,
                rect: Rect::new(0, 0, 1280, 800),
                workarea: Rect::new(0, 0, 1280, 800),
                scale: 1.0,
                primary: true,
                agent: false,
            }]),
            &mut out,
        );
        let mut dock = info(2);
        dock.window_type = WindowType::Dock;
        dock.decoration = pixelflux::wm::Decoration::None;
        engine.handle(Event::Added(dock), &mut out);
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 1280, h: 40 },
            },
            &mut out,
        );

        let mut w1 = info(1);
        w1.decoration = pixelflux::wm::Decoration::None;
        engine.handle(Event::Added(w1), &mut out);
        engine.handle(
            Event::Mapped {
                id: 1,
                size: Size { w: 1280, h: 800 },
            },
            &mut out,
        );
        engine.set_rect(
            1,
            Rect {
                x: 0,
                y: 0,
                w: 1280,
                h: 800,
            },
        );
        engine.set_focus(Some(1));
        assert!(engine.stands_in_for_fullscreen(&engine.windows[&1]));
        assert_eq!(engine.ordered_stack(), vec![2, 1]);

        engine.out.clear();
        engine.set_maximized(1, true);
        assert!(
            engine.out.iter().any(|c| matches!(
                c,
                Command::Configure { id: 1, rect, states }
                    if *rect == Rect::new(0, 0, 1280, 800) && states.maximized
            )),
            "maximizing should keep the 1280x800 rect unchanged while updating maximized state"
        );
        assert!(
            engine
                .out
                .iter()
                .any(|c| matches!(c, Command::Stack(order) if *order == vec![1, 2])),
            "maximizing a borderless output-sized window must re-emit Command::Stack"
        );
    }

    /// Where the focus does not follow the mouse, a window that has it is not given it again
    /// because another has not answered its offer: the one of its parts that holds it would
    /// lose it.
    #[test]
    fn an_unanswered_focus_offer_leaves_the_focused_window_alone() {
        let (mut engine, _) = engine();
        engine.backend = Backend::X11;
        open(&mut engine, 1, 500, 400);
        let mut out = Vec::new();
        engine.handle(Event::Added(info(2)), &mut out);
        engine.set_x11_focus_via_protocol(2, true);
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 300, h: 200 },
            },
            &mut out,
        );
        out.clear();
        engine.handle(
            Event::Request {
                id: 1,
                request: Request::Activate,
            },
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
        assert!(!out.iter().any(|c| matches!(c, Command::Focus(_))));
    }

    /// A window the pointer left during a menu, a drag, or a grab's end takes the focus when the
    /// pointer comes back to it, whichever window was clicked meanwhile.
    #[test]
    fn a_window_left_while_the_focus_was_held_is_entered_anew() {
        for way in ["menu", "paused"] {
            let (mut engine, _) = engine();
            engine.config.follow_mouse = true;
            open(&mut engine, 1, 400, 300);
            open(&mut engine, 2, 400, 300);
            engine.set_rect(1, Rect::new(50, 100, 400, 300));
            engine.set_rect(2, Rect::new(700, 100, 400, 300));
            let over = |engine: &mut Engine, id: WindowId| {
                let rect = engine.windows[&id].rect;
                let under = Under {
                    window: Some(id),
                    ..Under::default()
                };
                let (x, y) = (f64::from(rect.x) + 200.0, f64::from(rect.y) + 250.0);
                engine.handle(motion_at(x, y, under, 1), &mut Vec::new());
            };
            over(&mut engine, 2);
            over(&mut engine, 1);
            assert_eq!(engine.focus, Some(1));
            if way == "menu" {
                engine.open_menu("root-menu", (60, 110), None);
                assert!(engine.menu.is_some());
            }
            engine.pause_follow_mouse(way == "paused");
            over(&mut engine, 2);
            assert_eq!(engine.focus, Some(1), "{way}");
            engine.close_menu();
            engine.pause_follow_mouse(false);
            engine.set_focus(Some(2));
            over(&mut engine, 1);
            assert_eq!(engine.focus, Some(1), "{way}");
        }
    }

    /// Two-seat isolation: `SendToAgentScreen`, `Request::AgentScreen(bool)`, and drag-off
    /// move normal and maximized windows cleanly between `Seat 0` and `_SELKIES_AGENT_SCREEN`
    /// (`Seat 1`), show `"Send to Agent Screen"` in `client-menu` only for `Seat 0` windows when
    /// an agent screen exists, populate `OutputInfo.agent` and `WindowView.on_agent_screen`,
    /// exclude `Seat 1` windows from `Alt+Tab` / `ShowDesktop` / desktop switches, and keep
    /// transient, same-PID, and agent-positioned windows isolated on `Seat 1` without disturbing
    /// `Seat 0` focus.
    #[test]
    fn agent_screen_isolates_focus_menus_cycle_and_handover() {
        let (mut engine, _) = engine();
        engine.backend = Backend::X11;
        let agent_rect = Rect::new(1288, 808, 1920, 1080);
        let mut out = Vec::new();
        engine.handle(
            Event::Outputs(vec![
                OutputInfo {
                    id: 0,
                    rect: Rect::new(0, 0, 1280, 800),
                    workarea: Rect::new(0, 0, 1280, 768),
                    scale: 1.0,
                    primary: true,
                    agent: false,
                },
                OutputInfo {
                    id: AGENT_OUTPUT_ID,
                    rect: agent_rect,
                    workarea: agent_rect,
                    scale: 1.0,
                    primary: false,
                    agent: true,
                },
            ]),
            &mut out,
        );
        assert_eq!(engine.agent_screen(), Some(agent_rect));

        // Open two Seat 0 windows; window 2 holds Seat 0 focus.
        let mut w1 = info(1);
        w1.pid = Some(100);
        engine.handle(Event::Added(w1), &mut out);
        engine.handle(
            Event::Mapped {
                id: 1,
                size: Size { w: 500, h: 400 },
            },
            &mut out,
        );
        let mut w2 = info(2);
        w2.pid = Some(200);
        engine.handle(Event::Added(w2), &mut out);
        engine.handle(
            Event::Mapped {
                id: 2,
                size: Size { w: 600, h: 450 },
            },
            &mut out,
        );
        assert_eq!(engine.focus, Some(2));
        assert_eq!(engine.agent_focus(), None);

        // `client-menu` on Seat 0 window 2 includes "Send to Agent Screen".
        let menu_seat0 = engine.client_menu(Some(2));
        assert!(menu_seat0.iter().any(|e| matches!(
            e,
            Entry::Item { label, actions, .. }
                if label == "Send to Agent Screen" && actions == &vec![Action::SendToAgentScreen]
        )));

        // Maximize window 2 on Seat 0, then send it to the Agent Screen via Action::SendToAgentScreen.
        engine.handle(
            Event::Request {
                id: 2,
                request: Request::Maximize,
            },
            &mut out,
        );
        assert!(engine.windows[&2].maximized);
        out.clear();
        engine.run_action(&Action::SendToAgentScreen, Some(2), (100.0, 100.0));
        out.append(&mut engine.out);

        // Window 2 is now maximized on AGENT_OUTPUT_ID (`Seat 1`), Seat 0 focus fell back to 1!
        assert!(engine.is_agent_window(2));
        assert_eq!(engine.agent_windows(), vec![2]);
        assert_eq!(engine.agent_focus(), Some(2));
        assert_eq!(engine.take_agent_focus_change(), Some(Some(2)));
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.view().focus, Some(1));
        assert!(
            engine
                .view()
                .windows
                .iter()
                .find(|w| w.info.id == 2)
                .is_some_and(|w| w.on_agent_screen && !w.listed && w.states.activated)
        );
        assert!(!engine.windows[&2].listed());
        assert!(engine.windows[&2].maximized);
        assert!(agent_rect.contains(
            engine.windows[&2].rect.x + engine.windows[&2].rect.w / 2,
            engine.windows[&2].rect.y + engine.windows[&2].rect.h / 2,
        ));
        assert!(
            !out.iter().any(|c| matches!(c, Command::Focus(Some(2)))),
            "Command::Focus must never point to a Seat 1 window"
        );
        // `client-menu` on a Seat 1 window omits "Send to Agent Screen".
        assert!(!engine.client_menu(Some(2)).iter().any(|e| matches!(
            e,
            Entry::Item { label, .. } if label == "Send to Agent Screen"
        )));

        // `Request::Activate` on Seat 1 window 2 keeps Seat 0 focus on window 1!
        out.clear();
        engine.handle(
            Event::Request {
                id: 2,
                request: Request::Activate,
            },
            &mut out,
        );
        assert_eq!(engine.focus, Some(1));
        assert!(!out.iter().any(|c| matches!(c, Command::Focus(Some(2)))));
        assert_eq!(engine.take_agent_focus_change(), Some(Some(2)));

        // Transient dialog for Seat 1 window 2, same-PID window (pid=200), and agent-positioned
        // window all open on Seat 1 and NEVER steal Seat 0 focus from window 1!
        out.clear();
        let mut dialog = info(3);
        dialog.parent = Some(2);
        dialog.window_type = WindowType::Dialog;
        engine.handle(Event::Added(dialog), &mut out);
        engine.handle(
            Event::Mapped {
                id: 3,
                size: Size { w: 300, h: 180 },
            },
            &mut out,
        );
        assert!(engine.is_agent_window(3));
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.agent_focus(), Some(3));
        assert!(agent_rect.contains(engine.windows[&3].rect.x, engine.windows[&3].rect.y));

        let mut same_pid = info(4);
        same_pid.pid = Some(200);
        engine.handle(Event::Added(same_pid), &mut out);
        engine.handle(
            Event::Mapped {
                id: 4,
                size: Size { w: 400, h: 300 },
            },
            &mut out,
        );
        assert!(engine.is_agent_window(4));
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.agent_focus(), Some(4));

        let mut at_agent = info(5);
        at_agent.requested = Some(Rect::new(1500, 1000, 320, 240));
        at_agent.positioned = true;
        engine.handle(Event::Added(at_agent), &mut out);
        engine.handle(
            Event::Mapped {
                id: 5,
                size: Size { w: 320, h: 240 },
            },
            &mut out,
        );
        assert!(engine.is_agent_window(5));
        assert_eq!(engine.focus, Some(1));
        assert_eq!(engine.agent_focus(), Some(5));
        assert!(!out.iter().any(|c| matches!(c, Command::Focus(Some(3..=5)))));

        // Alt+Tab (`NextWindow`), `ShowDesktop`, and virtual desktop switch exclude Seat 1 windows.
        engine.run_action(&Action::NextWindow, Some(1), (0.0, 0.0));
        assert_eq!(
            engine.cycle.as_ref().map(|c| c.windows.clone()),
            Some(vec![1]),
            "Alt+Tab must only list Seat 0 windows"
        );
        engine.finish_cycle(false);
        engine.run_action(&Action::ShowDesktop, None, (0.0, 0.0));
        assert!(engine.windows[&1].minimized);
        assert!(!engine.windows[&2].minimized && !engine.windows[&5].minimized);
        engine.run_action(&Action::ToggleShowDesktop, None, (0.0, 0.0));
        engine.run_action(&Action::GoToDesktop(DesktopTarget::Next), None, (0.0, 0.0));
        assert!(!engine.windows[&2].hidden && !engine.windows[&5].hidden);
        engine.run_action(&Action::GoToDesktop(DesktopTarget::Previous), None, (0.0, 0.0));

        // Shifting AGENT_OUTPUT_ID shifts parked normal and maximized Seat 1 windows along with it.
        let shifted_agent = Rect::new(1608, 908, 1920, 1080);
        let before_5 = engine.windows[&5].rect;
        engine.handle(
            Event::Outputs(vec![
                OutputInfo {
                    id: 0,
                    rect: Rect::new(0, 0, 1600, 900),
                    workarea: Rect::new(0, 0, 1600, 868),
                    scale: 1.0,
                    primary: true,
                    agent: false,
                },
                OutputInfo {
                    id: AGENT_OUTPUT_ID,
                    rect: shifted_agent,
                    workarea: shifted_agent,
                    scale: 1.0,
                    primary: false,
                    agent: true,
                },
            ]),
            &mut out,
        );
        assert_eq!(
            (
                engine.windows[&5].rect.x - before_5.x,
                engine.windows[&5].rect.y - before_5.y
            ),
            (320, 100)
        );
        assert!(shifted_agent.contains(
            engine.windows[&2].rect.x + engine.windows[&2].rect.w / 2,
            engine.windows[&2].rect.y + engine.windows[&2].rect.h / 2,
        ));

        // Pulling window 5 back to Seat 0 via `Request::AgentScreen(false)` moves it to primary,
        // focuses it on Seat 0, and moves Seat 1 focus back to window 4!
        out.clear();
        engine.handle(
            Event::Request {
                id: 5,
                request: Request::AgentScreen(false),
            },
            &mut out,
        );
        assert!(!engine.is_agent_window(5));
        assert!(engine.windows[&5].listed());
        assert_eq!(engine.focus, Some(5));
        assert_eq!(engine.agent_focus(), Some(4));
        assert_eq!(engine.take_agent_focus_change(), Some(Some(4)));
        assert!(Rect::new(0, 0, 1600, 868).contains(
            engine.windows[&5].rect.x + engine.windows[&5].rect.w / 2,
            engine.windows[&5].rect.y + engine.windows[&5].rect.h / 2,
        ));

        // Sending window 5 back via `Request::AgentScreen(true)` then dragging it back onto output 0
        // detaches it cleanly from the agent screen.
        engine.handle(
            Event::Request {
                id: 5,
                request: Request::AgentScreen(true),
            },
            &mut out,
        );
        assert!(engine.is_agent_window(5));
        engine.begin_grab(5, GrabKind::Move, Some(1));
        if let Some(win) = engine.windows.get_mut(&5) {
            win.rect = Rect::new(100, 100, 320, 240);
        }
        engine.end_grab();
        assert!(!engine.is_agent_window(5));
        assert_eq!(engine.focus, Some(5));

        // Pulling maximized window 2 (with child dialog 3) preserves maximized state on Seat 0!
        out.clear();
        assert!(engine.pull_window_from_agent_screen(2, &mut out));
        assert!(!engine.is_agent_window(2) && !engine.is_agent_window(3));
        assert!(engine.windows[&2].maximized);
        assert!(Rect::new(0, 0, 1600, 868).contains(
            engine.windows[&2].rect.x + engine.windows[&2].rect.w / 2,
            engine.windows[&2].rect.y + engine.windows[&2].rect.h / 2,
        ));

        // Pulling the last Seat 1 window (4) detaches Seat 1 focus (`Some(None)`).
        out.clear();
        assert!(engine.pull_window_from_agent_screen(4, &mut out));
        assert!(engine.agent_windows().is_empty());
        assert_eq!(engine.agent_focus(), None);
        assert_eq!(engine.take_agent_focus_change(), Some(None));
        assert_eq!(engine.focus, Some(4));
    }

    #[test]
    fn seat1_pointer_isolation_frame_close_and_bidirectional_drag_handover() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        let user_rect = Rect::new(0, 0, 1600, 900);
        let agent_rect = Rect::new(1608, 908, 1920, 1080);
        engine.handle(
            Event::Outputs(vec![
                OutputInfo {
                    id: 0,
                    rect: user_rect,
                    workarea: Rect::new(0, 0, 1600, 868),
                    scale: 1.0,
                    primary: true,
                    agent: false,
                },
                OutputInfo {
                    id: AGENT_OUTPUT_ID,
                    rect: agent_rect,
                    workarea: agent_rect,
                    scale: 1.0,
                    primary: false,
                    agent: true,
                },
            ]),
            &mut out,
        );
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        assert!(engine.send_to_agent_screen(2));
        assert!(engine.is_agent_window(2));

        // Seat 1 clicks the Close button on window 2's titlebar.
        let frame2 = engine.frame_rect(2);
        let layout2 = frame::layout(
            &engine.theme.look.style,
            Size {
                w: engine.windows[&2].rect.w,
                h: engine.windows[&2].rect.h,
            },
            false,
            false,
            engine.buttons_of(2),
        );
        let close_btn = layout2
            .buttons
            .iter()
            .find(|(part, _)| *part == Context::Close)
            .expect("close button")
            .1;
        let cx = f64::from(frame2.x + close_btn.x + close_btn.w / 2);
        let cy = f64::from(frame2.y + close_btn.y + close_btn.h / 2);
        out.clear();
        assert_eq!(
            engine.agent_pointer(
                PointerEvent {
                    x: cx,
                    y: cy,
                    kind: PointerKind::Button {
                        button: BTN_LEFT,
                        pressed: true,
                    },
                    modifiers: Modifiers::default(),
                    time: 10,
                },
                Under::default(),
                &mut out,
            ),
            Verdict::Consumed
        );
        assert_eq!(
            engine.agent_pointer(
                PointerEvent {
                    x: cx,
                    y: cy,
                    kind: PointerKind::Button {
                        button: BTN_LEFT,
                        pressed: false,
                    },
                    modifiers: Modifiers::default(),
                    time: 11,
                },
                Under::default(),
                &mut out,
            ),
            Verdict::Consumed
        );
        assert!(
            out.iter().any(|c| matches!(c, Command::Close(2))),
            "clicking Seat 1 close button must emit Command::Close(2): {out:?}"
        );

        // Start a Seat 0 move drag on window 1, and concurrently start a Seat 1 move drag on window 2.
        let f1 = engine.frame_rect(1);
        let t1 = (f64::from(f1.x + f1.w / 2), f64::from(f1.y + 8));
        let before1 = engine.windows[&1].rect;
        engine.handle(
            Event::Pointer(
                PointerEvent {
                    x: t1.0,
                    y: t1.1,
                    kind: PointerKind::Button {
                        button: BTN_LEFT,
                        pressed: true,
                    },
                    modifiers: Modifiers::default(),
                    time: 20,
                },
                Under::default(),
            ),
            &mut out,
        );
        engine.handle(
            Event::Pointer(
                PointerEvent {
                    x: t1.0 + 20.0,
                    y: t1.1 + 10.0,
                    kind: PointerKind::Motion,
                    modifiers: Modifiers::default(),
                    time: 21,
                },
                Under::default(),
            ),
            &mut out,
        );
        assert!(engine.grabbing());

        let f2 = engine.frame_rect(2);
        let t2 = (f64::from(f2.x + f2.w / 2), f64::from(f2.y + 8));
        engine.agent_pointer(
            PointerEvent {
                x: t2.0,
                y: t2.1,
                kind: PointerKind::Button {
                    button: BTN_LEFT,
                    pressed: true,
                },
                modifiers: Modifiers::default(),
                time: 22,
            },
            Under::default(),
            &mut out,
        );
        // Drag window 2 off the agent screen onto Seat 0 while Seat 0's grab is still active.
        let dx2 = 200.0 - t2.0;
        let dy2 = 150.0 - t2.1;
        engine.agent_pointer(
            PointerEvent {
                x: t2.0 + dx2,
                y: t2.1 + dy2,
                kind: PointerKind::Motion,
                modifiers: Modifiers::default(),
                time: 23,
            },
            Under::default(),
            &mut out,
        );
        assert!(engine.grabbing());
        assert!(engine.agent_grabbing());
        // Seat 0's window 1 remained at its dragged position untouched by Seat 1.
        assert_eq!(
            engine.windows[&1].rect,
            Rect::new(before1.x + 20, before1.y + 10, before1.w, before1.h)
        );

        // Release Seat 1: window 2 lands on output 0 and detaches from the agent screen.
        engine.agent_pointer(
            PointerEvent {
                x: t2.0 + dx2,
                y: t2.1 + dy2,
                kind: PointerKind::Button {
                    button: BTN_LEFT,
                    pressed: false,
                },
                modifiers: Modifiers::default(),
                time: 24,
            },
            Under::default(),
            &mut out,
        );
        assert!(!engine.agent_grabbing());
        assert!(engine.grabbing());
        assert!(!engine.is_agent_window(2));

        // Now drag Seat 0's window 1 onto the agent screen and release: window 1 hands over to Seat 1!
        let to_agent_x = f64::from(agent_rect.x + 300);
        let to_agent_y = f64::from(agent_rect.y + 200);
        engine.handle(
            Event::Pointer(
                PointerEvent {
                    x: to_agent_x,
                    y: to_agent_y,
                    kind: PointerKind::Motion,
                    modifiers: Modifiers::default(),
                    time: 25,
                },
                Under::default(),
            ),
            &mut out,
        );
        engine.handle(
            Event::Pointer(
                PointerEvent {
                    x: to_agent_x,
                    y: to_agent_y,
                    kind: PointerKind::Button {
                        button: BTN_LEFT,
                        pressed: false,
                    },
                    modifiers: Modifiers::default(),
                    time: 26,
                },
                Under::default(),
            ),
            &mut out,
        );
        assert!(!engine.grabbing());
        assert!(engine.is_agent_window(1));
    }

    /// Without an agent screen the focus is given back only to a window that had it, never to
    /// one that merely is the topmost.
    #[test]
    fn focus_never_falls_back_to_a_window_that_did_not_have_it() {
        let (mut engine, _) = engine();
        open(&mut engine, 1, 400, 300);
        engine.config.focus_new = false;
        open(&mut engine, 2, 400, 300);
        assert_eq!(engine.focus, Some(1));
        engine.handle(Event::Removed { id: 1 }, &mut Vec::new());
        assert_eq!(engine.focus, None);
    }

    /// The windows of an agent screen that ends are in the user's focus history again.
    #[test]
    fn a_window_back_from_an_ended_agent_screen_takes_the_focus_in_its_turn() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        engine.set_agent_screen(Some(Rect::new(1288, 808, 1920, 1080)), &mut out);
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);
        assert!(engine.send_to_agent_screen(1));
        engine.set_agent_screen(None, &mut out);
        assert_eq!(engine.focus, Some(2));
        engine.handle(Event::Removed { id: 2 }, &mut out);
        assert_eq!(engine.focus, Some(1));
    }

    /// A window dragged between two of the user's monitors keeps to the work area of the one it
    /// is on, whichever the pointer has reached.
    #[test]
    fn a_drag_between_monitors_keeps_to_the_work_area_of_the_windows_own() {
        let (mut engine, _) = engine();
        let output = |id, rect, workarea| OutputInfo {
            id,
            rect,
            workarea,
            scale: 1.0,
            primary: id == 0,
            agent: false,
        };
        let first = Rect::new(0, 0, 1280, 800);
        engine.handle(
            Event::Outputs(vec![
                output(0, first, first),
                output(1, Rect::new(1280, 0, 1280, 800), Rect::new(1280, 40, 1280, 760)),
            ]),
            &mut Vec::new(),
        );
        open(&mut engine, 1, 400, 300);
        engine.set_rect(1, Rect::new(300, 200, 400, 300));
        let top = frame::extents(&engine.theme.look.style, false, false).top;
        engine.pointer = (500.0, 190.0);
        engine.begin_grab(1, GrabKind::Move, None);
        engine.grab_motion(1290.0, 14.0);
        let rect = engine.windows[&1].rect;
        assert_eq!((rect.x, rect.y), (1090, top));
    }

    #[test]
    fn window_list_agent_submenu_fetches_window_back() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        engine.set_agent_screen(Some(Rect::new(1288, 808, 1920, 1080)), &mut out);
        open(&mut engine, 1, 400, 300);
        open(&mut engine, 2, 400, 300);

        // No agent windows yet -> no "Agent Screen" submenu in client_list.
        assert!(!engine.client_list().iter().any(|e| matches!(
            e,
            Entry::Submenu { label, .. } if label == "Agent Screen"
        )));

        assert!(engine.send_to_agent_screen(2));
        assert!(engine.is_agent_window(2));

        // Window 2 is listed in the "Agent Screen" submenu with PullFromAgentScreen.
        assert!(engine.client_list().iter().any(|e| matches!(
            e,
            Entry::Submenu { label, target: Target::Menu(id), .. }
                if label == "Agent Screen" && id == AGENT_LIST_MENU
        )));
        let agent_entries = engine.agent_client_list();
        assert!(agent_entries.iter().any(|e| matches!(
            e,
            Entry::Item { window: Some(2), actions, .. }
                if actions == &vec![Action::PullFromAgentScreen]
        )));

        // One that keeps out of the taskbar is listed too: nothing else brings it back.
        engine.windows.get_mut(&2).unwrap().skip_taskbar = true;
        assert_eq!(engine.agent_client_list().len(), 1);

        // Triggering PullFromAgentScreen brings window 2 back to Seat 0 and clears the submenu.
        engine.run_action(&Action::PullFromAgentScreen, Some(2), (0.0, 0.0));
        assert!(!engine.is_agent_window(2));
        assert_eq!(engine.focus, Some(2));
        assert!(!engine.client_list().iter().any(|e| matches!(
            e,
            Entry::Submenu { label, .. } if label == "Agent Screen"
        )));
    }

    #[test]
    fn a_window_too_large_for_the_agent_screen_gets_its_size_back() {
        let (mut engine, _) = engine();
        engine.backend = Backend::X11;
        let mut out = Vec::new();
        engine.set_agent_screen(Some(Rect::new(1288, 0, 640, 480)), &mut out);
        open(&mut engine, 1, 900, 600);
        let size = |engine: &Engine| (engine.windows[&1].rect.w, engine.windows[&1].rect.h);
        assert_eq!(size(&engine), (900, 600));
        assert!(engine.send_to_agent_screen(1));
        let fitted = size(&engine);
        assert!(fitted.0 <= 640 && fitted.1 <= 480, "{fitted:?}");
        assert!(engine.pull_from_agent_screen(1));
        assert_eq!(size(&engine), (900, 600));

        // A size it was given there is the one it keeps.
        assert!(engine.send_to_agent_screen(1));
        let rect = engine.windows[&1].rect;
        engine.set_rect(1, Rect::new(rect.x, rect.y, 300, 200));
        assert!(engine.pull_from_agent_screen(1));
        assert_eq!(size(&engine), (300, 200));
    }

    #[test]
    fn post_close_agent_pid_grace_applies_only_to_splash_windows() {
        let (mut engine, _) = engine();
        let mut out = Vec::new();
        let agent_rect = Rect::new(1288, 808, 1920, 1080);
        engine.set_agent_screen(Some(agent_rect), &mut out);

        // Normal window on agent screen closes -> next window with same PID opens on Seat 0.
        engine.handle(
            Event::Added(WindowInfo {
                id: 1,
                pid: Some(4242),
                positioned: true,
                requested: Some(Rect::new(1300, 820, 400, 300)),
                ..WindowInfo::default()
            }),
            &mut out,
        );
        assert!(engine.is_agent_window(1));
        engine.handle(Event::Removed { id: 1 }, &mut out);

        engine.handle(
            Event::Added(WindowInfo {
                id: 2,
                pid: Some(4242),
                ..WindowInfo::default()
            }),
            &mut out,
        );
        assert!(
            !engine.is_agent_window(2),
            "normal close must not trap next window on agent screen"
        );

        // Splash window on agent screen closes -> delayed main window with same PID opens on agent screen.
        engine.handle(
            Event::Added(WindowInfo {
                id: 3,
                pid: Some(5353),
                window_type: WindowType::Splash,
                positioned: true,
                requested: Some(Rect::new(1300, 820, 300, 200)),
                ..WindowInfo::default()
            }),
            &mut out,
        );
        assert!(engine.is_agent_window(3));
        engine.handle(Event::Removed { id: 3 }, &mut out);

        engine.handle(
            Event::Added(WindowInfo {
                id: 4,
                pid: Some(5353),
                ..WindowInfo::default()
            }),
            &mut out,
        );
        assert!(
            engine.is_agent_window(4),
            "splash close must keep 60s agent placement for main window"
        );
    }
}
