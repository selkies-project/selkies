/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Multi-window borderless `winit` desktop application host with hardware-accelerated OpenGL
//! rendering and automatic `softbuffer` CPU fallback.
//!
//! [`run_desktop_app`] opens a borderless, resizable primary window (`1280x800` default,
//! `with_decorations(false)`) hosting [`FrontController`], [`ChromeState`], [`AudioEngine`], and
//! [`GamepadEngine`], and another borderless OS window for each display beside the primary
//! (`LaunchDisplay`). On Linux and Windows, the primary window prefers hardware
//! OpenGL via [`crate::gpu_gl::GlPresenter`] (driving full GPU animations through
//! `SelkiesUi::draw_gpu()`, GPU video/still texture compositing, and mipmapped textures) and falls
//! back seamlessly to `softbuffer` CPU compositing when no hardware OpenGL context is available.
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
use selkies_client_core::decode::{DecodedFrame, StillOverlayCompositor};
use selkies_client_core::display::{DisplayEvent, RemoteDisplay};
use selkies_client_core::input::{
    GrabAction, GrabKey, GrabKeyEvent, KeyTransition, MOUSE_BUTTON_MIDDLE, MOUSE_BUTTON_PRIMARY,
    MOUSE_BUTTON_SECONDARY, ModifierMask, encoder,
};
use selkies_client_core::monitors::{DisplayGeometry, PRIMARY_DISPLAY_ID};
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
use selkies_ui::batch::UiFrame;
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
use selkies_ui::contract::Rect as UiRect;
use selkies_ui::contract::{InputOwnership, UiShellId};
use selkies_ui::draw::CpuSurface;
use selkies_ui::input::{
    DisplayMetrics, KeyCode as UiKeyCode, Modifiers as UiModifiers, MouseButton as UiMouseButton,
    UiInput,
};
use selkies_ui::runtime::{CursorKind, HitResult};
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
use selkies_ui::state::HubTransitionKind;
use selkies_ui::state::ModalKind;
use selkies_ui::state::ToastLevel;
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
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
use crate::audio_io::{AudioEngine, enumerate_audio_devices};
use crate::chrome::{
    ChromeButton, ChromeClickAction, ChromeHit, ChromeState, ResizeEdge, RgbaImageRef,
    composite_frame,
};
use crate::front::{
    FrontController, FrontMode, NO_PLACES, RemoteCursorUpdate, SealSkinLaunchConfig, WindowAction,
};
use crate::gamepad_io::GamepadEngine;
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
use crate::gpu_gl::{GlPresentFrame, GlPresenter, VideoZoomState};
use crate::place::{self, WindowPlace};
use crate::seamless::SeamlessHost;
use crate::vault::{ClientVault, resolve_data_dir};

/// Default logical width of the primary desktop window.
const DEFAULT_WINDOW_WIDTH: f64 = 1280.0;

/// Default logical height of the primary desktop window.
const DEFAULT_WINDOW_HEIGHT: f64 = 800.0;

/// Polling cadence when a streaming session is live (~120 Hz cap for frame & gamepad drain).
const STREAMING_POLL_INTERVAL: Duration = Duration::from_millis(8);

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
    /// Hardware-accelerated OpenGL / OpenGL ES presentation (`glutin` + `glow`).
    #[cfg(not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "macos",
        target_family = "wasm"
    )))]
    Gl(Box<GlPresenter>),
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
    chrome: ChromeState,
    #[cfg(not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "macos",
        target_family = "wasm"
    )))]
    cached_ui_frame: Option<UiFrame>,
    ui_surface: Option<CpuSurface>,
    chrome_rgba: Vec<u8>,
    still_scratch: Vec<u8>,
    pointer_logical: (f32, f32),
    mouse_buttons: u32,
    modifiers: ModifiersState,
    cursor_grabbed: bool,
    active_remote_cursor: ActiveRemoteCursor,
    remote_cursor_cache: HashMap<u64, CustomCursor>,
    applied_cursor: Option<AppliedCursor>,
    next_custom_cursor_id: u64,
}

impl PrimaryWindow {
    /// Returns `true` when this window is driven by the hardware OpenGL presenter.
    const fn is_gpu(&self) -> bool {
        match self.renderer {
            #[cfg(not(any(
                target_os = "android",
                target_os = "ios",
                target_os = "macos",
                target_family = "wasm"
            )))]
            WindowRenderer::Gl(_) => true,
            WindowRenderer::Softbuffer(_) => false,
        }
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
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    chrome: ChromeState,
    still_overlay: StillOverlayCompositor,
    latest_video: Option<DecodedFrame>,
    chrome_rgba: Vec<u8>,
    still_scratch: Vec<u8>,
    pointer_logical: (f32, f32),
    mouse_buttons: u32,
    modifiers: ModifiersState,
    cursor_grabbed: bool,
    applied_cursor: Option<AppliedCursor>,
}

impl SecondaryWindow {
    /// The window's size in points, and its scale.
    fn size(&self) -> (f32, f32, f32) {
        let scale = (self.window.scale_factor() as f32).max(0.1);
        let size = self.window.inner_size();
        (size.width as f32 / scale, size.height as f32 / scale, scale)
    }
}

/// What each key held was pressed as. A key's release is reported as what it would type by then,
/// so a `$` whose Shift goes up first ends as a `4`; sent on as that, it would leave the session
/// holding the `$` and taking the next press of the key for its repeat.
#[derive(Debug, Default)]
struct HeldKeys(HashMap<PhysicalKey, (GrabKey, u32)>);

impl HeldKeys {
    /// What to send a key's change as, `now` being what it types at the moment.
    fn name(
        &mut self,
        key: PhysicalKey,
        state: ElementState,
        repeat: bool,
        now: Option<(GrabKey, u32)>,
    ) -> Option<(GrabKey, u32)> {
        match state {
            ElementState::Pressed if repeat && self.0.contains_key(&key) => {
                self.0.get(&key).copied()
            }
            ElementState::Pressed => {
                self.0.insert(key, now?);
                now
            }
            ElementState::Released => self.0.remove(&key).or(now),
        }
    }
}

/// `winit` multi-window application handler driving [`FrontController`].
struct DesktopApp {
    launch: DesktopLaunchConfig,
    front: FrontController,
    audio: AudioEngine,
    gamepad: GamepadEngine,
    softbuffer_ctx: Option<softbuffer::Context<Arc<Window>>>,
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
    /// What each key held was pressed as.
    held_keys: HeldKeys,
    /// The session's windows as local ones, while seamless mode is on.
    seamless: Option<SeamlessHost>,
    /// Whether the controls were open, which in seamless mode brings this window back.
    controls_open: bool,
    /// Whether the program ends because no window could be made.
    windowless: bool,
}

impl DesktopApp {
    fn new(launch: DesktopLaunchConfig, wake: EventLoopProxy<()>) -> Result<Self, DesktopError> {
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
        front.ui.state.audio_devices = enumerate_audio_devices();

        if let Some(ss) = launch.sealskin.clone() {
            front.configure_sealskin(ss);
        }
        if let Some(direct) = launch.direct_connect.clone() {
            front.connect_direct(direct);
        }

        let prev_mode = front.mode.clone();
        Ok(Self {
            launch,
            front,
            audio: AudioEngine::new(),
            gamepad: GamepadEngine::new(),
            softbuffer_ctx: None,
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
            held_keys: HeldKeys::default(),
            seamless: None,
            controls_open: false,
            windowless: false,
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
        }
    }

    /// Lets the system's input method write in the field that is written in, beside it.
    fn sync_input_method(&mut self) {
        let field = self.front.ui.field();
        let Some(p) = self.primary.as_ref() else {
            return;
        };
        if field.is_some() != self.writing {
            self.writing = field.is_some();
            p.window.set_ime_allowed(self.writing);
        }
        if let Some(field) = field {
            let [x, y, w, h] = field.rect.map(f64::from);
            p.window
                .set_ime_cursor_area(LogicalPosition::new(x, y), LogicalSize::new(w, h));
        }
    }

    fn sync_primary_cursor(&mut self) {
        let Some(p) = self.primary.as_mut() else {
            return;
        };
        let (lx, ly) = p.pointer_logical;
        let scale = p.window.scale_factor() as f32;
        let phys = p.window.inner_size();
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

    /// Opens, follows, and ends the session's own windows as the controller has them.
    fn sync_seamless(&mut self, event_loop: &ActiveEventLoop) {
        let Some(primary) = self.primary.as_ref() else {
            return;
        };
        let window = Arc::clone(&primary.window);
        if self.front.seamless.desktop.is_none() {
            if let Some(host) = self.seamless.take() {
                host.end(&window);
                let size = window.inner_size();
                self.handle_primary_event(event_loop, WindowEvent::Resized(size));
            }
            return;
        }
        if self.seamless.is_none() {
            match SeamlessHost::new(&window, &self.front) {
                Ok(host) => self.seamless = Some(host),
                Err(error) => {
                    log::warn!(target: "desktop", "seamless mode has nothing to draw with: {error}");
                    self.front.end_seamless();
                    return;
                }
            }
        }
        if let Some(host) = self.seamless.as_mut() {
            host.update(event_loop, &mut self.front);
        }
        self.sync_seamless_cursor();
        let open = self.front.ui.state.dashboard_open;
        if open && !self.controls_open {
            window.set_minimized(false);
            window.focus_window();
        }
        self.controls_open = open;
    }

    /// Gives the session's pointer to its own windows that do not have it yet.
    fn sync_seamless_cursor(&mut self) {
        if let (Some(host), Some(primary)) = (self.seamless.as_mut(), self.primary.as_ref()) {
            host.set_cursor(|window| match &primary.active_remote_cursor {
                ActiveRemoteCursor::Hidden => window.set_cursor_visible(false),
                ActiveRemoteCursor::Default => {
                    window.set_cursor_visible(true);
                    window.set_cursor(CursorIcon::Default);
                }
                ActiveRemoteCursor::Custom { cursor, .. } => {
                    window.set_cursor_visible(true);
                    window.set_cursor(cursor.clone());
                }
            });
        }
    }

    fn process_window_actions(&mut self, event_loop: &ActiveEventLoop) {
        let actions = self.front.drain_window_actions();
        for action in actions {
            match action {
                WindowAction::SetFullscreen(fs) => {
                    if let Some(p) = self.primary.as_mut() {
                        p.window.set_fullscreen(if fs {
                            Some(Fullscreen::Borderless(None))
                        } else {
                            None
                        });
                        p.chrome.fullscreen = fs;
                        self.front.grab.set_fullscreen(fs);
                        p.window.request_redraw();
                    }
                }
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
                                p.window.set_cursor_visible(true);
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
                WindowAction::LaunchDisplay(config) => {
                    self.open_display(event_loop, *config);
                }
                WindowAction::PushAudioPacket(pkt) => {
                    // Told once there is something to hear
                    if !pkt.quiet
                        && let Some(reason) = self.audio.take_silence()
                    {
                        self.front
                            .notice(ToastLevel::Error, "client.noSound", &reason);
                    }
                    self.audio.push_packet(pkt);
                }
                WindowAction::AudioPacingHint(hint) => {
                    self.audio.on_pacing_hint(hint);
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
                WindowAction::SelectAudioDevice { kind, device_id } => {
                    if kind.eq_ignore_ascii_case("input") {
                        self.audio.select_input_device(&device_id);
                    } else {
                        self.audio.select_output_device(&device_id);
                    }
                }
                WindowAction::SetGamepadEnabled(enabled) => {
                    for verb in self.gamepad.set_enabled(enabled) {
                        self.front.send_control(verb);
                    }
                }
                WindowAction::SetGamepadRumble(enabled) => {
                    self.gamepad.set_rumble_enabled(enabled);
                }
                WindowAction::TriggerRumble(cmd) => {
                    self.gamepad.apply_rumble(cmd);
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

    fn create_primary_window_and_renderer(
        &mut self,
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
    ) -> (Option<Arc<Window>>, Option<WindowRenderer>) {
        #[cfg(not(any(
            target_os = "android",
            target_os = "ios",
            target_os = "macos",
            target_family = "wasm"
        )))]
        {
            match GlPresenter::new(event_loop, attrs.clone()) {
                Ok((window, gl)) => {
                    log::info!(
                        target: "desktop",
                        "hardware OpenGL renderer active: {} ({})",
                        gl.renderer_name(),
                        gl.version_string(),
                    );
                    return (Some(window), Some(WindowRenderer::Gl(Box::new(gl))));
                }
                Err(err) => {
                    log::info!(
                        target: "desktop",
                        "OpenGL unavailable ({err}); using softbuffer CPU renderer",
                    );
                }
            }
        }

        let Ok(raw_win) = event_loop.create_window(attrs) else {
            log::error!(target: "desktop", "failed to create primary borderless window");
            return (None, None);
        };
        let window = Arc::new(raw_win);
        let Ok(ctx) = softbuffer::Context::new(Arc::clone(&window)) else {
            log::error!(target: "desktop", "failed to initialize softbuffer context");
            return (None, None);
        };
        let Ok(surface) = softbuffer::Surface::new(&ctx, Arc::clone(&window)) else {
            log::error!(target: "desktop", "failed to initialize softbuffer surface");
            return (None, None);
        };
        self.softbuffer_ctx = Some(ctx);
        #[cfg(target_os = "macos")]
        log::info!(target: "desktop", "using softbuffer CPU renderer");
        (Some(window), Some(WindowRenderer::Softbuffer(surface)))
    }

    /// Where a window for another display opens: on a monitor the first one is not on, where there
    /// is one, and else beside its corner.
    fn beside_primary(&self, event_loop: &ActiveEventLoop) -> Option<place::Opening> {
        let window = &self.primary.as_ref()?.window;
        let here = window.current_monitor();
        let free = event_loop
            .available_monitors()
            .find(|m| self.secondaries.is_empty() && here.is_some() && Some(m) != here.as_ref());
        let others = self.secondaries.values().map(|other| &other.window);
        let there = std::iter::once(window).chain(others);
        let corners: Vec<_> = there
            .filter_map(|window| window.outer_position().ok())
            .map(|at| (at.x, at.y))
            .collect();
        let area = place::area_of(&free.or(here)?);
        Some(area.beside(&corners))
    }

    /// Keeps where the window is for the next start, as it is about to go or to be left.
    fn keep_place(&mut self) {
        let Some(p) = self.primary.as_ref() else {
            return;
        };
        let place = place::now(&p.window, self.place);
        self.front.keep_window(place);
    }

    /// Open a window for a display beside the primary, and its connection.
    fn open_display(&mut self, event_loop: &ActiveEventLoop, mut config: ClientConfig) {
        let id = config.display_id.clone();
        let title = format!("Selkies - {id}");
        let attrs = window_identity(Window::default_attributes())
            .with_title(&title)
            .with_decorations(false)
            .with_resizable(true)
            .with_min_inner_size(LogicalSize::<f64>::from(place::LEAST));
        let attrs = opened_at(attrs, self.beside_primary(event_loop));
        let window = match event_loop.create_window(attrs) {
            Ok(window) => Arc::new(window),
            Err(err) => {
                log::warn!(target: "desktop", "no window for {id}: {err}");
                return;
            }
        };
        if self.softbuffer_ctx.is_none() {
            match softbuffer::Context::new(Arc::clone(&window)) {
                Ok(ctx) => self.softbuffer_ctx = Some(ctx),
                Err(err) => {
                    log::warn!(target: "desktop", "nothing draws the window of {id}: {err}");
                    return;
                }
            }
        }
        let Some(ctx) = self.softbuffer_ctx.as_ref() else {
            return;
        };
        let Ok(surface) = softbuffer::Surface::new(ctx, Arc::clone(&window)) else {
            log::warn!(target: "desktop", "nothing draws the window of {id}");
            return;
        };

        let scale = window.scale_factor() as f32;
        let phys = window.inner_size();
        let geom = DisplayGeometry::from_physical(&id, phys.width, phys.height, scale);
        (config.initial_width, config.initial_height) = geom.aligned_stream_size();
        config.display_scale = scale;
        self.front.topology.attach(geom);
        let display = RemoteDisplay::open(self.front.runtime().handle(), config);

        let mut chrome = ChromeState::new(&title, self.front.grab.shortcut().display_label());
        chrome.show_hub_button = false;
        chrome.set_in_session(true);

        let win_id = window.id();
        window.request_redraw();
        self.secondaries.insert(
            win_id,
            SecondaryWindow {
                id,
                display,
                window,
                surface,
                chrome,
                still_overlay: StillOverlayCompositor::new(),
                latest_video: None,
                chrome_rgba: Vec::new(),
                still_scratch: Vec::new(),
                pointer_logical: (0.0, 0.0),
                mouse_buttons: 0,
                modifiers: ModifiersState::empty(),
                cursor_grabbed: false,
                applied_cursor: None,
            },
        );
    }

    #[cfg(not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "macos",
        target_family = "wasm"
    )))]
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
        #[cfg(not(any(
            target_os = "android",
            target_os = "ios",
            target_os = "macos",
            target_family = "wasm"
        )))]
        let video_zoom = self.build_video_zoom_state();

        let Some(primary) = self.primary.as_mut() else {
            return;
        };
        let size = primary.window.inner_size();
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

        match &mut primary.renderer {
            #[cfg(not(any(
                target_os = "android",
                target_os = "ios",
                target_os = "macos",
                target_family = "wasm"
            )))]
            WindowRenderer::Gl(gl) => {
                if self.front.ui.changed() || primary.cached_ui_frame.is_none() {
                    primary.cached_ui_frame = Some(self.front.ui.draw_gpu());
                }
                let live_video_ref = self.front.latest_video.as_ref().map(|frame| RgbaImageRef {
                    pixels: &frame.pixels,
                    width: frame.width,
                    height: frame.height,
                });
                let gl_video_ref =
                    if self.front.mode == FrontMode::Streaming || video_zoom.is_some() {
                        live_video_ref.or_else(|| {
                            video_zoom.as_ref()?;
                            let (_, preview) = self.front.ui.state.hub_session_preview(
                                &self.front.ui.state.hub.transition.session_id_or_app_id,
                            )?;
                            Some(RgbaImageRef {
                                pixels: &preview.rgba,
                                width: preview.width,
                                height: preview.height,
                            })
                        })
                    } else {
                        None
                    };
                let still_ref = (self.front.mode == FrontMode::Streaming
                    || (video_zoom.is_some() && self.front.latest_video.is_some()))
                .then_some(&self.front.still_overlay);
                let present_res = gl.present(GlPresentFrame {
                    fb_width: size.width,
                    fb_height: size.height,
                    logical_width: self.front.ui.metrics.width,
                    logical_height: self.front.ui.metrics.height,
                    video_rgba: gl_video_ref,
                    still_overlay: still_ref,
                    ui_frame: primary.cached_ui_frame.as_ref(),
                    chrome_rgba: chrome_ref,
                    video_zoom,
                });
                if let Err(err) = present_res {
                    log::warn!(target: "desktop", "OpenGL present error: {err}");
                }
                // Texture uploads and releases are consumed on the frame they are emitted; clear
                // them so video-only redraws reuse the cached draw commands without re-uploading.
                if let Some(cached) = primary.cached_ui_frame.as_mut() {
                    cached.uploads.clear();
                    cached.releases.clear();
                }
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
                            pixels: &frame.pixels,
                            width: frame.width,
                            height: frame.height,
                        })
                    })
                    .flatten();
                let still_ref =
                    (self.front.mode == FrontMode::Streaming).then_some(&self.front.still_overlay);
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
        if sec.surface.resize(nw, nh).is_err() {
            return;
        }

        let (cw, ch) = sec
            .chrome
            .render_bar_rgba(size.width, scale, &mut sec.chrome_rgba);
        let video_ref = sec.latest_video.as_ref().map(|frame| RgbaImageRef {
            pixels: &frame.pixels,
            width: frame.width,
            height: frame.height,
        });
        let chrome_ref = (cw > 0 && ch > 0).then_some(RgbaImageRef {
            pixels: &sec.chrome_rgba,
            width: cw,
            height: ch,
        });

        let Ok(mut buffer) = sec.surface.buffer_mut() else {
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
            WindowEvent::Resized(phys) => {
                self.placed = true;
                if let Some(p) = self.primary.as_mut() {
                    #[cfg(not(any(
                        target_os = "android",
                        target_os = "ios",
                        target_os = "macos",
                        target_family = "wasm"
                    )))]
                    if let WindowRenderer::Gl(gl) = &mut p.renderer {
                        gl.resize(phys.width, phys.height);
                    }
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
                    self.front.on_window_resized(lw, lh, scale);
                    p.window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(p) = self.primary.as_mut() {
                    let phys = p.window.inner_size();
                    let scale = scale_factor as f32;
                    let lw = ((f64::from(phys.width)) / f64::from(scale.max(0.1)))
                        .round()
                        .max(1.0) as u32;
                    let lh = ((f64::from(phys.height)) / f64::from(scale.max(0.1)))
                        .round()
                        .max(1.0) as u32;
                    self.front.on_window_resized(lw, lh, scale);
                    p.window.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                if let Some(p) = self.primary.as_mut() {
                    p.modifiers = mods.state();
                }
            }
            WindowEvent::Focused(true) => {
                if std::mem::take(&mut self.front.ui.state.covered) {
                    self.front.ui.mark_dirty();
                }
            }
            WindowEvent::Ime(ime) => {
                let input = match ime {
                    Ime::Preedit(text, _) => UiInput::Compose(text),
                    Ime::Commit(text) => UiInput::TextInput(text),
                    Ime::Enabled | Ime::Disabled => return,
                };
                self.front.handle_ui_input(&input);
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
                self.held_keys.0.clear();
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
                    let phys = p.window.inner_size();
                    let win_w = (phys.width as f32) / scale.max(0.1);
                    let win_h = (phys.height as f32) / scale.max(0.1);
                    p.pointer_logical = (lx, ly);
                    let changed = p.chrome.on_pointer_move(lx, ly, win_w, win_h);
                    let hit = p.chrome.hit_test(lx, ly, win_w, win_h);
                    (lx, ly, win_w, win_h, p.mouse_buttons, changed, hit)
                };

                let ui_hit = self.front.ui.hit_test(lx, ly);
                if self.front.mode != FrontMode::Streaming || ui_hit != HitResult::PassThrough {
                    self.front
                        .handle_ui_input(&UiInput::PointerMove { x: lx, y: ly });
                } else if hit == ChromeHit::None
                    && let Some(pt) = self.front.topology.map_letterboxed_window_to_stream(
                        PRIMARY_DISPLAY_ID,
                        lx,
                        ly,
                        win_w,
                        win_h,
                    )
                {
                    self.front.send_control(encoder::mouse_absolute(
                        pt.stream_x,
                        pt.stream_y,
                        btn_mask,
                        0,
                    ));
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
                    let phys = p.window.inner_size();
                    (
                        p.pointer_logical.0,
                        p.pointer_logical.1,
                        (phys.width as f32) / scale.max(0.1),
                        (phys.height as f32) / scale.max(0.1),
                    )
                };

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
                if let Some(pt) = self.front.topology.map_letterboxed_window_to_stream(
                    PRIMARY_DISPLAY_ID,
                    lx,
                    ly,
                    win_w,
                    win_h,
                ) {
                    self.front.send_control(encoder::mouse_absolute(
                        pt.stream_x,
                        pt.stream_y,
                        btn_mask,
                        0,
                    ));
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
                } else {
                    self.front.send_control(encoder::finger_scroll(dx, dy));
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
            WindowEvent::KeyboardInput { event, .. } => {
                self.handle_primary_key_event(&event);
            }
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
            ChromeClickAction::StartDrag => {
                let _ = p.window.drag_window();
                true
            }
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
                        let next = p.window.fullscreen().is_none();
                        p.window.set_fullscreen(if next {
                            Some(Fullscreen::Borderless(None))
                        } else {
                            None
                        });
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
                }
                true
            }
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

        // The interface's own chords open it over the session, which otherwise has every key.
        let own = ui_mods.ctrl
            && ui_mods.shift
            && !ui_mods.alt
            && matches!(
                event.physical_key,
                PhysicalKey::Code(WinitKeyCode::KeyM | WinitKeyCode::KeyP)
            );

        // 1. In Streaming mode, GrabController always runs first so the user's grab/fullscreen
        // escape chord (default Ctrl+Alt+G) is guaranteed to work even during full keyboard grab.
        if self.front.mode == FrontMode::Streaming
            && !self.front.ui.wants_keyboard_capture()
            && !(own && event.state == ElementState::Pressed)
            && let Some((grab_key, keysym)) = self.held_keys.name(
                event.physical_key,
                event.state,
                event.repeat,
                map_winit_key_to_grab_and_keysym(event),
            )
        {
            let transition = match event.state {
                ElementState::Pressed => KeyTransition::Down,
                ElementState::Released => KeyTransition::Up,
            };
            match self.front.grab.on_key_event(GrabKeyEvent {
                key: grab_key,
                keysym,
                transition,
                modifiers: grab_mods,
            }) {
                GrabAction::ConsumedToggleGrab {
                    grabbed,
                    exit_fullscreen,
                    release_verbs,
                } => {
                    for verb in release_verbs {
                        self.front.send_control(verb);
                    }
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
                GrabAction::ForwardToRemote { wire_verb } => {
                    self.front.send_control(wire_verb);
                    return;
                }
                GrabAction::ConsumedSilent => {
                    return;
                }
                GrabAction::PassToLocalOs => {
                    // Fall through to local UI shortcuts (Ctrl+Shift+M, Ctrl+Shift+P, etc.).
                }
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
        if let Some(sec) = self.secondaries.remove(&win_id) {
            self.front.topology.detach(&sec.id);
        }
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
            let mut dirty = false;
            while let Some(event) = sec.display.try_next() {
                match event {
                    DisplayEvent::Picture(picture) => {
                        let (width, height) = (picture.width, picture.height);
                        self.front
                            .topology
                            .update_stream_size(&sec.id, width, height);
                        sec.latest_video = Some(picture);
                        dirty = true;
                    }
                    DisplayEvent::Still(still) => {
                        dirty |= sec.still_overlay.apply(&still).is_ok();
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
                self.front.topology.update_display_size(
                    &sec.id,
                    width as u32,
                    height as u32,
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
            WindowEvent::ModifiersChanged(mods) => sec.modifiers = mods.state(),
            WindowEvent::Focused(false) => {
                if let Some(release) = self.front.grab.on_focus_lost() {
                    sec.display.say(release);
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
                if sec.chrome.on_pointer_move(lx, ly, win_w, win_h) {
                    sec.window.request_redraw();
                }
                if sec.chrome.hit_test(lx, ly, win_w, win_h) == ChromeHit::None {
                    self.point(win_id);
                }
                self.sync_secondary_cursor(win_id);
            }
            WindowEvent::MouseInput { state, button, .. } => {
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
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = wheel_pixels(delta);
                sec.display.say(encoder::finger_scroll(dx, dy));
            }
            WindowEvent::KeyboardInput { event, .. } => self.handle_secondary_key(win_id, &event),
            WindowEvent::RedrawRequested => self.render_secondary(win_id),
            _ => {}
        }
    }

    /// Say where the pointer is on the display, and which buttons it holds.
    fn point(&self, win_id: WindowId) {
        let Some(sec) = self.secondaries.get(&win_id) else {
            return;
        };
        let (win_w, win_h, _) = sec.size();
        let (lx, ly) = sec.pointer_logical;
        let topology = &self.front.topology;
        let point = topology.map_letterboxed_window_to_stream(&sec.id, lx, ly, win_w, win_h);
        if let Some(at) = point {
            let buttons = sec.mouse_buttons;
            sec.display.say(encoder::mouse_absolute(
                at.stream_x,
                at.stream_y,
                buttons,
                0,
            ));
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
            ChromeClickAction::StartDrag => {
                let _ = sec.window.drag_window();
            }
            ChromeClickAction::ToggleMaximize
            | ChromeClickAction::Button(ChromeButton::Maximize) => {
                let next = !sec.window.is_maximized();
                sec.window.set_maximized(next);
                sec.chrome.maximized = next;
            }
            ChromeClickAction::Button(ChromeButton::ReturnToHub) => {}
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
        let Some((key, keysym)) = map_winit_key_to_grab_and_keysym(event) else {
            return;
        };
        let modifiers = modifier_mask_from_winit(sec.modifiers, event.physical_key, event.state);
        let transition = match event.state {
            ElementState::Pressed => KeyTransition::Down,
            ElementState::Released => KeyTransition::Up,
        };
        match self.front.grab.on_key_event(GrabKeyEvent {
            key,
            keysym,
            transition,
            modifiers,
        }) {
            GrabAction::ConsumedToggleGrab {
                grabbed,
                exit_fullscreen,
                release_verbs,
            } => {
                for verb in release_verbs {
                    sec.display.say(verb);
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
            GrabAction::ForwardToRemote { wire_verb } => sec.display.say(wire_verb),
            GrabAction::ConsumedSilent | GrabAction::PassToLocalOs => {}
        }
    }
}

impl ApplicationHandler for DesktopApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.primary.is_some() {
            return;
        }
        if !places_windows(event_loop) {
            self.front.seamless.host_refusal = Some(NO_PLACES);
        }
        let attrs = window_identity(Window::default_attributes())
            .with_title(self.front.stream_title())
            .with_decorations(false)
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

        let (window, renderer) = self.create_primary_window_and_renderer(event_loop, attrs);
        let Some((window, renderer)) = window.zip(renderer) else {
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

        if self.launch.fullscreen {
            window.set_fullscreen(Some(Fullscreen::Borderless(None)));
            chrome.fullscreen = true;
            self.front.grab.set_fullscreen(true);
        }

        let scale = window.scale_factor() as f32;
        let phys = window.inner_size();
        let lw = ((f64::from(phys.width)) / f64::from(scale.max(0.1)))
            .round()
            .max(1.0) as u32;
        let lh = ((f64::from(phys.height)) / f64::from(scale.max(0.1)))
            .round()
            .max(1.0) as u32;
        self.front.on_window_resized(lw, lh, scale);
        window.request_redraw();

        self.primary = Some(PrimaryWindow {
            window,
            renderer,
            chrome,
            #[cfg(not(any(
                target_os = "android",
                target_os = "ios",
                target_os = "macos",
                target_family = "wasm"
            )))]
            cached_ui_frame: None,
            ui_surface: None,
            chrome_rgba: Vec::new(),
            still_scratch: Vec::new(),
            pointer_logical: (0.0, 0.0),
            mouse_buttons: 0,
            modifiers: ModifiersState::empty(),
            cursor_grabbed: false,
            active_remote_cursor: ActiveRemoteCursor::Default,
            remote_cursor_cache: HashMap::new(),
            applied_cursor: None,
            next_custom_cursor_id: 1,
        });
    }

    /// Android takes the surface of a program it puts in the background; [`Self::resumed`] makes
    /// the window anew. No other system calls this.
    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.primary = None;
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
        if is_primary {
            if let Some((voice, p)) = self.voice.as_mut().zip(self.primary.as_ref()) {
                voice.window_event(&p.window, &event);
            }
            self.handle_primary_event(event_loop, event);
        } else if self.secondaries.contains_key(&window_id) {
            self.handle_secondary_event(window_id, event);
        } else if let Some(host) = self.seamless.as_mut().filter(|h| h.owns(window_id)) {
            if matches!(event, WindowEvent::Focused(false)) {
                self.held_keys.0.clear();
            }
            match event {
                WindowEvent::KeyboardInput { event, .. } => self.handle_primary_key_event(&event),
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
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && self.front.mode == FrontMode::Streaming
            && self.front.grab.is_grabbed()
            && self.front.ui.state.snapshot.input_ownership == InputOwnership::GamingLock
        {
            let btn_mask = self.primary.as_ref().map_or(0, |p| p.mouse_buttons);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "relative mouse motion deltas are clamped to i32 range"
            )]
            let rdx = dx.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "relative mouse motion deltas are clamped to i32 range"
            )]
            let rdy = dy.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
            if rdx != 0 || rdy != 0 {
                self.front
                    .send_control(encoder::mouse_relative(rdx, rdy, btn_mask, 0));
            }
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.keep_place();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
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
        self.sync_input_method();
        if let Some((voice, p)) = self.voice.as_mut().zip(self.primary.as_ref()) {
            let title = self.front.stream_title();
            let ui = &self.front.ui;
            for input in voice.exchange(&p.window, title, || ui.words()) {
                self.front.handle_ui_input(&input);
            }
        }
        let is_gpu = self.primary.as_ref().is_some_and(PrimaryWindow::is_gpu);
        let mut primary_dirty = self.front.poll_session_events();
        if self.front.ui.tick(dt_ms, is_gpu) {
            primary_dirty = true;
        }

        // Sync Hub-vs-Session CSD split and keep keyboard grab disengaged by default when entering
        // a live stream so normal desktop typing works immediately while Alt+Tab and Super stay
        // local until the user explicitly presses the grab chord (Ctrl+Alt+G).
        if self.front.mode != self.prev_mode {
            let streaming = self.front.mode == FrontMode::Streaming;
            if let Some(p) = self.primary.as_mut() {
                p.chrome.show_hub_button = true;
                p.chrome.set_in_session(streaming);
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
                        self.audio.reset();
                    }
                }
            }
            self.prev_mode = self.front.mode.clone();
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

        // Poll physical gamepads and OS clipboard while streaming.
        if self.front.mode == FrontMode::Streaming {
            let pad_out = self.gamepad.poll();
            for verb in pad_out.wire_verbs {
                self.front.send_control(verb);
            }
            if !pad_out.ui_snapshots.is_empty() {
                self.front.ui.state.replace_gamepads(pad_out.ui_snapshots);
            }
            if now.saturating_duration_since(self.last_clipboard_poll) >= CLIPBOARD_POLL_INTERVAL {
                self.last_clipboard_poll = now;
                self.front.poll_local_clipboard();
            }
        }

        self.process_window_actions(event_loop);
        self.sync_seamless(event_loop);

        if primary_dirty || self.front.ui.changed() {
            self.sync_primary_cursor();
        }

        let animating =
            self.front.ui.clock.is_active() || self.front.ui.state.hub.transition.is_active();
        if (primary_dirty || self.front.ui.changed() || animating)
            && let Some(p) = self.primary.as_ref()
        {
            p.window.request_redraw();
        }

        self.poll_displays();

        // Smooth 8ms cadence while GPU animations are active or streaming; zero-poll when idle.
        if animating || self.front.has_active_session() || !self.secondaries.is_empty() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + STREAMING_POLL_INTERVAL));
        } else if let Some(wake_ms) = self.front.ui.next_wake_ms() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                now + Duration::from_millis(u64::from(wake_ms)),
            ));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

/// Launches the native borderless multi-window desktop Selkies client.
pub fn run_desktop_app(config: DesktopLaunchConfig) -> Result<(), DesktopError> {
    let mut builder = EventLoop::builder();
    if config.seamless {
        prefer_places(&mut builder);
    }
    run(builder, config)
}

/// Runs the same host in Android's `NativeActivity`, its state in the folder the system gives the
/// application, connected to the address `adb` names, if any.
#[cfg(target_os = "android")]
pub fn run_android_app(app: AndroidApp) -> Result<(), DesktopError> {
    use winit::platform::android::EventLoopBuilderExtAndroid as _;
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
    config.data_dir = Some(host.data_dir);
    let mut builder = EventLoop::builder();
    builder.with_android_app(app);
    run(builder, config)
}

fn run(mut builder: EventLoopBuilder<()>, config: DesktopLaunchConfig) -> Result<(), DesktopError> {
    let event_loop = builder
        .build()
        .map_err(|e| DesktopError::EventLoop(e.to_string()))?;
    let mut app = DesktopApp::new(config, event_loop.create_proxy())?;
    event_loop
        .run_app(&mut app)
        .map_err(|e| DesktopError::EventLoop(e.to_string()))?;
    if app.windowless {
        return Err(DesktopError::EventLoop(
            "the system made no window; the log says why".to_owned(),
        ));
    }
    Ok(())
}

/// Has a window open where it is told to, or where the system puts it.
fn opened_at(attrs: WindowAttributes, opening: Option<place::Opening>) -> WindowAttributes {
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

/// Whether a program may say where on the desktop its windows stand, which seamless mode needs:
/// everywhere but in a Wayland client.
#[cfg(target_os = "linux")]
fn places_windows(event_loop: &ActiveEventLoop) -> bool {
    use winit::platform::x11::ActiveEventLoopExtX11;
    event_loop.is_x11()
}

/// See the Linux form.
#[cfg(not(target_os = "linux"))]
fn places_windows(_event_loop: &ActiveEventLoop) -> bool {
    true
}

/// On a Wayland desktop with an X server beside it, takes the X server, where windows have places.
#[cfg(target_os = "linux")]
fn prefer_places(builder: &mut EventLoopBuilder<()>) {
    use winit::platform::x11::EventLoopBuilderExtX11;
    if std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty()) {
        builder.with_x11();
    }
}

/// See the Linux form.
#[cfg(not(target_os = "linux"))]
fn prefer_places(_builder: &mut EventLoopBuilder<()>) {}

fn apply_cursor_grab(window: &Window, grabbed: bool, current: &mut bool) {
    if grabbed == *current {
        return;
    }
    if grabbed {
        if window.set_cursor_grab(CursorGrabMode::Confined).is_ok()
            || window.set_cursor_grab(CursorGrabMode::Locked).is_ok()
        {
            *current = true;
        }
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
        _ => 0,
    }
}

fn modifier_mask_from_winit(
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

/// Maps a `winit::event::KeyEvent` to `(GrabKey, X11 keysym)` for [`GrabController`] and Selkies
/// `kd`/`ku` input forwarding.
fn map_winit_key_to_grab_and_keysym(event: &KeyEvent) -> Option<(GrabKey, u32)> {
    if let PhysicalKey::Code(code) = event.physical_key {
        match code {
            WinitKeyCode::ControlLeft => return Some((GrabKey::LeftCtrl, 0xffe3)),
            WinitKeyCode::ControlRight => return Some((GrabKey::RightCtrl, 0xffe4)),
            WinitKeyCode::AltLeft => return Some((GrabKey::LeftAlt, 0xffe9)),
            WinitKeyCode::AltRight => return Some((GrabKey::RightAlt, 0xffea)),
            WinitKeyCode::ShiftLeft => return Some((GrabKey::LeftShift, 0xffe1)),
            WinitKeyCode::ShiftRight => return Some((GrabKey::RightShift, 0xffe2)),
            WinitKeyCode::SuperLeft => return Some((GrabKey::Keysym(0xffeb), 0xffeb)),
            WinitKeyCode::SuperRight => return Some((GrabKey::Keysym(0xffec), 0xffec)),
            WinitKeyCode::ScrollLock => return Some((GrabKey::ScrollLock, 0xff14)),
            WinitKeyCode::Pause => return Some((GrabKey::Pause, 0xff13)),
            WinitKeyCode::Escape => return Some((GrabKey::Escape, 0xff1b)),
            WinitKeyCode::KeyG => return Some((GrabKey::KeyG, 0x0067)),
            WinitKeyCode::F1 => return Some((GrabKey::Function(1), 0xffbe)),
            WinitKeyCode::F2 => return Some((GrabKey::Function(2), 0xffbf)),
            WinitKeyCode::F3 => return Some((GrabKey::Function(3), 0xffc0)),
            WinitKeyCode::F4 => return Some((GrabKey::Function(4), 0xffc1)),
            WinitKeyCode::F5 => return Some((GrabKey::Function(5), 0xffc2)),
            WinitKeyCode::F6 => return Some((GrabKey::Function(6), 0xffc3)),
            WinitKeyCode::F7 => return Some((GrabKey::Function(7), 0xffc4)),
            WinitKeyCode::F8 => return Some((GrabKey::Function(8), 0xffc5)),
            WinitKeyCode::F9 => return Some((GrabKey::Function(9), 0xffc6)),
            WinitKeyCode::F10 => return Some((GrabKey::Function(10), 0xffc7)),
            WinitKeyCode::F11 => return Some((GrabKey::Function(11), 0xffc8)),
            WinitKeyCode::F12 => return Some((GrabKey::Function(12), 0xffc9)),
            _ => {}
        }
    }

    match &event.logical_key {
        Key::Named(named) => {
            let ks = match named {
                NamedKey::Backspace => 0xff08,
                NamedKey::Tab => 0xff09,
                NamedKey::Enter => 0xff0d,
                NamedKey::Escape => 0xff1b,
                NamedKey::Space => 0x0020,
                NamedKey::Home => 0xff50,
                NamedKey::ArrowLeft => 0xff51,
                NamedKey::ArrowUp => 0xff52,
                NamedKey::ArrowRight => 0xff53,
                NamedKey::ArrowDown => 0xff54,
                NamedKey::PageUp => 0xff55,
                NamedKey::PageDown => 0xff56,
                NamedKey::End => 0xff57,
                NamedKey::Insert => 0xff63,
                NamedKey::Delete => 0xffff,
                NamedKey::CapsLock => 0xffe5,
                _ => return None,
            };
            Some((GrabKey::Keysym(ks), ks))
        }
        Key::Character(s) => {
            let ch = s.chars().next()?;
            let cp = u32::from(ch);
            let ks = if cp <= 0x00ff { cp } else { 0x0100_0000 | cp };
            Some((GrabKey::Char(ch).normalized(), ks))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_has_the_programs_icon() {
        assert!(window_icon().is_some());
    }

    #[test]
    fn a_key_is_released_as_what_it_was_pressed_as() {
        let key = PhysicalKey::Code(WinitKeyCode::Digit4);
        let dollar = Some((GrabKey::Char('$'), 0x24));
        let four = Some((GrabKey::Char('4'), 0x34));
        let mut held = HeldKeys::default();
        let (down, up) = (ElementState::Pressed, ElementState::Released);
        assert_eq!(held.name(key, down, false, dollar), dollar);
        assert_eq!(held.name(key, down, true, four), dollar);
        assert_eq!(held.name(key, up, false, four), dollar);
        assert_eq!(held.name(key, down, false, four), four);
        assert_eq!(held.name(key, up, false, None), four);
        assert_eq!(held.name(key, up, false, four), four);
        // A release that went elsewhere leaves nothing behind.
        assert_eq!(held.name(key, down, false, dollar), dollar);
        assert_eq!(held.name(key, down, false, four), four);
    }
}
