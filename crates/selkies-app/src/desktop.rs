/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Multi-window borderless `winit` desktop application host that draws with the graphics card and
//! falls back to the processor.
//!
//! [`run_desktop_app`] opens a borderless, resizable primary window (`1280x800` default,
//! `with_decorations(false)`) hosting [`FrontController`], [`ChromeState`], [`AudioEngine`], and
//! [`Gamepads`], and another borderless OS window for each display beside the primary
//! (`LaunchDisplay`). Each window is drawn by [`crate::gpu::Presenter`], the interface through
//! `SelkiesUi::draw_gpu()` with its full animations, or by `softbuffer` on the processor where the
//! system has no graphics card for it.
//! In Hub mode the floating top chrome bar stays disabled so the Hub's integrated client-side
//! decorations handle window controls while 8-edge borderless resizing stays active; in Streaming
//! mode the `10px` top-edge hover bar reveals a left-side `[Hub]` button, session title,
//! grab-hotkey badge, and window controls.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use selkies_client_core::ClientConfig;
use selkies_client_core::chop::ChopMask;
use selkies_client_core::decode::{Abilities, StillOverlayCompositor};
use selkies_client_core::display::{DisplayEvent, RemoteDisplay};
use selkies_client_core::input::keyboard::Habits;
use selkies_client_core::input::{
    MOUSE_BUTTON_MIDDLE, MOUSE_BUTTON_PRIMARY, MOUSE_BUTTON_SCROLL_DOWN, MOUSE_BUTTON_SCROLL_UP,
    MOUSE_BUTTON_SECONDARY, ModifierMask, encoder,
};
use selkies_client_core::monitors::{DisplayGeometry, PRIMARY_DISPLAY_ID, ViewportRect};
use selkies_ui::contract::Rect as UiRect;
use selkies_ui::contract::{DisplayMode, InputOwnership, UiShellId};
use selkies_ui::draw::CpuSurface;
use selkies_ui::input::{
    DisplayMetrics, KeyCode as UiKeyCode, Modifiers as UiModifiers, MouseButton as UiMouseButton,
    UiInput,
};
use selkies_ui::runtime::{CursorKind, HitResult};
use selkies_ui::state::HubTransitionKind;
use selkies_ui::state::ToastLevel;
use selkies_ui::state::{ModalKind, Unfinished};
use selkies_ui::theme::{ShellPalette, ThemeMode, Translucency};
use thiserror::Error;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{
    DeviceEvent, DeviceId, ElementState, Ime, KeyEvent, MouseButton as WinitMouseButton,
    MouseScrollDelta, Touch, TouchPhase, WindowEvent,
};
use winit::event_loop::{
    ActiveEventLoop, ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy,
};
use winit::keyboard::{Key, KeyCode as WinitKeyCode, ModifiersState, NamedKey, PhysicalKey};
#[cfg(target_os = "android")]
pub use winit::platform::android::activity::AndroidApp;
use winit::window::{
    CursorGrabMode, CursorIcon, CustomCursor, Fullscreen, Icon, ResizeDirection, Window,
    WindowAttributes, WindowId,
};

use crate::aids::{MediaKeys, Picker, Voice, Wanted, Wishes};
use crate::audio_io::AudioEngine;
use crate::awake::Awake;
use crate::bar_strut::{BarEdge, BarPointerEvent, BarReserve, BarStrut, split_crop_y};
use crate::canvas::{BarStripTarget, Canvas, Small};
use crate::chrome::{
    ChromeButton, ChromeClickAction, ChromeHit, ChromeState, ResizeEdge, RgbaImageRef,
    composite_frame,
};
use crate::clickthrough::ClickThrough;
use crate::front::{
    FrontController, FrontMode, Linked, RemoteCursorUpdate, SealSkinLaunchConfig, Seen,
    WindowAction, draw_over, rate_of,
};
use crate::gamepad_io::Gamepads;
use crate::gpu::{Presenter, VideoZoomState};
use crate::hold::Hold;
use crate::keys::{Does, Keys};
use crate::painter::{LatestPicture, Painter, Steps};
use crate::place::{self, WindowPlace};
use crate::seamless::SeamlessHost;
use crate::soft_keys::{self, Typed};
use crate::surface;
use crate::vault::{ClientVault, resolve_data_dir};

mod across;
mod apart;
mod beside;
mod due;
mod gaming;
pub(crate) mod hands;
mod pens;

/// Default logical width of the primary desktop window.
const DEFAULT_WINDOW_WIDTH: f64 = 1280.0;

/// Default logical height of the primary desktop window.
const DEFAULT_WINDOW_HEIGHT: f64 = 800.0;

/// The height of a line of text whose caret nobody told of, in logical pixels.
const LINE: f32 = 24.0;

/// How often the windows are asked whether they can be seen: not every system says it by itself.
const LOOK_INTERVAL: Duration = Duration::from_millis(250);

/// Clipboard poll cadence while streaming.
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(350);

/// Maximum number of decoded remote [`CustomCursor`] bitmaps retained in [`PrimaryWindow`]'s
/// handle cache before evicting.
const MAX_REMOTE_CURSOR_CACHE_ENTRIES: usize = 64;

/// Errors returned by [`run_desktop_app`].
#[derive(Debug, Error)]
pub enum DesktopError {
    /// Vault or controller initialization failed.
    #[error("application initialization failed: {0}")]
    Init(String),
    /// Creating or running the OS `winit` event loop failed.
    #[error("window event loop error: {0}")]
    EventLoop(String),
}

/// Launch configuration for [`run_desktop_app`].
#[derive(Clone, Debug, Default)]
pub struct DesktopLaunchConfig {
    /// Optional isolated configuration and vault directory (`--data-dir`).
    pub data_dir: Option<PathBuf>,
    /// Optional direct Selkies server configuration (`--connect` or `--open-url`).
    pub direct_connect: Option<ClientConfig>,
    /// Optional SealSkin launcher configuration (`--sealskin`).
    pub sealskin: Option<SealSkinLaunchConfig>,
    /// Whether where to connect comes from a link or a file, which the user is asked about first.
    pub linked: bool,
    /// Optional UI shell override (`--shell`).
    pub shell: Option<UiShellId>,
    /// Start the primary window directly in borderless fullscreen (`--fullscreen`).
    pub fullscreen: bool,
    /// Optional grab shortcut override (`--grab-shortcut`).
    pub grab_shortcut: Option<String>,
    /// Show the session's windows as windows of their own once connected (`--seamless`).
    pub seamless: bool,
}

/// Active presentation backend for the primary desktop window.
enum WindowRenderer {
    /// The graphics card, on a thread of its own.
    Canvas(Canvas<Presenter>),
    /// Pure-CPU `softbuffer` presentation fallback.
    Softbuffer(softbuffer::Surface<Arc<Window>, Arc<Window>>),
}

/// Deduplication identity for a custom remote cursor bitmap applied to a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteCursorKey {
    /// Server-provided non-zero cache handle.
    Handle(u64),
    /// Monotonic local identifier for unkeyed (`handle == 0`) cursor updates.
    Anon(u64),
}

/// Active cursor shape requested by the remote Selkies server.
#[derive(Clone, Debug, Default)]
enum ActiveRemoteCursor {
    /// Standard OS arrow cursor.
    #[default]
    Default,
    /// Hide the OS cursor while hovering over the remote stream.
    Hidden,
    /// Custom RGBA8 bitmap cursor received from the server.
    Custom {
        key: RemoteCursorKey,
        cursor: CustomCursor,
    },
}

/// Last cursor state actually applied to the primary `winit::Window`, used to avoid redundant
/// `set_cursor` / `set_cursor_visible` calls on every pointer move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppliedCursor {
    Icon(CursorIcon),
    Hidden,
    RemoteCustom(RemoteCursorKey),
}

/// Primary window state wrapping `winit::Window`, [`WindowRenderer`], and borderless chrome.
struct PrimaryWindow {
    window: Arc<Window>,
    renderer: WindowRenderer,
    /// Whether other windows cover it.
    covered: bool,
    chrome: ChromeState,
    ui_surface: Option<CpuSurface>,
    chrome_rgba: Vec<u8>,
    still_scratch: Vec<u8>,
    pointer_logical: (f32, f32),
    /// Where a button last went down.
    pressed_at: (f32, f32),
    mouse_buttons: u32,
    modifiers: ModifiersState,
    cursor_grabbed: bool,
    active_remote_cursor: ActiveRemoteCursor,
    remote_cursor_cache: HashMap<u64, CustomCursor>,
    applied_cursor: Option<AppliedCursor>,
    next_custom_cursor_id: u64,
    click_through: ClickThrough,
    bar_strut: BarStrut,
    last_active_split: Option<(BarEdge, u32)>,
    last_bar_strip: Option<(BarEdge, u32)>,
}

impl PrimaryWindow {
    /// Returns `true` when this window is driven by the hardware OpenGL presenter.
    const fn is_gpu(&self) -> bool {
        !matches!(self.renderer, WindowRenderer::Softbuffer(_))
    }

    fn apply_icon_cursor(&mut self, icon: CursorIcon) {
        apply_icon_cursor(&self.window, &mut self.applied_cursor, icon);
    }

    /// Applies [`Self::active_remote_cursor`] while the pointer hovers over the remote stream.
    fn apply_remote_cursor(&mut self) {
        let applied = &mut self.applied_cursor;
        apply_remote_cursor(&self.window, applied, &self.active_remote_cursor);
    }
}

/// Applies a standard `CursorIcon` and ensures OS cursor visibility, skipping redundant calls.
fn apply_icon_cursor(window: &Window, applied: &mut Option<AppliedCursor>, icon: CursorIcon) {
    let target = AppliedCursor::Icon(icon);
    if *applied == Some(target) {
        return;
    }
    if matches!(*applied, Some(AppliedCursor::Hidden) | None) {
        window.set_cursor_visible(true);
    }
    window.set_cursor(icon);
    *applied = Some(target);
}

fn apply_remote_cursor(
    window: &Window,
    applied: &mut Option<AppliedCursor>,
    remote: &ActiveRemoteCursor,
) {
    match remote {
        ActiveRemoteCursor::Default => apply_icon_cursor(window, applied, CursorIcon::Default),
        ActiveRemoteCursor::Hidden => {
            if *applied != Some(AppliedCursor::Hidden) {
                window.set_cursor_visible(false);
                *applied = Some(AppliedCursor::Hidden);
            }
        }
        ActiveRemoteCursor::Custom { key, cursor } => {
            let target = AppliedCursor::RemoteCustom(*key);
            if *applied == Some(target) {
                return;
            }
            if matches!(*applied, Some(AppliedCursor::Hidden) | None) {
                window.set_cursor_visible(true);
            }
            window.set_cursor(cursor.clone());
            *applied = Some(target);
        }
    }
}

/// The window of a display beside the primary.
struct SecondaryWindow {
    /// The display's name, as the server has it.
    id: String,
    display: RemoteDisplay,
    window: Arc<Window>,
    renderer: WindowRenderer,
    chrome: ChromeState,
    /// Shared with the thread that draws, as the primary's.
    still_overlay: Arc<StillOverlayCompositor>,
    /// The side of the window that its decoder sees.
    painter: Arc<Painter>,
    /// The newest picture, and the one that was counted last.
    newest: LatestPicture,
    counted: u64,
    /// Counts the pictures that came.
    pictures: u64,
    seen: Seen,
    /// Whether other windows cover it.
    covered: bool,
    chrome_rgba: Vec<u8>,
    still_scratch: Vec<u8>,
    pointer_logical: (f32, f32),
    mouse_buttons: u32,
    modifiers: ModifiersState,
    cursor_grabbed: bool,
    applied_cursor: Option<AppliedCursor>,
    click_through: ClickThrough,
    bar_strut: BarStrut,
    last_active_split: Option<(BarEdge, u32)>,
    last_bar_strip: Option<(BarEdge, u32)>,
}

impl SecondaryWindow {
    /// The window's size in points, and its scale.
    fn size(&self) -> (f32, f32, f32) {
        let scale = (self.window.scale_factor() as f32).max(0.1);
        let size = surface::size(&self.window);
        (size.width as f32 / scale, size.height as f32 / scale, scale)
    }
}

/// `winit` multi-window application handler driving [`FrontController`].
struct DesktopApp {
    launch: DesktopLaunchConfig,
    front: FrontController,
    audio: AudioEngine,
    gamepads: Gamepads,
    softbuffer_ctx: Option<softbuffer::Context<Arc<Window>>>,
    /// Whether the system has put the program away, as a phone does.
    away: bool,
    /// When the windows were last asked whether they can be seen.
    looked: Option<Instant>,
    primary: Option<PrimaryWindow>,
    secondaries: HashMap<WindowId, SecondaryWindow>,
    last_tick: Instant,
    last_clipboard_poll: Instant,
    prev_mode: FrontMode,
    /// Where the window was when it was last neither maximized nor out of sight.
    place: Option<WindowPlace>,
    /// Whether it was moved or sized since.
    placed: bool,
    /// The system's own dialogs for files.
    picker: Picker,
    /// How the user asked the system to go easy on them.
    wishes: Wishes,
    /// The session's player among the system's media controls.
    media_keys: MediaKeys,
    /// Whether the input method is let into the window.
    writing: bool,
    /// What a screen reader is told by, once there is a window.
    voice: Option<Voice>,
    /// Wakes the loop from another thread, as it sleeps while nothing happens.
    wake: EventLoopProxy<()>,
    /// The system's shortcuts, while the session has the whole keyboard.
    hold: Hold,
    /// The screen, kept on while a session is on it.
    awake: Awake,
    /// The keys that are held in the window that has the keyboard.
    keys: Keys,
    /// Where the input method was last told that the text it writes is, in logical pixels.
    writing_at: Option<[f64; 4]>,
    /// The session's windows as local ones, while seamless mode is on.
    seamless: Option<SeamlessHost>,
    /// Whether the transparent maximized click-through seamless overlay is active.
    seamless_overlay: bool,
    /// Whether the primary window was maximized before entering seamless overlay mode.
    pre_seamless_maximized: bool,
    /// Last remote panel edge (`"top"` or `"bottom"`) sent opposite the host OS taskbar.
    panel_edge_sent: Option<&'static str>,
    /// When the interface's animations are drawn next.
    steps: Steps,
    /// Whether the program ends because no window could be made.
    windowless: bool,
    hands: hands::Hands,
    /// Gaming mode, and the pointer while it is locked.
    gaming: gaming::Gaming,
}

impl DesktopApp {
    fn new(launch: DesktopLaunchConfig, wake: EventLoopProxy<()>) -> Result<Self, DesktopError> {
        Abilities::ask();
        let data_dir = resolve_data_dir(launch.data_dir.as_deref());
        let vault = ClientVault::open(&data_dir)
            .map_err(|e| DesktopError::Init(format!("failed to open vault: {e}")))?;

        let metrics = DisplayMetrics {
            width: DEFAULT_WINDOW_WIDTH as u32,
            height: DEFAULT_WINDOW_HEIGHT as u32,
            scale: 1.0,
            insets: [0.0; 4],
            touch: cfg!(any(target_os = "android", target_os = "ios")),
            dark_mode: vault.prefs.theme_dark,
        };

        let mut front = FrontController::new(vault, metrics, crate::app_info().capabilities)
            .map_err(DesktopError::Init)?;
        let kept = front.vault.prefs.window;

        if let Some(shell) = launch.shell {
            front.set_active_shell(shell);
        }
        if let Some(spec) = &launch.grab_shortcut {
            front.set_grab_shortcut_spec(spec);
        }
        let audio = AudioEngine::new(front.ear.clone());
        let waker = wake.clone();
        front.painter.wake_by(move || {
            let _ = waker.send_event(());
        });
        #[cfg(target_os = "android")]
        crate::writing::wakes(&front.painter);
        let painter = Arc::clone(&front.painter);
        let gamepads = Gamepads::begin(move || painter.wake());

        if let Some(ss) = launch.sealskin.clone() {
            if launch.linked {
                front.open_link(Linked::SealSkin(ss));
            } else {
                front.configure_sealskin(ss);
            }
        }
        if let Some(direct) = launch.direct_connect.clone() {
            if launch.linked {
                front.open_link(Linked::Session(Box::new(direct)));
            } else {
                front.connect_direct(direct);
            }
        }

        let prev_mode = front.mode.clone();
        Ok(Self {
            launch,
            front,
            audio,
            gamepads,
            softbuffer_ctx: None,
            away: false,
            looked: None,
            primary: None,
            secondaries: HashMap::new(),
            last_tick: Instant::now(),
            last_clipboard_poll: Instant::now(),
            prev_mode,
            place: kept,
            // The first look at it is due once it is there.
            placed: true,
            picker: Picker::new(wake.clone()),
            wishes: Wishes::new(wake.clone()),
            media_keys: MediaKeys::new(wake.clone()),
            writing: false,
            voice: None,
            wake,
            hold: Hold::default(),
            awake: Awake::default(),
            keys: Keys::default(),
            writing_at: None,
            seamless: None,
            seamless_overlay: false,
            pre_seamless_maximized: false,
            panel_edge_sent: None,
            steps: Steps::default(),
            windowless: false,
            hands: hands::Hands::default(),
            gaming: gaming::Gaming::default(),
        })
    }

    /// Asks the user, in the system's own dialog, for files or for a place to save one.
    fn pick(&self, wanted: Wanted) {
        let window = self.primary.as_ref().map(|p| &*p.window);
        self.picker.ask(wanted, window, &self.front.runtime());
    }

    /// Does with what the user picked what it was picked for.
    fn take_picked(&mut self) {
        while let Some((wanted, mut picked)) = self.picker.take() {
            match wanted {
                Wanted::Folder(folder) => self.front.send_files(folder, picked),
                Wanted::Dialog(asked) if asked.save && !picked.is_empty() => {
                    self.front.accept_save(asked.id, picked.swap_remove(0));
                }
                Wanted::Dialog(asked) => self.front.answer_dialog(&asked.id, picked),
            }
        }
    }

    /// Shows the session's player to the system, where the user wants its keys to work it, and does
    /// what they ask.
    fn work_player(&mut self) {
        let state = &self.front.ui.state;
        let wanted = self.front.has_active_session() && state.on("media_keys");
        let player = state.media_player.as_ref().filter(|_| wanted);
        let window = self.primary.as_ref().map(|p| &*p.window);
        self.media_keys.show(player, window);
        for asked in self.media_keys.take() {
            self.front.execute_ui_command(asked);
        }
    }

    /// Does as the user asked the system to have it done.
    fn take_wishes(&mut self) {
        if let Some(wish) = self.wishes.take() {
            let ui = &mut self.front.ui;
            ui.set_reduced_motion(wish.less_motion);
            ui.state.more_contrast = wish.more_contrast;
            ui.state.less_glass = wish.less_glass;
            ui.rebuild();
            ui.mark_dirty();
        }
    }

    /// Whether what is typed is for the session's first display.
    fn types_for_session(&self) -> bool {
        self.front.mode == FrontMode::Streaming && !self.front.ui.wants_keyboard_capture()
    }

    /// What an input method writes, for the interface's field or the session.
    fn input_method_wrote(&mut self, ime: Ime) {
        if !self.types_for_session() {
            let input = match ime {
                Ime::Preedit(text, _) => UiInput::Compose(text),
                Ime::Commit(text) => UiInput::TextInput(text),
                Ime::Enabled | Ime::Disabled => return,
            };
            self.front.handle_ui_input(&input);
            return;
        }
        let text = match ime {
            Ime::Preedit(text, _) => text,
            Ime::Commit(text) => {
                let verbs = self.keys.commit(&text);
                self.say_all(verbs);
                String::new()
            }
            Ime::Enabled | Ime::Disabled => String::new(),
        };
        self.keys.set_composing(!text.is_empty());
        self.show_unfinished(text);
    }

    /// Takes what Android's keyboard on the screen wrote.
    #[cfg(target_os = "android")]
    fn take_writing(&mut self) {
        use crate::writing::Wrote;

        let written = crate::writing::take();
        if written.is_empty() {
            return;
        }
        for wrote in written {
            match wrote {
                Wrote::Composing(text) => self.input_method_wrote(Ime::Preedit(text, None)),
                Wrote::Text(text) => self.input_method_wrote(Ime::Commit(text)),
                Wrote::Erased(before, after) => {
                    self.press_again(UiKeyCode::Backspace, 0xff08, before);
                    self.press_again(UiKeyCode::Delete, 0xffff, after);
                }
            }
        }
        if let Some(p) = self.primary.as_ref() {
            p.window.request_redraw();
        }
    }

    /// Presses a key so many times, for whom the text is.
    #[cfg(target_os = "android")]
    fn press_again(&mut self, key: UiKeyCode, keysym: u32, times: usize) {
        let session = self.types_for_session();
        for _ in 0..times {
            if session {
                self.front.send_control(encoder::key_down(keysym, 0));
                self.front.send_control(encoder::key_up(keysym, 0));
            } else {
                let mods = UiModifiers::default();
                self.front.handle_ui_input(&UiInput::KeyPress { key, mods });
            }
        }
    }

    /// Shows what an input method has not finished, or nothing.
    fn show_unfinished(&mut self, text: String) {
        let ([x, y, _, line], told) = self.session_line();
        let state = &mut self.front.ui.state;
        let unfinished = (!text.is_empty()).then_some(Unfinished {
            text,
            at: [x, y + line * 0.5],
            line,
            told,
        });
        if state.unfinished != unfinished {
            state.unfinished = unfinished;
            self.front.ui.rebuild();
            self.front.ui.mark_dirty();
        }
    }

    /// The line the session's text is most likely written on, in logical pixels, and whether the
    /// session told of it: its caret, or else where the user last pressed the pointer.
    fn session_line(&self) -> ([f32; 4], bool) {
        let Some(p) = self.primary.as_ref() else {
            return ([0.0; 4], false);
        };
        let caret = self.front.session_caret.as_ref();
        let caret = caret.filter(|(display, _)| display == PRIMARY_DISPLAY_ID);
        if let Some((_, [x, y, w, h])) = caret {
            let scale = p.window.scale_factor() as f32;
            let size = surface::size(&p.window).to_logical::<f32>(f64::from(scale));
            let stream = self.front.topology.primary();
            let (across, down) = (stream.physical_width, stream.physical_height);
            let picture = ViewportRect::fit_aspect(size.width, size.height, across, down);
            let (sx, sy) = (
                picture.width / across.max(1) as f32,
                picture.height / down.max(1) as f32,
            );
            let line = (h * sy).max(LINE / 3.0);
            let at = [
                picture.origin_x + x * sx,
                picture.origin_y + y * sy,
                (w * sx).max(1.0),
                line,
            ];
            return (at, true);
        }
        let (x, y) = p.pressed_at;
        ([x, y - LINE * 0.5, 1.0, LINE], false)
    }

    /// Lets the system's input method write where text is typed, and tells it where that is.
    fn sync_input_method(&mut self) {
        let field = self.front.ui.field().map(|field| field.rect);
        let phone = cfg!(any(target_os = "android", target_os = "ios"));
        // A phone's method is its on-screen keyboard, which is there when it is asked for.
        let session = self.types_for_session() && (!phone || self.front.soft_keyboard);
        let writing = field.is_some() || session;
        let at = field.or_else(|| session.then(|| self.session_line().0));
        let at = at.map(|rect| rect.map(f64::from));
        if !session && self.front.ui.state.unfinished.is_some() {
            self.keys.set_composing(false);
            self.show_unfinished(String::new());
        }
        let Some(p) = self.primary.as_ref() else {
            return;
        };
        if writing != self.writing {
            self.writing = writing;
            self.writing_at = None;
            #[cfg(not(target_os = "android"))]
            p.window.set_ime_allowed(writing);
            #[cfg(target_os = "android")]
            if let Some(app) = surface::activity() {
                let secret = self.front.ui.field().is_some_and(|field| field.secret);
                crate::writing::show(&app, writing, secret);
            }
        }
        if let Some([x, y, w, h]) = at.filter(|_| at != self.writing_at) {
            self.writing_at = at;
            p.window
                .set_ime_cursor_area(LogicalPosition::new(x, y), LogicalSize::new(w, h));
        }
    }

    /// Follows the settings that change what a key is, and says which keys are held.
    fn work_keys(&mut self, now: Instant) {
        let state = &self.front.ui.state;
        let habits = Habits {
            command_is_control: state.on("mac_cmd_as_ctrl"),
            option_is_alt: state.on("mac_option_as_alt"),
            keypad_keys: state.settings.policy_flag("keypad_keys", false),
        };
        self.keys.set_habits(habits);
        if self.front.mode != FrontMode::Streaming {
            self.keys.clear();
        }
        #[cfg(target_os = "macos")]
        if let Some(p) = self.primary.as_ref() {
            use winit::platform::macos::{OptionAsAlt, WindowExtMacOS as _};
            let wanted = if habits.option_is_alt {
                OptionAsAlt::Both
            } else {
                OptionAsAlt::None
            };
            if p.window.option_as_alt() != wanted {
                p.window.set_option_as_alt(wanted);
            }
        }
        let focused = self.secondaries.values().find(|sec| sec.window.has_focus());
        let first = self.primary.as_ref().filter(|p| p.window.has_focus());
        let first = first.filter(|_| !self.front.ui.wants_keyboard_capture());
        let window = focused.map(|sec| &*sec.window);
        let window = window.or_else(|| first.map(|p| &*p.window));
        self.hold
            .follow(window.filter(|_| self.front.grab.is_grabbed()));
        self.keys.set_hidden_meta(self.hold.hides_meta());
        self.front.soft_held = self.keys.soft().collect();
        if let Some(beat) = self.keys.beat(now) {
            match focused {
                Some(sec) => {
                    self.front.tell(&sec.id, &sec.display, beat);
                }
                None => self.front.send_control(beat),
            }
        }
    }

    fn sync_primary_cursor(&mut self) {
        if self.gaming.locked {
            return;
        }
        let Some(p) = self.primary.as_mut() else {
            return;
        };
        let (lx, ly) = p.pointer_logical;
        let scale = p.window.scale_factor() as f32;
        let phys = surface::size(&p.window);
        let win_w = (phys.width as f32) / scale.max(0.1);
        let win_h = (phys.height as f32) / scale.max(0.1);
        let hit = p.chrome.hit_test(lx, ly, win_w, win_h);
        match hit {
            ChromeHit::Resize(edge) => {
                p.apply_icon_cursor(resize_edge_to_cursor(edge));
            }
            ChromeHit::Button(_) => {
                p.apply_icon_cursor(CursorIcon::Pointer);
            }
            ChromeHit::DragTitleBar => {
                p.apply_icon_cursor(CursorIcon::Default);
            }
            ChromeHit::None => {
                let ui_hit = self.front.ui.hit_test(lx, ly);
                if self.front.mode != FrontMode::Streaming || ui_hit != HitResult::PassThrough {
                    let ui_cursor = cursor_kind_to_winit(self.front.ui.cursor_kind());
                    p.apply_icon_cursor(ui_cursor);
                } else {
                    p.apply_remote_cursor();
                }
            }
        }
    }

    /// Opens, follows, and ends transparent click-through seamless overlay mode on the primary
    /// window and every open secondary display window.
    fn sync_seamless(&mut self, _event_loop: &ActiveEventLoop) {
        let active = self.front.seamless.chop_active && self.front.mode == FrontMode::Streaming;
        if active && !self.seamless_overlay {
            if let Some(p) = self.primary.as_mut() {
                self.pre_seamless_maximized = p.window.is_maximized();
                p.chrome.set_in_session(false);
                p.last_active_split = None;
                p.last_bar_strip = None;
                #[cfg(target_os = "macos")]
                crate::clickthrough::fit_macos_visible_frame(&p.window);
                #[cfg(not(target_os = "macos"))]
                if !self.pre_seamless_maximized {
                    p.window.set_maximized(true);
                }
                p.window.request_redraw();
            }
            for sec in self.secondaries.values_mut() {
                sec.chrome.set_in_session(false);
                sec.last_active_split = None;
                sec.last_bar_strip = None;
                #[cfg(target_os = "macos")]
                crate::clickthrough::fit_macos_visible_frame(&sec.window);
                #[cfg(not(target_os = "macos"))]
                if !sec.window.is_maximized() {
                    sec.window.set_maximized(true);
                }
                sec.display
                    .say(r#"wm,{"action":"set_mode","data":"chop"}"#.to_owned());
                sec.window.request_redraw();
            }
            self.seamless_overlay = true;
            self.panel_edge_sent = None;
        } else if !active && self.seamless_overlay {
            let streaming = self.front.mode == FrontMode::Streaming;
            if let Some(p) = self.primary.as_mut() {
                p.click_through.clear(&p.window);
                p.bar_strut.clear(&p.window);
                p.last_active_split = None;
                p.last_bar_strip = None;
                p.chrome.set_in_session(streaming);
                if !self.pre_seamless_maximized && p.window.is_maximized() {
                    p.window.set_maximized(false);
                }
                p.window.request_redraw();
            }
            for sec in self.secondaries.values_mut() {
                sec.click_through.clear(&sec.window);
                sec.bar_strut.clear(&sec.window);
                sec.last_active_split = None;
                sec.last_bar_strip = None;
                sec.chrome.set_in_session(true);
                sec.display
                    .say(r#"wm,{"action":"set_mode","data":"windowed"}"#.to_owned());
                sec.window.request_redraw();
            }
            self.seamless_overlay = false;
            self.panel_edge_sent = None;
            return;
        }

        if !self.seamless_overlay {
            return;
        }

        // Detect which edge the host OS taskbar occupies once on entering seamless mode so the
        // remote desktop panel sits on the opposite edge (and does not re-flip against our own
        // dynamic host strut).
        if self.panel_edge_sent.is_none()
            && let Some(p) = self.primary.as_ref()
            && let Some(edge) = detect_opposite_panel_edge(&p.window)
        {
            self.front.send_panel_edge(edge);
            self.panel_edge_sent = Some(edge);
        }

        // Mirror the remote panel's dynamic reserved workarea insets into the host OS strut; the
        // Canvas draw thread reads back and pushes fresh masked bar strips right after video
        // upload/present so the Layer::Top taskbar stays live even when host windows cover ours.
        if let Some(p) = self.primary.as_mut() {
            let reserve = self
                .front
                .latest_video
                .as_ref()
                .and_then(|f| f.chop.as_deref())
                .map_or(BarReserve::default(), |m| {
                    BarReserve::from_insets(m.insets())
                });
            p.bar_strut.sync(&p.window, reserve);
            let cur_split = p.bar_strut.active_split();
            let cur_strip = p.bar_strut.wants_bar_strip();
            if cur_split != p.last_active_split || cur_strip != p.last_bar_strip {
                p.last_active_split = cur_split;
                p.last_bar_strip = cur_strip;
                p.window.request_redraw();
            }
        }
        for sec in self.secondaries.values_mut() {
            let latest = sec.newest.lock().clone();
            let reserve = latest
                .as_deref()
                .and_then(|f| f.chop.as_deref())
                .map_or(BarReserve::default(), |m| {
                    BarReserve::from_insets(m.insets())
                });
            sec.bar_strut.sync(&sec.window, reserve);
            let cur_split = sec.bar_strut.active_split();
            let cur_strip = sec.bar_strut.wants_bar_strip();
            if cur_split != sec.last_active_split || cur_strip != sec.last_bar_strip {
                sec.last_active_split = cur_split;
                sec.last_bar_strip = cur_strip;
                sec.window.request_redraw();
            }
        }

        self.sync_click_through();
    }

    /// Updates OS click-through hit-test regions on the primary and every secondary window from
    /// each display's active frame-attached [`ChopMask`] plus any interactive local HUD/chrome.
    fn sync_click_through(&mut self) {
        if let Some(p) = self.primary.as_mut() {
            let ui_modal_open = self.front.ui.state.dashboard_open
                || self.front.ui.state.modal != ModalKind::None
                || self.front.mode != FrontMode::Streaming;
            if ui_modal_open {
                if p.click_through.clear(&p.window) {
                    p.window.request_redraw();
                }
            } else if let Some(frame) = self.front.latest_video.as_ref()
                && let Some(mask) = frame.chop.as_deref()
            {
                let size = surface::size(&p.window);
                let scale = p.window.scale_factor().max(0.1);
                let crop_y = split_crop_y(p.bar_strut.active_split(), frame.height);
                let mut rects = map_chop_to_window(
                    mask,
                    frame.width,
                    frame.height,
                    size.width,
                    size.height,
                    crop_y,
                );
                // Inflate OS click-through regions slightly around visible remote windows so
                // CSD outer resize borders and corners remain grabbable over the host desktop
                // while keeping the rendered video mask pixel-tight.
                let slop_px = (SEAMLESS_RESIZE_SLOP_LOGICAL * scale).ceil() as i32;
                inflate_click_rects(&mut rects, slop_px, size.width, size.height);
                // Keep every visible selkies-ui part (HUD pill/beacon/ticker/toast) clickable,
                // never letting a full-page container swallow background click-through.
                for part in &self.front.ui.scene().parts {
                    if matches!(part.ground, selkies_ui::layout::Ground::Page) {
                        continue;
                    }
                    let [x, y, w, h] = part.rect;
                    if w <= 0.0 || h <= 0.0 {
                        continue;
                    }
                    let pad = 10.0;
                    let px = ((f64::from(x) - pad).max(0.0) * scale).floor() as i32;
                    let py = ((f64::from(y) - pad).max(0.0) * scale).floor() as i32;
                    let pw = ((f64::from(w) + pad * 2.0) * scale).ceil() as i32;
                    let ph = ((f64::from(h) + pad * 2.0) * scale).ceil() as i32;
                    rects.push((px, py, pw, ph));
                }
                // Keep the top hover chrome trigger/bar clickable only when chrome is enabled.
                if p.chrome.enabled {
                    let chrome_h = if p.chrome.visible {
                        (36.0 * scale).ceil() as i32
                    } else {
                        (4.0 * scale).ceil() as i32
                    };
                    if let Ok(fw) = i32::try_from(size.width)
                        && fw > 0
                    {
                        rects.push((0, 0, fw, chrome_h));
                    }
                }
                let merged = ChopMask::from_rects(
                    u16::try_from(size.width.min(u32::from(u16::MAX))).unwrap_or(u16::MAX),
                    u16::try_from(size.height.min(u32::from(u16::MAX))).unwrap_or(u16::MAX),
                    &rects,
                );
                let final_rects: Vec<(i32, i32, i32, i32)> = merged
                    .iter_rects()
                    .map(|r| {
                        (
                            i32::from(r.x),
                            i32::from(r.y),
                            i32::from(r.w),
                            i32::from(r.h),
                        )
                    })
                    .collect();
                if p.click_through.apply(&p.window, Some(&final_rects)) {
                    p.window.request_redraw();
                }
            }
            p.click_through
                .sync_pointer_passthrough(&p.window, p.mouse_buttons != 0);
        }

        for sec in self.secondaries.values_mut() {
            let latest = sec.newest.lock().clone();
            if let Some(frame) = latest.as_deref()
                && let Some(mask) = frame.chop.as_deref()
            {
                let size = surface::size(&sec.window);
                let scale = sec.window.scale_factor().max(0.1);
                let crop_y = split_crop_y(sec.bar_strut.active_split(), frame.height);
                let mut rects = map_chop_to_window(
                    mask,
                    frame.width,
                    frame.height,
                    size.width,
                    size.height,
                    crop_y,
                );
                let slop_px = (SEAMLESS_RESIZE_SLOP_LOGICAL * scale).ceil() as i32;
                inflate_click_rects(&mut rects, slop_px, size.width, size.height);
                if sec.chrome.enabled {
                    let chrome_h = if sec.chrome.visible {
                        (36.0 * scale).ceil() as i32
                    } else {
                        (4.0 * scale).ceil() as i32
                    };
                    if let Ok(fw) = i32::try_from(size.width)
                        && fw > 0
                    {
                        rects.push((0, 0, fw, chrome_h));
                    }
                }
                let merged = ChopMask::from_rects(
                    u16::try_from(size.width.min(u32::from(u16::MAX))).unwrap_or(u16::MAX),
                    u16::try_from(size.height.min(u32::from(u16::MAX))).unwrap_or(u16::MAX),
                    &rects,
                );
                let final_rects: Vec<(i32, i32, i32, i32)> = merged
                    .iter_rects()
                    .map(|r| {
                        (
                            i32::from(r.x),
                            i32::from(r.y),
                            i32::from(r.w),
                            i32::from(r.h),
                        )
                    })
                    .collect();
                if sec.click_through.apply(&sec.window, Some(&final_rects)) {
                    sec.window.request_redraw();
                }
            }
            sec.click_through
                .sync_pointer_passthrough(&sec.window, sec.mouse_buttons != 0);
        }
    }

    /// Forwards pointer events received on Wayland layer-shell bar surfaces directly to the
    /// remote session in full-stream coordinates.
    fn drain_bar_pointer_events(&mut self) {
        if self.front.mode != FrontMode::Streaming {
            return;
        }
        if let Some(p) = self.primary.as_mut() {
            let events = p.bar_strut.drain_pointer_events();
            if !events.is_empty()
                && let (Some((edge, thickness_px)), Some(frame)) = (
                    p.bar_strut.wants_bar_strip(),
                    self.front.latest_video.as_ref(),
                )
            {
                let scale = p.window.scale_factor().max(0.5) as f32;
                let bar_w = p.bar_strut.configured_logical_width();
                let max_x = i32::try_from(frame.width.saturating_sub(1)).unwrap_or(0);
                let max_y = i32::try_from(frame.height.saturating_sub(1)).unwrap_or(0);
                let y_off = match edge {
                    BarEdge::Top => 0i32,
                    BarEdge::Bottom => {
                        i32::try_from(frame.height.saturating_sub(thickness_px)).unwrap_or(0)
                    }
                };
                let map_x = |x: f32| -> i32 {
                    if bar_w > 0 && frame.width > 1 {
                        let nx = (x / (bar_w as f32)).clamp(0.0, 1.0);
                        ((nx * (frame.width.saturating_sub(1) as f32)).round() as i32)
                            .clamp(0, max_x)
                    } else {
                        ((x * scale).round() as i32).clamp(0, max_x)
                    }
                };
                for ev in events {
                    match ev {
                        BarPointerEvent::Activate(token) => {
                            crate::bar_strut::activate_window(&p.window, &token);
                        }
                        BarPointerEvent::Motion { x, y } => {
                            let sx = map_x(x);
                            let sy = y_off
                                .saturating_add((y * scale).round() as i32)
                                .clamp(0, max_y);
                            self.front.send_control(encoder::mouse_absolute(
                                sx,
                                sy,
                                p.mouse_buttons,
                                0,
                            ));
                        }
                        BarPointerEvent::Button {
                            x,
                            y,
                            button,
                            pressed,
                        } => {
                            if pressed && self.front.ui.wants_keyboard_capture() {
                                self.front.ui.release_keyboard_capture();
                                p.window.request_redraw();
                            }
                            let bit = match button {
                                1 => MOUSE_BUTTON_PRIMARY,
                                2 => MOUSE_BUTTON_MIDDLE,
                                3 => MOUSE_BUTTON_SECONDARY,
                                _ => 0,
                            };
                            if pressed {
                                p.mouse_buttons |= bit;
                            } else {
                                p.mouse_buttons &= !bit;
                            }
                            let sx = map_x(x);
                            let sy = y_off
                                .saturating_add((y * scale).round() as i32)
                                .clamp(0, max_y);
                            self.front.send_control(encoder::mouse_absolute(
                                sx,
                                sy,
                                p.mouse_buttons,
                                0,
                            ));
                        }
                        BarPointerEvent::Scroll { x, y, dy, .. } => {
                            let sx = map_x(x);
                            let sy = y_off
                                .saturating_add((y * scale).round() as i32)
                                .clamp(0, max_y);
                            let bit = if dy > 0.0 {
                                MOUSE_BUTTON_SCROLL_UP
                            } else if dy < 0.0 {
                                MOUSE_BUTTON_SCROLL_DOWN
                            } else {
                                0
                            };
                            if bit != 0 {
                                self.front.send_control(encoder::mouse_absolute(
                                    sx,
                                    sy,
                                    p.mouse_buttons | bit,
                                    10,
                                ));
                                self.front.send_control(encoder::mouse_absolute(
                                    sx,
                                    sy,
                                    p.mouse_buttons,
                                    0,
                                ));
                            }
                        }
                    }
                }
            }
        }

        let sec_ids: Vec<WindowId> = self.secondaries.keys().copied().collect();
        for win_id in sec_ids {
            let Some(sec) = self.secondaries.get_mut(&win_id) else {
                continue;
            };
            let events = sec.bar_strut.drain_pointer_events();
            if events.is_empty() {
                continue;
            }
            let latest = sec.newest.lock().clone();
            let (Some((edge, thickness_px)), Some(frame)) =
                (sec.bar_strut.wants_bar_strip(), latest.as_deref())
            else {
                continue;
            };
            let scale = sec.window.scale_factor().max(0.5) as f32;
            let bar_w = sec.bar_strut.configured_logical_width();
            let max_x = i32::try_from(frame.width.saturating_sub(1)).unwrap_or(0);
            let max_y = i32::try_from(frame.height.saturating_sub(1)).unwrap_or(0);
            let y_off = match edge {
                BarEdge::Top => 0i32,
                BarEdge::Bottom => {
                    i32::try_from(frame.height.saturating_sub(thickness_px)).unwrap_or(0)
                }
            };
            let map_x = |x: f32| -> i32 {
                if bar_w > 0 && frame.width > 1 {
                    let nx = (x / (bar_w as f32)).clamp(0.0, 1.0);
                    ((nx * (frame.width.saturating_sub(1) as f32)).round() as i32).clamp(0, max_x)
                } else {
                    ((x * scale).round() as i32).clamp(0, max_x)
                }
            };
            for ev in events {
                match ev {
                    BarPointerEvent::Activate(token) => {
                        crate::bar_strut::activate_window(&sec.window, &token);
                    }
                    BarPointerEvent::Motion { x, y } => {
                        let sx = map_x(x);
                        let sy = y_off
                            .saturating_add((y * scale).round() as i32)
                            .clamp(0, max_y);
                        let verb = encoder::mouse_absolute(sx, sy, sec.mouse_buttons, 0);
                        self.front.tell(&sec.id, &sec.display, verb);
                    }
                    BarPointerEvent::Button {
                        x,
                        y,
                        button,
                        pressed,
                    } => {
                        let bit = match button {
                            1 => MOUSE_BUTTON_PRIMARY,
                            2 => MOUSE_BUTTON_MIDDLE,
                            3 => MOUSE_BUTTON_SECONDARY,
                            _ => 0,
                        };
                        if pressed {
                            sec.mouse_buttons |= bit;
                        } else {
                            sec.mouse_buttons &= !bit;
                        }
                        let sx = map_x(x);
                        let sy = y_off
                            .saturating_add((y * scale).round() as i32)
                            .clamp(0, max_y);
                        let verb = encoder::mouse_absolute(sx, sy, sec.mouse_buttons, 0);
                        self.front.tell(&sec.id, &sec.display, verb);
                    }
                    BarPointerEvent::Scroll { x, y, dy, .. } => {
                        let sx = map_x(x);
                        let sy = y_off
                            .saturating_add((y * scale).round() as i32)
                            .clamp(0, max_y);
                        let bit = if dy > 0.0 {
                            MOUSE_BUTTON_SCROLL_UP
                        } else if dy < 0.0 {
                            MOUSE_BUTTON_SCROLL_DOWN
                        } else {
                            0
                        };
                        if bit != 0 {
                            let down = encoder::mouse_absolute(sx, sy, sec.mouse_buttons | bit, 10);
                            let up = encoder::mouse_absolute(sx, sy, sec.mouse_buttons, 0);
                            self.front.tell(&sec.id, &sec.display, down);
                            self.front.tell(&sec.id, &sec.display, up);
                        }
                    }
                }
            }
        }
    }

    fn process_window_actions(&mut self, event_loop: &ActiveEventLoop) {
        let actions = self.front.drain_window_actions();
        for action in actions {
            match action {
                WindowAction::SetFullscreen(fs) => {
                    if let Some(p) = self.primary.as_mut() {
                        surface::fill(&p.window, fs);
                        p.chrome.fullscreen = fs;
                        self.front.grab.set_fullscreen(fs);
                        self.keys.clear();
                        p.window.request_redraw();
                    }
                }
                WindowAction::SetGaming(on) => self.set_gaming(on),
                WindowAction::SetGrab(grabbed) => {
                    if let Some(p) = self.primary.as_mut() {
                        apply_cursor_grab(&p.window, grabbed, &mut p.cursor_grabbed);
                        if !grabbed {
                            p.applied_cursor = None;
                        }
                        p.chrome.grabbed = grabbed;
                        p.window.request_redraw();
                    }
                    if !grabbed {
                        self.sync_primary_cursor();
                    }
                }
                WindowAction::SetRemoteCursor(update) => {
                    if let Some(host) = self.seamless.as_mut() {
                        host.cursor_changed();
                    }
                    if let Some(p) = self.primary.as_mut() {
                        match update {
                            RemoteCursorUpdate::Default => {
                                p.active_remote_cursor = ActiveRemoteCursor::Default;
                                p.applied_cursor = None;
                            }
                            RemoteCursorUpdate::Hidden => {
                                p.active_remote_cursor = ActiveRemoteCursor::Hidden;
                            }
                            RemoteCursorUpdate::Custom {
                                handle,
                                width,
                                height,
                                hot_x,
                                hot_y,
                                rgba,
                            } => {
                                if handle != 0
                                    && let Some(cached) =
                                        p.remote_cursor_cache.get(&handle).cloned()
                                {
                                    p.active_remote_cursor = ActiveRemoteCursor::Custom {
                                        key: RemoteCursorKey::Handle(handle),
                                        cursor: cached,
                                    };
                                } else {
                                    match CustomCursor::from_rgba(rgba, width, height, hot_x, hot_y)
                                    {
                                        Ok(source) => {
                                            let cursor = event_loop.create_custom_cursor(source);
                                            let key = if handle != 0 {
                                                if p.remote_cursor_cache.len()
                                                    >= MAX_REMOTE_CURSOR_CACHE_ENTRIES
                                                {
                                                    p.remote_cursor_cache.clear();
                                                }
                                                p.remote_cursor_cache
                                                    .insert(handle, cursor.clone());
                                                RemoteCursorKey::Handle(handle)
                                            } else {
                                                let id = p.next_custom_cursor_id;
                                                p.next_custom_cursor_id =
                                                    p.next_custom_cursor_id.saturating_add(1);
                                                RemoteCursorKey::Anon(id)
                                            };
                                            p.active_remote_cursor =
                                                ActiveRemoteCursor::Custom { key, cursor };
                                        }
                                        Err(err) => {
                                            log::debug!(
                                                target: "desktop",
                                                "failed to construct custom cursor ({width}x{height}): {err}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    self.sync_primary_cursor();
                }
                WindowAction::UpdateWindowTitle(title) => {
                    if let Some(p) = self.primary.as_mut() {
                        p.window.set_title(&title);
                        p.chrome.title = title;
                        p.window.request_redraw();
                    }
                }
                WindowAction::UpdateGrabShortcutLabel(label) => {
                    if let Some(p) = self.primary.as_mut() {
                        p.chrome.grab_shortcut_label = label;
                        p.window.request_redraw();
                    }
                }
                WindowAction::HoldKey(code) => {
                    let said = self.keys.toggle_soft(&code);
                    self.say_all(said);
                }
                WindowAction::OpenPage(page) => {
                    if let Err(error) = webbrowser::open(&page) {
                        log::warn!(target: "desktop", "no browser opens a page: {error}");
                        self.front.say_page(page);
                    }
                }
                WindowAction::ShowDisplay(id) => {
                    let beside = self.secondaries.values().find(|sec| sec.id == id);
                    let window = match (beside, &self.primary) {
                        (Some(sec), _) => &sec.window,
                        (None, Some(p)) => &p.window,
                        (None, None) => continue,
                    };
                    window.set_minimized(false);
                    window.focus_window();
                }
                WindowAction::LaunchDisplay(config) => {
                    self.open_display(event_loop, *config);
                }
                WindowAction::SetAudioPlayback(enabled) => {
                    self.audio.set_playback_enabled(enabled);
                }
                WindowAction::PickFiles { folder } => self.pick(Wanted::Folder(folder)),
                WindowAction::PickFor(asked) => self.pick(Wanted::Dialog(asked)),
                WindowAction::SetVolume(volume) => self.audio.set_volume(volume),
                WindowAction::SetMuted(muted) => self.audio.set_muted(muted),
                WindowAction::CopyText(text) => {
                    if let Err(err) = crate::clipboard_io::write_text_once(text) {
                        log::warn!(target: "desktop", "nothing was put on the clipboard: {err}");
                    }
                }
                WindowAction::SetMicCapture { enabled, mic_tx } => {
                    self.audio.set_mic_enabled(enabled, mic_tx);
                }
                WindowAction::SetGamepadEnabled(enabled) => {
                    self.gamepads.set_enabled(enabled);
                }
                WindowAction::SetGamepadRumble(enabled) => {
                    self.gamepads.set_rumble_enabled(enabled);
                }
                WindowAction::TriggerRumble(cmd) => {
                    self.gamepads.rumble(cmd);
                }
                WindowAction::Minimize => {
                    if let Some(p) = self.primary.as_ref() {
                        p.window.set_minimized(true);
                    }
                }
                WindowAction::ToggleMaximize => {
                    if let Some(p) = self.primary.as_mut() {
                        let next = !p.window.is_maximized();
                        p.window.set_maximized(next);
                        p.chrome.maximized = next;
                        p.window.request_redraw();
                    }
                }
                WindowAction::StartDrag => {
                    if let Some(p) = self.primary.as_ref() {
                        let _ = p.window.drag_window();
                    }
                }
                WindowAction::RequestClose => {
                    self.front.disconnect();
                    event_loop.exit();
                }
            }
        }
    }

    /// Creates a window and what draws it, the graphics card where it can.
    fn create_window_and_renderer(
        &mut self,
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
        painter: &Painter,
    ) -> Option<(Arc<Window>, WindowRenderer)> {
        match Presenter::new(event_loop, attrs.clone()) {
            Ok((window, card)) => {
                log::info!(
                    target: "desktop",
                    "the graphics card draws: {} ({})",
                    card.renderer_name(),
                    card.version_string(),
                );
                let canvas = Canvas::begin(card)
                    .inspect_err(|error| {
                        log::error!(target: "desktop", "there is no thread to draw with: {error}");
                    })
                    .ok()?;
                painter.drawn_by(Some(Box::new(canvas.shower())));
                return Some((window, WindowRenderer::Canvas(canvas)));
            }
            Err(err) => {
                log::info!(
                    target: "desktop",
                    "the processor draws: {err}",
                );
            }
        }

        let Ok(raw_win) = event_loop.create_window(attrs) else {
            log::error!(target: "desktop", "failed to create a borderless window");
            return None;
        };
        let window = Arc::new(raw_win);
        let Ok(ctx) = softbuffer::Context::new(Arc::clone(&window)) else {
            log::error!(target: "desktop", "failed to initialize softbuffer context");
            return None;
        };
        let Ok(surface) = softbuffer::Surface::new(&ctx, Arc::clone(&window)) else {
            log::error!(target: "desktop", "failed to initialize softbuffer surface");
            return None;
        };
        self.softbuffer_ctx = Some(ctx);
        Some((window, WindowRenderer::Softbuffer(surface)))
    }

    /// Lets go of the primary window and of all that draws to it.
    fn leave_primary(&mut self) {
        self.front.painter.drawn_by(None);
        self.primary = None;
    }

    /// Keeps where the window is for the next start, as it is about to go or to be left.
    fn keep_place(&mut self) {
        let Some(p) = self.primary.as_ref() else {
            return;
        };
        let place = place::now(&p.window, self.place);
        self.front.keep_window(place);
    }

    /// What has this loop look at what came for a display.
    fn waker(&self) -> impl Fn() + Send + Sync + 'static + use<> {
        let painter = Arc::clone(&self.front.painter);
        move || painter.wake()
    }

    /// Open a window for a display beside the primary, and its connection.
    fn open_display(&mut self, event_loop: &ActiveEventLoop, mut config: ClientConfig) {
        let id = config.display_id.clone();
        let title = format!("Selkies - {id}");
        let attrs = window_identity(Window::default_attributes())
            .with_title(&title)
            .with_decorations(false)
            .with_transparent(!cfg!(any(target_os = "android", target_os = "ios")))
            .with_resizable(true)
            .with_min_inner_size(LogicalSize::<f64>::from(place::LEAST));
        let side = config.display_position.unwrap_or_default();
        let attrs = self.beside_the_primary(event_loop, attrs, side);
        let painter = Arc::<Painter>::default();
        painter.wake_by(self.waker());
        let Some((window, renderer)) = self.create_window_and_renderer(event_loop, attrs, &painter)
        else {
            log::warn!(target: "desktop", "nothing draws the window of {id}");
            return;
        };

        let scale = window.scale_factor() as f32;
        let phys = surface::size(&window);
        let geom = DisplayGeometry::from_physical(&id, phys.width, phys.height, scale);
        (config.initial_width, config.initial_height) = geom.aligned_stream_size();
        config.display_scale = scale;
        self.front.topology.attach(geom);
        painter.draw_from_memory(matches!(renderer, WindowRenderer::Softbuffer(_)));
        let runtime = self.front.runtime().handle().clone();
        let newest = LatestPicture::default();
        let (taker, slot) = (Arc::clone(&painter), Arc::clone(&newest));
        let show = move |picture| taker.take(&slot, picture);
        let display = RemoteDisplay::open(&runtime, config, show, self.waker());
        if self.seamless_overlay {
            #[cfg(target_os = "macos")]
            crate::clickthrough::fit_macos_visible_frame(&window);
            #[cfg(not(target_os = "macos"))]
            if !window.is_maximized() {
                window.set_maximized(true);
            }
            display.say(r#"wm,{"action":"set_mode","data":"chop"}"#.to_owned());
        }

        let mut chrome = ChromeState::new(&title, self.front.grab.shortcut().display_label());
        chrome.show_hub_button = false;
        chrome.set_in_session(!self.seamless_overlay);
        chrome.fullscreen = window.fullscreen().is_some();

        let win_id = window.id();
        window.set_ime_allowed(!cfg!(any(target_os = "android", target_os = "ios")));
        window.request_redraw();
        self.secondaries.insert(
            win_id,
            SecondaryWindow {
                id,
                display,
                window,
                renderer,
                chrome,
                still_overlay: Arc::default(),
                painter,
                newest,
                counted: 0,
                pictures: 0,
                seen: Seen::default(),
                covered: false,
                chrome_rgba: Vec::new(),
                still_scratch: Vec::new(),
                pointer_logical: (0.0, 0.0),
                mouse_buttons: 0,
                modifiers: ModifiersState::empty(),
                cursor_grabbed: false,
                applied_cursor: None,
                click_through: ClickThrough::new(),
                bar_strut: BarStrut::new(),
                last_active_split: None,
                last_bar_strip: None,
            },
        );
    }

    fn build_video_zoom_state(&self) -> Option<VideoZoomState> {
        let viewport = UiRect::new(
            0,
            0,
            i32::try_from(self.front.ui.metrics.width).unwrap_or(i32::MAX),
            i32::try_from(self.front.ui.metrics.height).unwrap_or(i32::MAX),
        );
        let transition = &self.front.ui.state.hub.transition;
        let rect = transition.active_video_rect(viewport)?;
        let eased = transition.eased_progress();
        let (corner_radius_logical, scrim_alpha, opacity) = match transition.kind {
            HubTransitionKind::ZoomIn => (
                18.0 * (1.0 - eased),
                0.55 * eased,
                (0.25 + 0.75 * eased).clamp(0.0, 1.0),
            ),
            HubTransitionKind::ZoomOut => (
                18.0 * eased,
                0.55 * (1.0 - eased),
                (1.0 - 0.15 * eased).clamp(0.0, 1.0),
            ),
            HubTransitionKind::Idle => return None,
        };
        let mode = if self.front.ui.state.theme_dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        let accent = ShellPalette::for_shell(
            self.front.ui.state.active_shell,
            mode,
            Translucency::Balanced,
        )
        .accent;
        let rim_alpha = 0.75 * (corner_radius_logical / 18.0).clamp(0.0, 1.0);
        Some(VideoZoomState {
            dst_rect_logical: rect.to_f32(),
            corner_radius_logical,
            opacity,
            scrim_alpha,
            accent_rgba: [
                f32::from(accent.r) / 255.0,
                f32::from(accent.g) / 255.0,
                f32::from(accent.b) / 255.0,
                rim_alpha,
            ],
        })
    }

    fn render_primary(&mut self) {
        let video_zoom = self.build_video_zoom_state();

        let Some(primary) = self.primary.as_mut() else {
            return;
        };
        #[cfg(target_os = "android")]
        surface::ask(&primary.window);
        let mut insets = surface::insets(&primary.window);
        if self.seamless_overlay
            && primary.bar_strut.active_split().is_none()
            && let Some(mask) = self
                .front
                .latest_video
                .as_ref()
                .and_then(|f| f.chop.as_deref())
        {
            let scale_f = primary.window.scale_factor().max(0.5);
            let bar = mask.insets();
            if bar[0] > 0 {
                insets[0] += (f64::from(bar[0]) / scale_f).ceil() as f32;
            }
            if bar[1] > 0 {
                insets[2] += (f64::from(bar[1]) / scale_f).ceil() as f32;
            }
        }
        if insets != self.front.ui.metrics.insets {
            let metrics = DisplayMetrics {
                insets,
                ..self.front.ui.metrics
            };
            self.front.handle_ui_input(&UiInput::Resize(metrics));
        }
        let size = surface::size(&primary.window);
        if size.width == 0 || size.height == 0 {
            return;
        }
        let scale = primary.window.scale_factor() as f32;

        let (cw, ch) = primary
            .chrome
            .render_bar_rgba(size.width, scale, &mut primary.chrome_rgba);

        let chrome_ref = (cw > 0 && ch > 0).then_some(RgbaImageRef {
            pixels: &primary.chrome_rgba,
            width: cw,
            height: ch,
        });

        let bar_crop = primary.bar_strut.active_split();
        let bar_strip = primary
            .bar_strut
            .wants_bar_strip()
            .and_then(|(edge, thickness_px)| {
                primary.bar_strut.strip_sink().map(|sink| BarStripTarget {
                    edge,
                    thickness_px,
                    scale_factor: primary.window.scale_factor(),
                    sink,
                })
            });

        match &mut primary.renderer {
            WindowRenderer::Canvas(canvas) => {
                let bar = chrome_ref.is_some().then(|| Small {
                    pixels: std::mem::take(&mut primary.chrome_rgba),
                    width: cw,
                    height: ch,
                });
                apart::hand(
                    canvas,
                    &mut self.front,
                    size,
                    video_zoom,
                    bar,
                    self.seamless_overlay,
                    bar_crop,
                    bar_strip,
                );
            }
            WindowRenderer::Softbuffer(surface) => {
                let (Some(nw), Some(nh)) =
                    (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
                else {
                    return;
                };
                if surface.resize(nw, nh).is_err() {
                    return;
                }
                if self.front.ui.changed() || primary.ui_surface.is_none() {
                    primary.ui_surface = Some(self.front.ui.draw_cpu());
                }
                let ui_ref = primary.ui_surface.as_ref().map(|surf| RgbaImageRef {
                    pixels: &surf.pixels,
                    width: surf.width,
                    height: surf.height,
                });
                let video_ref = (self.front.mode == FrontMode::Streaming)
                    .then(|| {
                        self.front.latest_video.as_ref().map(|frame| RgbaImageRef {
                            pixels: frame.pixels(),
                            width: frame.width,
                            height: frame.height,
                        })
                    })
                    .flatten();
                let still_ref =
                    (self.front.mode == FrontMode::Streaming).then_some(&*self.front.still_overlay);
                let Ok(mut buffer) = surface.buffer_mut() else {
                    return;
                };
                composite_frame(
                    video_ref,
                    still_ref,
                    ui_ref,
                    chrome_ref,
                    size.width,
                    size.height,
                    &mut buffer,
                    &mut primary.still_scratch,
                );
                if let Some((image, place)) = self.front.pointer_drawn() {
                    let place = place.map(|part| part * scale);
                    draw_over(&mut buffer, size.width as usize, &image, place);
                }
                primary.window.pre_present_notify();
                let _ = buffer.present();
            }
        }
    }

    fn render_secondary(&mut self, win_id: WindowId) {
        let Some(sec) = self.secondaries.get_mut(&win_id) else {
            return;
        };
        let size = sec.window.inner_size();
        let (Some(nw), Some(nh)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };
        let scale = sec.window.scale_factor() as f32;
        let (cw, ch) = sec
            .chrome
            .render_bar_rgba(size.width, scale, &mut sec.chrome_rgba);
        let chrome_ref = (cw > 0 && ch > 0).then_some(RgbaImageRef {
            pixels: &sec.chrome_rgba,
            width: cw,
            height: ch,
        });
        if matches!(sec.renderer, WindowRenderer::Canvas(_)) {
            let bar = chrome_ref.is_some().then(|| Small {
                pixels: std::mem::take(&mut sec.chrome_rgba),
                width: cw,
                height: ch,
            });
            let bar_crop = sec.bar_strut.active_split();
            let bar_strip = sec
                .bar_strut
                .wants_bar_strip()
                .and_then(|(edge, thickness_px)| {
                    sec.bar_strut.strip_sink().map(|sink| BarStripTarget {
                        edge,
                        thickness_px,
                        scale_factor: sec.window.scale_factor(),
                        sink,
                    })
                });
            sec.hand(size, bar, self.seamless_overlay, bar_crop, bar_strip);
            return;
        }
        let newest = sec.newest.lock().clone();
        let surface = match &mut sec.renderer {
            WindowRenderer::Canvas(_) => return,
            WindowRenderer::Softbuffer(surface) => surface,
        };
        if surface.resize(nw, nh).is_err() {
            return;
        }
        let video_ref = newest.as_ref().map(|frame| RgbaImageRef {
            pixels: frame.pixels(),
            width: frame.width,
            height: frame.height,
        });
        let Ok(mut buffer) = surface.buffer_mut() else {
            return;
        };
        composite_frame(
            video_ref,
            Some(&sec.still_overlay),
            None,
            chrome_ref,
            size.width,
            size.height,
            &mut buffer,
            &mut sec.still_scratch,
        );
        let _ = buffer.present();
    }

    fn handle_primary_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.front.disconnect();
                self.secondaries.clear();
                event_loop.exit();
            }
            WindowEvent::Moved(_) => self.placed = true,
            WindowEvent::Occluded(covered) => {
                if let Some(p) = self.primary.as_mut() {
                    p.covered = covered;
                    if let WindowRenderer::Canvas(canvas) = &p.renderer {
                        canvas.cover(covered);
                    }
                }
                self.looked = None;
                if covered && cfg!(target_os = "ios") {
                    self.put_away();
                }
            }
            WindowEvent::Resized(phys) => {
                self.placed = true;
                if let Some(p) = self.primary.as_mut() {
                    let scale = p.window.scale_factor() as f32;
                    let lw = ((f64::from(phys.width)) / f64::from(scale.max(0.1)))
                        .round()
                        .max(1.0) as u32;
                    let lh = ((f64::from(phys.height)) / f64::from(scale.max(0.1)))
                        .round()
                        .max(1.0) as u32;
                    p.chrome.maximized = p.window.is_maximized();
                    p.chrome.fullscreen = p.window.fullscreen().is_some();
                    self.front.grab.set_fullscreen(p.chrome.fullscreen);
                    let mode = &mut self.front.ui.state.snapshot.display_mode;
                    if *mode != DisplayMode::Seamless {
                        *mode = if p.chrome.fullscreen {
                            DisplayMode::Fullscreen
                        } else {
                            DisplayMode::Windowed
                        };
                    }
                    self.front.ui.metrics.insets = surface::insets(&p.window);
                    let extra_h = p.bar_strut.active_split().map_or(0, |(_, px)| {
                        (f64::from(px) / f64::from(scale.max(0.1))).round().max(0.0) as u32
                    });
                    self.front
                        .on_window_resized_with_bar(lw, lh, extra_h, scale);
                    p.window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(p) = self.primary.as_mut() {
                    let phys = surface::size(&p.window);
                    let scale = scale_factor as f32;
                    let lw = ((f64::from(phys.width)) / f64::from(scale.max(0.1)))
                        .round()
                        .max(1.0) as u32;
                    let lh = ((f64::from(phys.height)) / f64::from(scale.max(0.1)))
                        .round()
                        .max(1.0) as u32;
                    self.front.ui.metrics.insets = surface::insets(&p.window);
                    let extra_h = p.bar_strut.active_split().map_or(0, |(_, px)| {
                        (f64::from(px) / f64::from(scale.max(0.1))).round().max(0.0) as u32
                    });
                    self.front
                        .on_window_resized_with_bar(lw, lh, extra_h, scale);
                    p.window.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                if let Some(p) = self.primary.as_mut() {
                    p.modifiers = mods.state();
                }
            }
            WindowEvent::Focused(true) => {
                self.follow_opened();
                if std::mem::take(&mut self.front.ui.state.covered) {
                    self.front.ui.mark_dirty();
                }
            }
            WindowEvent::Ime(ime) => {
                self.input_method_wrote(ime);
            }
            WindowEvent::DroppedFile(path) => {
                let files = &self.front.ui.state.files;
                let shown = self.front.ui.state.modal == ModalKind::Files;
                let folder = if shown {
                    files.cwd.clone()
                } else {
                    String::new()
                };
                self.front.send_files(folder, vec![path]);
            }
            WindowEvent::Focused(false) => {
                self.keep_place();
                let hides = self.front.ui.state.on("hide_on_blur");
                if hides && self.front.mode == FrontMode::Streaming {
                    self.front.ui.state.covered = true;
                    self.front.ui.mark_dirty();
                }
                let said = self.keys.let_go_soft();
                self.say_all(said);
                self.keys.clear();
                if let Some(kr) = self.front.grab.on_focus_lost() {
                    self.front.send_control(kr);
                }
                if let Some(p) = self.primary.as_mut() {
                    apply_cursor_grab(&p.window, false, &mut p.cursor_grabbed);
                    p.applied_cursor = None;
                    p.chrome.grabbed = false;
                    p.window.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(p) = self.primary.as_mut()
                    && p.chrome.on_pointer_leave()
                {
                    p.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (lx, ly, win_w, win_h, btn_mask, chrome_changed, hit) = {
                    let Some(p) = self.primary.as_mut() else {
                        return;
                    };
                    let scale = p.window.scale_factor() as f32;
                    let lx = (position.x as f32) / scale.max(0.1);
                    let ly = (position.y as f32) / scale.max(0.1);
                    let phys = surface::size(&p.window);
                    let win_w = (phys.width as f32) / scale.max(0.1);
                    let win_h = (phys.height as f32) / scale.max(0.1);
                    p.pointer_logical = (lx, ly);
                    if p.chrome.drags(lx, ly) {
                        let _ = p.window.drag_window();
                        return;
                    }
                    let changed = p.chrome.on_pointer_move(lx, ly, win_w, win_h);
                    let hit = p.chrome.hit_test(lx, ly, win_w, win_h);
                    (lx, ly, win_w, win_h, p.mouse_buttons, changed, hit)
                };

                let ui_hit = self.front.ui.hit_test(lx, ly);
                if self.front.mode != FrontMode::Streaming || ui_hit != HitResult::PassThrough {
                    self.front
                        .handle_ui_input(&UiInput::PointerMove { x: lx, y: ly });
                } else if hit == ChromeHit::None
                    && let Some((sx, sy)) = map_overlay_pointer_to_stream(
                        &self.front.topology,
                        PRIMARY_DISPLAY_ID,
                        lx,
                        ly,
                        win_w,
                        win_h,
                        self.primary
                            .as_ref()
                            .and_then(|p| p.bar_strut.active_split()),
                        self.front
                            .latest_video
                            .as_ref()
                            .map(|f| (f.width, f.height)),
                    )
                {
                    self.front
                        .send_control(encoder::mouse_absolute(sx, sy, btn_mask, 0));
                }

                self.sync_primary_cursor();

                if (chrome_changed || self.front.ui.changed())
                    && let Some(p) = self.primary.as_ref()
                {
                    p.window.request_redraw();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let (lx, ly, win_w, win_h) = {
                    let Some(p) = self.primary.as_ref() else {
                        return;
                    };
                    let scale = p.window.scale_factor() as f32;
                    let phys = surface::size(&p.window);
                    (
                        p.pointer_logical.0,
                        p.pointer_logical.1,
                        (phys.width as f32) / scale.max(0.1),
                        (phys.height as f32) / scale.max(0.1),
                    )
                };

                if state == ElementState::Pressed
                    && let Some(p) = self.primary.as_mut()
                {
                    p.pressed_at = (lx, ly);
                    if self.seamless_overlay && !p.window.has_focus() {
                        // Raise immediately on button press rather than waiting for release so
                        // dragging a remote window brings it above host native windows at once.
                        p.window.focus_window();
                    }
                }

                // 1. Borderless chrome buttons, resize edges, title drag, and double-click maximize.
                if button == WinitMouseButton::Left {
                    match state {
                        ElementState::Pressed => {
                            let action =
                                self.primary.as_mut().map_or(ChromeClickAction::None, |p| {
                                    p.chrome.on_left_press(lx, ly, win_w, win_h, Instant::now())
                                });
                            if self.handle_chrome_action(event_loop, action) {
                                return;
                            }
                        }
                        ElementState::Released => {
                            if let Some(p) = self.primary.as_mut() {
                                p.chrome.on_left_release();
                            }
                        }
                    }
                }

                // 2. Route to `selkies-ui` if Hub/OSD owns this hit or click.
                let ui_hit = self.front.ui.hit_test(lx, ly);
                if self.front.mode != FrontMode::Streaming || ui_hit != HitResult::PassThrough {
                    if let Some(ui_btn) = winit_button_to_ui(button) {
                        let ui_ev = match state {
                            ElementState::Pressed => UiInput::PointerDown {
                                x: lx,
                                y: ly,
                                button: ui_btn,
                            },
                            ElementState::Released => UiInput::PointerUp {
                                x: lx,
                                y: ly,
                                button: ui_btn,
                            },
                        };
                        self.front.handle_ui_input(&ui_ev);
                        if let Some(p) = self.primary.as_ref() {
                            p.window.request_redraw();
                        }
                    }
                    return;
                }
                if state == ElementState::Pressed && self.front.ui.wants_keyboard_capture() {
                    // Clicking into the live stream while a floating dashboard (Pulse/Vector01)
                    // is open returns keyboard focus to the session without closing the panel.
                    self.front.ui.release_keyboard_capture();
                    if let Some(p) = self.primary.as_ref() {
                        p.window.request_redraw();
                    }
                }

                // 3. Forward pointer button transitions to remote Selkies session.
                let bit = winit_button_to_wire_bit(button);
                let btn_mask = if let Some(p) = self.primary.as_mut() {
                    if state == ElementState::Pressed {
                        p.mouse_buttons |= bit;
                    } else {
                        p.mouse_buttons &= !bit;
                    }
                    p.mouse_buttons
                } else {
                    0
                };
                if let Some((sx, sy)) = map_overlay_pointer_to_stream(
                    &self.front.topology,
                    PRIMARY_DISPLAY_ID,
                    lx,
                    ly,
                    win_w,
                    win_h,
                    self.primary
                        .as_ref()
                        .and_then(|p| p.bar_strut.active_split()),
                    self.front
                        .latest_video
                        .as_ref()
                        .map(|f| (f.width, f.height)),
                ) {
                    self.front
                        .send_control(encoder::mouse_absolute(sx, sy, btn_mask, 0));
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = wheel_pixels(delta);
                let (lx, ly) = self
                    .primary
                    .as_ref()
                    .map_or((0.0, 0.0), |p| p.pointer_logical);
                if self.front.mode != FrontMode::Streaming
                    || self.front.ui.hit_test(lx, ly) != HitResult::PassThrough
                {
                    self.front.handle_ui_input(&UiInput::Scroll {
                        x: lx,
                        y: ly,
                        dx,
                        dy,
                    });
                    if let Some(p) = self.primary.as_ref() {
                        p.window.request_redraw();
                    }
                }
            }
            WindowEvent::Touch(Touch {
                phase, location, ..
            }) => {
                let scale = self
                    .primary
                    .as_ref()
                    .map_or(1.0, |p| p.window.scale_factor() as f32);
                let lx = (location.x as f32) / scale.max(0.1);
                let ly = (location.y as f32) / scale.max(0.1);
                match phase {
                    TouchPhase::Started => {
                        self.front
                            .handle_ui_input(&UiInput::TouchDown { x: lx, y: ly });
                    }
                    TouchPhase::Ended => {
                        self.front
                            .handle_ui_input(&UiInput::TouchTap { x: lx, y: ly });
                    }
                    TouchPhase::Moved | TouchPhase::Cancelled => {}
                }
                if let Some(p) = self.primary.as_ref() {
                    p.window.request_redraw();
                }
            }
            // One that was down as the window came to the front was pressed for another.
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } if !(is_synthetic && event.state == ElementState::Pressed) => {
                match soft_keys::sort(event) {
                    Typed::Key(event) => self.handle_primary_key_event(&event),
                    Typed::Text(text) => {
                        self.input_method_wrote(Ime::Commit(text));
                        if let Some(p) = self.primary.as_ref() {
                            p.window.request_redraw();
                        }
                    }
                    Typed::Nothing => {}
                }
            }
            // A phone lets no program draw that it has put away.
            WindowEvent::RedrawRequested if self.away => {}
            WindowEvent::RedrawRequested => {
                self.render_primary();
            }
            _ => {}
        }
    }

    fn handle_chrome_action(
        &mut self,
        event_loop: &ActiveEventLoop,
        action: ChromeClickAction,
    ) -> bool {
        let Some(p) = self.primary.as_mut() else {
            return false;
        };
        match action {
            ChromeClickAction::None => false,
            ChromeClickAction::StartResize(edge) => {
                let _ = p.window.drag_resize_window(resize_edge_to_winit(edge));
                true
            }
            ChromeClickAction::Hold => true,
            ChromeClickAction::ToggleMaximize => {
                let next = !p.window.is_maximized();
                p.window.set_maximized(next);
                p.chrome.maximized = next;
                p.window.request_redraw();
                true
            }
            ChromeClickAction::Button(btn) => {
                match btn {
                    ChromeButton::ReturnToHub => {
                        self.front.return_to_hub();
                        p.chrome.set_in_session(false);
                        p.chrome.grabbed = false;
                        p.window.request_redraw();
                    }
                    ChromeButton::Fullscreen => {
                        let next = !surface::fills(&p.window, p.chrome.fullscreen);
                        surface::fill(&p.window, next);
                        p.chrome.fullscreen = next;
                        self.front.grab.set_fullscreen(next);
                        p.window.request_redraw();
                    }
                    ChromeButton::Minimize => {
                        p.window.set_minimized(true);
                    }
                    ChromeButton::Maximize => {
                        let next = !p.window.is_maximized();
                        p.window.set_maximized(next);
                        p.chrome.maximized = next;
                        p.window.request_redraw();
                    }
                    ChromeButton::Close => {
                        self.front.disconnect();
                        event_loop.exit();
                    }
                    ChromeButton::CameraOff => self.front.turn_camera(false),
                }
                true
            }
        }
    }

    /// Tells the session of the first display.
    fn say_all(&mut self, verbs: Vec<String>) {
        for verb in verbs {
            self.front.send_control(verb);
        }
    }

    fn handle_primary_key_event(&mut self, event: &KeyEvent) {
        let mods_state = self
            .primary
            .as_ref()
            .map_or(ModifiersState::empty(), |p| p.modifiers);
        let grab_mods = modifier_mask_from_winit(mods_state, event.physical_key, event.state);
        let ui_mods = UiModifiers {
            ctrl: grab_mods.ctrl,
            shift: grab_mods.shift,
            alt: grab_mods.alt,
            meta: grab_mods.meta,
        };

        if self.own_key(event, grab_mods) {
            return;
        }

        // The interface's own chord opens it over the session, which otherwise has every key.
        let own = ui_mods.ctrl
            && ui_mods.shift
            && !ui_mods.alt
            && !self.in_game()
            && self.chords()
            && event.physical_key == PhysicalKey::Code(WinitKeyCode::KeyM);

        // 1. In Streaming mode, GrabController always runs first so the user's grab/fullscreen
        // escape chord (default Ctrl+Alt+G) is guaranteed to work even during full keyboard grab.
        // A key that went down in the session goes up there, whoever has the keyboard by then.
        let released = event.state == ElementState::Released;
        if self.front.mode == FrontMode::Streaming
            && (released || !(own || self.front.ui.wants_keyboard_capture()))
        {
            match self.keys.change(event, grab_mods, &mut self.front.grab) {
                Does::Say(verbs) => {
                    self.say_all(verbs);
                    return;
                }
                Does::Grab {
                    grabbed,
                    exit_fullscreen,
                    say,
                } => {
                    self.say_all(say);
                    if let Some(p) = self.primary.as_mut() {
                        apply_cursor_grab(&p.window, grabbed, &mut p.cursor_grabbed);
                        if !grabbed {
                            p.applied_cursor = None;
                        }
                        p.chrome.grabbed = grabbed;
                        if exit_fullscreen {
                            p.window.set_fullscreen(None);
                            p.chrome.fullscreen = false;
                        }
                        p.window.request_redraw();
                    }
                    if !grabbed {
                        self.sync_primary_cursor();
                    }
                    return;
                }
                // It may be the interface's (Ctrl+Shift+M).
                Does::Local => {}
            }
        }

        // 2. Support Ctrl+V pasting from the local OS clipboard in Hub mode or while `selkies-ui`
        // captures keyboard focus (for example pasting SealSkin `ssk_...` App Keys).
        if event.state == ElementState::Pressed
            && (self.front.mode != FrontMode::Streaming || self.front.ui.wants_keyboard_capture())
            && ui_mods.ctrl
            && !ui_mods.alt
            && is_paste_key(event)
        {
            if let Some(text) = crate::clipboard_io::read_text_once() {
                let trimmed = text.trim_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    self.front
                        .handle_ui_input(&UiInput::TextInput(trimmed.to_owned()));
                    if let Some(p) = self.primary.as_ref() {
                        p.window.request_redraw();
                    }
                }
            }
            return;
        }

        // 3. Route pressed keys and committed text to `selkies-ui`.
        if event.state == ElementState::Pressed {
            if let Some(ui_key) = map_winit_key_to_ui(&event.logical_key) {
                self.front.handle_ui_input(&UiInput::KeyPress {
                    key: ui_key,
                    mods: ui_mods,
                });
            } else if let Some(text) = &event.text
                && !text.is_empty()
                && !ui_mods.ctrl
                && !ui_mods.alt
                && !ui_mods.meta
            {
                self.front
                    .handle_ui_input(&UiInput::TextInput(text.to_string()));
            }
            if let Some(p) = self.primary.as_ref() {
                p.window.request_redraw();
            }
        }
    }

    fn close_display(&mut self, win_id: WindowId) {
        self.leave(win_id);
        if let Some(sec) = self.secondaries.remove(&win_id) {
            self.front.topology.detach(&sec.id);
            self.front.forget_keys(&sec.id);
        }
    }

    /// Asks about what another program opened with this one, if any did.
    fn follow_opened(&mut self) {
        match crate::opened::take() {
            Some(Ok(link)) => self.front.open_link(link),
            Some(Err(err)) => {
                log::warn!(target: "desktop", "what was opened leads nowhere: {err}");
                self.front
                    .notice(ToastLevel::Error, "client.badAddress", "");
            }
            None => {}
        }
    }

    /// The system puts the program away. It may take its time next, so the server is told at once.
    fn put_away(&mut self) {
        let now = Instant::now();
        self.away = true;
        self.rest(true);
        self.front.seen.gone(now);
        self.front.look(false, None, now);
        self.awake.follow(None, self.front.runtime().handle());
    }

    /// Plays the session's sound on the devices there are, and says once where there is none.
    fn tend_sound(&mut self, now: Instant) {
        let in_session = self.front.has_active_session();
        let known = &mut self.front.ui.state.audio_devices;
        if self.audio.tend(in_session, known, now) {
            self.front.is_deaf = known.outputs.is_empty();
            self.front.ui.mark_dirty();
        }
        if let Some(why) = self.audio.take_silence() {
            self.front.notice(ToastLevel::Error, "client.noSound", &why);
        }
    }

    /// Tells the servers of each window whether anybody can see it, and of the primary's screen,
    /// and keeps that screen on while one shows a session.
    fn look_at_windows(&mut self, now: Instant) {
        if !self.away
            && self
                .looked
                .is_some_and(|at| now.duration_since(at) < LOOK_INTERVAL)
        {
            return;
        }
        self.looked = Some(now);
        let away = self.away;
        let sees = |window: &Window, covered: bool| {
            !away && !covered && window.is_minimized() != Some(true)
        };
        // The session's own windows or layer-shell bar show it even while host windows cover the
        // primary overlay window.
        let apart = self.seamless.is_some() || self.seamless_overlay;
        let seen = self
            .primary
            .as_ref()
            .is_some_and(|p| (apart && !away) || sees(&p.window, p.covered));
        let mut lit = self.primary.as_ref().filter(|_| seen).map(|p| &p.window);
        let monitor = self
            .primary
            .as_ref()
            .and_then(|p| p.window.current_monitor());
        let refresh = monitor.and_then(|monitor| monitor.refresh_rate_millihertz());
        self.front.look(seen, refresh.map(rate_of), now);
        for sec in self.secondaries.values_mut() {
            let seen = (self.seamless_overlay && !away) || sees(&sec.window, sec.covered);
            for verb in sec.seen.look(seen, true, sec.pictures, now) {
                sec.display.say(verb.to_owned());
            }
            sec.painter.await_picture(sec.seen.has_stopped());
            lit = lit.or(seen.then_some(&sec.window));
        }
        let lit = lit.filter(|_| self.front.mode == FrontMode::Streaming);
        let runtime = self.front.runtime();
        self.awake.follow(lit.map(AsRef::as_ref), runtime.handle());
    }

    /// Take what came of the displays beside the primary, which are there as long as its session is.
    fn poll_displays(&mut self) {
        let in_session = self.front.has_active_session();
        let mut closed = Vec::new();
        for (win_id, sec) in &mut self.secondaries {
            if !in_session {
                closed.push(*win_id);
                continue;
            }
            sec.painter.looks();
            let mut dirty = false;
            let newest = sec.newest.lock().clone();
            if let Some(picture) = newest.filter(|picture| picture.serial() != sec.counted) {
                self.front
                    .topology
                    .update_stream_size(&sec.id, picture.width, picture.height);
                sec.counted = picture.serial();
                sec.pictures = sec.pictures.wrapping_add(1);
                dirty = sec.painter.takes_pictures();
            }
            while let Some(event) = sec.display.try_next() {
                match event {
                    DisplayEvent::Still(still) => {
                        let overlay = Arc::make_mut(&mut sec.still_overlay);
                        for change in &still {
                            dirty |= overlay.change(change).is_ok();
                        }
                    }
                    DisplayEvent::Ended(why) => {
                        self.front.say_display_ended(&sec.id, &why);
                        closed.push(*win_id);
                    }
                }
            }
            if dirty {
                sec.window.request_redraw();
            }
        }
        for win_id in closed {
            self.close_display(win_id);
        }
    }

    fn handle_secondary_event(&mut self, win_id: WindowId, event: WindowEvent) {
        let Some(sec) = self.secondaries.get_mut(&win_id) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => self.close_display(win_id),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                let (width, height, scale) = sec.size();
                let (width, height) = (width.round().max(1.0), height.round().max(1.0));
                let extra_h = sec.bar_strut.active_split().map_or(0, |(_, px)| {
                    (f64::from(px) / f64::from(scale.max(0.1))).round().max(0.0) as u32
                });
                self.front.topology.update_display_size(
                    &sec.id,
                    width as u32,
                    (height as u32).saturating_add(extra_h),
                    scale,
                );
                if let Some(geom) = self.front.topology.display(&sec.id) {
                    let (width, height) = geom.aligned_stream_size();
                    sec.display.say(encoder::resize(width, height));
                }
                sec.chrome.maximized = sec.window.is_maximized();
                sec.chrome.fullscreen = sec.window.fullscreen().is_some();
                sec.window.request_redraw();
            }
            WindowEvent::Occluded(covered) => {
                sec.covered = covered;
                if let WindowRenderer::Canvas(canvas) = &sec.renderer {
                    canvas.cover(covered);
                }
                self.looked = None;
            }
            WindowEvent::ModifiersChanged(mods) => sec.modifiers = mods.state(),
            WindowEvent::Ime(Ime::Commit(text)) => {
                for verb in self.keys.commit(&text) {
                    self.front.tell(&sec.id, &sec.display, verb);
                }
            }
            WindowEvent::Ime(Ime::Preedit(text, _)) => self.keys.set_composing(!text.is_empty()),
            WindowEvent::Focused(false) => {
                self.keys.clear();
                if let Some(release) = self.front.grab.on_focus_lost() {
                    self.front.tell(&sec.id, &sec.display, release);
                }
                apply_cursor_grab(&sec.window, false, &mut sec.cursor_grabbed);
                sec.applied_cursor = None;
                sec.chrome.grabbed = false;
                sec.window.request_redraw();
            }
            WindowEvent::CursorLeft { .. } => {
                if sec.chrome.on_pointer_leave() {
                    sec.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (win_w, win_h, scale) = sec.size();
                let (lx, ly) = (position.x as f32 / scale, position.y as f32 / scale);
                sec.pointer_logical = (lx, ly);
                if sec.chrome.drags(lx, ly) {
                    let _ = sec.window.drag_window();
                    return;
                }
                if sec.chrome.on_pointer_move(lx, ly, win_w, win_h) {
                    sec.window.request_redraw();
                }
                if sec.chrome.hit_test(lx, ly, win_w, win_h) == ChromeHit::None {
                    self.point(win_id);
                }
                self.sync_secondary_cursor(win_id);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if state == ElementState::Pressed {
                    if self.seamless_overlay && !sec.window.has_focus() {
                        sec.window.focus_window();
                    }
                    if self.front.ui.wants_keyboard_capture() {
                        self.front.ui.release_keyboard_capture();
                        if let Some(p) = self.primary.as_ref() {
                            p.window.request_redraw();
                        }
                    }
                }
                let (win_w, win_h, _) = sec.size();
                let (lx, ly) = sec.pointer_logical;
                if button == WinitMouseButton::Left {
                    if state == ElementState::Pressed {
                        let chrome = &mut sec.chrome;
                        let action = chrome.on_left_press(lx, ly, win_w, win_h, Instant::now());
                        if self.handle_secondary_chrome(win_id, action) {
                            return;
                        }
                    } else {
                        sec.chrome.on_left_release();
                    }
                }
                if let Some(sec) = self.secondaries.get_mut(&win_id) {
                    let bit = winit_button_to_wire_bit(button);
                    if state == ElementState::Pressed {
                        sec.mouse_buttons |= bit;
                    } else {
                        sec.mouse_buttons &= !bit;
                    }
                }
                self.point(win_id);
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } if !(is_synthetic && event.state == ElementState::Pressed) => {
                self.handle_secondary_key(win_id, &event);
            }
            WindowEvent::RedrawRequested => self.render_secondary(win_id),
            _ => {}
        }
    }

    /// Tells the clipboard whether a window of the session has the focus, and lets go of the keys that
    /// waited for a copy.
    fn tend_clipboard(&mut self, now: Instant) {
        let own = self.primary.as_ref().map(|p| &p.window);
        let others = self.secondaries.values().map(|other| &other.window);
        let mut windows = own.into_iter().chain(others);
        let focused = windows.any(|window| window.has_focus())
            || self.seamless.as_ref().is_some_and(SeamlessHost::has_focus);
        self.front.set_focused(focused);
        if now.saturating_duration_since(self.last_clipboard_poll) >= CLIPBOARD_POLL_INTERVAL {
            self.last_clipboard_poll = now;
            self.front.poll_local_clipboard();
        }
        for (display, verb) in self.front.release_keys() {
            if let Some(other) = self.secondaries.values().find(|other| other.id == display) {
                other.display.say(verb);
            }
        }
    }

    /// Say where the pointer is on the display, and which buttons it holds.
    fn point(&self, win_id: WindowId) {
        let Some(sec) = self.secondaries.get(&win_id) else {
            return;
        };
        let (win_w, win_h, _) = sec.size();
        let (lx, ly) = sec.pointer_logical;
        if let Some((sx, sy)) = map_overlay_pointer_to_stream(
            &self.front.topology,
            &sec.id,
            lx,
            ly,
            win_w,
            win_h,
            sec.bar_strut.active_split(),
            sec.newest.lock().as_ref().map(|f| (f.width, f.height)),
        ) {
            let buttons = sec.mouse_buttons;
            let verb = encoder::mouse_absolute(sx, sy, buttons, 0);
            self.front.tell(&sec.id, &sec.display, verb);
        }
    }

    /// The cursor over a display beside the primary is the session's, as it is over the primary.
    fn sync_secondary_cursor(&mut self, win_id: WindowId) {
        let (Some(sec), Some(primary)) = (self.secondaries.get_mut(&win_id), &self.primary) else {
            return;
        };
        let (win_w, win_h, _) = sec.size();
        let (lx, ly) = sec.pointer_logical;
        let (window, applied) = (&sec.window, &mut sec.applied_cursor);
        match sec.chrome.hit_test(lx, ly, win_w, win_h) {
            ChromeHit::Resize(edge) => {
                apply_icon_cursor(window, applied, resize_edge_to_cursor(edge));
            }
            ChromeHit::Button(_) => apply_icon_cursor(window, applied, CursorIcon::Pointer),
            ChromeHit::DragTitleBar => apply_icon_cursor(window, applied, CursorIcon::Default),
            ChromeHit::None => {
                apply_remote_cursor(window, applied, &primary.active_remote_cursor);
            }
        }
    }

    /// Do what a press on the window's own bar asks for; whether it was one.
    fn handle_secondary_chrome(&mut self, win_id: WindowId, action: ChromeClickAction) -> bool {
        let Some(sec) = self.secondaries.get_mut(&win_id) else {
            return true;
        };
        match action {
            ChromeClickAction::None => return false,
            ChromeClickAction::StartResize(edge) => {
                let _ = sec.window.drag_resize_window(resize_edge_to_winit(edge));
            }
            ChromeClickAction::Hold => {}
            ChromeClickAction::ToggleMaximize
            | ChromeClickAction::Button(ChromeButton::Maximize) => {
                let next = !sec.window.is_maximized();
                sec.window.set_maximized(next);
                sec.chrome.maximized = next;
            }
            ChromeClickAction::Button(ChromeButton::ReturnToHub | ChromeButton::CameraOff) => {}
            ChromeClickAction::Button(ChromeButton::Close) => self.close_display(win_id),
            ChromeClickAction::Button(ChromeButton::Minimize) => sec.window.set_minimized(true),
            ChromeClickAction::Button(ChromeButton::Fullscreen) => {
                let next = sec.window.fullscreen().is_none();
                let fullscreen = next.then_some(Fullscreen::Borderless(None));
                sec.window.set_fullscreen(fullscreen);
                sec.chrome.fullscreen = next;
            }
        }
        true
    }

    /// Type a key on the display's own connection, in order with what is pointed at there.
    fn handle_secondary_key(&mut self, win_id: WindowId, event: &KeyEvent) {
        let Some(sec) = self.secondaries.get_mut(&win_id) else {
            return;
        };
        let modifiers = modifier_mask_from_winit(sec.modifiers, event.physical_key, event.state);
        match self.keys.change(event, modifiers, &mut self.front.grab) {
            Does::Grab {
                grabbed,
                exit_fullscreen,
                say,
            } => {
                for verb in say {
                    self.front.tell(&sec.id, &sec.display, verb);
                }
                apply_cursor_grab(&sec.window, grabbed, &mut sec.cursor_grabbed);
                sec.chrome.grabbed = grabbed;
                if exit_fullscreen {
                    sec.window.set_fullscreen(None);
                    sec.chrome.fullscreen = false;
                }
                sec.window.request_redraw();
                if !grabbed {
                    sec.applied_cursor = None;
                    self.sync_secondary_cursor(win_id);
                }
            }
            Does::Say(verbs) => {
                for verb in verbs {
                    self.front.tell(&sec.id, &sec.display, verb);
                }
            }
            Does::Local => {}
        }
    }
}

impl ApplicationHandler for DesktopApp {
    #[cfg(target_os = "ios")]
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: winit::event::StartCause) {
        // What started the program comes right after.
        if cause == winit::event::StartCause::Init {
            crate::opened::listen();
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.follow_opened();
        (self.away, self.looked) = (false, None);
        self.rest(false);
        if let Some(p) = &self.primary {
            p.window.request_redraw();
            return;
        }
        let attrs = window_identity(Window::default_attributes())
            .with_title(self.front.stream_title())
            .with_decorations(false)
            .with_transparent(!cfg!(any(target_os = "android", target_os = "ios")))
            .with_resizable(true)
            // It is shown once a screen reader can be told of it.
            .with_visible(false)
            .with_min_inner_size(LogicalSize::<f64>::from(place::LEAST));
        let kept = self.front.vault.prefs.window;
        let areas = place::areas(event_loop);
        let maximized = kept.map_or_else(
            || areas.first().is_some_and(place::Area::is_small),
            |kept| kept.maximized,
        );
        let attrs = opened_at(attrs, place::first(kept.as_ref(), &areas)).with_maximized(maximized);

        let painter = Arc::clone(&self.front.painter);
        let Some((window, renderer)) = self.create_window_and_renderer(event_loop, attrs, &painter)
        else {
            self.windowless = true;
            event_loop.exit();
            return;
        };
        self.voice = Some(Voice::new(event_loop, &window, &self.wake));
        window.set_visible(true);
        // A window manager of X11 does not hear it of a window that is not shown.
        if maximized && !window.is_maximized() {
            window.set_maximized(true);
        }

        let mut chrome = ChromeState::new(
            self.front.stream_title(),
            self.front.grab.shortcut().display_label(),
        );
        chrome.show_hub_button = true;
        chrome.set_in_session(self.front.mode == FrontMode::Streaming);

        // A phone takes the window away with the program and wants another one after.
        let mode = &mut self.front.ui.state.snapshot.display_mode;
        if std::mem::take(&mut self.launch.fullscreen) {
            *mode = DisplayMode::Fullscreen;
        }
        if *mode == DisplayMode::Fullscreen {
            surface::fill(&window, true);
            chrome.fullscreen = true;
            self.front.grab.set_fullscreen(true);
        }

        let scale = window.scale_factor() as f32;
        let phys = surface::size(&window);
        let lw = ((f64::from(phys.width)) / f64::from(scale.max(0.1)))
            .round()
            .max(1.0) as u32;
        let lh = ((f64::from(phys.height)) / f64::from(scale.max(0.1)))
            .round()
            .max(1.0) as u32;
        self.front.ui.metrics.insets = surface::insets(&window);
        self.front.on_window_resized(lw, lh, scale);
        window.request_redraw();

        self.primary = Some(PrimaryWindow {
            window,
            renderer,
            covered: false,
            chrome,
            ui_surface: None,
            chrome_rgba: Vec::new(),
            still_scratch: Vec::new(),
            pointer_logical: (0.0, 0.0),
            pressed_at: (0.0, 0.0),
            mouse_buttons: 0,
            modifiers: ModifiersState::empty(),
            cursor_grabbed: false,
            active_remote_cursor: ActiveRemoteCursor::Default,
            remote_cursor_cache: HashMap::new(),
            applied_cursor: None,
            next_custom_cursor_id: 1,
            click_through: ClickThrough::new(),
            bar_strut: BarStrut::new(),
            last_active_split: None,
            last_bar_strip: None,
        });
    }

    /// Android takes the surface of a program it puts in the background; [`Self::resumed`] makes
    /// the window anew. No other system calls this.
    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        // iOS says so whenever something lies over the program, which is still seen beneath and
        // keeps its window. There the window is covered once the program is put away.
        if cfg!(target_os = "ios") {
            return;
        }
        self.put_away();
        self.leave_primary();
        self.softbuffer_ctx = None;
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let is_primary = self
            .primary
            .as_ref()
            .is_some_and(|p| p.window.id() == window_id);
        if is_primary && let Some((voice, p)) = self.voice.as_mut().zip(self.primary.as_ref()) {
            voice.window_event(&p.window, &event);
        }
        let event = self.as_clicked(window_id, event);
        if self.take_by_game(window_id, &event) || self.take_by_hand(event_loop, window_id, &event)
        {
            // It was the session's.
        } else if is_primary {
            self.handle_primary_event(event_loop, event);
        } else if self.secondaries.contains_key(&window_id) {
            self.handle_secondary_event(window_id, event);
        } else if let Some(host) = self.seamless.as_mut().filter(|h| h.owns(window_id)) {
            if matches!(event, WindowEvent::Focused(false)) {
                self.keys.clear();
            }
            match event {
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic,
                    ..
                } => {
                    if !(is_synthetic && event.state == ElementState::Pressed) {
                        self.handle_primary_key_event(&event);
                    }
                }
                WindowEvent::Ime(ime) => self.input_method_wrote(ime),
                WindowEvent::ModifiersChanged(mods) => {
                    if let Some(p) = self.primary.as_mut() {
                        p.modifiers = mods.state();
                    }
                }
                event => host.event(window_id, &event, &mut self.front),
            }
        }
        self.process_window_actions(event_loop);
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta } = event {
            self.went(delta);
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.keep_place();
        self.hands.pens.close();
        // The window may take its time to go, and shows nothing more meanwhile.
        if self.front.has_camera() {
            self.front.turn_camera(false);
        }
        // Release Wayland idle-inhibit proxies and windows while the event loop's display
        // connection is still alive.
        self.awake.follow(None, self.front.runtime().handle());
        self.secondaries.clear();
        self.leave_primary();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        self.front.painter.looks();
        let dt_ms = u32::try_from(now.saturating_duration_since(self.last_tick).as_millis())
            .unwrap_or(16)
            .min(100);
        self.last_tick = now;

        if std::mem::take(&mut self.placed)
            && let Some(p) = self.primary.as_ref()
        {
            self.place = place::now(&p.window, self.place);
        }
        self.take_picked();
        self.take_wishes();
        self.work_player();
        #[cfg(target_os = "android")]
        self.take_writing();
        self.sync_input_method();
        self.work_keys(now);
        if let Some((voice, p)) = self.voice.as_mut().zip(self.primary.as_ref()) {
            let title = self.front.stream_title();
            let ui = &self.front.ui;
            for input in voice.exchange(&p.window, title, || ui.words()) {
                self.front.handle_ui_input(&input);
            }
        }
        let is_gpu = self.primary.as_ref().is_some_and(PrimaryWindow::is_gpu);
        let painter = &self.front.painter;
        painter.draw_from_memory(!is_gpu);
        let mut primary_dirty = self.front.poll_session_events();
        let moved = self.front.ui.tick(dt_ms, is_gpu);

        // Sync Hub-vs-Session CSD split and keep keyboard grab disengaged by default when entering
        // a live stream so normal desktop typing works immediately while Alt+Tab and Super stay
        // local until the user explicitly presses the grab chord (Ctrl+Alt+G).
        if self.front.mode != self.prev_mode {
            let streaming = self.front.mode == FrontMode::Streaming;
            if let Some(p) = self.primary.as_mut() {
                p.chrome.show_hub_button = true;
                p.chrome.set_in_session(streaming && !self.seamless_overlay);
                if streaming {
                    let shortcut = self.front.grab.shortcut();
                    let fs = self.front.grab.is_fullscreen();
                    self.front.grab =
                        selkies_client_core::input::GrabController::new(shortcut, false);
                    self.front.grab.set_fullscreen(fs);
                    apply_cursor_grab(&p.window, false, &mut p.cursor_grabbed);
                    p.applied_cursor = None;
                    p.chrome.grabbed = false;
                } else {
                    apply_cursor_grab(&p.window, false, &mut p.cursor_grabbed);
                    p.applied_cursor = None;
                    p.chrome.grabbed = false;
                    if !self.front.has_active_session() {
                        self.front.ear.reset();
                    }
                }
            }
            self.prev_mode = self.front.mode.clone();
            self.looked = None;
            if streaming && self.launch.seamless {
                self.front.start_seamless();
            }
            self.sync_primary_cursor();
            primary_dirty = true;
        }

        // Refresh running SealSkin session preview screenshots periodically while in Hub mode.
        if self.front.mode == FrontMode::Hub {
            self.front.poll_hub_preview_refresh();
        }

        // What the controllers say wakes this thread.
        self.gamepads
            .follow(self.front.mode == FrontMode::Streaming);
        let (verbs, pads) = self.gamepads.take();
        for verb in verbs {
            self.front.send_control(verb);
        }
        if let Some(pads) = pads {
            self.front.ui.state.replace_gamepads(pads);
            if self.front.ui.state.dashboard_open || self.front.ui.state.touch_gamepad_open {
                self.front.ui.rebuild();
                self.front.ui.mark_dirty();
            }
        }
        self.tend_clipboard(now);

        self.process_window_actions(event_loop);
        self.poll_displays();
        self.guard_camera(now);
        if let Some(p) = &mut self.primary
            && p.chrome.camera != self.front.has_camera()
        {
            p.chrome.camera = self.front.has_camera();
            p.window.request_redraw();
        }
        self.sync_seamless(event_loop);
        self.drain_bar_pointer_events();

        if primary_dirty || moved || self.front.ui.changed() {
            self.sync_primary_cursor();
        }

        let animating =
            self.front.ui.clock.is_active() || self.front.ui.state.hub.transition.is_active();
        let steps = moved || animating || self.front.ui.changed();
        if (primary_dirty || (steps && self.steps.due(now)))
            && let Some(p) = self.primary.as_ref()
        {
            p.window.request_redraw();
        }

        self.look_at_windows(now);
        self.tend_sound(now);
        if let Some(why) = self.audio.take_unheard() {
            self.front.say_unheard(&why);
        }
        self.tick_hands(event_loop, now);
        self.tick_game();

        event_loop.set_control_flow(self.next_turn(now, steps));
    }
}

/// Launches the native borderless multi-window desktop Selkies client.
pub fn run_desktop_app(config: DesktopLaunchConfig) -> Result<(), DesktopError> {
    let builder = EventLoop::builder();
    run(builder, config).map(|_| ())
}

/// Runs the same host in Android's `NativeActivity`, its state in the folder the system gives the
/// application, connected to the address `adb` names, if any.
///
/// It returns when the system destroys the activity, which it does to make it anew after a change
/// that no manifest can name, such as another theme, and then calls this again in the same process.
/// The session of the last one is opened again.
#[cfg(target_os = "android")]
pub fn run_android_app(app: AndroidApp) -> Result<(), DesktopError> {
    use winit::platform::android::EventLoopBuilderExtAndroid as _;

    static LEFT: parking_lot::Mutex<Option<ClientConfig>> = parking_lot::Mutex::new(None);

    log::info!(target: "desktop", "the activity starts");
    surface::belongs_to(&app);
    let host = crate::mobile::android_host_config(&app);
    let mut config = DesktopLaunchConfig::default();
    if let Some(crate::handlers::HandoffIntent::DirectConnect {
        config: direct,
        shell,
        fullscreen,
    }) = host.initial_intent()
    {
        config.direct_connect = Some(direct);
        config.shell = shell;
        config.fullscreen = fullscreen;
    } else if host.initial_handoff_url.is_some() {
        log::warn!(target: "desktop", "the address to open names no Selkies server");
    }
    if let Some(left) = LEFT.lock().take() {
        config.direct_connect = Some(left);
    }
    config.data_dir = Some(host.data_dir);
    let mut builder = EventLoop::builder();
    builder.with_android_app(app);
    let ended = run(builder, config)?;
    *LEFT.lock() = ended.front.open_session();
    log::info!(target: "desktop", "the activity ends");
    Ok(())
}

/// Runs the host until it is to end, and returns what is left of it.
fn run(
    mut builder: EventLoopBuilder<()>,
    config: DesktopLaunchConfig,
) -> Result<DesktopApp, DesktopError> {
    let event_loop = builder
        .build()
        .map_err(|e| DesktopError::EventLoop(e.to_string()))?;
    let mut app = DesktopApp::new(config, event_loop.create_proxy())?;
    let run_result = event_loop.run_app(&mut app);
    // Drop foreign Wayland proxies (idle inhibitor) and windows before `event_loop` disconnects
    // its display on return, even if `run_app` exited with a protocol error without `exiting()`.
    app.awake.follow(None, app.front.runtime().handle());
    app.secondaries.clear();
    app.leave_primary();
    run_result.map_err(|e| DesktopError::EventLoop(e.to_string()))?;
    if app.windowless {
        return Err(DesktopError::EventLoop(
            "the system made no window; the log says why".to_owned(),
        ));
    }
    Ok(app)
}

/// Has a window open where it is told to, or where the system puts it. On a phone the window is
/// the screen, and iOS would make it as small as it is asked to be.
fn opened_at(attrs: WindowAttributes, opening: Option<place::Opening>) -> WindowAttributes {
    if cfg!(any(target_os = "android", target_os = "ios")) {
        return attrs;
    }
    let Some(place::Opening { at, size }) = opening else {
        return attrs.with_inner_size(LogicalSize::new(
            DEFAULT_WINDOW_WIDTH,
            DEFAULT_WINDOW_HEIGHT,
        ));
    };
    attrs
        .with_inner_size(PhysicalSize::new(size.0, size.1))
        .with_position(PhysicalPosition::new(at.0, at.1))
}

/// Marks a window as the program's, for the taskbar: on Linux the name of its desktop entry
/// (`infra/client/selkies-client.desktop`), whatever file the program was started as, and the
/// icon where a window brings its own (X11 and Windows; elsewhere the entry or the bundle has it).
pub fn window_identity(attrs: WindowAttributes) -> WindowAttributes {
    #[cfg(target_os = "linux")]
    let attrs = {
        // The name is one for X11 and Wayland, whichever trait sets it
        use winit::platform::x11::WindowAttributesExtX11 as _;
        attrs.with_name("selkies-client", "selkies-client")
    };
    attrs.with_window_icon(window_icon())
}

fn window_icon() -> Option<Icon> {
    let icon = include_bytes!("../assets/icon.png");
    let mut reader = png::Decoder::new(std::io::Cursor::new(&icon[..]))
        .read_info()
        .ok()?;
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut pixels).ok()?;
    Icon::from_rgba(pixels, frame.width, frame.height).ok()
}

/// How far a turn of the wheel scrolls.
const fn wheel_pixels(delta: MouseScrollDelta) -> (f32, f32) {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => (-x * 48.0, -y * 48.0),
        MouseScrollDelta::PixelDelta(pos) => (-(pos.x as f32), -(pos.y as f32)),
    }
}

/// Maps a stream-space [`ChopMask`] into physical window pixel rectangles using the exact
/// Returns the vertical `[y_start, y_end)` stream crop for a seamless overlay window when a
/// Wayland layer-shell bar strut renders the reserved bar strip separately.
/// Maps a logical pointer position `(lx, ly)` inside a seamless overlay window to full-stream
/// `(stream_x, stream_y)` coordinates, accounting for any split bar crop.
#[expect(
    clippy::too_many_arguments,
    reason = "pure coordinate transform grouping window, split, and stream bounds"
)]
fn map_overlay_pointer_to_stream(
    topology: &selkies_client_core::monitors::MonitorTopology,
    display_id: &str,
    lx: f32,
    ly: f32,
    win_w: f32,
    win_h: f32,
    split: Option<(BarEdge, u32)>,
    stream_size: Option<(u32, u32)>,
) -> Option<(i32, i32)> {
    let Some((sw, sh)) = stream_size else {
        let pt = topology.map_letterboxed_window_to_stream(display_id, lx, ly, win_w, win_h)?;
        return Some((pt.stream_x, pt.stream_y));
    };
    let Some((cy0, cy1)) = split_crop_y(split, sh) else {
        let pt = topology.map_letterboxed_window_to_stream(display_id, lx, ly, win_w, win_h)?;
        return Some((pt.stream_x, pt.stream_y));
    };
    let crop_h = cy1 - cy0;
    let vp = ViewportRect::fit_aspect(win_w.max(1.0), win_h.max(1.0), sw.max(1), crop_h.max(1));
    let nx = ((lx - vp.origin_x) / vp.width.max(1.0)).clamp(0.0, 1.0);
    let ny = ((ly - vp.origin_y) / vp.height.max(1.0)).clamp(0.0, 1.0);
    let max_x = i32::try_from(sw.saturating_sub(1)).unwrap_or(0);
    let max_y = i32::try_from(sh.saturating_sub(1)).unwrap_or(0);
    let sx = ((nx * (sw.saturating_sub(1) as f32)).round() as i32).clamp(0, max_x);
    let sy = i32::try_from(cy0)
        .unwrap_or(0)
        .saturating_add((ny * (crop_h.saturating_sub(1) as f32)).round() as i32)
        .clamp(0, max_y);
    Some((sx, sy))
}

/// Extra logical-pixel click-through margin around remote windows so CSD invisible outer resize
/// borders and corners stay grabbable over the host desktop without changing the visual chop mask.
const SEAMLESS_RESIZE_SLOP_LOGICAL: f64 = 10.0;

/// Expands each `(x, y, w, h)` physical click-through rectangle outward by `slop_px`, clamped to
/// `[0..fb_w, 0..fb_h]`.
fn inflate_click_rects(rects: &mut [(i32, i32, i32, i32)], slop_px: i32, fb_w: u32, fb_h: u32) {
    if slop_px <= 0 {
        return;
    }
    let max_w = i32::try_from(fb_w).unwrap_or(i32::MAX);
    let max_h = i32::try_from(fb_h).unwrap_or(i32::MAX);
    for (x, y, w, h) in rects.iter_mut() {
        if *w <= 0 || *h <= 0 {
            continue;
        }
        let x0 = x.saturating_sub(slop_px).clamp(0, max_w);
        let y0 = y.saturating_sub(slop_px).clamp(0, max_h);
        let x1 = x.saturating_add(*w).saturating_add(slop_px).clamp(0, max_w);
        let y1 = y.saturating_add(*h).saturating_add(slop_px).clamp(0, max_h);
        *x = x0;
        *y = y0;
        *w = x1.saturating_sub(x0);
        *h = y1.saturating_sub(y0);
    }
}

/// Projects physical stream [`ChopMask`] rectangles into physical window pixels using the same
/// letterbox viewport transform used by the GPU presenter (respecting any vertical `crop_y`).
fn map_chop_to_window(
    mask: &ChopMask,
    stream_w: u32,
    stream_h: u32,
    fb_w: u32,
    fb_h: u32,
    crop_y: Option<(u32, u32)>,
) -> Vec<(i32, i32, i32, i32)> {
    let crop = crop_y
        .filter(|&(y0, y1)| y1 > y0 && y0 < stream_h)
        .map(|(y0, y1)| (y0, y1.min(stream_h)));
    let eff_h = crop.map_or(stream_h, |(y0, y1)| y1 - y0).max(1);
    let vp = ViewportRect::fit_aspect(fb_w as f32, fb_h as f32, stream_w.max(1), eff_h);
    let mw = f32::from(mask.width().max(1));
    let mh = f32::from(mask.height().max(1));
    let (cy0, cy1) = crop.map_or((0.0, mh), |(y0, y1)| {
        let sy = mh / (stream_h.max(1) as f32);
        ((y0 as f32) * sy, (y1 as f32) * sy)
    });
    let crop_span = (cy1 - cy0).max(1.0);
    let mut out = Vec::with_capacity(mask.rect_count());
    for rect in mask.iter_rects() {
        let ry0 = f32::from(rect.y).max(cy0);
        let ry1 = f32::from(rect.y.saturating_add(rect.h)).min(cy1);
        if ry1 <= ry0 {
            continue;
        }
        let u0 = f32::from(rect.x) / mw;
        let u1 = f32::from(rect.x.saturating_add(rect.w)) / mw;
        let dy0 = (ry0 - cy0) / crop_span;
        let dy1 = (ry1 - cy0) / crop_span;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "window pixel coordinates fit cleanly inside i32"
        )]
        let x0 = (vp.origin_x + u0 * vp.width).floor() as i32;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "window pixel coordinates fit cleanly inside i32"
        )]
        let y0 = (vp.origin_y + dy0 * vp.height).floor() as i32;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "window pixel coordinates fit cleanly inside i32"
        )]
        let x1 = (vp.origin_x + u1 * vp.width).ceil() as i32;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "window pixel coordinates fit cleanly inside i32"
        )]
        let y1 = (vp.origin_y + dy1 * vp.height).ceil() as i32;
        if x1 > x0 && y1 > y0 {
            out.push((x0, y0, x1 - x0, y1 - y0));
        }
    }
    out
}

/// Detects which edge (`"top"` or `"bottom"`) the remote desktop panel should sit on so it does
/// not overlap the host OS taskbar, inferred from the maximized overlay window's position within
/// its monitor.
fn detect_opposite_panel_edge(window: &Window) -> Option<&'static str> {
    let monitor = window.current_monitor()?;
    let mon_pos = monitor.position();
    let mon_size = monitor.size();
    let win_size = window.inner_size();
    if let Ok(win_pos) = window.outer_position() {
        let top_gap = win_pos.y.saturating_sub(mon_pos.y);
        let win_bottom = win_pos
            .y
            .saturating_add(i32::try_from(win_size.height).unwrap_or(0));
        let mon_bottom = mon_pos
            .y
            .saturating_add(i32::try_from(mon_size.height).unwrap_or(0));
        let bottom_gap = mon_bottom.saturating_sub(win_bottom);
        if top_gap > 8 && top_gap >= bottom_gap {
            return Some("bottom");
        }
        if bottom_gap > 8 {
            return Some("top");
        }
    }
    Some("top")
}

fn apply_cursor_grab(window: &Window, grabbed: bool, current: &mut bool) {
    if grabbed == *current {
        return;
    }
    if grabbed {
        // Where the pointer cannot be kept in (macOS) it stays free: locked, it would stand still.
        *current = window.set_cursor_grab(CursorGrabMode::Confined).is_ok();
    } else {
        let _ = window.set_cursor_grab(CursorGrabMode::None);
        window.set_cursor_visible(true);
        *current = false;
    }
}

const fn resize_edge_to_winit(edge: ResizeEdge) -> ResizeDirection {
    match edge {
        ResizeEdge::North => ResizeDirection::North,
        ResizeEdge::South => ResizeDirection::South,
        ResizeEdge::East => ResizeDirection::East,
        ResizeEdge::West => ResizeDirection::West,
        ResizeEdge::NorthEast => ResizeDirection::NorthEast,
        ResizeEdge::NorthWest => ResizeDirection::NorthWest,
        ResizeEdge::SouthEast => ResizeDirection::SouthEast,
        ResizeEdge::SouthWest => ResizeDirection::SouthWest,
    }
}

const fn resize_edge_to_cursor(edge: ResizeEdge) -> CursorIcon {
    match edge {
        ResizeEdge::North => CursorIcon::NResize,
        ResizeEdge::South => CursorIcon::SResize,
        ResizeEdge::East => CursorIcon::EResize,
        ResizeEdge::West => CursorIcon::WResize,
        ResizeEdge::NorthEast => CursorIcon::NeResize,
        ResizeEdge::NorthWest => CursorIcon::NwResize,
        ResizeEdge::SouthEast => CursorIcon::SeResize,
        ResizeEdge::SouthWest => CursorIcon::SwResize,
    }
}

const fn cursor_kind_to_winit(kind: CursorKind) -> CursorIcon {
    match kind {
        CursorKind::Default => CursorIcon::Default,
        CursorKind::Pointer => CursorIcon::Pointer,
        CursorKind::Grab => CursorIcon::Grab,
        CursorKind::Grabbing => CursorIcon::Grabbing,
        CursorKind::EwResize => CursorIcon::EwResize,
        CursorKind::NsResize => CursorIcon::NsResize,
        CursorKind::Text => CursorIcon::Text,
    }
}

const fn winit_button_to_ui(button: WinitMouseButton) -> Option<UiMouseButton> {
    match button {
        WinitMouseButton::Left => Some(UiMouseButton::Left),
        WinitMouseButton::Right => Some(UiMouseButton::Right),
        WinitMouseButton::Middle => Some(UiMouseButton::Middle),
        _ => None,
    }
}

const fn winit_button_to_wire_bit(button: WinitMouseButton) -> u32 {
    match button {
        WinitMouseButton::Left => MOUSE_BUTTON_PRIMARY,
        WinitMouseButton::Middle => MOUSE_BUTTON_MIDDLE,
        WinitMouseButton::Right => MOUSE_BUTTON_SECONDARY,
        // The wheel's bits, which mean these buttons in a message without notches.
        WinitMouseButton::Back => MOUSE_BUTTON_SCROLL_DOWN,
        WinitMouseButton::Forward => MOUSE_BUTTON_SCROLL_UP,
        WinitMouseButton::Other(_) => 0,
    }
}

/// The modifiers that are held once a key's change is done. The key of a modifier counts at once,
/// as winit tells of its state after the key.
pub fn modifier_mask_from_winit(
    mods: ModifiersState,
    physical: PhysicalKey,
    state: ElementState,
) -> ModifierMask {
    let pressed = state == ElementState::Pressed;
    let mut mask = ModifierMask {
        ctrl: mods.control_key(),
        alt: mods.alt_key(),
        shift: mods.shift_key(),
        meta: mods.super_key(),
    };
    if let PhysicalKey::Code(code) = physical {
        match code {
            WinitKeyCode::ControlLeft | WinitKeyCode::ControlRight => mask.ctrl = pressed,
            WinitKeyCode::AltLeft | WinitKeyCode::AltRight => mask.alt = pressed,
            WinitKeyCode::ShiftLeft | WinitKeyCode::ShiftRight => mask.shift = pressed,
            WinitKeyCode::SuperLeft | WinitKeyCode::SuperRight => mask.meta = pressed,
            _ => {}
        }
    }
    mask
}

fn is_paste_key(event: &KeyEvent) -> bool {
    matches!(&event.logical_key, Key::Character(ch) if ch.eq_ignore_ascii_case("v"))
        || matches!(event.physical_key, PhysicalKey::Code(WinitKeyCode::KeyV))
}

fn map_winit_key_to_ui(key: &Key) -> Option<UiKeyCode> {
    match key {
        Key::Named(named) => match named {
            NamedKey::ArrowUp => Some(UiKeyCode::ArrowUp),
            NamedKey::ArrowDown => Some(UiKeyCode::ArrowDown),
            NamedKey::ArrowLeft => Some(UiKeyCode::ArrowLeft),
            NamedKey::ArrowRight => Some(UiKeyCode::ArrowRight),
            NamedKey::Enter => Some(UiKeyCode::Enter),
            NamedKey::Escape => Some(UiKeyCode::Escape),
            NamedKey::Tab => Some(UiKeyCode::Tab),
            NamedKey::Space => Some(UiKeyCode::Space),
            NamedKey::Backspace => Some(UiKeyCode::Backspace),
            NamedKey::Delete => Some(UiKeyCode::Delete),
            NamedKey::Home => Some(UiKeyCode::Home),
            NamedKey::End => Some(UiKeyCode::End),
            NamedKey::PageUp => Some(UiKeyCode::PageUp),
            NamedKey::PageDown => Some(UiKeyCode::PageDown),
            NamedKey::F1 => Some(UiKeyCode::F1),
            NamedKey::F2 => Some(UiKeyCode::F2),
            NamedKey::F3 => Some(UiKeyCode::F3),
            NamedKey::F4 => Some(UiKeyCode::F4),
            NamedKey::F5 => Some(UiKeyCode::F5),
            NamedKey::F6 => Some(UiKeyCode::F6),
            NamedKey::F7 => Some(UiKeyCode::F7),
            NamedKey::F8 => Some(UiKeyCode::F8),
            NamedKey::F9 => Some(UiKeyCode::F9),
            NamedKey::F10 => Some(UiKeyCode::F10),
            NamedKey::F11 => Some(UiKeyCode::F11),
            NamedKey::F12 => Some(UiKeyCode::F12),
            _ => None,
        },
        Key::Character(ch_str) => {
            let mut chars = ch_str.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            match ch {
                '/' => Some(UiKeyCode::Slash),
                '`' => Some(UiKeyCode::Backquote),
                ' ' => Some(UiKeyCode::Space),
                other => Some(UiKeyCode::Char(other)),
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mouses_buttons_have_the_bits_of_the_page() {
        let bits = [
            (WinitMouseButton::Left, 1),
            (WinitMouseButton::Middle, 2),
            (WinitMouseButton::Right, 4),
            (WinitMouseButton::Back, 8),
            (WinitMouseButton::Forward, 16),
            (WinitMouseButton::Other(9), 0),
        ];
        for (button, bit) in bits {
            assert_eq!(winit_button_to_wire_bit(button), bit, "{button:?}");
        }
    }

    #[test]
    fn a_window_has_the_programs_icon() {
        assert!(window_icon().is_some());
    }

    #[test]
    fn overlay_pointer_mapping_offsets_top_and_bottom_split_bars_accurately() {
        let geom = DisplayGeometry::from_physical(PRIMARY_DISPLAY_ID, 2560, 1392, 1.0);
        let topology = selkies_client_core::monitors::MonitorTopology::new(geom);

        // Top 44px bar split: window sits at y = 44..1392 (height 1348).
        let top_hit = map_overlay_pointer_to_stream(
            &topology,
            PRIMARY_DISPLAY_ID,
            500.0,
            100.0,
            2560.0,
            1348.0,
            Some((BarEdge::Top, 44)),
            Some((2560, 1392)),
        );
        assert_eq!(top_hit, Some((500, 144)));

        // Bottom 44px bar split: window sits at y = 0..1348 (height 1348).
        let bottom_hit = map_overlay_pointer_to_stream(
            &topology,
            PRIMARY_DISPLAY_ID,
            500.0,
            100.0,
            2560.0,
            1348.0,
            Some((BarEdge::Bottom, 44)),
            Some((2560, 1392)),
        );
        assert_eq!(bottom_hit, Some((500, 100)));

        // No split: full stream 2560x1392 maps 1:1.
        let full_hit = map_overlay_pointer_to_stream(
            &topology,
            PRIMARY_DISPLAY_ID,
            500.0,
            100.0,
            2560.0,
            1392.0,
            None,
            Some((2560, 1392)),
        );
        assert_eq!(full_hit, Some((500, 100)));
    }

    #[test]
    fn inflate_click_rects_adds_clamped_resize_slop() {
        let mut rects = vec![(100, 200, 400, 300), (4, 3, 50, 40)];
        inflate_click_rects(&mut rects, 10, 1000, 800);
        assert_eq!(rects, vec![(90, 190, 420, 320), (0, 0, 64, 53)]);
    }
}
