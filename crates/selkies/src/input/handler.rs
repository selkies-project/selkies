/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The input authority shared by both transports ([`Dispatcher`]): its state, the key
//! injectors on both backends with their fallback ladders, the Wayland keyboard worker, the
//! stale-key sweep and server-side auto-repeat, keyboard resets, the client layout hint, and
//! the app compositor the Wayland injection is aimed at.
//!
//! Keyboard injection follows the module-level ladders. On Wayland all key work is serialized
//! through one queue and a single worker task so key ordering holds across the seat,
//! virtual-keyboard, fake-input, and clipboard rungs; on X11 injection goes straight to the X
//! thread (XTEST first, xdotool fallback) with stale-key sweeping and server-side auto-repeat
//! emulation, since XTEST presses do not trigger the server's native repeat. Clients heartbeat
//! held keys every 100 ms (`kh`) but hidden tabs throttle to a second or more, so the stale
//! window is two seconds; the repeat loop lets a key go once its heartbeats are 0.3 s stale,
//! before any repeat is due, and presses it again a tick after two arrive within that grace,
//! unless the release the stall held back arrives with them, so a press whose release a
//! stalled uplink holds back types once rather than a run.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Component;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use log::{debug, error, info, warn};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

use super::command::{
    AppSession, CommandOutcome, SessionEnvCache, live_x_displays, run_client_command, run_watched,
};
use super::cursor::{CursorEncoder, CursorMessage, DEFAULT_MAX_CURSOR_SIZE};
use super::keysyms::{
    self, KEYSYM_CAPS_LOCK, cyrillic_to_qwerty, dead_key_keysyms, is_action_modifier,
    is_function_keysym, is_level_modifier, is_modifier, is_printable, is_unicode_plane,
    keysym_to_character, layout_text_keysym, lower_case_keysym, printable_codepoint,
    text_to_wayland_keysyms, xkey_name,
};
#[cfg(target_os = "linux")]
use super::pointer::caret_message;
use super::pointer::{PointerEcho, PointerTracker, WheelTravel};
use super::seat::{CAPS_LOCKED, WaylandSeat};
use super::wayland_keymap::WaylandKeymapOwner;
use super::x11_link::{X11Link, XLink};
use super::x11_worker::XWorker;
use super::{ClipboardSink, GamepadSink, InputHost, NullSink, PointerSink, VirtualDeviceSink};
use crate::clipboard::{PasteKeys, Pasted, Session};
use crate::gamepad::ConnId;
#[cfg(target_os = "linux")]
use crate::gamepad::virtual_device::InterposedPen;
use crate::midi::MidiInputs;
use crate::remote::Machine;
use crate::remote::link::RemoteLink;
use crate::session_screens::app_jobs::{JobOp, Refused};
use crate::session_screens::{AppCompositor, AppsRunner, JobHost};

/// Bound on waiting for a queued Wayland reset: the worker drains key work in client order,
/// each item a bounded compositor round trip at most.
const WL_RESET_WAIT: Duration = Duration::from_secs(5);
/// How long a failed keymap owner build backs off.
const WL_KEYMAP_RETRY: Duration = Duration::from_secs(5);
/// How long a compositor without the virtual-keyboard protocol is left unprobed.
const WL_TYPER_RETRY: Duration = Duration::from_secs(30);
/// Initial negative-cache TTL for app-compositor auto-detect: short while a nested compositor
/// may still be starting beside the capture socket, doubling to [`APP_WL_NEGCACHE_MAX`].
const APP_WL_NEGCACHE_INITIAL: Duration = Duration::from_millis(100);
/// Steady-state ceiling for the app-compositor auto-detect negative cache.
const APP_WL_NEGCACHE_MAX: Duration = Duration::from_secs(2);
/// How long a key's text batch waits for the next key before it types.
const WL_TEXT_FLUSH_AFTER: Duration = Duration::from_millis(50);
/// How long after a failed attempt the input X connection is tried again.
const X_REPROBE_AFTER: Duration = Duration::from_secs(5);
/// How long after an app launch its failure is the launch's rather than the application's.
const LAUNCH_FAILURE_WINDOW: Duration = Duration::from_secs(15);

/// What the handler is configured with; `from_settings` reads the process settings.
#[derive(Clone, Debug)]
pub struct InputConfig {
    /// Whether the session is the pixelflux Wayland compositor rather than an X server.
    pub is_wayland: bool,
    /// Whether the session captures an external compositor (`wayland_host_display`).
    pub host_capture: bool,
    /// Whether a pen has a tablet to reach: the capture compositor's own, or, where it captures
    /// a host session (`Settings::wayland_host_display`), a uinput tablet `/dev/uinput` serves.
    pub pen_tablet: bool,
    /// The Input Interposer's socket directory, where the session preloads it.
    pub interposer_dir: Option<std::path::PathBuf>,
    /// The X display to inject on; None for `$DISPLAY`.
    pub x_display: Option<String>,
    pub enable_cursors: bool,
    /// The configured cursor size; above the default cap it raises the cap.
    pub cursor_size: i64,
    /// The delivery cap for a cursor at 96 DPI.
    pub max_cursor_size: u32,
    pub cursor_debug: bool,
    /// The uinput mouse helper socket; empty for XTEST.
    pub uinput_mouse_socket: String,
    /// The compositor apps run under when it differs from the capture compositor; empty
    /// auto-detects, and `none` keeps the capture compositor.
    pub app_wayland_display: String,
    /// Whether the seat types with its layout's own keys alone
    /// ([`WaylandKeymapOwner::physical`]).
    pub physical_keys: bool,
    /// Whether the primary display's page may press the virtual machine's buttons
    /// ([`crate::machine`]).
    pub vm_controls: bool,
    /// The socket the compositor was asked to listen on (`Settings::wayland_socket`).
    pub wayland_socket: Option<String>,
    pub command_enabled: bool,
    pub enable_collab: bool,
    /// Whether a master token is set.
    pub secure: bool,
    /// `XKB_DEFAULT_LAYOUT`, `_VARIANT`, `_OPTIONS`, `_MODEL`, and `_RULES` of the deployment,
    /// the base layout a seat starts on and is restored to.
    pub xkb_defaults: [String; 5],
    /// Whether an X11 session reads the focused text field's caret off the accessibility bus
    /// (`Settings::atspi_caret`).
    pub atspi_caret: bool,
    /// The machine the session shows in place of this host's desktop, which takes all of the
    /// input then.
    pub remote: Option<Arc<Machine>>,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            is_wayland: false,
            host_capture: false,
            pen_tablet: true,
            interposer_dir: None,
            x_display: None,
            enable_cursors: true,
            cursor_size: -1,
            max_cursor_size: DEFAULT_MAX_CURSOR_SIZE,
            cursor_debug: false,
            uinput_mouse_socket: String::new(),
            app_wayland_display: String::new(),
            physical_keys: false,
            vm_controls: false,
            wayland_socket: None,
            command_enabled: false,
            enable_collab: true,
            secure: false,
            xkb_defaults: Default::default(),
            atspi_caret: false,
            remote: None,
        }
    }
}

impl InputConfig {
    /// The configuration the process settings name.
    pub fn from_settings() -> Self {
        let s = crate::settings::settings();
        Self {
            is_wayland: s.wayland().on,
            host_capture: !s.wayland_host_display().trim().is_empty(),
            #[cfg(target_os = "linux")]
            pen_tablet: s.wayland_host_display().trim().is_empty()
                || pixelflux::uinput::available(),
            #[cfg(windows)]
            pen_tablet: false,
            interposer_dir: crate::gamepad::uinput::interposer_configured()
                .then(|| crate::settings::socket_dir(s.js_socket_path()).into()),
            x_display: None,
            enable_cursors: s.enable_cursors().on,
            cursor_size: s.cursor_size(),
            max_cursor_size: DEFAULT_MAX_CURSOR_SIZE,
            cursor_debug: false,
            uinput_mouse_socket: s.uinput_mouse_socket().to_string(),
            app_wayland_display: s.app_wayland_display().to_string(),
            physical_keys: s.physical_keys().on,
            vm_controls: s.vm_controls().on,
            wayland_socket: s.wayland_socket(),
            command_enabled: s.command_enabled().on,
            enable_collab: s.enable_collab().on,
            secure: !s.master_token().is_empty(),
            xkb_defaults: ["LAYOUT", "VARIANT", "OPTIONS", "MODEL", "RULES"]
                .map(|n| std::env::var(format!("XKB_DEFAULT_{n}")).unwrap_or_default()),
            atspi_caret: s.atspi_caret().on,
            remote: None,
        }
    }

    /// This configuration for a session that shows `machine`, with none of what reaches or reads
    /// this host's own desktop.
    pub fn driving(self, machine: Option<Arc<Machine>>) -> Self {
        if machine.is_none() {
            return self;
        }
        Self {
            remote: machine,
            atspi_caret: false,
            uinput_mouse_socket: String::new(),
            ..self
        }
    }
}

/// Offer the X server a tablet for a pen; true once it took one. A server that preloads the
/// interposer has one of the session's own; a uinput tablet, which is the whole machine's, is made
/// only where that was not taken.
#[cfg(target_os = "linux")]
async fn offer_kernel_pen(x: &XWorker, sock_dir: Option<&std::path::Path>) -> bool {
    if let Some(dir) = sock_dir
        && let Some(pen) = InterposedPen::open(dir).await
        && x.adopt_kernel_pen(pen).await
    {
        return true;
    }
    match tokio::task::spawn_blocking(pixelflux::uinput::Pen::open).await {
        Ok(Some(pen)) => x.adopt_kernel_pen(pen).await,
        _ => false,
    }
}

/// Offer a pen the one Windows makes; true where it makes one.
#[cfg(windows)]
async fn offer_kernel_pen(x: &XWorker, _sock_dir: Option<&std::path::Path>) -> bool {
    match super::windows_pointer::WindowsPen::open() {
        Some(pen) => x.adopt_kernel_pen(pen).await,
        None => false,
    }
}

/// One entry of the Wayland keyboard worker's queue.
pub(crate) enum KeyItem {
    Kd(u32),
    Ku(u32),
    Scroll(f64, f64),
    FingerScroll(Option<(f64, f64)>),
    /// An evdev button code, pressed (1) or released (0), at the position its message put the
    /// pointer (None for a delta).
    Button(Option<(f64, f64)>, u32, u32),
    Chord(Vec<(u32, bool)>),
    /// A reset; the sender is a server-side reset awaiting it, None from a client.
    Kr(Option<oneshot::Sender<()>>),
    CoEnd(String),
}

/// The handler's mutable state, behind one lock held for a decision and never across an await.
pub(crate) struct State {
    /// Keysym to last `kh` heartbeat; the sweep auto-releases any key whose heartbeat stops.
    pub pressed_keys: HashMap<u32, Instant>,
    /// Atomic keys the sweep reaped were never physically held, so a late `ku` would emit a
    /// spurious keyup; tracked to swallow it, and a fresh `kd` clears the entry.
    pub reaped_atomic_keys: HashSet<u32>,
    pub active_modifiers: HashSet<u32>,
    pub active_shortcut_modifiers: HashSet<&'static str>,
    pub atomically_typed_keys: HashSet<u32>,
    pub translated_keys: HashSet<u32>,
    /// Keysym to its next due repeat, insertion ordered so the last entry is the newest held key.
    pub key_repeat_state: Vec<(u32, Instant)>,
    /// Held keys let go at the server while their heartbeats have stopped, to the last
    /// heartbeat since and when two came within the grace.
    pub key_suspended: HashMap<u32, (Option<Instant>, Option<Instant>)>,
    pub key_repeat_enabled: bool,
    pub key_repeat_delay: Duration,
    pub key_repeat_interval: Duration,
    /// Keysyms whose `kd` became buffered text on the Wayland worker: their `ku` is swallowed.
    pub wl_text_routed: Vec<u32>,
    pub wl_queue: VecDeque<KeyItem>,
    /// Whether the keyboard worker is injecting an entry it has taken off the queue. It is set
    /// under the same lock as the pop that takes the entry, so `Dispatcher::behind_keys` never
    /// finds a key that is neither queued nor in hand, and a pointer event sent behind it waits
    /// rather than reaching the seat first. Text the worker holds in its buffer counts as
    /// neither: a pointer event can go ahead of it until the buffer flushes,
    /// `WL_TEXT_FLUSH_AFTER` after the last text joins it.
    pub keyboard_busy: bool,
    pub pointer: PointerTracker,
    /// The highest pointer message number each connection has sent.
    pub pointer_seq: HashMap<ConnId, u64>,
    /// Each connection that sent a pen sample, and whether its pen is in range: the pen's tools
    /// on the tablet go when the connection does.
    pub pens: HashMap<ConnId, bool>,
    pub pointer_echoes: HashMap<ConnId, PointerEcho>,
    /// The last caret message the pages were told, `caret,none` among them, for a page that
    /// joins after (`current_caret`).
    pub caret: Option<String>,
    pub pointer_echo_at: Option<Instant>,
    pub pointer_moved_at: Option<Instant>,
    pub echo_trailing_scheduled: bool,
    pub echo_poll_running: bool,
    /// The number pixelflux gave the last Wayland move (`pointer_location`).
    pub wl_motion: Option<u64>,
    pub wl_keymap_owner: Option<WaylandKeymapOwner>,
    pub wl_keymap_stale: bool,
    /// The seat's [`WaylandSeat::keymap_generation`] the owner was built at: a host whose
    /// keymap or layout moved since makes the owner stale.
    pub wl_keymap_generation: u64,
    pub wl_keymap_retry_at: Option<Instant>,
    pub wl_typer_retry_at: Option<Instant>,
    /// Last client `keyboardLayout` hint seen on either transport.
    pub client_kb_layout: Option<String>,
    /// The hint the Wayland seat's base layout carries; None on the deployment layout.
    pub wl_seat_client_layout: Option<String>,
    pub app_wl_cached: Option<String>,
    pub app_wl_negcache: Option<String>,
    pub app_wl_negcache_at: Option<Instant>,
    pub app_wl_negcache_ttl: Duration,
    pub app_wl_is_separate: bool,
    pub system_dpi: f64,
    /// A touchpad's scroll short of a step of the wheel (`XLink::turns_wheel_in_fractions`).
    pub wheel_travel: WheelTravel,
    pub cursor_size_cap: u32,
    pub cursor_encoder: CursorEncoder,
    pub ping_start: Option<Instant>,
    pub x: Option<XWorker>,
    pub x_reconnecting: bool,
    /// The X pointer reader a trackpad page's echo asks the server through.
    pub pointer_reader: Option<Arc<dyn super::dispatch::PointerReader>>,
    /// When the input X connection was last tried, which paces the re-probe of a server that
    /// refused it.
    pub x_tried_at: Option<Instant>,
    pub x_failure_logged: bool,
    pub session_env: SessionEnvCache,
    pub wl_worker: Option<JoinHandle<()>>,
    pub tasks: Vec<JoinHandle<()>>,
}

impl State {
    fn new(cfg: &InputConfig) -> Self {
        let max_cursor = if cfg.cursor_size > 0 {
            cfg.max_cursor_size.max(cfg.cursor_size as u32)
        } else {
            cfg.max_cursor_size
        };
        Self {
            pressed_keys: HashMap::new(),
            reaped_atomic_keys: HashSet::new(),
            active_modifiers: HashSet::new(),
            active_shortcut_modifiers: HashSet::new(),
            atomically_typed_keys: HashSet::new(),
            translated_keys: HashSet::new(),
            key_repeat_state: Vec::new(),
            key_suspended: HashMap::new(),
            key_repeat_enabled: !cfg.is_wayland,
            key_repeat_delay: Duration::from_millis(500),
            key_repeat_interval: Duration::from_millis(40),
            wl_text_routed: Vec::new(),
            wl_queue: VecDeque::new(),
            keyboard_busy: false,
            pointer: PointerTracker::new(),
            pointer_seq: HashMap::new(),
            pens: HashMap::new(),
            pointer_echoes: HashMap::new(),
            caret: None,
            pointer_echo_at: None,
            pointer_moved_at: None,
            echo_trailing_scheduled: false,
            echo_poll_running: false,
            wl_motion: None,
            wl_keymap_owner: None,
            wl_keymap_stale: false,
            wl_keymap_generation: 0,
            wl_keymap_retry_at: None,
            wl_typer_retry_at: None,
            client_kb_layout: None,
            wl_seat_client_layout: None,
            app_wl_cached: None,
            app_wl_negcache: None,
            app_wl_negcache_at: None,
            app_wl_negcache_ttl: APP_WL_NEGCACHE_INITIAL,
            app_wl_is_separate: false,
            system_dpi: 96.0,
            wheel_travel: WheelTravel::default(),
            cursor_size_cap: max_cursor,
            cursor_encoder: CursorEncoder::default(),
            ping_start: None,
            x: None,
            x_reconnecting: false,
            pointer_reader: None,
            x_tried_at: None,
            x_failure_logged: false,
            session_env: SessionEnvCache::default(),
            wl_worker: None,
            tasks: Vec::new(),
        }
    }

    /// The level-selecting modifiers the client holds.
    pub fn held_level_mods(&self) -> Vec<u32> {
        self.active_modifiers
            .iter()
            .copied()
            .filter(|k| is_level_modifier(*k))
            .collect()
    }

    /// Whether a chord modifier is held.
    pub fn action_held(&self) -> bool {
        self.active_modifiers.iter().any(|k| is_action_modifier(*k))
    }

    /// Arm or re-arm a key's repeat at `at`, moving it to the end (only the newest repeats).
    pub fn arm_repeat(&mut self, keysym: u32, at: Instant) {
        self.key_repeat_state.retain(|(k, _)| *k != keysym);
        self.key_repeat_state.push((keysym, at));
    }

    pub fn disarm_repeat(&mut self, keysym: u32) {
        self.key_repeat_state.retain(|(k, _)| *k != keysym);
    }
}

/// The cap on `pressed_keys` so a `kd` flood cannot grow it unbounded.
pub const MAX_PRESSED_KEYS: usize = 1024;
/// Clients heartbeat every 100 ms but hidden tabs throttle to a second or more.
pub const KEY_STALE_WINDOW: Duration = Duration::from_secs(2);
const KEY_SWEEP_INTERVAL: Duration = Duration::from_millis(100);
/// The repeat loop's poll period.
pub const KEY_REPEAT_TICK: Duration = Duration::from_millis(20);
/// Repeat pauses when the held key's last heartbeat is older than this; above three times the
/// client's 100 ms heartbeat.
pub const KEY_REPEAT_HEARTBEAT_GRACE: Duration = Duration::from_millis(300);
/// The keyboard queue's cap; a flood evicts the oldest entry.
const KEYBOARD_QUEUE_MAX: usize = 4096;

/// The server-side input authority shared by both transports; see the module docstring.
pub struct Dispatcher {
    pub(crate) cfg: InputConfig,
    pub(crate) host: Arc<dyn InputHost>,
    pub(crate) gamepads: Arc<dyn GamepadSink>,
    pub(crate) midi: OnceLock<Arc<MidiInputs>>,
    pub(crate) clipboard: RwLock<Arc<dyn ClipboardSink>>,
    pub(crate) pointer_sink: Arc<dyn PointerSink>,
    pub(crate) devices: Option<Arc<dyn VirtualDeviceSink>>,
    pub(crate) seat: Option<Arc<dyn WaylandSeat>>,
    pub(crate) state: Mutex<State>,
    pub(crate) queue_notify: Notify,
    wl_keymap_owner_lock: tokio::sync::Mutex<()>,
    wl_typer_lock: tokio::sync::Mutex<()>,
    apps: Arc<AppsRunner>,
    pub(crate) windows: crate::seamless::Feed,
    me: Weak<Dispatcher>,
}

impl Dispatcher {
    /// A handler for one transport service. `seat` is the Wayland compositor (None on X11);
    /// `devices` the published input devices, if any; `apps` the apps runner the server's
    /// transports share. The clipboard, which needs this handler
    /// as its `clipboard::Session`, comes after (`set_clipboard`).
    pub fn new(
        cfg: InputConfig,
        host: Arc<dyn InputHost>,
        gamepads: Arc<dyn GamepadSink>,
        pointer_sink: Arc<dyn PointerSink>,
        seat: Option<Arc<dyn WaylandSeat>>,
        devices: Option<Arc<dyn VirtualDeviceSink>>,
        apps: Arc<AppsRunner>,
    ) -> Arc<Self> {
        let state = State::new(&cfg);
        if cfg.is_wayland && seat.is_none() {
            error!(target: "input", "Failed to initialize Wayland input: no compositor seat");
        }
        Arc::new_cyclic(|me| Self {
            cfg,
            host,
            gamepads,
            midi: OnceLock::new(),
            clipboard: RwLock::new(Arc::new(NullSink)),
            pointer_sink,
            devices,
            seat,
            state: Mutex::new(state),
            queue_notify: Notify::new(),
            wl_keymap_owner_lock: tokio::sync::Mutex::new(()),
            wl_typer_lock: tokio::sync::Mutex::new(()),
            apps,
            windows: crate::seamless::Feed::new(Arc::new(crate::seamless::SessionDesktop)),
            me: me.clone(),
        })
    }

    /// Wire the MIDI inputs the `midi,` verb plays; without them it does nothing.
    pub fn set_midi(&self, midi: Option<Arc<MidiInputs>>) {
        if let Some(midi) = midi {
            let _ = self.midi.set(midi);
        }
    }

    /// Wire the clipboard the verbs, the paste chords, and the paste rung reach.
    pub fn set_clipboard(&self, clipboard: Arc<dyn ClipboardSink>) {
        *self.clipboard.write() = clipboard;
    }

    /// The clipboard sink, out of its lock, to await on.
    pub(crate) fn clipboard(&self) -> Arc<dyn ClipboardSink> {
        self.clipboard.read().clone()
    }

    /// Whether this session injects on the Wayland seat.
    pub fn is_wayland(&self) -> bool {
        self.cfg.is_wayland
    }

    /// The X thread, while a connection is up.
    pub(crate) fn x(&self) -> Option<XWorker> {
        self.state.lock().x.clone()
    }

    /// The apps panel's runner.
    pub fn apps(&self) -> &AppsRunner {
        &self.apps
    }

    /// A DPI a client synced: what a session compositor adopted later takes, and the scale of the
    /// remote-cursor delivery cap.
    pub fn set_system_dpi(&self, dpi: f64) {
        let mut st = self.state.lock();
        st.system_dpi = dpi;
        st.cursor_size_cap = (f64::from(self.max_cursor_size()) * dpi / 96.0).round() as u32;
    }

    /// The remote-cursor cap at unity: the configured maximum, or the operator's cursor size above it.
    fn max_cursor_size(&self) -> u32 {
        if self.cfg.cursor_size > 0 {
            self.cfg.max_cursor_size.max(self.cfg.cursor_size as u32)
        } else {
            self.cfg.max_cursor_size
        }
    }

    /// Bring the input backends up: the X connection or the Wayland worker, DPI detection,
    /// the keyboard reset, the background key tasks, and the apps runner's probe.
    pub async fn connect(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move { me.apps.probe().await });
        if !self.cfg.is_wayland {
            self.open_x().await;
            self.find_kernel_pen();
        }
        if let Some(x) = self.x() {
            if let Some(dpi) = x.call(|s| s.link().screen_dpi()).await.flatten() {
                self.set_system_dpi(dpi);
                let cap = self.cursor_metrics().1;
                debug!(target: "input", "System DPI detected as ~{dpi:.0}. Cursor size cap set to {cap}x{cap}px.");
            }
            if let Some(Some((delay_ms, interval_ms))) = x.call(|s| s.link().autorepeat()).await {
                let mut st = self.state.lock();
                // Reject nonsense (a 0) that would busy-repeat or never repeat.
                if (100..=2000).contains(&delay_ms) {
                    st.key_repeat_delay = Duration::from_millis(u64::from(delay_ms));
                }
                if (10..=1000).contains(&interval_ms) {
                    st.key_repeat_interval = Duration::from_millis(u64::from(interval_ms));
                }
                debug!(target: "input", "Server autorepeat: delay {:?}, interval {:?}.", st.key_repeat_delay, st.key_repeat_interval);
            }
            self.reset_keyboard().await;
        }
        self.start_tasks();
        #[cfg(target_os = "linux")]
        if !self.cfg.is_wayland && self.cfg.atspi_caret {
            self.follow_atspi_caret();
        }
        if self.cfg.is_wayland {
            #[cfg(target_os = "linux")]
            self.report_text_caret();
            self.take_wayland_keymap().await;
            self.push_wayland_base_layout(false).await;
            // After the worker starts: a Lock left engaged by a previous session inverts every
            // letter, and the reset rides the fresh worker.
            self.reset_keyboard().await;
        }
    }

    /// Tell every page where the focused text field's caret is, as the compositor reports it
    /// (`caret_message`), so the page of its display composes its input method's text there.
    /// The compositor's caret thread hands each report to the transport itself, since neither
    /// waits to queue a system action.
    #[cfg(target_os = "linux")]
    fn report_text_caret(self: &Arc<Self>) {
        let Some(seat) = &self.seat else { return };
        let me = Arc::downgrade(self);
        seat.set_text_caret_sink(Arc::new(
            move |caret: Option<pixelflux::sink::TextCaret>| {
                if let Some(h) = me.upgrade() {
                    h.tell_caret(caret);
                }
            },
        ));
    }

    /// Tell every page where the focused text field's caret is on an X11 session, as the
    /// applications report it on the accessibility bus ([`super::atspi_caret`]).
    #[cfg(target_os = "linux")]
    fn follow_atspi_caret(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        super::atspi_caret::watch(
            self.cfg.x_display.clone(),
            || {
                crate::wm::session_bus_address()
                    .or_else(|| std::env::var("DBUS_SESSION_BUS_ADDRESS").ok())
            },
            Arc::new(move |caret: Option<pixelflux::sink::TextCaret>| {
                if let Some(h) = me.upgrade() {
                    h.tell_caret(caret);
                }
            }),
        );
    }

    /// Send one caret, or its absence, to every page, and keep it for a page that joins after.
    #[cfg(target_os = "linux")]
    fn tell_caret(&self, caret: Option<pixelflux::sink::TextCaret>) {
        let message = caret_message(&self.host.display_layouts(), caret);
        self.state.lock().caret = Some(message.clone());
        self.host.send_system_action(None, &message);
    }

    /// The caret message a page joining now needs, once the session has reported one: a
    /// page reconnecting after the field lost the focus is told `caret,none`.
    pub fn current_caret(&self) -> Option<String> {
        self.state.lock().caret.clone()
    }

    /// Start the background tasks: the Wayland keyboard worker, the watch of which desktop of
    /// Windows has the input, the stale-key sweep, and the repeat loop. Each holds the handler
    /// weakly and ends with it.
    pub(crate) fn start_tasks(self: &Arc<Self>) {
        let mut tasks = Vec::new();
        if self.cfg.is_wayland {
            let me = Arc::downgrade(self);
            let worker = tokio::spawn(async move {
                loop {
                    let Some(h) = me.upgrade() else { break };
                    h.keyboard_worker_step().await;
                }
            });
            self.state.lock().wl_worker = Some(worker);
        }
        let me = Arc::downgrade(self);
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(KEY_SWEEP_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(h) = me.upgrade() else { break };
                h.x_health_tick();
                h.key_stale_sweep().await;
            }
        }));
        let me = Arc::downgrade(self);
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(KEY_REPEAT_TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(h) = me.upgrade() else { break };
                h.key_repeat_tick().await;
            }
        }));
        #[cfg(target_os = "windows")]
        if self.cfg.remote.is_none() {
            let me = Arc::downgrade(self);
            let monitor = std::thread::Builder::new()
                .name("windows-desktop".into())
                .spawn(move || {
                    let mut desktop = super::windows_link::DesktopWatch::default();
                    loop {
                        let Some(h) = me.upgrade() else { break };
                        if desktop.moved()
                            && let Some(x) = h.x()
                        {
                            x.send(|s| s.link().flush());
                        }
                        drop(h);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                });
            if let Err(e) = monitor {
                error!(target: "input", "The input is not followed between the desktops: {e}");
            }
        }
        self.state.lock().tasks.extend(tasks);
    }

    /// Install an X thread built elsewhere (a test's fake connection).
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn install_x(&self, worker: XWorker) {
        self.state.lock().x = Some(worker);
    }

    /// Open the input X connection on its thread; a failure leaves input on the xdotool rungs
    /// until the health tick tries again, and is an error once, not per try.
    async fn open_x(&self) {
        let display = self.cfg.x_display.clone();
        let remote = self.cfg.remote.clone();
        self.state.lock().x_tried_at = Some(Instant::now());
        let opened = tokio::task::spawn_blocking(move || {
            let link: Arc<dyn XLink> = match remote {
                Some(machine) => {
                    let layout = crate::settings::settings()
                        .vnc_keyboard_layout()
                        .to_string();
                    Arc::new(RemoteLink::with_layout(machine, &layout))
                }
                None => Arc::new(X11Link::connect(display.as_deref())?),
            };
            XWorker::spawn(link).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|worker| worker);
        let mut st = self.state.lock();
        match opened {
            Ok(worker) => {
                st.x = Some(worker);
                st.x_failure_logged = false;
            }
            Err(e) if st.x_failure_logged => {
                debug!(target: "input", "Failed to connect to X display: {e}")
            }
            Err(e) => {
                error!(target: "input", "Failed to connect to X display: {e}");
                st.x_failure_logged = true;
            }
        }
    }

    /// Give a pen a tablet the X server reads, and on Windows fingers a touchscreen, beside
    /// whatever else input waits for: `pen_available` and `touch_available` once it does. A server
    /// that takes none has its input devices switched off, or takes no new ones, so it is offered
    /// one again as it switches one on.
    fn find_kernel_pen(&self) {
        if let Some(x) = self.x() {
            let (host, sock_dir) = (self.host.clone(), self.cfg.interposer_dir.clone());
            tokio::spawn(async move {
                if !x.may_adopt_kernel_pen().await {
                    return;
                }
                #[cfg(windows)]
                if let Some(screen) = super::windows_pointer::WindowsTouch::open()
                    && x.adopt_touch(screen).await
                {
                    host.input_capabilities_changed().await;
                }
                while !offer_kernel_pen(&x, sock_dir.as_deref()).await {
                    if !x.device_switched_on().await {
                        return;
                    }
                }
                host.input_capabilities_changed().await;
            });
        }
    }

    /// Notice a connection that broke, and re-probe one that is gone: the ladder's top rung is
    /// never latched off.
    fn x_health_tick(self: &Arc<Self>) {
        if self.cfg.is_wayland {
            return;
        }
        let reconnect = {
            let st = self.state.lock();
            !st.x_reconnecting
                && match &st.x {
                    Some(x) => x.broken(),
                    None => st
                        .x_tried_at
                        .is_none_or(|at| at.elapsed() >= X_REPROBE_AFTER),
                }
        };
        if reconnect {
            self.reconnect_x();
        }
    }

    /// Rebuild the input X connection after a bounded reply wait abandoned it.
    ///
    /// Fire-and-forget: the rebuild runs off the runtime and installs when it lands, so the
    /// thread stays None, and input degraded to the xdotool fallbacks, until then; callers just
    /// continue and the next X failure retries. Against a server hung under another client's
    /// grab, the main condition this reconnect exists to survive, the handshake must not freeze
    /// anything, and the stuck thread ends on its own once the server answers.
    pub(crate) fn reconnect_x(self: &Arc<Self>) {
        {
            let mut st = self.state.lock();
            if st.x_reconnecting {
                return;
            }
            st.x_reconnecting = true;
            if let Some(old) = st.x.take() {
                old.abandon();
            }
        }
        let me = self.clone();
        tokio::spawn(async move {
            me.open_x().await;
            me.find_kernel_pen();
            let mut st = me.state.lock();
            st.x_reconnecting = false;
            if st.x.is_some() {
                warn!(target: "input", "Input X connection was lost; reconnected.");
            }
        });
    }

    /// Tear down this handler's own resources; the gamepad slots stay up.
    pub async fn disconnect(self: &Arc<Self>) {
        let conns: Vec<ConnId> = self.state.lock().pointer_echoes.keys().copied().collect();
        for conn in conns {
            self.drop_pointer_echo(conn);
        }
        // Before the pointer backends go away, or a held button stays pressed for good; the
        // Wayland reset drains a release still queued behind keys in the worker.
        self.release_mouse_buttons().await;
        if self.cfg.is_wayland {
            self.reset_keyboard().await;
        }
        if let Some(x) = self.x() {
            x.send(|s| s.keyboard.release_group_lock());
            x.drain().await;
        }
        let mut st = self.state.lock();
        if let Some(old) = st.x.take() {
            old.abandon();
        }
        if let Some(worker) = st.wl_worker.take() {
            worker.abort();
        }
        for task in st.tasks.drain(..) {
            task.abort();
        }
        st.pressed_keys.clear();
        st.reaped_atomic_keys.clear();
        st.key_repeat_state.clear();
        st.key_suspended.clear();
        st.wl_queue.clear();
    }

    /// Carry one key to the published keyboard, as the evdev code the session's own keymap puts
    /// the keysym on (XKB numbers keys eight above evdev), so applications reading the device
    /// see what the desktop sees. The X11 half runs on the X thread with the injection.
    fn virtual_key_wayland(&self, st: &State, keysym: u32, down: bool) {
        let Some(devices) = &self.devices else { return };
        let keycode = st
            .wl_keymap_owner
            .as_ref()
            .and_then(|o| o.base_keycode(keysym))
            .unwrap_or(0);
        if keycode > 8 {
            devices.key(keycode - 8, down);
        }
    }

    /// Enqueue input for the Wayland keyboard worker, evicting the oldest entry on overflow so
    /// a message flood cannot grow the queue without bound. A held key orphaned by an evicted
    /// release is recovered by the stale sweep, which only covers keysyms tracked in
    /// `pressed_keys`; server-generated sequences go through `enqueue_chord` instead. A button
    /// whose release is evicted stays down until that button's next click.
    pub(crate) fn enqueue(&self, item: KeyItem) {
        {
            let mut st = self.state.lock();
            if st.wl_queue.len() >= KEYBOARD_QUEUE_MAX {
                // A queued server-side reset is awaited; its waiter must not sit out the
                // timeout because a flood evicted it.
                if let Some(KeyItem::Kr(Some(done))) = st.wl_queue.pop_front() {
                    let _ = done.send(());
                }
            }
            st.wl_queue.push_back(item);
        }
        self.queue_notify.notify_one();
    }

    /// Enqueue a server-synthesized press/release sequence as one entry, so overflow eviction
    /// can only lose it whole: these keysyms never enter `pressed_keys`, so a release evicted on
    /// its own would leave the modifier held with nothing to heal it.
    pub(crate) fn enqueue_chord(&self, keys: Vec<(u32, bool)>) {
        self.enqueue(KeyItem::Chord(keys));
    }

    /// Record a keysym whose `kd` became buffered text, so its `ku` is swallowed instead of
    /// releasing a key that was never pressed. Bounded like `pressed_keys`.
    fn route_key_as_text(st: &mut State, keysym: u32) {
        if st.wl_text_routed.len() >= MAX_PRESSED_KEYS {
            st.wl_text_routed.remove(0);
        }
        if !st.wl_text_routed.contains(&keysym) {
            st.wl_text_routed.push(keysym);
        }
    }

    /// Whether the keymap owner can deliver any keysym in order: only when the capture
    /// compositor is also where the apps run, since a nested app compositor never sees its
    /// overlay binds.
    fn native_inject(&self) -> bool {
        self.seat.is_some() && !self.has_separate_app_compositor()
    }

    /// One step of Wayland's single serialized key-injection loop.
    ///
    /// Drains the queue so every rung (seat keymap, virtual-keyboard batch, fake-input
    /// keysyms, clipboard paste) sees keys in client order. Character-bearing keysyms the seat
    /// cannot deliver, Unicode plane keysyms off the seat, and legacy-plane keysyms the base
    /// layout lacks when a nested app compositor would re-translate a seat overlay bind,
    /// accumulate in a text buffer that flushes as one batch to the app compositor; the flush
    /// happens before any directly injected key so ordering still holds. Chord-translated
    /// Cyrillic stays on the seat, where its QWERTY keysym resolves under any latin-based
    /// keymap; control and navigation keysyms spell no character, so the owner is never
    /// consulted for them. A modifier-held Unicode
    /// keysym normally goes through the seat so the app sees the chord, but under a nested app
    /// compositor, which never resolves seat-overlay keysyms, the text is typed plain rather
    /// than vanishing. Keys that pass to a host which reads them through its own keymap
    /// ([`WaylandKeymapOwner::on_host`]) are placed in that keymap alone; a character it has
    /// no key for goes to the buffer whatever the topology, and a chord on one is left out,
    /// since typed as text it would lose its modifiers.
    async fn keyboard_worker_step(self: &Arc<Self>) {
        let mut buffer = String::new();
        loop {
            // One lock for both: a pointer event checking `behind_keys` between a pop and a
            // separate busy store would overtake the key.
            let item = {
                let mut st = self.state.lock();
                let item = st.wl_queue.pop_front();
                st.keyboard_busy = item.is_some();
                item
            };
            let item = match item {
                Some(item) => item,
                None if !buffer.is_empty() => {
                    let waited =
                        tokio::time::timeout(WL_TEXT_FLUSH_AFTER, self.queue_notify.notified())
                            .await;
                    if waited.is_err() {
                        self.flush_text_buffer(&mut buffer).await;
                    }
                    continue;
                }
                None => {
                    self.queue_notify.notified().await;
                    continue;
                }
            };
            self.worker_item(item, &mut buffer).await;
            self.state.lock().keyboard_busy = false;
            if buffer.is_empty() && self.state.lock().wl_queue.is_empty() {
                return;
            }
        }
    }

    /// Type the buffered text (non-layout keysyms and IME strings) through
    /// `zwp_virtual_keyboard`; on a compositor without that protocol (KWin), as keysyms
    /// through its `org_kde_kwin_fake_input`, which every toolkit reads as keys
    /// ([`Self::fake_input_type`]), stretch by stretch ([`Self::fake_input_stretches`]), with
    /// only the characters its keymap cannot spell pasted via the clipboard in between, which
    /// only a toolkit honoring the paste chord takes; a lone one nothing took rides KWin's
    /// temporary keymap after all. Without the fake input the batch is one
    /// paste. Never through the keymap overlay. On a host capture whose host lets its
    /// keymap be set (Mutter's `SetKeymap`), the batch goes to the host whole after the
    /// virtual keyboard, typed as keys over its own keymap with spare keys bound to what its
    /// layout lacks ([`Self::host_type_text`]); one without it gets a
    /// batch its layout spells all of on those keys ([`Self::type_with_host_keys`]).
    async fn flush_text_buffer(self: &Arc<Self>, buffer: &mut String) {
        if buffer.is_empty() {
            return;
        }
        let text = std::mem::take(buffer);
        if self.cfg.physical_keys && self.type_with_host_keys(&text).await {
            return;
        }
        match self.wl_type_text(&text).await {
            Ok(()) => return,
            Err(e) => debug!(target: "input", "virtual-keyboard batch failed ({e})"),
        }
        if !self.cfg.physical_keys && self.type_with_host_keys(&text).await {
            return;
        }
        match self.host_type_text(&text).await {
            Ok(()) => return,
            Err(pixelflux::Error::Unavailable(e)) => {
                debug!(target: "input", "host keymap batch not taken ({e})");
            }
            Err(e) => {
                // The host may still type it: another way would type it twice.
                warn!(target: "input", "Host keymap batch not confirmed ({e}); {} chars may be lost.", text.chars().count());
                return;
            }
        }
        let stretches = self.fake_input_stretches(&text).await;
        // A paste ahead of the first typed stretch would split a batch a missing fake input pastes whole.
        if stretches.len() > 1 && stretches[0].keysyms.is_none() && !self.fake_input_ready().await {
            debug!(target: "input", "fake-input keysyms unavailable; pasting via clipboard");
            self.paste_text_batch(&text).await;
            return;
        }
        let mut stretches = stretches.into_iter();
        while let Some(stretch) = stretches.next() {
            let Some(keysyms) = stretch.keysyms else {
                let pasted = self.paste_text_batch(&stretch.text).await;
                if pasted == Pasted::Ignored
                    && let Some(keysym) = lone_keysym(&text)
                {
                    // For Qt, which reads KWin's temporary keymap, in a window that pastes nothing.
                    if let Err(e) = self.fake_input_type(vec![keysym]).await {
                        debug!(target: "input", "fake-input keysym not typed: {e}");
                    }
                }
                continue;
            };
            match self.fake_input_type(keysyms).await {
                Ok(()) => {}
                Err(pixelflux::Error::Unavailable(e)) => {
                    debug!(target: "input", "fake-input keysyms unavailable ({e}); pasting via clipboard");
                    let rest: String = std::iter::once(stretch.text)
                        .chain(stretches.map(|s| s.text))
                        .collect();
                    self.paste_text_batch(&rest).await;
                    return;
                }
                Err(e) => {
                    // KWin may have typed some of it: a paste would type that twice.
                    warn!(target: "input", "Fake-input keysyms failed once sent ({e}); {} chars may be lost.", text.chars().count());
                    return;
                }
            }
        }
    }

    /// Paste `text` via the clipboard, the last rung of [`Self::flush_text_buffer`].
    async fn paste_text_batch(self: &Arc<Self>, text: &str) -> Pasted {
        let pasted = self.inject_text_via_clipboard(text).await;
        if pasted == Pasted::Failed {
            warn!(target: "input", "Batched text injection failed; {} chars dropped.", text.chars().count());
        }
        pasted
    }

    async fn worker_item(self: &Arc<Self>, item: KeyItem, buffer: &mut String) {
        match item {
            KeyItem::Kd(keysym) => {
                let unicode_fallback =
                    (0xA0..=0xFF).contains(&keysym) || keysym == 0x20AC || is_unicode_plane(keysym);
                let native = self.native_inject();
                let separate = self.has_separate_app_compositor();
                let on_host = !is_modifier(keysym) && self.keys_on_host().await;
                {
                    let mut st = self.state.lock();
                    if unicode_fallback
                        && !native
                        && !on_host
                        && (st.active_modifiers.is_empty() || separate)
                        && let Some(ch) = char::from_u32(printable_codepoint(keysym))
                    {
                        buffer.push(ch);
                        Self::route_key_as_text(&mut st, keysym);
                        return;
                    }
                }
                if keysym == keysyms::KEYSYM_BACKSPACE && !buffer.is_empty() {
                    // One character, as the client counts them: an IME commit waits here whole.
                    buffer.pop();
                    return;
                }
                if (on_host || (!unicode_fallback && !native)) && !is_modifier(keysym) {
                    let chorded = self.state.lock().action_held();
                    let chorded_cyrillic = chorded && cyrillic_to_qwerty(keysym).is_some();
                    if !chorded_cyrillic && let Some(ch) = keysym_to_character(keysym) {
                        let resolves = self.ensure_wayland_keymap_owner().await
                            && self.state.lock().wl_keymap_owner.as_ref().is_some_and(|o| {
                                if on_host && chorded {
                                    o.resolves_chord(keysym)
                                } else if on_host {
                                    o.presses(keysym)
                                } else {
                                    o.resolves(keysym)
                                }
                            });
                        if !resolves && on_host && chorded {
                            debug!(target: "input", "no layout of the host has a key for a chord; left out");
                            return;
                        }
                        if !resolves {
                            buffer.push(ch);
                            Self::route_key_as_text(&mut self.state.lock(), keysym);
                            return;
                        }
                    }
                }
                self.flush_text_buffer(buffer).await;
                if is_modifier(keysym) {
                    self.state.lock().active_modifiers.insert(keysym);
                }
                self.send_keypress(keysym, true, None).await;
            }
            KeyItem::Ku(keysym) => {
                let unicode_fallback =
                    (0xA0..=0xFF).contains(&keysym) || keysym == 0x20AC || is_unicode_plane(keysym);
                // Read before the state lock, which it takes itself.
                let native = self.native_inject();
                let release = {
                    let mut st = self.state.lock();
                    if let Some(i) = st.wl_text_routed.iter().position(|k| *k == keysym) {
                        // Its kd became text, whatever the topology is by now.
                        st.wl_text_routed.remove(i);
                        false
                    } else if unicode_fallback
                        && !native
                        && st
                            .wl_keymap_owner
                            .as_ref()
                            .is_none_or(|o| o.held_keycode(keysym).is_none())
                    {
                        // Buffered text was typed atomically; no held key.
                        false
                    } else {
                        if is_modifier(keysym) {
                            st.active_modifiers.remove(&keysym);
                        }
                        !st.atomically_typed_keys.remove(&keysym)
                    }
                };
                if release {
                    self.send_keypress(keysym, false, None).await;
                }
            }
            KeyItem::Scroll(dx, dy) => {
                self.flush_text_buffer(buffer).await;
                if let Some(seat) = &self.seat
                    && let Err(e) = seat.inject_mouse_scroll(dx, dy)
                {
                    debug!(target: "input", "scroll injection failed: {e}");
                }
            }
            KeyItem::FingerScroll(delta) => {
                self.flush_text_buffer(buffer).await;
                self.inject_finger_scroll(delta);
            }
            KeyItem::Button(at, button, state) => {
                self.flush_text_buffer(buffer).await;
                self.inject_held_button(at, button, state);
            }
            KeyItem::Chord(keys) => {
                // Back-to-back, so no other queued key lands inside the chord.
                self.flush_text_buffer(buffer).await;
                for (keysym, down) in keys {
                    if is_modifier(keysym) {
                        let mut st = self.state.lock();
                        if down {
                            st.active_modifiers.insert(keysym);
                        } else {
                            st.active_modifiers.remove(&keysym);
                        }
                    }
                    self.send_keypress(keysym, down, None).await;
                }
            }
            KeyItem::Kr(done) => {
                self.state.lock().wl_text_routed.clear();
                self.flush_text_buffer(buffer).await;
                self.reset_keyboard_wayland().await;
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            KeyItem::CoEnd(text) => {
                if self.native_inject() && !self.keys_on_host().await {
                    // One keymap swap binds every missing keysym; per-character is the fallback.
                    let mut typed = false;
                    if self.ensure_wayland_keymap_owner().await {
                        let mut st = self.state.lock();
                        let neutralize = !st.action_held();
                        if let Some(owner) = st.wl_keymap_owner.as_mut() {
                            match owner.type_text(&text, neutralize) {
                                Ok(ok) => typed = ok,
                                Err(e) => {
                                    warn!(target: "input", "Batched Wayland composition type failed; falling back per-char: {e}")
                                }
                            }
                        }
                    }
                    if !typed {
                        for ch in text.chars() {
                            let cp = ch as u32;
                            let ks = if (0x20..=0xFF).contains(&cp) {
                                cp
                            } else {
                                0x0100_0000 | cp
                            };
                            self.send_keypress(ks, true, None).await;
                            self.send_keypress(ks, false, None).await;
                        }
                    }
                } else {
                    buffer.push_str(&text);
                }
            }
        }
    }

    /// Whether a key is still waiting in the Wayland keyboard worker. Keys reach the seat
    /// through the worker and pointer events straight from the message, so a pointer event sent
    /// right behind a key waits in the worker too while this holds: a modifier and a click or a
    /// wheel click sent back to back (a Ctrl-click; a pinch, which arrives as Ctrl+wheel) would
    /// otherwise land before the modifier is down, or after its release.
    fn behind_keys(&self) -> bool {
        let st = self.state.lock();
        !st.wl_queue.is_empty() || st.keyboard_busy
    }

    /// Scroll the Wayland seat, behind any key still waiting in the keyboard worker
    /// (`behind_keys`); with nothing queued the click goes out at once.
    pub(crate) fn wl_scroll(&self, dx: f64, dy: f64) {
        if self.behind_keys() {
            self.enqueue(KeyItem::Scroll(dx, dy));
        } else if let Some(seat) = &self.seat
            && let Err(e) = seat.inject_mouse_scroll(dx, dy)
        {
            debug!(target: "input", "scroll injection failed: {e}");
        }
    }

    /// Press or release a button on the Wayland seat, behind any key still waiting in the
    /// keyboard worker (`behind_keys`); `at` is where its message put the pointer, None for a
    /// delta.
    pub(crate) fn wl_button(&self, at: Option<(f64, f64)>, button: u32, state: u32) {
        if self.behind_keys() {
            self.enqueue(KeyItem::Button(at, button, state));
        } else {
            self.inject_button(button, state);
        }
    }

    /// A button the keyboard worker held back. The motion behind it went to the seat at once,
    /// so the pointer goes back where the button's own message put it, and returns to where
    /// that motion left it: a drag begun behind a key still starts where it was pressed.
    fn inject_held_button(&self, at: Option<(f64, f64)>, button: u32, state: u32) {
        let Some(seat) = &self.seat else { return };
        let latest = {
            let st = self.state.lock();
            (!st.pointer.stale)
                .then(|| (f64::from(st.pointer.last_x), f64::from(st.pointer.last_y)))
        };
        let away = at.filter(|_| at != latest);
        let warp = |(x, y): (f64, f64)| {
            if let Ok(Some(n)) = seat.inject_mouse_move(x, y) {
                self.state.lock().wl_motion = Some(n);
            }
        };
        if let Some(at) = away {
            warp(at);
        }
        self.inject_button(button, state);
        if let (Some(_), Some(latest)) = (away, latest) {
            warp(latest);
        }
    }

    fn inject_button(&self, button: u32, state: u32) {
        if let Some(seat) = &self.seat
            && let Err(e) = seat.inject_mouse_button(button, state)
        {
            debug!(target: "input", "button injection failed: {e}");
        }
    }

    /// Whether this session takes a touchpad's scroll as it moves: Wayland with its seat, as a
    /// finger's, and Windows, as fractions of a wheel's notch. The display config tells the page
    /// (`finger_scroll`); X11 scrolls by the page's wheel notches.
    pub fn finger_scroll_available(&self) -> bool {
        if self.cfg.is_wayland {
            self.seat.is_some()
        } else {
            self.x().is_some_and(|x| x.turns_wheel_in_fractions())
        }
    }

    /// Whether the host has gamepads at all; where it has none, the page's settings say so
    /// (`gamepads_available`).
    pub fn gamepads_available(&self) -> bool {
        self.gamepads.available()
    }

    /// Whether a gamepad slot takes a pad's motion (`js,m`), which none does while
    /// `gamepad_enabled` is off; the display config tells the page (`gamepad_motion`).
    pub fn gamepad_motion_available(&self) -> bool {
        self.gamepads.motion_available() && crate::settings::settings().gamepad_enabled().on
    }

    /// Whether this session takes a pen's pressure, tilt and eraser (`pn`): Wayland, whose seat
    /// has a tablet, other than a host session without a uinput one (`InputConfig::pen_tablet`),
    /// and an X server with the images' pen devices or one that reads a uinput tablet
    /// (`XWorker::has_pen`). The display config tells the page (`pen`); elsewhere a pen is the mouse.
    pub fn pen_available(&self) -> bool {
        if self.cfg.is_wayland {
            self.seat.is_some() && self.cfg.pen_tablet
        } else {
            self.x().is_some_and(|x| x.has_pen())
        }
    }

    /// Whether this session takes a page's fingers as contacts of their own (`tc`): a Windows
    /// desktop does. The display config tells the page (`touch`); elsewhere, and where the page's
    /// user chose a touch mode, the page makes the pointer's gestures of them.
    pub fn touch_available(&self) -> bool {
        self.x().is_some_and(|x| x.has_touch())
    }

    /// A touchpad's scroll, or its end with None, where [`Self::finger_scroll_available`].
    pub(crate) fn finger_scroll(&self, delta: Option<(f64, f64)>) {
        if self.cfg.is_wayland {
            return self.wl_finger_scroll(delta);
        }
        let Some((dx, dy)) = delta else { return };
        let (right, down) = {
            let mut st = self.state.lock();
            let scale = st.system_dpi / 96.0;
            st.wheel_travel.add(dx, dy, scale)
        };
        if let Some(x) = self.x().filter(|_| (right, down) != (0, 0)) {
            x.send(move |s| {
                let link = s.link();
                for (horizontal, delta) in [(true, right), (false, -down)] {
                    if delta != 0 {
                        link.turn_wheel(horizontal, delta);
                    }
                }
                link.flush();
            });
        }
    }

    /// A touchpad's scroll on the Wayland seat, or its end with None, behind any key still
    /// waiting in the keyboard worker (`behind_keys`).
    fn wl_finger_scroll(&self, delta: Option<(f64, f64)>) {
        if self.behind_keys() {
            self.enqueue(KeyItem::FingerScroll(delta));
        } else {
            self.inject_finger_scroll(delta);
        }
    }

    pub(crate) fn inject_finger_scroll(&self, delta: Option<(f64, f64)>) {
        let Some(seat) = &self.seat else { return };
        let result = match delta {
            None => seat.inject_finger_scroll_end(),
            Some((dx, dy)) => seat.inject_finger_scroll(dx, dy),
        };
        if let Err(e) = result {
            debug!(target: "input", "finger scroll injection failed: {e}");
        }
    }

    /// Inject one key transition on whichever backend this session uses.
    ///
    /// Wayland routes through the seat keymap owner (virtual keyboard or clipboard on error),
    /// X11 through XTEST with xdotool fallbacks. Cyrillic keysyms chorded with an action
    /// modifier are translated to the QWERTY keysym on the same physical key so shortcuts
    /// (Ctrl+C on a ЙЦУКЕН layout) reach the application as it expects.
    ///
    /// On X11 a keysym with a keycode in the current keymap is injected through XTEST on the
    /// open connection, which spares a ~15 ms xdotool fork per shortcut, arrow, or function key;
    /// a keysym the layout lacks is overlay-bound once by the shim and reused, and one only a
    /// later layout group carries is injected under that group's lock, never a per-key xdotool
    /// fork, whose transient rebind floods `MappingNotify` and lags the whole input queue behind
    /// real typing. xdotool remains for a keysym with no keycode at all that it can still
    /// synthesize.
    ///
    /// `neutralize` None derives whether a conflicting held Shift/AltGr is lifted around the key
    /// from the keysym and the client's held modifiers: lifted around plain glyphs only, since
    /// while a chord modifier is down every held modifier is part of the chord, and a function
    /// keysym has no glyph level for the held modifier to disturb, so Shift+Arrow selection
    /// keeps its Shift. A server-synthesized chord passes Some(false), since a Shift it pressed
    /// through this injector is not in `active_modifiers` and would be lifted for the very key
    /// it modifies.
    pub async fn send_keypress(
        self: &Arc<Self>,
        keysym: u32,
        down: bool,
        neutralize: Option<bool>,
    ) {
        let (keysym, neutralize, held_level_mods, shortcut_held) = {
            let mut st = self.state.lock();
            let mut keysym = keysym;
            if down {
                if st.action_held()
                    && let Some(qwerty) = cyrillic_to_qwerty(keysym)
                {
                    st.translated_keys.insert(keysym);
                    keysym = qwerty;
                }
            } else if st.translated_keys.remove(&keysym)
                && let Some(qwerty) = cyrillic_to_qwerty(keysym)
            {
                keysym = qwerty;
            }
            let neutralize = neutralize.unwrap_or_else(|| {
                !is_modifier(keysym) && !is_function_keysym(keysym) && !st.action_held()
            });
            let held = st.held_level_mods();
            if self.cfg.is_wayland {
                self.virtual_key_wayland(&st, keysym, down);
            }
            (
                keysym,
                neutralize,
                held,
                !st.active_shortcut_modifiers.is_empty(),
            )
        };

        if self.cfg.is_wayland {
            if self.seat.is_some() && self.ensure_wayland_keymap_owner().await {
                let result = {
                    let mut st = self.state.lock();
                    st.wl_keymap_owner.as_mut().map(|owner| {
                        if down {
                            owner.press(keysym, neutralize)
                        } else {
                            owner.release(keysym)
                        }
                    })
                };
                match result {
                    Some(Ok(())) => return,
                    Some(Err(e)) => {
                        warn!(target: "input", "Wayland keymap injection failed for {}; falling back: {e}", keysyms::kind(keysym))
                    }
                    None => {}
                }
            }
            Box::pin(self.type_keysym_fallback(keysym, down)).await;
            return;
        }

        // X11: characters go to the shim, which sets the Shift and the AltGr of the level their key
        // has them at, other named keys to XTEST or else xdotool.
        let mut command: Option<String> = None;
        let mut use_keyboard_for_printable = false;
        let mut allow_xtest = false;
        if is_printable(keysym) {
            let cp = printable_codepoint(keysym);
            match char::from_u32(cp) {
                Some(ch) if ch.is_alphabetic() => use_keyboard_for_printable = true,
                Some(_) => {
                    if !shortcut_held {
                        use_keyboard_for_printable = true;
                    } else {
                        command = Some(format!("U{cp:04X}"));
                        allow_xtest = true;
                    }
                }
                None => use_keyboard_for_printable = true,
            }
        } else if let Some(name) = xkey_name(keysym)
            && (is_function_keysym(keysym) || keysym_to_character(keysym).is_none())
        {
            command = Some(name.to_string());
            allow_xtest = true;
            if let Some(shortcut) = keysyms::SHORTCUT_MODIFIER_XKEY_NAMES
                .iter()
                .find(|n| **n == name)
            {
                let mut st = self.state.lock();
                if down {
                    st.active_shortcut_modifiers.insert(shortcut);
                } else {
                    st.active_shortcut_modifiers.remove(shortcut);
                }
            }
        }
        let devices = self.devices.clone();
        if let Some(name) = &command {
            if allow_xtest && let Some(x) = self.x() {
                let held = held_level_mods.clone();
                let devices = devices.clone();
                let injected = x
                    .call(move |s| {
                        Self::virtual_key_x(&devices, s, keysym, down);
                        let mut keycode = s.link().keysym_to_keycode(keysym);
                        if s.keyboard.outside_base_group(keysym) {
                            // A bare keycode would type the group-1 glyph; the shim locks the
                            // group around the injection instead.
                            keycode = 0;
                        }
                        if keycode != 0 {
                            s.link().fake_key(keycode, down);
                            s.link().flush();
                            return Ok(());
                        }
                        if down {
                            s.keyboard.press(keysym, neutralize, &held)
                        } else {
                            s.keyboard.release(keysym)
                        }
                    })
                    .await;
                match injected {
                    Some(Ok(())) => return,
                    Some(Err(e)) => {
                        debug!(target: "input", "XTEST inject failed for {}; falling back to xdotool: {e}", keysyms::kind(keysym))
                    }
                    None => self.reconnect_x(),
                }
            }
            let action = if down { "keydown" } else { "keyup" };
            match self
                .xdotool(&[action, name], Duration::from_millis(500))
                .await
            {
                Some(true) => return,
                Some(false) => {
                    warn!(target: "input", "xdotool {action} failed for {}", keysyms::kind(keysym))
                }
                None => {}
            }
        }
        if use_keyboard_for_printable || command.is_none() {
            let Some(x) = self.x() else {
                Box::pin(self.type_keysym_fallback(keysym, down)).await;
                return;
            };
            let held = held_level_mods.clone();
            let injected = x
                .call(move |s| {
                    Self::virtual_key_x(&devices, s, keysym, down);
                    if down {
                        s.keyboard.press(keysym, neutralize, &held)
                    } else {
                        s.keyboard.release(keysym)
                    }
                })
                .await;
            match injected {
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    debug!(target: "input", "XTEST inject failed for {}: {e}", keysyms::kind(keysym));
                    Box::pin(self.type_keysym_fallback(keysym, down)).await;
                }
                None => {
                    self.reconnect_x();
                    Box::pin(self.type_keysym_fallback(keysym, down)).await;
                }
            }
        }
    }

    /// `virtual_key_wayland`'s X11 half, on the X thread.
    fn virtual_key_x(
        devices: &Option<Arc<dyn VirtualDeviceSink>>,
        s: &super::x11_worker::XState,
        keysym: u32,
        down: bool,
    ) {
        if let Some(devices) = devices {
            let keycode = u32::from(s.link().keysym_to_keycode(keysym));
            if keycode > 8 {
                devices.key(keycode - 8, down);
            }
        }
    }

    /// Run `xdotool` on this host's desktop; `None` without a try where the session shows another
    /// machine, whose keys must not land here.
    pub(crate) async fn xdotool(&self, args: &[&str], timeout: Duration) -> Option<bool> {
        if self.cfg.remote.is_some() {
            return None;
        }
        run_xdotool(args, timeout).await
    }

    /// Deliver a keysym the primary injector could not, resolving the newest mechanism first
    /// and degrading rung by rung. Wayland is subprocess-free: the keysym becomes text and goes
    /// through the in-process virtual-keyboard client, then the clipboard paste. X11 falls to
    /// an xdotool key, then an xdotool type of the plain character.
    async fn type_keysym_fallback(self: &Arc<Self>, keysym: u32, down: bool) {
        if self.cfg.is_wayland {
            if !down {
                return;
            }
            if let Some(ch) = keysym_to_character(keysym) {
                let text = ch.to_string();
                if let Err(e) = self.wl_type_text(&text).await
                    && self.inject_text_via_clipboard(&text).await == Pasted::Failed
                {
                    warn!(target: "input", "virtual-keyboard fallback failed: {e}");
                }
            }
            return;
        }
        if self.x().is_none() {
            return;
        }
        let (key_arg, char_fallback) = match xdotool_key_arg(keysym) {
            Some(args) => args,
            None => return,
        };
        let action = if down { "keydown" } else { "keyup" };
        match self
            .xdotool(&[action, &key_arg], Duration::from_secs(1))
            .await
        {
            Some(true) | None => {}
            Some(false) => {
                if down && let Some(ch) = char_fallback {
                    let cp = ch as u32;
                    if ((0x20..=0x7E).contains(&cp) || cp >= 0xA0) && !ch.is_control() {
                        self.xdotool(
                            &["type", "--clearmodifiers", "--", &ch.to_string()],
                            Duration::from_secs(1),
                        )
                        .await;
                    }
                }
            }
        }
    }

    /// Type a string in-process through the XTEST shim; false, having typed nothing, if the shim is
    /// unavailable or any character cannot be resolved, so the caller falls back to xdotool without
    /// double-typing.
    pub(crate) async fn type_text_xtest(self: &Arc<Self>, text: &str, neutralize: bool) -> bool {
        let Some(x) = self.x() else { return false };
        if text.is_empty() {
            return false;
        }
        let held = self.state.lock().held_level_mods();
        let text = text.to_string();
        match x
            .call(move |s| s.keyboard.type_text(&text, neutralize, &held))
            .await
        {
            Some(ok) => ok,
            None => {
                self.reconnect_x();
                false
            }
        }
    }

    /// Whether keys pass to a host that reads them through its own keymap
    /// ([`WaylandKeymapOwner::on_host`]): there a character its layout lacks goes as text, since
    /// no key of it can be bound.
    async fn keys_on_host(&self) -> bool {
        self.ensure_wayland_keymap_owner().await
            && self
                .state
                .lock()
                .wl_keymap_owner
                .as_ref()
                .is_some_and(WaylandKeymapOwner::on_host)
    }

    /// Get or build the keymap owner; a stale one (base layout changed, or the host's keymap or
    /// layout, [`WaylandSeat::keymap_generation`]) is rebuilt the same way, adopting the keys it
    /// holds down and the overlay binds the compositor keeps spliced on the new base. Reading the
    /// compositor keymap blocks and compiling it costs milliseconds, so both run off the
    /// runtime; after that, press and release are
    /// dictionary work plus channel sends. False while a failed build backs off (callers fall
    /// to the next injection rung) or there is no seat.
    pub(crate) async fn ensure_wayland_keymap_owner(&self) -> bool {
        let Some(seat) = self.seat.clone() else {
            return false;
        };
        let generation = seat.keymap_generation();
        {
            let st = self.state.lock();
            if st.wl_keymap_owner.is_some()
                && !st.wl_keymap_stale
                && st.wl_keymap_generation == generation
            {
                return true;
            }
            if st.wl_keymap_retry_at.is_some_and(|at| Instant::now() < at) {
                return false;
            }
        }
        let _guard = self.wl_keymap_owner_lock.lock().await;
        let carried = {
            let st = self.state.lock();
            if st.wl_keymap_owner.is_some()
                && !st.wl_keymap_stale
                && st.wl_keymap_generation == generation
            {
                return true;
            }
            st.wl_keymap_owner
                .as_ref()
                .map(WaylandKeymapOwner::overlay_binds)
                .unwrap_or_default()
        };
        let built = tokio::task::spawn_blocking({
            let seat = seat.clone();
            let physical = self.cfg.physical_keys;
            move || {
                #[cfg(target_os = "linux")]
                let owner = {
                    let keymap = seat.get_seat_keymap().map_err(|e| e.to_string())?;
                    WaylandKeymapOwner::for_seat(seat, &keymap, &carried)
                };
                #[cfg(not(target_os = "linux"))]
                let owner = {
                    let text = seat.get_xkb_keymap_string().map_err(|e| e.to_string())?;
                    WaylandKeymapOwner::with_overlay(seat, &text, &carried)
                };
                if physical {
                    owner.map(WaylandKeymapOwner::physical)
                } else {
                    owner
                }
            }
        })
        .await;
        let mut st = self.state.lock();
        match built {
            Ok(Ok(mut owner)) => {
                let carried = st.wl_keymap_owner.as_ref().map(|previous| {
                    owner.adopt_held(previous);
                    previous.held_count()
                });
                debug!(target: "input", "Wayland keymap owner ready ({} keysyms{})", owner.map_len(),
                    carried.map(|n| format!(", {n} held keys carried")).unwrap_or_default());
                st.wl_keymap_owner = Some(owner);
                st.wl_keymap_stale = false;
                st.wl_keymap_generation = generation;
                true
            }
            Ok(Err(e)) => {
                st.wl_keymap_retry_at = Some(Instant::now() + WL_KEYMAP_RETRY);
                warn!(target: "input", "Wayland keymap owner unavailable ({e}); retrying in 5s.");
                false
            }
            Err(e) => {
                st.wl_keymap_retry_at = Some(Instant::now() + WL_KEYMAP_RETRY);
                warn!(target: "input", "Wayland keymap owner unavailable ({e}); retrying in 5s.");
                false
            }
        }
    }

    /// Take the seat's keymap afresh as this handler's service starts. Each transport's handler
    /// types through the one compositor seat with an owner of its own, and the one that served
    /// last left its overlay binds spliced on the seat, which this handler's owner would index
    /// as base keys and drop at its first bind; what this handler knew of the seat, its owner's
    /// binds and the client layout it set, is as old as its own last service. Its held keys are
    /// released through that owner, the compositor's overlay is cleared, and both start over.
    pub(crate) async fn take_wayland_keymap(&self) {
        let Some(seat) = self.seat.clone() else {
            return;
        };
        let _guard = self.wl_keymap_owner_lock.lock().await;
        let previous = {
            let mut st = self.state.lock();
            st.wl_keymap_stale = false;
            st.wl_keymap_retry_at = None;
            st.wl_seat_client_layout = None;
            st.wl_keymap_owner.take()
        };
        if let Some(mut previous) = previous {
            previous.reset();
        }
        match tokio::task::spawn_blocking(move || seat.set_keymap_overlay(Vec::new())).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(target: "input", "Clearing the Wayland keymap overlay failed: {e}"),
            Err(e) => warn!(target: "input", "Clearing the Wayland keymap overlay failed: {e}"),
        }
    }

    /// The seat's base layout changed: the owner's keycode resolution is against the old base,
    /// so it is rebuilt, carrying what it holds down.
    pub(crate) fn invalidate_wayland_keymap_owner(&self) {
        let mut st = self.state.lock();
        st.wl_keymap_stale = true;
        st.wl_keymap_retry_at = None;
    }

    /// Set the compositor seat's base xkb layout from the deployment's XKB env config
    /// (`XKB_DEFAULT_LAYOUT` and friends): at session start, so common non-US keysyms resolve
    /// as base keys instead of overlay binds, and again (`restore`) when a nested session
    /// compositor turns up after a client hint moved the seat off that layout. The nested
    /// compositor translates keycodes with the keymap it built from the same env, so the seat
    /// must resolve keysyms against it; with no env layout the xkbcommon default is what both
    /// run on. The compositor re-splices its overlay binds on top with unchanged keycodes; the
    /// keymap owner rebuilds on the new base and keeps them as its own.
    pub(crate) async fn push_wayland_base_layout(&self, restore: bool) {
        let Some(seat) = self.seat.clone() else {
            return;
        };
        let [layout, variant, options, model, rules] = self.cfg.xkb_defaults.clone();
        if layout.is_empty() && !restore {
            return;
        }
        let pushed = tokio::task::spawn_blocking({
            let (layout, variant) = (layout.clone(), variant.clone());
            move || seat.set_xkb_layout(layout, variant, options, model, rules)
        })
        .await;
        match pushed {
            Ok(Ok(true)) => {
                self.state.lock().wl_seat_client_layout = None;
                self.invalidate_wayland_keymap_owner();
                info!(target: "input", "Wayland base layout set to '{}'{}{}",
                    if layout.is_empty() { "default" } else { &layout },
                    if variant.is_empty() { String::new() } else { format!(" ({variant})") },
                    if restore { " (restored for the session compositor)" } else { "" });
            }
            Ok(Ok(false)) => {
                warn!(target: "input", "Wayland base layout '{layout}' rejected by the compositor; keeping the default.")
            }
            Ok(Err(e)) => warn!(target: "input", "Wayland base layout push failed: {e}"),
            Err(e) => warn!(target: "input", "Wayland base layout push failed: {e}"),
        }
    }

    /// A nested session compositor was just adopted while the seat carries a client layout
    /// hint: put the seat back on the deployment layout the session translates keycodes with.
    pub(crate) fn schedule_seat_layout_restore(self: &Arc<Self>) {
        if self.state.lock().wl_seat_client_layout.is_none() {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move { me.push_wayland_base_layout(true).await });
    }

    /// Client `SETTINGS` `keyboardLayout` hint ("de", "ch(fr)", ...). On Wayland with the apps
    /// on the capture compositor it becomes the seat's base xkb layout, so the client's physical
    /// layout resolves as base keys instead of per-keysym overlay binds. Under a nested session
    /// compositor it is informational, as on X11: the session translates keycodes with its own
    /// keymap, so a seat moved to the client layout transposes every key the two layouts place
    /// apart. Idempotent per value, since clients re-assert `SETTINGS` on reconnects and
    /// broadcasts, and a hint only noted under a session compositor is applied once the apps
    /// are back on the capture compositor.
    pub async fn apply_client_keyboard_layout(&self, layout_hint: &str) {
        let hint = layout_hint.trim();
        let Some((layout, variant)) = parse_layout_hint(hint) else {
            if !hint.is_empty() {
                warn!(target: "input", "Ignoring malformed keyboardLayout hint: {:?}", hint.chars().take(48).collect::<String>());
            }
            return;
        };
        let noted = self.note_layout_hint(hint);
        if !self.cfg.is_wayland {
            if !noted {
                info!(target: "input", "Client keyboard layout hint '{hint}' noted (X11 keymap is deployment-owned; not applied).");
            }
            return;
        }
        if self.has_separate_app_compositor() {
            if !noted {
                info!(target: "input", "Client keyboard layout hint '{hint}' noted (the session compositor owns the keymap; not applied).");
            }
            return;
        }
        if self.state.lock().wl_seat_client_layout.as_deref() == Some(hint) {
            return;
        }
        let Some(seat) = self.seat.clone() else {
            warn!(target: "input", "Client keyboard layout '{hint}' not applied: compositor keymap control unavailable.");
            return;
        };
        let pushed = tokio::task::spawn_blocking({
            let (layout, variant) = (layout.clone(), variant.clone());
            move || {
                seat.set_xkb_layout(layout, variant, String::new(), String::new(), String::new())
            }
        })
        .await;
        match pushed {
            Ok(Ok(true)) => {
                self.state.lock().wl_seat_client_layout = Some(hint.to_string());
                self.invalidate_wayland_keymap_owner();
                info!(target: "input", "Wayland base layout set to '{layout}'{} from client hint",
                    if variant.is_empty() { String::new() } else { format!(" ({variant})") });
            }
            Ok(Ok(false)) => {
                warn!(target: "input", "Wayland base layout '{hint}' rejected by the compositor; keeping the current layout.")
            }
            Ok(Err(e)) => warn!(target: "input", "Wayland base layout push failed: {e}"),
            Err(e) => warn!(target: "input", "Wayland base layout push failed: {e}"),
        }
    }

    /// The primary display's sanitized `SETTINGS` `color_scheme`, handed to the window manager
    /// that keeps the desktop's appearance ([`crate::wm::browser_color_scheme`]). Returns at once.
    pub fn apply_client_color_scheme(&self, scheme: &str) {
        crate::wm::browser_color_scheme(scheme);
    }

    /// Record a hint; whether it was the one noted already, so a re-assert logs nothing.
    fn note_layout_hint(&self, hint: &str) -> bool {
        let mut st = self.state.lock();
        let noted = st.client_kb_layout.as_deref() == Some(hint);
        st.client_kb_layout = Some(hint.to_string());
        noted
    }

    /// Inject text through the app compositor's `zwp_virtual_keyboard_manager_v1` via
    /// pixelflux's one-shot in-process client: the first fallback rung under the seat keymap,
    /// above the clipboard paste. Fails when the compositor lacks the protocol or the injection
    /// fails, so callers drop to the next rung the same way they would on any injection error.
    /// A failure against an auto-detected app compositor also drops the cached socket, so the
    /// next attempt re-detects a compositor that died or restarted under another name rather
    /// than aiming at a dead socket.
    async fn wl_type_text(&self, text: &str) -> Result<(), String> {
        let Some(seat) = self.seat.clone() else {
            return Err("no compositor seat".into());
        };
        let _guard = self.wl_typer_lock.lock().await;
        if self
            .state
            .lock()
            .wl_typer_retry_at
            .is_some_and(|at| Instant::now() < at)
        {
            return Err(
                "compositor does not advertise zwp_virtual_keyboard_manager_v1 (retry pending)"
                    .into(),
            );
        }
        let display = self.app_wayland_display();
        let keysyms = text_to_wayland_keysyms(text);
        let typed =
            tokio::task::spawn_blocking(move || seat.type_keysyms_wayland(display, keysyms)).await;
        match typed {
            Ok(Ok(())) => Ok(()),
            Ok(Err(pixelflux::Error::Unavailable(e))) => {
                self.state.lock().wl_typer_retry_at = Some(Instant::now() + WL_TYPER_RETRY);
                Err(e)
            }
            Ok(Err(e)) => {
                if self.state.lock().app_wl_is_separate {
                    self.invalidate_app_wl_display();
                }
                Err(e.to_string())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// `text` cut into the stretches the fake-input rung types and the ones it leaves to the
    /// paste. KWin looks each keysym up in its own keymap, which is `text`'s layout's, so a
    /// character is its legacy keysym where one names it (`lstroke` for ł, `EuroSign` for €). A
    /// keysym KWin's keymap lacks rides a temporary keymap that Chromium, on Wayland and on
    /// X11, and Xwayland's X clients read only after KWin put its own back, so they never see
    /// it, nor read the keys right behind it against the right keymap. So a letter the base
    /// keymap carries in lower case alone (Ä on `ch`) is that lower case between two Caps Lock
    /// taps, and a character it carries a dead key for (ê) is that key and the one under it
    /// ([`dead_key_keysyms`]), as a keyboard of that layout types them. Each run of characters
    /// it cannot spell at all is a stretch of its own for the paste, and the rest is typed
    /// around it.
    async fn fake_input_stretches(&self, text: &str) -> Vec<TextStretch> {
        let owned = self.ensure_wayland_keymap_owner().await;
        let st = self.state.lock();
        let owner = st.wl_keymap_owner.as_ref().filter(|_| owned);
        let resolves = |k: u32| owner.is_some_and(|o| o.resolves(k));
        let mut stretches: Vec<TextStretch> = Vec::new();
        for ch in text.chars() {
            let keysyms = match layout_text_keysym(ch) {
                // Typed as nothing, in whichever stretch it falls.
                None => {
                    match stretches.last_mut() {
                        Some(last) => last.text.push(ch),
                        None => stretches.push(TextStretch {
                            text: ch.to_string(),
                            keysyms: Some(Vec::new()),
                        }),
                    }
                    continue;
                }
                Some(keysym) if resolves(keysym) => Some(vec![keysym]),
                Some(keysym) => match lower_case_keysym(keysym).filter(|l| resolves(*l)) {
                    Some(lower) => Some(vec![KEYSYM_CAPS_LOCK, lower, KEYSYM_CAPS_LOCK]),
                    None => dead_key_keysyms(ch, resolves).map(Vec::from),
                },
            };
            match (keysyms, stretches.last_mut()) {
                (
                    Some(keys),
                    Some(TextStretch {
                        text,
                        keysyms: Some(run),
                    }),
                ) => {
                    text.push(ch);
                    run.extend(keys);
                }
                (
                    None,
                    Some(TextStretch {
                        text,
                        keysyms: None,
                    }),
                ) => text.push(ch),
                (keysyms, _) => stretches.push(TextStretch {
                    text: ch.to_string(),
                    keysyms,
                }),
            }
        }
        stretches
    }

    /// Type `text` with the keys and dead keys of the host's own layout, all of it or none;
    /// whether it was. For a host that neither has its keymap set nor takes keysyms of text
    /// (Mutter before 50, a portal's session), and none under a held Ctrl, Alt or Super, which
    /// would make shortcuts of it; with [`InputConfig::physical_keys`] for every host, what has
    /// no key left out.
    async fn type_with_host_keys(&self, text: &str) -> bool {
        if !self.keys_on_host().await {
            return false;
        }
        if !self.cfg.physical_keys {
            let spelled = {
                let st = self.state.lock();
                !st.action_held() && st.wl_keymap_owner.as_ref().is_some_and(|o| o.spells(text))
            };
            if !spelled || self.host_type_text("").await.is_ok() || self.fake_input_ready().await {
                return false;
            }
        }
        let mut st = self.state.lock();
        let neutralize = !st.action_held();
        st.wl_keymap_owner
            .as_mut()
            .is_some_and(|owner| match owner.type_text(text, neutralize) {
                Ok(typed) => typed,
                Err(e) => {
                    debug!(target: "input", "text not typed with the host's keys: {e}");
                    false
                }
            })
    }

    /// Whether KWin's fake input types keysyms right now: an empty batch through it, which
    /// presses nothing.
    async fn fake_input_ready(&self) -> bool {
        let Some(seat) = self.seat.clone() else {
            return false;
        };
        tokio::task::spawn_blocking(move || seat.type_keysyms_fake_input(Vec::new()))
            .await
            .is_ok_and(|typed| typed.is_ok())
    }

    /// Type `text` on the host of a host capture through its keymap, in order with the keys
    /// sent before it; `Error::Unavailable` where the host takes no text that way, and with
    /// [`InputConfig::physical_keys`], which leaves every keymap as the user set it.
    async fn host_type_text(&self, text: &str) -> Result<(), pixelflux::Error> {
        if self.cfg.physical_keys {
            return Err(pixelflux::Error::Unavailable("physical keys".into()));
        }
        let Some(seat) = self.seat.clone() else {
            return Err(pixelflux::Error::Unavailable("no compositor seat".into()));
        };
        let text = text.to_string();
        tokio::task::spawn_blocking(move || seat.type_text_host(text))
            .await
            .unwrap_or_else(|e| Err(pixelflux::Error::Capture(e.to_string())))
    }

    /// The fake-input rung: `keysyms` through the app compositor's `org_kde_kwin_fake_input`
    /// (KWin from version 6), with the Shift and AltGr the client holds released around them,
    /// since KWin gives each keysym the level it needs and a held Shift would move the lower
    /// case of a Caps Lock letter onto another level. A Caps Lock the seat holds locked already
    /// gives that lower case its capital alone. `Error::Unavailable` when nothing was typed
    /// and the next rung should run.
    async fn fake_input_type(&self, mut keysyms: Vec<u32>) -> Result<(), pixelflux::Error> {
        let Some(seat) = self.seat.clone() else {
            return Err(pixelflux::Error::Unavailable("no compositor seat".into()));
        };
        let lifted = if self.ensure_wayland_keymap_owner().await {
            let mut st = self.state.lock();
            st.wl_keymap_owner
                .as_mut()
                .and_then(|o| o.lift_level_mods().ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let typed = tokio::task::spawn_blocking(move || {
            if keysyms.contains(&KEYSYM_CAPS_LOCK)
                && seat
                    .get_keyboard_state()
                    .is_ok_and(|(_, mods)| mods & CAPS_LOCKED != 0)
            {
                keysyms.retain(|k| *k != KEYSYM_CAPS_LOCK);
            }
            seat.type_keysyms_fake_input(keysyms)
        })
        .await
        .unwrap_or_else(|e| Err(pixelflux::Error::Capture(e.to_string())));
        if !lifted.is_empty()
            && let Some(Err(e)) = self
                .state
                .lock()
                .wl_keymap_owner
                .as_mut()
                .map(|o| o.restore_level_mods(&lifted))
        {
            debug!(target: "input", "held modifiers not restored after fake-input keysyms: {e}");
        }
        typed
    }

    /// The paste rung, through the clipboard: the last resort on a compositor with neither
    /// `zwp_virtual_keyboard` nor KWin's keysym fake input, and between the stretches KWin's
    /// fake input types for what its keymap cannot spell. The chord rides this handler's own
    /// keys.
    async fn inject_text_via_clipboard(self: &Arc<Self>, text: &str) -> Pasted {
        let keys = PasteChord(self.clone());
        self.clipboard().paste_text(text, &keys).await
    }

    /// The compositor's real socket name: the running backend is authoritative, the process
    /// env is next, then the socket the compositor was asked for; empty where none says.
    fn wayland_display_name(&self) -> String {
        #[cfg(target_os = "linux")]
        if let Some(name) = pixelflux::wayland_display_name()
            && !name.is_empty()
        {
            return name;
        }
        std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|n| !n.is_empty())
            .or_else(|| self.cfg.wayland_socket.clone())
            .unwrap_or_default()
    }

    /// Socket of the compositor applications run under, the target for input injection and the
    /// clipboard. It equals the capture compositor for a plain pixelflux session, but a nested
    /// session that pixelflux captures owns the apps on its own socket, so input and clipboard
    /// aimed at the capture compositor never reach them. Resolution order: the explicit
    /// `app_wayland_display` setting; else the single other live `wayland-*` socket in
    /// `XDG_RUNTIME_DIR` besides the capture compositor's (a numbered `wayland-<N>` over a
    /// differently named relay); else the capture socket. With no capture socket known there is
    /// nothing to tell a nested compositor from, so nothing is detected. A distinct result is cached
    /// permanently; the capture fallback is negative-cached on a short backoff starting at
    /// `APP_WL_NEGCACHE_INITIAL` (100 ms) and doubling to `APP_WL_NEGCACHE_MAX` (2 s), so a nested
    /// compositor that starts right after the capture socket is picked up quickly without relisting
    /// per call once a plain session has settled.
    pub fn app_wayland_display(&self) -> String {
        let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
        self.app_wayland_display_in(&runtime)
    }

    /// [`Self::app_wayland_display`] scanning `runtime` when auto-detecting a nested compositor.
    pub(crate) fn app_wayland_display_in(&self, runtime: &str) -> String {
        let prev_negcache_at = {
            let st = self.state.lock();
            if let Some(cached) = &st.app_wl_cached {
                return cached.clone();
            }
            if let (Some(neg), Some(at)) = (&st.app_wl_negcache, st.app_wl_negcache_at)
                && at.elapsed() < st.app_wl_negcache_ttl
            {
                return neg.clone();
            }
            st.app_wl_negcache_at
        };
        let capture = self.wayland_display_name();
        let override_ = self.cfg.app_wayland_display.trim();
        if override_ == "none" {
            return capture;
        }
        if !override_.is_empty() {
            return self.adopt_app_wl_display(override_, &capture, "configured");
        }
        if capture.is_empty() {
            return capture;
        }
        let resolved = detect_app_compositor_in(runtime, &capture);
        if let Some(resolved) = resolved
            && resolved != capture
        {
            return self.adopt_app_wl_display(&resolved, &capture, "auto-detected");
        }
        let mut st = self.state.lock();
        if let Some(cached) = &st.app_wl_cached {
            return cached.clone();
        }
        // Only advance the backoff once per expired probe window so concurrent callers do not
        // double the TTL multiple times for the same miss.
        if st.app_wl_negcache_at == prev_negcache_at {
            let next_ttl = if st.app_wl_negcache.is_some() {
                st.app_wl_negcache_ttl
                    .saturating_mul(2)
                    .min(APP_WL_NEGCACHE_MAX)
            } else {
                APP_WL_NEGCACHE_INITIAL
            };
            st.app_wl_negcache = Some(capture.clone());
            st.app_wl_negcache_at = Some(Instant::now());
            st.app_wl_negcache_ttl = next_ttl;
        }
        capture
    }

    /// Cache the resolved app compositor and, when it is distinct from the capture compositor,
    /// hand it to pixelflux so its Computer-Use backend targets the same session, and tell the
    /// transport.
    fn adopt_app_wl_display(&self, resolved: &str, capture: &str, how: &str) -> String {
        let separate = resolved != capture;
        {
            let mut st = self.state.lock();
            if st.app_wl_cached.as_deref() == Some(resolved) {
                return resolved.to_string();
            }
            st.app_wl_cached = Some(resolved.to_string());
            st.app_wl_negcache = None;
            st.app_wl_negcache_at = None;
            st.app_wl_negcache_ttl = APP_WL_NEGCACHE_INITIAL;
            st.app_wl_is_separate = separate;
        }
        if separate {
            info!(target: "input", "Wayland app compositor '{resolved}' ({how}); routing input + clipboard there, capture stays on '{capture}'.");
            if let Some(seat) = &self.seat {
                seat.set_app_wayland_display(resolved.to_string());
            }
            self.host.app_compositor_adopted(resolved);
            self.clipboard().notify_app_compositor();
            if let Some(me) = self.me.upgrade()
                && tokio::runtime::Handle::try_current().is_ok()
            {
                me.schedule_seat_layout_restore();
            }
        }
        resolved.to_string()
    }

    /// Drop the cached app-compositor resolution so the next call re-detects it: a nested
    /// compositor that died or restarted on a different socket name.
    pub fn invalidate_app_wl_display(&self) {
        let cached = {
            let mut st = self.state.lock();
            let cached = st.app_wl_cached.take();
            st.app_wl_is_separate = false;
            st.app_wl_negcache = None;
            st.app_wl_negcache_at = None;
            st.app_wl_negcache_ttl = APP_WL_NEGCACHE_INITIAL;
            cached
        };
        if let (Some(cached), Some(seat)) = (cached, &self.seat) {
            seat.clipboard_unwatch_app(cached);
        }
    }

    /// True when apps live under a compositor distinct from pixelflux's own, so pixelflux's
    /// keymap overlay and its selection never reach them. Resolves (throttled) then reads the
    /// cached flag, so it costs no per-call work once settled.
    pub fn has_separate_app_compositor(&self) -> bool {
        if !self.cfg.is_wayland {
            return false;
        }
        self.app_wayland_display();
        self.state.lock().app_wl_is_separate
    }

    /// Release every held key and modifier and normalize a stuck Caps Lock.
    ///
    /// Runs on a client `kr` (blur or visibility loss), at connect, and when a client holding
    /// input departs, on both backends: the client resolves letter case itself, so an engaged
    /// Lock modifier on the server would invert every letter it types. On Wayland every key
    /// goes through the serialized keyboard worker, so the reset is queued behind the key work
    /// in flight like a client `kr` is (a press still queued behind a text batch would otherwise
    /// land after the reset, untracked and held for good); it runs in place only when no worker
    /// is draining the queue.
    ///
    /// On X11 every still-held key is released, not just the modifier and hotkey list: once
    /// `pressed_keys` is cleared the stale sweep (the only other releaser) never runs for them,
    /// so a held 'w' in a game would stay pressed forever. Atomically-typed keys were never
    /// physically held and are skipped; translated (Cyrillic) keys go through the translation
    /// so the injected QWERTY key comes up. Caps Lock is not forwarded from the browser, but a
    /// prior session or the desktop's own startup can leave Lock engaged, so it is toggled off.
    pub async fn reset_keyboard(self: &Arc<Self>) {
        if self.cfg.is_wayland {
            let worker_running = self
                .state
                .lock()
                .wl_worker
                .as_ref()
                .is_some_and(|w| !w.is_finished());
            if !worker_running {
                self.reset_keyboard_wayland().await;
                return;
            }
            let (tx, rx) = oneshot::channel();
            self.enqueue(KeyItem::Kr(Some(tx)));
            if tokio::time::timeout(WL_RESET_WAIT, rx).await.is_ok() {
                return;
            }
            if self
                .state
                .lock()
                .wl_worker
                .as_ref()
                .is_none_or(|w| w.is_finished())
            {
                // The worker died with the reset queued; nothing else injects now.
                self.reset_keyboard_wayland().await;
            } else {
                warn!(target: "input", "Keyboard reset still queued behind pending key work.");
            }
            return;
        }
        let Some(x) = self.x() else {
            warn!(target: "input", "Cannot reset keyboard, X display or keyboard controller not available.");
            return;
        };
        debug!(target: "input", "Resetting keyboard modifiers.");
        // Ctrl, Shift, Alt, AltGr, Meta, Super, Hyper (the client maps the Meta/Windows key to
        // Super), f, F, m, M, and Escape.
        let keys = [
            65507u32, 65505, 65513, 65027, 65508, 65506, 65514, 65511, 65512, 65515, 65516, 65517,
            65518, 102, 70, 109, 77, 65307,
        ];
        for k in keys {
            self.send_keypress(k, false, None).await;
        }
        let (held, translated) = {
            let st = self.state.lock();
            let held: Vec<u32> = st
                .pressed_keys
                .keys()
                .copied()
                .filter(|k| !st.atomically_typed_keys.contains(k))
                .collect();
            (held, st.translated_keys.iter().copied().collect::<Vec<_>>())
        };
        for k in held {
            self.send_keypress(k, false, None).await;
        }
        for k in translated {
            self.send_keypress(k, false, None).await;
        }
        x.send(|s| {
            // X LockMask is bit 1 of the pointer query's modifier mask.
            if let Ok((_, _, mask)) = s.link().query_pointer()
                && mask & 0x2 != 0
            {
                let caps = s.link().keysym_to_keycode(KEYSYM_CAPS_LOCK);
                if caps != 0 {
                    s.link().fake_key(caps, true);
                    s.link().fake_key(caps, false);
                    s.link().flush();
                }
            }
            // Every key is up, so a group lock goes back at once, not after its linger.
            s.keyboard.release_group_lock();
        });
        let mut st = self.state.lock();
        st.active_modifiers.clear();
        st.active_shortcut_modifiers.clear();
        st.atomically_typed_keys.clear();
        st.translated_keys.clear();
        // Or the stale sweep would auto-release keys the reset just cleared.
        st.pressed_keys.clear();
        st.reaped_atomic_keys.clear();
        st.key_repeat_state.clear();
        st.key_suspended.clear();
    }

    /// The Wayland reset itself; see `reset_keyboard` for when it runs. Caps Lock is read back
    /// through `get_keyboard_state`, a compositor round trip answered by the thread that also
    /// renders, so it waits off the runtime, and toggled off with a virtual Caps_Lock tap.
    pub(crate) async fn reset_keyboard_wayland(self: &Arc<Self>) {
        if self.seat.is_some() {
            let modifiers = [
                65507u32, 65505, 65513, 65508, 65506, 65514, 65027, 65511, 65512, 65515, 65516,
                65517, 65518,
            ];
            // A stale owner (rebuild backing off) still knows what is down.
            let _ = self.ensure_wayland_keymap_owner().await;
            let mut st = self.state.lock();
            if let Some(owner) = st.wl_keymap_owner.as_mut() {
                for k in modifiers {
                    let _ = owner.release(k);
                }
                owner.reset();
            }
        }
        let (translated, held) = {
            let st = self.state.lock();
            let held: Vec<u32> = st
                .pressed_keys
                .keys()
                .copied()
                .filter(|k| !st.atomically_typed_keys.contains(k))
                .collect();
            (st.translated_keys.iter().copied().collect::<Vec<_>>(), held)
        };
        for k in translated {
            self.send_keypress(k, false, None).await;
        }
        for k in held {
            self.send_keypress(k, false, None).await;
        }
        {
            let mut st = self.state.lock();
            st.active_modifiers.clear();
            st.active_shortcut_modifiers.clear();
            st.atomically_typed_keys.clear();
            st.translated_keys.clear();
            st.pressed_keys.clear();
            st.reaped_atomic_keys.clear();
        }
        if let Some(seat) = self.seat.clone() {
            let state = tokio::task::spawn_blocking(move || seat.get_keyboard_state()).await;
            match state {
                Ok(Ok((_, mods))) if mods & CAPS_LOCKED != 0 => {
                    if self.ensure_wayland_keymap_owner().await {
                        if let Some(owner) = self.state.lock().wl_keymap_owner.as_mut() {
                            let _ = owner.press(KEYSYM_CAPS_LOCK, false);
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        if let Some(owner) = self.state.lock().wl_keymap_owner.as_mut() {
                            let _ = owner.release(KEYSYM_CAPS_LOCK);
                        }
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    debug!(target: "input", "Wayland caps-lock normalization skipped: {e}")
                }
                Err(e) => debug!(target: "input", "Wayland caps-lock normalization skipped: {e}"),
            }
        }
    }

    /// Auto-release keys whose heartbeats stopped, so no key stays stuck held when a key-up is lost to congestion or the client vanishes without a
    /// transport close. On Wayland a release rides the serialized keyboard queue. X11 injection
    /// is not queue-serialized, so the modifier and atomic state discard is deferred until
    /// after the release and a concurrent `kd` is checked for on both sides of the await: the
    /// keysym is popped first, so a non-None entry means a `kd` re-pressed it and already
    /// injected its own keydown, and the sweep then abandons its release (a second down would
    /// double-press) and leaves that `kd`'s state intact.
    pub(crate) async fn key_stale_sweep(self: &Arc<Self>) {
        let stale: Vec<u32> = {
            let st = self.state.lock();
            let now = Instant::now();
            st.pressed_keys
                .iter()
                .filter(|(_, seen)| now.duration_since(**seen) > KEY_STALE_WINDOW)
                .map(|(k, _)| *k)
                .collect()
        };
        for keysym in stale {
            let release = {
                let mut st = self.state.lock();
                // A heartbeat or re-press during a prior await may have refreshed this key.
                match st.pressed_keys.get(&keysym) {
                    Some(seen) if seen.elapsed() <= KEY_STALE_WINDOW => continue,
                    None => continue,
                    Some(_) => {}
                }
                let was_atomic = st.atomically_typed_keys.contains(&keysym);
                st.pressed_keys.remove(&keysym);
                st.disarm_repeat(keysym);
                warn!(target: "input", "Auto-releasing {} (heartbeat lost).", keysyms::kind(keysym));
                if st.key_suspended.remove(&keysym).is_some() {
                    continue;
                }
                // An atomically-typed key was never physically held on X11.
                if was_atomic && !self.cfg.is_wayland {
                    st.atomically_typed_keys.remove(&keysym);
                    if st.reaped_atomic_keys.len() < MAX_PRESSED_KEYS {
                        st.reaped_atomic_keys.insert(keysym);
                    }
                    continue;
                }
                if self.cfg.is_wayland {
                    st.active_modifiers.remove(&keysym);
                    st.atomically_typed_keys.remove(&keysym);
                    false
                } else {
                    true
                }
            };
            if !release {
                self.enqueue(KeyItem::Ku(keysym));
                continue;
            }
            if self.state.lock().pressed_keys.contains_key(&keysym) {
                // A kd raced us: it owns the key now.
                continue;
            }
            self.send_keypress(keysym, false, None).await;
            let mut st = self.state.lock();
            if st.pressed_keys.contains_key(&keysym) {
                // A kd raced the keyup await: leave its state intact.
                continue;
            }
            st.active_modifiers.remove(&keysym);
            st.atomically_typed_keys.remove(&keysym);
        }
    }

    /// Press or release `keysym` at the server, on the Wayland keyboard queue or by XTEST.
    async fn inject_held_key(self: &Arc<Self>, keysym: u32, down: bool) {
        if self.cfg.is_wayland {
            self.enqueue(if down {
                KeyItem::Kd(keysym)
            } else {
                KeyItem::Ku(keysym)
            });
        } else {
            self.send_keypress(keysym, down, None).await;
        }
    }

    /// One tick of X11 server-side key auto-repeat for held keys.
    ///
    /// XTEST presses do not trigger the X server's native auto-repeat, so without this a held
    /// key types a single character: the most recently pressed still-held repeatable key is
    /// re-emitted at the repeat interval after the initial delay, exactly like a physical
    /// keyboard, where only the last key pressed repeats and releasing it resumes the
    /// previously held one. Modifiers are never armed, so the repeated key carries whatever
    /// modifiers are held (Shift+Arrow, Ctrl+Backspace, Ctrl+Z all repeat like native);
    /// atomically typed keys (digits, punctuation) repeat as a self-contained XTEST press and
    /// release at their shift level, falling to the `co,end` path when they have no keycode in
    /// the layout. Repeats are KeyPress only, matching X11 detectable auto-repeat, so state
    /// based games keep the key held with no stutter. Repeat pauses while the key's heartbeats
    /// have stopped (stalled stream, hidden tab), bounding run-on to the grace rather than the
    /// stale window. The X server repeats a held key itself (an XTEST press included), and a
    /// Wayland app does, so on both a key whose heartbeats have stopped is let go at the server
    /// before its first repeat is due, and pressed again when one arrives; that is all the tick
    /// does on Wayland.
    pub(crate) async fn key_repeat_tick(self: &Arc<Self>) {
        let now = Instant::now();
        let resume: Vec<u32> = {
            let mut st = self.state.lock();
            let resume: Vec<u32> = st
                .key_suspended
                .iter()
                .filter(|(k, (_, live))| {
                    live.is_some_and(|l| now.duration_since(l) >= KEY_REPEAT_TICK)
                        && st.pressed_keys.contains_key(*k)
                })
                .map(|(k, _)| *k)
                .collect();
            for k in &resume {
                st.key_suspended.remove(k);
            }
            resume
        };
        for k in resume {
            self.inject_held_key(k, true).await;
        }
        let suspend: Vec<u32> = {
            let mut st = self.state.lock();
            let suspend: Vec<u32> = st
                .pressed_keys
                .iter()
                .filter(|(k, seen)| {
                    now.duration_since(**seen) > KEY_REPEAT_HEARTBEAT_GRACE
                        && !st.key_suspended.contains_key(*k)
                        && !is_modifier(**k)
                        && !st.atomically_typed_keys.contains(*k)
                })
                .map(|(k, _)| *k)
                .collect();
            for k in &suspend {
                st.key_suspended.insert(*k, (None, None));
            }
            suspend
        };
        for k in suspend {
            self.inject_held_key(k, false).await;
        }
        let (keysym, atomic, held) = {
            let mut st = self.state.lock();
            if !st.key_repeat_enabled || st.key_repeat_state.is_empty() {
                return;
            }
            // Keys released or reaped since arming: never inject a down after the key-up.
            let pressed = st.pressed_keys.clone();
            st.key_repeat_state.retain(|(k, _)| pressed.contains_key(k));
            let Some((keysym, due)) = st.key_repeat_state.last().copied() else {
                return;
            };
            let now = Instant::now();
            if now < due {
                return;
            }
            match st.pressed_keys.get(&keysym) {
                Some(seen) if now.duration_since(*seen) <= KEY_REPEAT_HEARTBEAT_GRACE => {}
                _ => return,
            }
            (
                keysym,
                st.atomically_typed_keys.contains(&keysym),
                st.held_level_mods(),
            )
        };
        if atomic {
            let mut injected = false;
            if let Some(x) = self.x() {
                match x
                    .call(move |s| {
                        s.keyboard
                            .press(keysym, false, &held)
                            .and_then(|_| s.keyboard.release(keysym))
                    })
                    .await
                {
                    Some(Ok(())) => injected = true,
                    Some(Err(e)) => {
                        debug!(target: "input", "XTEST atomic repeat failed for {}; falling back: {e}", keysyms::kind(keysym))
                    }
                    None => self.reconnect_x(),
                }
            }
            if !injected && let Some(ch) = char::from_u32(printable_codepoint(keysym)) {
                self.dispatch(&format!("co,end,{ch}"), crate::core::PRIMARY_DISPLAY, None)
                    .await;
            }
        } else {
            self.send_keypress(keysym, true, None).await;
        }
        let mut st = self.state.lock();
        // A `ku` during the await released the key; the extra down is healed by the real
        // key-up or the stale sweep.
        if st.pressed_keys.contains_key(&keysym) {
            let at = Instant::now() + st.key_repeat_interval;
            st.arm_repeat(keysym, at);
        } else {
            st.disarm_repeat(keysym);
        }
    }

    /// Release every pointer button still held server-side, and take a pen out of the tablet's
    /// range and the fingers off the touchscreen: a client that dies mid-drag never sends the mask
    /// with the button cleared, so the desktop would keep the drag alive until some future client
    /// happens to diff the bit away. The releases ride the normal mask-diff loop, so X11 and
    /// Wayland both heal; the zero-delta relative move leaves the pointer where it is and injects
    /// no motion.
    pub async fn release_mouse_buttons(self: &Arc<Self>) {
        self.release_pen(None);
        self.release_touch(None);
        if self.state.lock().pointer.button_mask == 0 {
            return;
        }
        self.send_mouse(0, 0, 0, 0, true, crate::core::PRIMARY_DISPLAY)
            .await;
    }

    /// One-shot fetch of the current X cursor as a client message, for seeding a newly connected
    /// client; None when unavailable, on Wayland and Windows, or for another machine's, which come
    /// with the picture.
    pub async fn current_cursor(self: &Arc<Self>) -> Option<CursorMessage> {
        let with_picture = cfg!(windows) || self.cfg.is_wayland || self.cfg.remote.is_some();
        if with_picture || !self.cfg.enable_cursors {
            return None;
        }
        let x = self.x()?;
        let image = match x.call(|s| s.link().cursor_image()).await {
            Some(Ok(image)) => image,
            Some(Err(e)) => {
                warn!(target: "input", "exception from fetching current cursor image: {e}");
                return None;
            }
            None => {
                self.reconnect_x();
                return None;
            }
        };
        let mut st = self.state.lock();
        let cap = st.cursor_size_cap;
        let debug_log = self.cfg.cursor_debug;
        Some(st.cursor_encoder.encode(&image, cap, debug_log))
    }

    /// A cursor pixelflux reported: forward it to the clients.
    pub fn cursor_changed(&self, cursor: &CursorMessage) {
        self.host.send_cursor(cursor);
    }

    /// The detected desktop DPI and the cursor delivery cap it set.
    pub fn cursor_metrics(&self) -> (f64, u32) {
        let st = self.state.lock();
        (st.system_dpi, st.cursor_size_cap)
    }

    /// Note a ping just sent, so the next `pong` measures the round trip.
    pub fn note_ping_sent(&self) {
        self.state.lock().ping_start = Some(Instant::now());
    }

    /// Whether the X server reads kernel input devices itself, as a desktop host's Xorg does
    /// through udev hotplug: a keyboard or pointer published to the kernel there is read
    /// straight back into the session the injection already reaches, and every event arrives
    /// twice. Xvfb and the images' Xorg, hotplug off, list none.
    pub async fn display_reads_kernel_input(&self) -> bool {
        match self.x() {
            Some(x) => x
                .call(|s| s.link().reads_kernel_input())
                .await
                .unwrap_or(false),
            None => false,
        }
    }

    /// Where the session's applications run. X11 backend: the server's own `DISPLAY`. Wayland
    /// backend: apps under a nested session compositor use its socket and the Xwayland it
    /// spawned (the one live X server; `$DISPLAY` when that is live); with no nested compositor
    /// a rootful Xwayland on `$DISPLAY` hosts an X11 desktop, whose apps are X clients and must
    /// not be offered the capture compositor's socket, which would take them out of the desktop
    /// as fullscreen toplevels. The server on `$DISPLAY` counts only when it is that Xwayland,
    /// not a leftover Xvfb or Xorg holding the number; otherwise the apps are Wayland clients of
    /// the capture compositor itself. Blocking.
    pub fn app_session(&self) -> AppSession {
        self.app_session_on(
            std::env::var("DISPLAY")
                .ok()
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty()),
        )
    }

    /// `app_session` for the server's `DISPLAY` as given.
    pub(crate) fn app_session_on(&self, env_display: Option<String>) -> AppSession {
        if !self.cfg.is_wayland {
            return AppSession {
                x11_display: env_display,
                wayland_display: None,
                kind: "x11",
            };
        }
        let wayland = self.app_wayland_display();
        if Dispatcher::has_separate_app_compositor(self) {
            let live = live_x_displays();
            let x11 = env_display
                .filter(|d| live.contains(d))
                .or_else(|| live.first().cloned());
            return AppSession {
                x11_display: x11,
                wayland_display: Some(wayland),
                kind: "wayland",
            };
        }
        if let Some(display) = env_display
            && crate::clipboard::x11::display_live(&display)
            && crate::clipboard::x11::display_is_xwayland(&display)
        {
            return AppSession {
                x11_display: Some(display),
                wayland_display: None,
                kind: "x11",
            };
        }
        AppSession {
            x11_display: None,
            wayland_display: Some(wayland),
            kind: "wayland",
        }
    }

    /// Send a command notice (`command_error`, `command_done`, `apps_installed`) to the
    /// connection that asked, or to everyone with None.
    pub fn send_command_status(&self, action: &str, conn: Option<ConnId>) {
        self.host.send_system_action(conn, action);
    }

    /// Launch a client's command in the session's environment and report how it ended to the
    /// connection that asked (`command` module).
    pub(crate) async fn launch_command(&self, command: String, conn: Option<ConnId>) {
        let Some(me) = self.me.upgrade() else { return };
        let Some(env) = self.session_launch_env().await else {
            self.send_command_status(&format!("command_error,failed to launch: {command}"), conn);
            return;
        };
        let echoed = command.clone();
        run_client_command(command, env, move |outcome| match outcome {
            CommandOutcome::Done => {
                me.send_command_status(&format!("command_done,{echoed}"), conn);
            }
            CommandOutcome::Error(text) => {
                me.send_command_status(&format!("command_error,{text}"), conn)
            }
        })
        .await;
    }

    /// The environment a command or an apps job runs in, with the apps repository where the
    /// runner reads it. Under the window manager it is the one the manager starts every program
    /// in ([`crate::wm::launch_env`]), so a launch from here matches one from the shell or a
    /// menu; without one, the session's display and bus are found (`SessionEnvCache`), which
    /// reads the display sockets and walks `/proc`, so that runs off the runtime.
    async fn session_launch_env(&self) -> Option<HashMap<String, String>> {
        let repo = crate::settings::settings().apps_repo_path();
        if let Some(mut env) = crate::wm::launch_env() {
            if repo.is_empty() {
                env.remove("PA_REPO_FOLDER");
            } else {
                env.insert("PA_REPO_FOLDER".into(), repo);
            }
            return Some(env);
        }
        let me = self.me.upgrade()?;
        let env = tokio::task::spawn_blocking(move || {
            let session = me.app_session();
            let repo = crate::settings::settings().apps_repo_path();
            me.state.lock().session_env.launch_env(&session, &repo)
        })
        .await;
        match env {
            Ok(env) => Some(env),
            Err(e) => {
                error!(target: "input", "Failed to prepare the session environment: {e}");
                None
            }
        }
    }

    /// The session bus the session's applications are on, found as a command's is
    /// ([`Self::session_launch_env`]).
    #[cfg(target_os = "linux")]
    pub(crate) async fn session_bus(&self) -> Option<String> {
        self.session_launch_env()
            .await?
            .remove("DBUS_SESSION_BUS_ADDRESS")
            .filter(|address| !address.is_empty())
    }

    /// `apps,<json>`: the apps panel's request, `{"op": ..., "app"?: ..., "id"?: ...}`.
    ///
    /// `install`, `remove`, and `update` queue a job (`app_jobs`) and `cancel` and `clear` act
    /// on one by its `id` (`clear` without one drops every finished job); each change is told to
    /// every page. `list` answers the page that asked with `apps_state`. `launch` starts the
    /// application the way its desktop entry does, through the runner's `run`, and reports a
    /// failure to the page that asked only within [`LAUNCH_FAILURE_WINDOW`]: an application
    /// that ran and later exited nonzero is its own lifecycle, not a failed launch. An
    /// application name is checked before anything runs and reaches the runner as an argument,
    /// never through a shell.
    pub(crate) async fn apps_request(&self, body: &str, conn: Option<ConnId>) {
        let Ok(request) = serde_json::from_str::<serde_json::Value>(body) else {
            warn!(target: "input", "Rejecting an apps request that is not JSON");
            return;
        };
        let op = request.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let app = request.get("app").and_then(|v| v.as_str()).unwrap_or("");
        let id = request.get("id").and_then(|v| v.as_u64());
        match op {
            "list" => {
                let state = self.apps.state_action().await;
                self.send_command_status(&state, conn);
            }
            "launch" => {
                if !crate::session_screens::app_jobs::valid_app_name(app) {
                    warn!(target: "input", "Rejecting an app launch for an invalid name");
                    return;
                }
                let Some(me) = self.me.upgrade() else { return };
                let Some(env) = self.session_launch_env().await else {
                    return;
                };
                #[expect(
                    clippy::disallowed_methods,
                    reason = "the app runner, given a name valid_app_name took"
                )]
                let mut runner = tokio::process::Command::new(crate::session_screens::APP_RUNNER);
                runner.arg("run").arg(app);
                let command = format!("{} run {app}", crate::session_screens::APP_RUNNER);
                let started = Instant::now();
                run_watched(runner, command, env, move |outcome| {
                    if let CommandOutcome::Error(text) = outcome
                        && started.elapsed() < LAUNCH_FAILURE_WINDOW
                    {
                        me.send_command_status(&format!("command_error,{text}"), conn);
                    }
                })
                .await;
            }
            "cancel" => {
                if let Some(action) = id.and_then(|id| self.apps.jobs.cancel(id)) {
                    self.send_command_status(&action, None);
                }
            }
            "clear" => {
                if self.apps.jobs.clear(id) {
                    let state = self.apps.state_action().await;
                    self.send_command_status(&state, None);
                }
            }
            _ => {
                let Some(job_op) = JobOp::parse(op) else {
                    warn!(target: "input", "Rejecting an unknown apps request");
                    return;
                };
                match self.apps.queue(job_op, app) {
                    Ok(_) => {}
                    Err(Refused::BadName) => {
                        warn!(target: "input", "Rejecting an app {op} for an invalid name");
                    }
                    Err(Refused::Busy) => {
                        debug!(target: "input", "App {op} {app} not queued: a job for it is pending");
                    }
                    Err(Refused::Full) => {
                        warn!(target: "input", "App {op} {app} not queued: the apps queue is full");
                    }
                    Err(Refused::NoSession) => {
                        warn!(target: "input", "App {op} {app} not queued: no session runs jobs yet");
                    }
                }
            }
        }
    }

    /// The client `keyboardLayout` hint noted last.
    pub fn client_keyboard_layout(&self) -> Option<String> {
        self.state.lock().client_kb_layout.clone()
    }
}

/// The keysym of a text of one character.
fn lone_keysym(text: &str) -> Option<u32> {
    let mut keysyms = text.chars().filter_map(layout_text_keysym);
    keysyms.next().filter(|_| keysyms.next().is_none())
}

/// A stretch of a text batch for KWin's fake input ([`Dispatcher::fake_input_stretches`]).
struct TextStretch {
    text: String,
    /// The keysyms the fake input types `text` with; None where only the paste can.
    keysyms: Option<Vec<u32>>,
}

/// The paste chord's keys, on the handler's own injector.
struct PasteChord(Arc<Dispatcher>);

#[async_trait]
impl PasteKeys for PasteChord {
    async fn key(&self, keysym: u32, down: bool, neutralize: bool) {
        // True leaves the injector's own reading of the keysym, as any client key has.
        self.0
            .send_keypress(keysym, down, if neutralize { None } else { Some(false) })
            .await;
    }

    fn held_modifiers(&self) -> Vec<u32> {
        self.0
            .state
            .lock()
            .active_modifiers
            .iter()
            .copied()
            .collect()
    }

    fn modifier_held(&self, keysym: u32) -> bool {
        self.0.state.lock().active_modifiers.contains(&keysym)
    }
}

#[async_trait]
impl JobHost for Dispatcher {
    async fn job_env(&self) -> Option<HashMap<String, String>> {
        self.session_launch_env().await
    }

    fn broadcast(&self, action: &str) {
        self.send_command_status(action, None);
    }
}

impl AppCompositor for Dispatcher {
    fn app_wayland_display(&self) -> String {
        Dispatcher::app_wayland_display(self)
    }

    fn has_separate_app_compositor(&self) -> bool {
        Dispatcher::has_separate_app_compositor(self)
    }

    fn x11_session_display(&self) -> Option<String> {
        Session::x11_session_display(self)
    }

    fn system_dpi(&self) -> f64 {
        self.cursor_metrics().0
    }
}

impl Session for Dispatcher {
    /// Another machine's clipboard is reached as a compositor's is: through its capture.
    fn is_wayland(&self) -> bool {
        self.cfg.is_wayland || self.cfg.remote.is_some()
    }

    /// This host's X server, which is no part of a session that shows another machine.
    fn x11_display(&self) -> Option<String> {
        if self.cfg.remote.is_some() {
            return None;
        }
        std::env::var("DISPLAY")
            .ok()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
    }

    fn is_host_capture(&self) -> bool {
        self.cfg.host_capture
    }

    fn app_display(&self) -> String {
        self.app_wayland_display()
    }

    fn has_separate_app_compositor(&self) -> bool {
        Dispatcher::has_separate_app_compositor(self)
    }

    fn invalidate_app_display_if_dead(&self, display: &str) -> bool {
        if display.is_empty() {
            return false;
        }
        let path = if display.starts_with('/') {
            std::path::PathBuf::from(display)
        } else {
            std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap_or_default())
                .join(display)
        };
        if wl_socket_live(&path) {
            return false;
        }
        // An explicitly configured socket cannot auto-detect to anything else: tear down any
        // dead watch so the clipboard monitor retries arming it, without repeatedly dropping and
        // re-adopting the same configured display.
        if !self.cfg.app_wayland_display.trim().is_empty() {
            if let Some(seat) = &self.seat {
                seat.clipboard_unwatch_app(display.to_string());
            }
            return true;
        }
        info!(target: "input", "Wayland app compositor '{display}' no longer answers; re-detecting.");
        self.invalidate_app_wl_display();
        true
    }

    fn x11_session_adopted(&self) {
        self.host.session_screens_changed();
    }
}

/// Parse a `keyboardLayout` hint ("de", "ch(fr)") into `(layout, variant)`.
pub(crate) fn parse_layout_hint(hint: &str) -> Option<(String, String)> {
    let ok = |s: &str| {
        (1..=32).contains(&s.len())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_,- ".contains(c))
    };
    let (layout, variant) = match hint.find('(') {
        Some(open) => {
            let variant = hint[open + 1..].strip_suffix(')')?;
            (&hint[..open], variant)
        }
        None => (hint, ""),
    };
    if !ok(layout) || (!variant.is_empty() && !ok(variant)) {
        return None;
    }
    Some((layout.trim().to_string(), variant.trim().to_string()))
}

/// `detect_app_compositor_in` scans the runtime directory given for the other live `wayland-*`
/// socket besides `capture`; `None` where it is not an absolute path free of `..`.
pub(crate) fn detect_app_compositor_in(runtime: &str, capture: &str) -> Option<String> {
    let cap_base = std::path::Path::new(capture)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(capture)
        .to_string();
    let runtime = std::path::Path::new(runtime);
    if !(runtime.is_absolute() && !runtime.components().any(|c| c == Component::ParentDir)) {
        return None;
    }
    let entries = std::fs::read_dir(runtime).ok()?;
    let mut others: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if !name.starts_with("wayland-") || name.ends_with(".lock") || name == cap_base {
                return None;
            }
            #[cfg(target_os = "linux")]
            let meta = std::fs::metadata(e.path()).ok()?;
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::FileTypeExt;
                if !meta.file_type().is_socket() {
                    return None;
                }
            }
            // A stale wayland-* file left by a dead compositor must not be adopted; it would
            // silently break clipboard and input.
            wl_socket_live(&e.path()).then_some(name)
        })
        .collect();
    others.sort();
    match others.len() {
        0 => None,
        1 => others.pop(),
        _ => {
            // `wayland-<N>` is a compositor; a differently named socket is a relay a session
            // listens on.
            let numbered: Vec<&String> = others
                .iter()
                .filter(|n| {
                    n["wayland-".len()..].chars().all(|c| c.is_ascii_digit())
                        && n.len() > "wayland-".len()
                })
                .collect();
            if numbered.len() == 1 {
                Some(numbered[0].clone())
            } else {
                warn!(target: "input", "Multiple candidate app-compositor sockets {others:?}; set app_wayland_display to choose. Using capture compositor.");
                None
            }
        }
    }
}

/// Whether a Wayland socket accepts a connection right now (rejecting a stale socket file with
/// no listener).
#[cfg(target_os = "linux")]
fn wl_socket_live(path: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// No compositor's socket on Windows.
#[cfg(windows)]
fn wl_socket_live(_path: &std::path::Path) -> bool {
    false
}

/// The `xdotool key` argument for a keysym the shim could not inject, and the character an
/// `xdotool type` of the plain character falls back to.
fn xdotool_key_arg(keysym: u32) -> Option<(String, Option<char>)> {
    if is_unicode_plane(keysym) {
        let cp = keysym & 0x00FF_FFFF;
        if cp > 0x10FFFF {
            return None;
        }
        return Some((format!("U{cp:04X}"), char::from_u32(cp)));
    }
    let (name, char_fallback) = match keysyms::keysym_name(keysym) {
        Some(name) => {
            let ch = if name.chars().count() == 1 {
                name.chars().next()
            } else {
                None
            };
            (name, ch)
        }
        None => {
            // Decoded, not treated as a codepoint: a keysym is a codepoint only in Latin-1.
            let ch = keysym_to_character(keysym)?;
            (ch.to_string(), Some(ch))
        }
    };
    let mut key_arg = name.clone();
    if let Some(ch) = char_fallback
        && name.chars().count() == 1
    {
        let code = ch as u32;
        if code >= 0x80 || (code == keysym && code != 0) {
            key_arg = format!("U{code:04X}");
        }
    } else if keysym == 0xA3 {
        key_arg = "sterling".to_string();
    }
    Some((
        key_arg,
        char_fallback.or(if keysym == 0xA3 { Some('£') } else { None }),
    ))
}

/// Run `xdotool <args>` to completion within `timeout`; Some(exit ok), None when it could not
/// be started.
#[expect(clippy::disallowed_methods, reason = "xdotool, a fixed program")]
pub(crate) async fn run_xdotool(args: &[&str], timeout: Duration) -> Option<bool> {
    let mut child = tokio::process::Command::new("xdotool")
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => Some(status.success()),
        Ok(Err(_)) => Some(false),
        Err(_) => {
            let _ = child.kill().await;
            Some(false)
        }
    }
}

/// The argument vector of the `co,end` xdotool fallback: the options end before the text, so a
/// payload starting with '-' is typed, not parsed.
pub fn xdotool_type_args(text: &str) -> Vec<String> {
    vec!["type".to_string(), "--".to_string(), text.to_string()]
}
