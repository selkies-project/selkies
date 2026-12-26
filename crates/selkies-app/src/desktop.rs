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
//! [`GamepadEngine`], and spawns a second borderless OS window for `display2` whenever the user
//! triggers `LaunchSecondDisplay`. On Linux and Windows, the primary window prefers hardware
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
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use mundy::{Interest, Preferences, Subscription};
use selkies_client_core::decode::{
    AutoVideoDecoder, DecodedFrame, StillOverlayCompositor, VideoDecoder as _,
};
use selkies_client_core::input::{
    GrabAction, GrabKey, GrabKeyEvent, KeyTransition, MOUSE_BUTTON_MIDDLE, MOUSE_BUTTON_PRIMARY,
    MOUSE_BUTTON_SECONDARY, ModifierMask, encoder,
};
use selkies_client_core::monitors::{DisplayGeometry, PRIMARY_DISPLAY_ID, SECONDARY_DISPLAY_ID};
use selkies_client_core::transport::NativeTransport;
use selkies_client_core::ws::WsTransport;
use selkies_client_core::{
    ClientConfig, DisplayPosition, StillTileUpdate, TlsPolicy, TransportEvent,
};
use selkies_ui::batch::UiFrame;
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
use selkies_ui::contract::Rect as UiRect;
use selkies_ui::contract::{ClientCapabilities, InputOwnership, UiShellId};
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
use selkies_ui::state::{FilePrompt, HubTransitionKind, ModalKind};
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
use selkies_ui::theme::{ShellPalette, ThemeMode, Translucency};
use thiserror::Error;
use tokio::sync::mpsc;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{
    DeviceEvent, DeviceId, ElementState, Ime, KeyEvent, MouseButton as WinitMouseButton,
    MouseScrollDelta, Touch, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode as WinitKeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{
    CursorGrabMode, CursorIcon, CustomCursor, Fullscreen, ResizeDirection, Window,
    WindowAttributes, WindowId,
};

use crate::audio_io::{AudioEngine, enumerate_audio_devices};
use crate::chrome::{
    ChromeButton, ChromeClickAction, ChromeHit, ChromeState, ResizeEdge, RgbaImageRef,
    composite_frame,
};
use crate::front::{
    FrontController, FrontMode, RemoteCursorUpdate, SealSkinLaunchConfig, WindowAction,
};
use crate::gamepad_io::GamepadEngine;
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
use crate::gpu_gl::{GlPresentFrame, GlPresenter, VideoZoomState};
use crate::vault::{ClientVault, resolve_data_dir};
use crate::voice::Voice;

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

    /// Applies a standard `CursorIcon` and ensures OS cursor visibility, skipping redundant calls.
    fn apply_icon_cursor(&mut self, icon: CursorIcon) {
        let target = AppliedCursor::Icon(icon);
        if self.applied_cursor == Some(target) {
            return;
        }
        if self.applied_cursor == Some(AppliedCursor::Hidden) || self.applied_cursor.is_none() {
            self.window.set_cursor_visible(true);
        }
        self.window.set_cursor(icon);
        self.applied_cursor = Some(target);
    }

    /// Applies [`Self::active_remote_cursor`] while the pointer hovers over the remote stream.
    fn apply_remote_cursor(&mut self) {
        match &self.active_remote_cursor {
            ActiveRemoteCursor::Default => {
                self.apply_icon_cursor(CursorIcon::Default);
            }
            ActiveRemoteCursor::Hidden => {
                if self.applied_cursor != Some(AppliedCursor::Hidden) {
                    self.window.set_cursor_visible(false);
                    self.applied_cursor = Some(AppliedCursor::Hidden);
                }
            }
            ActiveRemoteCursor::Custom { key, cursor } => {
                let target = AppliedCursor::RemoteCustom(*key);
                if self.applied_cursor == Some(target) {
                    return;
                }
                if self.applied_cursor == Some(AppliedCursor::Hidden)
                    || self.applied_cursor.is_none()
                {
                    self.window.set_cursor_visible(true);
                }
                self.window.set_cursor(cursor.clone());
                self.applied_cursor = Some(target);
            }
        }
    }
}

/// Secondary display (`display2`) window state with its own background WebSocket session.
struct SecondaryWindow {
    window: Arc<Window>,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    chrome: ChromeState,
    still_overlay: StillOverlayCompositor,
    latest_video: Option<DecodedFrame>,
    chrome_rgba: Vec<u8>,
    still_scratch: Vec<u8>,
    pointer_logical: (f32, f32),
    mouse_buttons: u32,
    cmd_tx: mpsc::Sender<String>,
    video_rx: mpsc::Receiver<DecodedFrame>,
    still_rx: mpsc::Receiver<StillTileUpdate>,
}

/// What files are picked for.
enum Wanted {
    /// To go into this folder of the session.
    Folder(String),
    /// For an application's dialog.
    Dialog(FilePrompt),
}

/// What was picked, and for what.
type Picked = (Wanted, Vec<PathBuf>);

/// A dialog the user has not answered yet.
type Picking = Pin<Box<dyn Future<Output = Vec<PathBuf>> + Send>>;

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
    /// What the user picks in the system's dialogs, as it is picked.
    picked_tx: Sender<Picked>,
    picked_rx: Receiver<Picked>,
    /// Whether the input method is let into the window.
    writing: bool,
    /// What a screen reader is told by, once there is a window.
    voice: Option<Voice>,
    /// Wakes the loop from another thread, as it sleeps while nothing happens.
    wake: EventLoopProxy<()>,
    /// How the user asked the system to go easy on them, as they change it.
    wishes: Receiver<Preferences>,
    /// Keeps `wishes` coming.
    _asking: Subscription,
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
            touch: false,
            dark_mode: vault.prefs.theme_dark,
        };

        let mut front = FrontController::new(vault, metrics, ClientCapabilities::desktop_native())
            .map_err(DesktopError::Init)?;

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
        let (picked_tx, picked_rx) = channel();
        let (wishes_tx, wishes) = channel();
        let woken = wake.clone();
        let what = Interest::ReducedMotion | Interest::Contrast | Interest::ReducedTransparency;
        let asking = Preferences::subscribe(what, move |now| {
            let _ = wishes_tx.send(now);
            let _ = woken.send_event(());
        });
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
            picked_tx,
            picked_rx,
            writing: false,
            voice: None,
            wake,
            wishes,
            _asking: asking,
        })
    }

    /// Asks the user, in the system's own dialog, for files or for a place to save one.
    fn pick(&self, wanted: Wanted) {
        let mut dialog = rfd::AsyncFileDialog::new();
        if let Some(p) = self.primary.as_ref() {
            dialog = dialog.set_parent(&*p.window);
        }
        let one = |file: rfd::FileHandle| file.path().to_owned();
        // The dialog is made here, on the thread of the windows, and waited for elsewhere.
        let picking: Picking = match &wanted {
            Wanted::Dialog(asked) if asked.save => {
                let place = dialog.set_file_name(&asked.name).save_file();
                Box::pin(async move { place.await.map(one).into_iter().collect() })
            }
            Wanted::Dialog(asked) if asked.directory => {
                let folder = dialog.pick_folder();
                Box::pin(async move { folder.await.map(one).into_iter().collect() })
            }
            Wanted::Dialog(asked) if !asked.multiple => {
                let file = dialog.pick_file();
                Box::pin(async move { file.await.map(one).into_iter().collect() })
            }
            Wanted::Dialog(_) | Wanted::Folder(_) => {
                let files = dialog.pick_files();
                Box::pin(async move { files.await.into_iter().flatten().map(one).collect() })
            }
        };
        let (tx, wake) = (self.picked_tx.clone(), self.wake.clone());
        self.front.runtime().spawn(async move {
            let _ = tx.send((wanted, picking.await));
            let _ = wake.send_event(());
        });
    }

    /// Does with what the user picked what it was picked for.
    fn take_picked(&mut self) {
        while let Ok((wanted, mut picked)) = self.picked_rx.try_recv() {
            match wanted {
                Wanted::Folder(folder) => self.front.send_files(folder, picked),
                Wanted::Dialog(asked) if asked.save && !picked.is_empty() => {
                    self.front.accept_save(asked.id, picked.swap_remove(0));
                }
                Wanted::Dialog(asked) => self.front.answer_dialog(&asked.id, picked),
            }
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
                WindowAction::LaunchSecondDisplay { direction, config } => {
                    self.spawn_secondary_window(event_loop, direction, config);
                }
                WindowAction::PushAudioPacket(pkt) => {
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
                    if let Err(err) =
                        arboard::Clipboard::new().and_then(|mut held| held.set_text(text))
                    {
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

    fn spawn_secondary_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        direction: DisplayPosition,
        mut config: ClientConfig,
    ) {
        let attrs = Window::default_attributes()
            .with_title("Selkies - Display 2")
            .with_decorations(false)
            .with_resizable(true)
            .with_inner_size(LogicalSize::new(1280.0, 720.0));
        let Ok(raw_win) = event_loop.create_window(attrs) else {
            log::warn!(target: "desktop", "failed to create display2 window");
            return;
        };
        let window = Arc::new(raw_win);
        if self.softbuffer_ctx.is_none() {
            match softbuffer::Context::new(Arc::clone(&window)) {
                Ok(ctx) => self.softbuffer_ctx = Some(ctx),
                Err(err) => {
                    log::warn!(
                        target: "desktop",
                        "failed to create softbuffer context for display2: {err}"
                    );
                    return;
                }
            }
        }
        let Some(ctx) = self.softbuffer_ctx.as_ref() else {
            return;
        };
        let Ok(surface) = softbuffer::Surface::new(ctx, Arc::clone(&window)) else {
            log::warn!(target: "desktop", "failed to create softbuffer surface for display2");
            return;
        };

        let scale = window.scale_factor() as f32;
        let phys = window.inner_size();
        let geom =
            DisplayGeometry::from_physical(SECONDARY_DISPLAY_ID, phys.width, phys.height, scale);
        let (ew, eh) = geom.aligned_stream_size();
        self.front.topology.attach_secondary(geom, direction);

        SECONDARY_DISPLAY_ID.clone_into(&mut config.display_id);
        config.display_position = Some(direction);
        config.initial_width = ew;
        config.initial_height = eh;
        config.display_scale = scale;
        if matches!(config.tls_policy, TlsPolicy::SystemRoots) && config.tls_fingerprint.is_none() {
            config.tls_policy = TlsPolicy::Tofu {
                store: Arc::clone(&self.front.pin_store)
                    as Arc<dyn selkies_client_core::TlsPinStore>,
            };
        }

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<String>(128);
        let (video_tx, video_rx) = mpsc::channel::<DecodedFrame>(4);
        let (still_tx, still_rx) = mpsc::channel::<StillTileUpdate>(32);

        self.front.runtime().spawn(async move {
            let Ok(ws) = WsTransport::connect(config).await else {
                return;
            };
            let ws = Arc::new(ws);
            let rx_ws = Arc::clone(&ws);
            let reader = tokio::spawn(async move {
                let mut decoder = AutoVideoDecoder::new();
                while let Some(ev) = rx_ws.recv_event().await {
                    match ev {
                        TransportEvent::VideoFrame(frame) => {
                            let fid = frame.frame_id;
                            let t0 = Instant::now();
                            if let Ok(Some(decoded)) = decoder.decode_video(&frame) {
                                let ms = t0.elapsed().as_secs_f32() * 1000.0;
                                let _ = rx_ws.send_frame_ack(fid, ms).await;
                                let _ = video_tx.try_send(decoded);
                            }
                        }
                        TransportEvent::JpegStripe(stripe) => {
                            let fid = stripe.frame_id;
                            let t0 = Instant::now();
                            if let Ok(decoded) = decoder.decode_jpeg_stripe(&stripe) {
                                let ms = t0.elapsed().as_secs_f32() * 1000.0;
                                let _ = rx_ws.send_frame_ack(fid, ms).await;
                                let _ = video_tx.try_send(decoded);
                            }
                        }
                        TransportEvent::StillUpdate(still) => {
                            let _ = still_tx.try_send(still);
                        }
                        _ => {}
                    }
                }
            });

            while let Some(verb) = cmd_rx.recv().await {
                if verb == "__CLOSE__" {
                    break;
                }
                let _ = ws.send_control(verb).await;
            }
            let _ = ws.close().await;
            reader.abort();
        });

        let mut chrome = ChromeState::new(
            "Selkies - Display 2",
            self.front.grab.shortcut().display_label(),
        );
        chrome.show_hub_button = false;
        chrome.set_in_session(true);

        let win_id = window.id();
        window.request_redraw();
        self.secondaries.insert(
            win_id,
            SecondaryWindow {
                window,
                surface,
                chrome,
                still_overlay: StillOverlayCompositor::new(),
                latest_video: None,
                chrome_rgba: Vec::new(),
                still_scratch: Vec::new(),
                pointer_logical: (0.0, 0.0),
                mouse_buttons: 0,
                cmd_tx,
                video_rx,
                still_rx,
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
                for (_, sec) in self.secondaries.drain() {
                    let _ = sec.cmd_tx.try_send("__CLOSE__".to_owned());
                }
                event_loop.exit();
            }
            WindowEvent::Resized(phys) => {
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
                let hides = self.front.ui.state.on("hide_on_blur");
                if hides && self.front.mode == FrontMode::Streaming {
                    self.front.ui.state.covered = true;
                    self.front.ui.mark_dirty();
                }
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
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-x * 48.0, -y * 48.0),
                    MouseScrollDelta::PixelDelta(pos) => (-(pos.x as f32), -(pos.y as f32)),
                };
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
            && let Some((grab_key, keysym)) = map_winit_key_to_grab_and_keysym(event)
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
            if let Ok(mut cb) = arboard::Clipboard::new()
                && let Ok(text) = cb.get_text()
            {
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

    fn handle_secondary_event(&mut self, win_id: WindowId, event: WindowEvent) {
        let mut close_secondary = false;
        if let Some(sec) = self.secondaries.get_mut(&win_id) {
            match event {
                WindowEvent::CloseRequested => {
                    close_secondary = true;
                }
                WindowEvent::Resized(phys) => {
                    let scale = sec.window.scale_factor() as f32;
                    let lw = ((f64::from(phys.width)) / f64::from(scale.max(0.1)))
                        .round()
                        .max(1.0) as u32;
                    let lh = ((f64::from(phys.height)) / f64::from(scale.max(0.1)))
                        .round()
                        .max(1.0) as u32;
                    self.front
                        .topology
                        .update_display_size(SECONDARY_DISPLAY_ID, lw, lh, scale);
                    if let Some(geom) = self.front.topology.secondary() {
                        let (ew, eh) = geom.aligned_stream_size();
                        let _ = sec.cmd_tx.try_send(encoder::resize(ew, eh));
                    }
                    sec.window.request_redraw();
                }
                WindowEvent::CursorMoved { position, .. } => {
                    let scale = sec.window.scale_factor() as f32;
                    let lx = (position.x as f32) / scale.max(0.1);
                    let ly = (position.y as f32) / scale.max(0.1);
                    let phys = sec.window.inner_size();
                    let win_w = (phys.width as f32) / scale.max(0.1);
                    let win_h = (phys.height as f32) / scale.max(0.1);
                    sec.pointer_logical = (lx, ly);
                    if sec.chrome.on_pointer_move(lx, ly, win_w, win_h) {
                        sec.window.request_redraw();
                    }
                    if sec.chrome.hit_test(lx, ly, win_w, win_h) == ChromeHit::None
                        && let Some(pt) = self.front.topology.map_letterboxed_window_to_stream(
                            SECONDARY_DISPLAY_ID,
                            lx,
                            ly,
                            win_w,
                            win_h,
                        )
                    {
                        let _ = sec.cmd_tx.try_send(encoder::mouse_absolute(
                            pt.stream_x,
                            pt.stream_y,
                            sec.mouse_buttons,
                            0,
                        ));
                    }
                }
                WindowEvent::MouseInput { state, button, .. } => {
                    let scale = sec.window.scale_factor() as f32;
                    let phys = sec.window.inner_size();
                    let win_w = (phys.width as f32) / scale.max(0.1);
                    let win_h = (phys.height as f32) / scale.max(0.1);
                    let (lx, ly) = sec.pointer_logical;

                    if button == WinitMouseButton::Left && state == ElementState::Pressed {
                        match sec
                            .chrome
                            .on_left_press(lx, ly, win_w, win_h, Instant::now())
                        {
                            ChromeClickAction::StartResize(edge) => {
                                let _ = sec.window.drag_resize_window(resize_edge_to_winit(edge));
                                return;
                            }
                            ChromeClickAction::StartDrag => {
                                let _ = sec.window.drag_window();
                                return;
                            }
                            ChromeClickAction::ToggleMaximize => {
                                let next = !sec.window.is_maximized();
                                sec.window.set_maximized(next);
                                sec.chrome.maximized = next;
                                return;
                            }
                            ChromeClickAction::Button(ChromeButton::ReturnToHub) => {
                                return;
                            }
                            ChromeClickAction::Button(ChromeButton::Close) => {
                                close_secondary = true;
                            }
                            ChromeClickAction::Button(ChromeButton::Minimize) => {
                                sec.window.set_minimized(true);
                                return;
                            }
                            ChromeClickAction::Button(ChromeButton::Maximize) => {
                                let next = !sec.window.is_maximized();
                                sec.window.set_maximized(next);
                                sec.chrome.maximized = next;
                                return;
                            }
                            ChromeClickAction::Button(ChromeButton::Fullscreen) => {
                                let next = sec.window.fullscreen().is_none();
                                sec.window.set_fullscreen(if next {
                                    Some(Fullscreen::Borderless(None))
                                } else {
                                    None
                                });
                                sec.chrome.fullscreen = next;
                                return;
                            }
                            ChromeClickAction::None => {}
                        }
                    } else if button == WinitMouseButton::Left && state == ElementState::Released {
                        sec.chrome.on_left_release();
                    }

                    if !close_secondary {
                        let bit = winit_button_to_wire_bit(button);
                        if state == ElementState::Pressed {
                            sec.mouse_buttons |= bit;
                        } else {
                            sec.mouse_buttons &= !bit;
                        }
                        if let Some(pt) = self.front.topology.map_letterboxed_window_to_stream(
                            SECONDARY_DISPLAY_ID,
                            lx,
                            ly,
                            win_w,
                            win_h,
                        ) {
                            let _ = sec.cmd_tx.try_send(encoder::mouse_absolute(
                                pt.stream_x,
                                pt.stream_y,
                                sec.mouse_buttons,
                                0,
                            ));
                        }
                    }
                }
                WindowEvent::RedrawRequested => {
                    self.render_secondary(win_id);
                }
                _ => {}
            }
        }
        if close_secondary && let Some(sec) = self.secondaries.remove(&win_id) {
            let _ = sec.cmd_tx.try_send("__CLOSE__".to_owned());
            self.front.topology.detach_secondary();
        }
    }
}

impl ApplicationHandler for DesktopApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.primary.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(self.front.stream_title())
            .with_decorations(false)
            .with_resizable(true)
            // It is shown once a screen reader can be told of it.
            .with_visible(false)
            .with_inner_size(LogicalSize::new(
                DEFAULT_WINDOW_WIDTH,
                DEFAULT_WINDOW_HEIGHT,
            ));

        let (window, renderer) = self.create_primary_window_and_renderer(event_loop, attrs);
        let Some((window, renderer)) = window.zip(renderer) else {
            event_loop.exit();
            return;
        };
        self.voice = Some(Voice::new(event_loop, &window, &self.wake));
        window.set_visible(true);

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

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let dt_ms = u32::try_from(now.saturating_duration_since(self.last_tick).as_millis())
            .unwrap_or(16)
            .min(100);
        self.last_tick = now;

        self.take_picked();
        if let Some(now) = self.wishes.try_iter().last() {
            let ui = &mut self.front.ui;
            ui.set_reduced_motion(now.reduced_motion.is_reduce());
            ui.state.more_contrast = now.contrast.is_more();
            ui.state.less_glass = now.reduced_transparency.is_reduce();
            ui.rebuild();
        }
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

        // Drain secondary window decoded frames and still updates.
        for sec in self.secondaries.values_mut() {
            let mut dirty = false;
            while let Ok(frame) = sec.video_rx.try_recv() {
                sec.latest_video = Some(frame);
                dirty = true;
            }
            while let Ok(still) = sec.still_rx.try_recv() {
                if sec.still_overlay.apply(&still).is_ok() {
                    dirty = true;
                }
            }
            if dirty {
                sec.window.request_redraw();
            }
        }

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
    let event_loop = EventLoop::new().map_err(|e| DesktopError::EventLoop(e.to_string()))?;
    let mut app = DesktopApp::new(config, event_loop.create_proxy())?;
    event_loop
        .run_app(&mut app)
        .map_err(|e| DesktopError::EventLoop(e.to_string()))
}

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
