/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! WebAssembly C-ABI bridge exposing the pure-Rust `selkies-ui` engine to browser hosts.
//!
//! This crate exports a compact, zero-`wasm-bindgen` C-ABI surface over linear memory so
//! `web/selkies-web-core` can mount any allowed pure-Rust UI shell (`tactile`, `aura`,
//! `vector01`, `pulse`, or `classic`) above a WebGL 2 or 2D software canvas. Control-plane updates from
//! `selkies-web-core` cross into Rust as JSON [`CoreEvent`] payloads, normalized input arrives as
//! [`selkies_ui::input::UiInput`] JSON, outbound [`UiCommand`]s are drained as a JSON array via
//! [`selkies_ui_take_commands`], and GPU display lists are exposed directly as a flat `i32`
//! buffer by [`packer::PackedBatch`].

pub mod packer;
#[cfg(target_family = "wasm")]
mod page_type;

use std::alloc::{Layout, alloc, dealloc};
use std::cell::RefCell;
use std::ptr;

use selkies_ui::access::Words;
use selkies_ui::agent::{AgentReply, dispatch_line, format_reply_line};
use selkies_ui::contract::{
    ClientCapabilities, ConnectionStatus, DisplayMode, InputOwnership, SessionRole,
    SessionSnapshot, ShellPolicy, TelemetrySnapshot, TransportKind, UI_ABI_VERSION, UiCommand,
    UiShellId, ViewerGrants,
};
use selkies_ui::i18n::{Locale, install};
use selkies_ui::input::{DisplayMetrics, KeyCode, Modifiers, MouseButton, PadButton, UiInput};
use selkies_ui::presets::PresetCatalog;
use selkies_ui::runtime::{CursorKind, HitResult, SelkiesUi};
use selkies_ui::settings::ServerSettingState;
use selkies_ui::state::{
    ActivatorEdge, AppEntry, AppJobInfo, AudioDeviceEntry, AudioDevicesState, ClipboardState,
    Device, FileEntry, GamepadSnapshot, MediaPlayerInfo, ModalKind, PageFigures, PageNotice,
    PageTool, StatsOverlayMode, StreamPipelineInfo, TelemetrySample, ToastLevel, Told,
    TouchGamepadProfile, UiState, ViewerGrantEntry,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::packer::PackedBatch;

/// The current C-ABI version exported by the `selkies-ui-wasm` module.
pub const ABI_VERSION: u32 = UI_ABI_VERSION;

/// Default display lifetime in milliseconds for host-pushed toast notifications.
const DEFAULT_TOAST_TTL_MS: u32 = 3500;
/// Most pixels across or down that a picture of the interface has.
const MOST_ACROSS: u32 = 16_384;

/// Configuration payload parsed by [`selkies_ui_init`] when mounting the WebAssembly UI engine.
#[derive(Clone, Debug, Deserialize)]
pub struct InitConfig {
    /// Requested default shell identifier (`"tactile"`, `"aura"`, `"vector01"`, `"pulse"`, or `"classic"`).
    pub shell: String,
    /// Ordered allow-list of shell identifiers permitted for live switching in this session.
    #[serde(default)]
    pub allowed_shells: Vec<String>,
    /// Optional BCP-47 or underscore language tag (defaults to English).
    #[serde(default)]
    pub locale: Option<String>,
    /// The language's strings, a flat JSON table of dotted keys.
    #[serde(default)]
    pub strings: Option<String>,
    /// Logical viewport width in pixels.
    pub width: u32,
    /// Logical viewport height in pixels.
    pub height: u32,
    /// Backing device pixel ratio (`>= 1.0`).
    pub scale: f32,
    /// Optional safe-area insets `[top, right, bottom, left]` in logical CSS pixels.
    #[serde(default)]
    pub insets: [f32; 4],
    /// `true` when the primary input device is coarse touch.
    pub touch: bool,
    /// `true` when dark appearance is active.
    pub dark: bool,
    /// Optional serialized [`PresetCatalog`] JSON overriding built-in placeholder presets.
    #[serde(default)]
    pub presets_json: Option<String>,
    /// Optional initial transport name (`"websockets"` or `"webrtc"`).
    #[serde(default)]
    pub transport: Option<String>,
    /// Optional flag indicating a secondary browser display window.
    #[serde(default)]
    pub is_secondary_display: Option<bool>,
    /// Whether a swipe from the screen's edge is the system's.
    #[serde(default)]
    pub edge_swipe: bool,
    /// Optional flag indicating whether the server exposes the Pelorus assistant.
    #[serde(default)]
    pub pelorus: Option<bool>,
}

/// Single connected viewer entry delivered inside [`CoreEvent::ViewerGrants`].
#[derive(Clone, Debug, Deserialize)]
pub struct ViewerGrantPayload {
    /// Unique server-assigned viewer client identifier.
    #[serde(alias = "id")]
    pub client_id: String,
    /// Human-readable viewer label (defaults to `client_id` when omitted or empty).
    #[serde(default)]
    pub label: String,
    /// Whether this viewer currently holds keyboard and pointer input rights.
    #[serde(default, alias = "input")]
    pub has_input: bool,
    /// Whether this viewer currently holds virtual gamepad input rights.
    #[serde(default, alias = "pad")]
    pub has_pad: bool,
    /// Assigned virtual gamepad slot (`1..=4`), when granted.
    #[serde(default, alias = "slot")]
    pub pad_slot: Option<u8>,
}

/// Host-to-UI control-plane event emitted by `selkies-web-core` and ingested by
/// [`selkies_ui_push_event`].
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoreEvent {
    /// Server settings and policy flags dictionary.
    ServerSettings {
        /// Map of server setting keys to either structured [`ServerSettingState`] objects or raw
        /// JSON values.
        settings: Map<String, Value>,
    },
    /// Updated authorization role for this client (`"controller"`, `"collaborator"`, `"viewer"`).
    Role {
        /// Role identifier string.
        role: String,
    },
    /// Updated interactive viewer grants and optional controller roster.
    ViewerGrants {
        /// Whether this client holds keyboard and pointer input permission.
        input: bool,
        /// Whether this client holds gamepad permission.
        pad: bool,
        /// Optional full roster of connected viewers for controller grant toggles.
        #[serde(default)]
        roster: Option<Vec<ViewerGrantPayload>>,
    },
    /// Active streaming transport update (`"websockets"` or `"webrtc"`).
    Transport {
        /// Transport identifier string.
        transport: String,
    },
    /// Connection lifecycle status transition.
    Connection {
        /// Status string (`"connecting"`, `"connected"`, `"reconnecting"`, `"disconnected"`, or
        /// `"failed"`).
        status: String,
    },
    /// Live telemetry sample from the streaming pipeline.
    StreamStats {
        /// Rendered frames per second.
        fps: f32,
        /// Frames per second the server encoded, where it says so.
        #[serde(default)]
        encoded_fps: Option<f32>,
        /// Round-trip network latency in milliseconds.
        rtt_ms: f32,
        /// Inter-arrival network jitter in milliseconds.
        jitter_ms: f32,
        /// Client video decode duration in milliseconds.
        decode_ms: f32,
        /// Incoming video bitrate in kilobits per second.
        video_bitrate_kbps: u32,
        /// Incoming audio bitrate in kilobits per second.
        audio_bitrate_kbps: u32,
        /// Observed packet loss percentage (`0.0..=100.0`).
        packet_loss_pct: f32,
        /// Remote stream width in pixels.
        width: u32,
        /// Remote stream height in pixels.
        height: u32,
        /// Optional server video encode duration in milliseconds.
        #[serde(default)]
        encode_ms: Option<f32>,
        /// Optional server screen capture duration in milliseconds.
        #[serde(default)]
        capture_ms: Option<f32>,
        /// Optional client frame-present latency in milliseconds.
        #[serde(default)]
        present_ms: Option<f32>,
        /// Optional cumulative lost frame count.
        #[serde(default)]
        lost_frames: Option<u32>,
        /// Optional cumulative dropped frame count.
        #[serde(default)]
        frames_dropped: Option<u32>,
        /// Optional cumulative freeze count.
        #[serde(default)]
        freezes: Option<u32>,
        /// Optional cumulative NACK retransmission count.
        #[serde(default)]
        nacks: Option<u32>,
        /// Optional host GPU utilization percentage.
        #[serde(default)]
        gpu_pct: Option<f32>,
        /// Optional host CPU utilization percentage.
        #[serde(default)]
        cpu_pct: Option<f32>,
        /// Optional host memory utilization percentage.
        #[serde(default)]
        mem_pct: Option<f32>,
    },
    /// Active media and peripheral pipeline toggle states reported by the host.
    PipelineStatus {
        /// Video stream active state.
        #[serde(default)]
        video: Option<bool>,
        /// Audio playback stream active state.
        #[serde(default)]
        audio: Option<bool>,
        /// Microphone uplink active state.
        #[serde(default)]
        microphone: Option<bool>,
        /// Webcam uplink active state.
        #[serde(default)]
        webcam: Option<bool>,
        /// Gamepad forwarding active state.
        #[serde(default)]
        gamepad: Option<bool>,
    },
    /// Pointer-lock gaming mode activation change.
    GamingMode {
        /// Whether gaming pointer lock is currently active.
        active: bool,
    },
    /// Server-side or local stream recording status update.
    Recording {
        /// Whether a recording is in progress.
        active: bool,
        /// Optional override for whether recording is available in this session.
        #[serde(default)]
        available: Option<bool>,
        /// Optional elapsed recording time in whole seconds.
        #[serde(default)]
        elapsed_secs: Option<u32>,
        /// Optional recording output file name.
        #[serde(default)]
        file_name: Option<String>,
    },
    /// Replacement quality preset catalog JSON pushed from the server.
    Presets {
        /// Serialized [`PresetCatalog`] JSON string.
        json: String,
    },
    /// The chord that opens the dashboard and closes it.
    ToggleDashboard {
        /// Whether it leads the keyboard there and back, rather than leave it where it is.
        #[serde(default)]
        keyboard: bool,
    },
    /// What the device can do.
    Device {
        /// The device.
        device: Device,
    },
    /// The settings the user picked before, which the page keeps.
    Picks {
        /// The values by the settings' keys.
        values: Map<String, Value>,
    },
    /// The page's own notices, the newest last.
    PageNotices {
        /// Them.
        notices: Vec<PageNotice>,
    },
    /// Whether the server finds the connection poor.
    PoorConnection {
        /// Whether it does.
        poor: bool,
    },
    /// How many displays the session has, and may have.
    Screens {
        /// Those it has, or as many as it may have where no other can be opened.
        open: usize,
        /// The most there may be.
        most: usize,
    },
    /// What the page itself can do.
    PageTools {
        /// Its tools.
        tools: Vec<PageTool>,
    },
    /// The media players there are to pick from.
    MediaPlayers {
        /// The players.
        players: Vec<AudioDeviceEntry>,
    },
    /// The stream's rows, tiles, and meters, worded by the page.
    Told {
        /// What it runs on.
        rows: Vec<Told>,
        /// Its figures.
        tiles: Vec<Told>,
        /// The host's load.
        meters: Vec<Told>,
    },
    /// Whether the page asks on which side a second screen goes.
    PlaceScreen {
        /// Whether it does.
        open: bool,
    },
    /// Whether the touch gamepad is on the screen.
    TouchGamepad {
        /// Whether it is.
        open: bool,
    },
    /// How the user asked the device to go easy on them.
    Ease {
        /// Whether nothing is to move that need not.
        reduced_motion: bool,
        /// How much larger than usual text is to be.
        text_scale: f32,
        /// Whether there is to be more contrast.
        more_contrast: bool,
        /// Whether less is to be seen through.
        less_glass: bool,
    },
    /// Enqueues a transient toast banner in the active UI shell.
    Toast {
        /// Severity level (`"info"`, `"success"`, `"warn"`, or `"error"`).
        level: String,
        /// Concise user-facing notification text.
        message: String,
    },
    /// Updates dark/light theme polarity.
    Theme {
        /// `true` for dark mode, `false` for light mode.
        dark: bool,
    },
    /// Updates host display presentation mode (`"windowed"`, `"fullscreen"`, or `"seamless"`).
    DisplayMode {
        /// Display mode identifier string.
        mode: String,
    },
    /// Live capture, encode, and decode pipeline metadata reported by the host.
    StreamInfo {
        /// Server display backend name (for example `"wayland"` or `"x11"`).
        #[serde(default)]
        backend: String,
        /// Server capture path name (for example `"pipewire"`, `"dmabuf"`, or `"xshm"`).
        #[serde(default)]
        capture: String,
        /// Whether capture-to-encode runs zero-copy on GPU memory.
        #[serde(default)]
        zero_copy: bool,
        /// Active server encoder name.
        #[serde(default)]
        encoder_name: String,
        /// Whether video encoding uses hardware acceleration.
        #[serde(default)]
        hardware_encode: bool,
        /// Active client decoder description.
        #[serde(default)]
        decoder_name: String,
        /// Whether video decoding uses hardware acceleration.
        #[serde(default)]
        hardware_decode: bool,
        /// Server GPU adapter name, when available.
        #[serde(default)]
        gpu_name: String,
        /// Human-readable active resolution label.
        #[serde(default)]
        resolution_label: String,
    },
    /// Live remote MPRIS media player state update (`None` when no player is active).
    MediaPlayer {
        /// Current remote player state, or `None` when idle.
        player: Option<MediaPlayerInfo>,
    },
    /// Single live gamepad button reading forwarded from `selkies-web-core`.
    GamepadButton {
        /// Zero-based host gamepad index.
        index: u32,
        /// Standard gamepad button index (`0..16`).
        button: u8,
        /// Normalized button value (`0.0..=1.0`).
        value: f32,
    },
    /// Single live gamepad analog axis reading forwarded from `selkies-web-core`.
    GamepadAxis {
        /// Zero-based host gamepad index.
        index: u32,
        /// Standard analog axis index (`0..4`).
        axis: u8,
        /// Normalized axis deflection (`-1.0..=1.0`).
        value: f32,
    },
    /// Full replacement snapshot of connected live gamepads.
    GamepadsSnapshot {
        /// Connected gamepad state snapshots.
        pads: Vec<GamepadSnapshot>,
    },
    /// Synchronized remote clipboard preview update.
    Clipboard {
        /// Latest non-secret clipboard preview text.
        text: String,
        /// Whether `text` was truncated for preview display.
        #[serde(default)]
        truncated: bool,
        /// Whether the clipboard holds a redacted secret entry.
        #[serde(default)]
        secret: bool,
    },
    /// Whether the user lets the session ask for no more files.
    FilesRefused {
        /// Whether that is so.
        refused: bool,
    },
    /// The diagnostics the page has collected.
    Diagnostics {
        /// As they are copied and saved.
        text: String,
    },
    /// Directory listing result from `/api/file-manager/browse`.
    FilesList {
        /// Remote directory path that was browsed.
        cwd: String,
        /// Entries returned for `cwd`.
        #[serde(default)]
        entries: Vec<FileEntry>,
        /// Optional error message if browsing failed.
        #[serde(default)]
        error: Option<String>,
    },
    /// Remote application catalog, active/recent jobs, and installation status update.
    AppsList {
        /// Available and installed remote applications.
        #[serde(default)]
        entries: Vec<AppEntry>,
        /// Active and recent application install/update/remove jobs.
        #[serde(default)]
        jobs: Vec<AppJobInfo>,
        /// Optional error message if loading the catalog failed.
        #[serde(default)]
        error: Option<String>,
        /// Whether the server permits running application commands.
        #[serde(default)]
        command_enabled: bool,
    },
    /// Enumerated client audio input/output devices and selected identifiers.
    AudioDevices {
        /// Available audio input devices.
        #[serde(default)]
        inputs: Vec<AudioDeviceEntry>,
        /// Available audio output devices.
        #[serde(default)]
        outputs: Vec<AudioDeviceEntry>,
        /// Currently selected audio input device ID.
        #[serde(default)]
        selected_input: String,
        /// Currently selected audio output device ID.
        #[serde(default)]
        selected_output: String,
        /// Why the browser gave none, or empty.
        #[serde(default)]
        error: String,
    },
    /// Persisted browser preferences restored immediately after initialization.
    RestorePrefs {
        /// Saved normalized activator X coordinate (`0.0..=1.0`).
        #[serde(default)]
        activator_x: Option<f32>,
        /// Saved normalized activator Y coordinate (`0.0..=1.0`).
        #[serde(default)]
        activator_y: Option<f32>,
        /// Saved snapped activator edge (`"top"`, `"bottom"`, `"left"`, `"right"`, `"free"`).
        #[serde(default)]
        activator_edge: Option<String>,
        /// Saved auto-hide activator preference (`true` fades pill out after inactivity).
        #[serde(default)]
        activator_auto_hide: Option<bool>,
        /// Whether the user was told where the controls are.
        #[serde(default)]
        handle_told: Option<bool>,
        /// Saved floating stats overlay mode (`0` off, `1` compact, `2` full).
        #[serde(default)]
        stats_mode: Option<u8>,
        /// Saved normalized floating stats X coordinate (`0.0..=1.0`).
        #[serde(default)]
        stats_x: Option<f32>,
        /// Saved normalized floating stats Y coordinate (`0.0..=1.0`).
        #[serde(default)]
        stats_y: Option<f32>,
        /// Saved glass translucency percentage (`0..=100`).
        #[serde(default)]
        translucency: Option<u8>,
        /// Whether the server exposes the Pelorus assistant.
        #[serde(default)]
        pelorus: Option<bool>,
        /// Saved on-screen touch gamepad open state.
        #[serde(default)]
        touch_gamepad: Option<bool>,
        /// Saved gamepad haptic rumble enabled state.
        #[serde(default)]
        gamepad_rumble: Option<bool>,
    },
}

/// JSON input DTO matching `web/selkies-dashboard/src/rust-ui/wasm-bridge.ts::WasmUiInput`.
///
/// Uses struct variants for `text_input` and `pad_press` so serde's internally tagged enum
/// representation deserializes cleanly without primitive-newtype limitations.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WasmInput {
    PointerMove {
        x: f32,
        y: f32,
    },
    PointerDown {
        x: f32,
        y: f32,
        button: MouseButton,
    },
    PointerUp {
        x: f32,
        y: f32,
        button: MouseButton,
    },
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    ScrollEnd {
        x: f32,
        y: f32,
    },
    TouchDown {
        x: f32,
        y: f32,
    },
    KeyPress {
        key: KeyCode,
        mods: Modifiers,
    },
    TextInput {
        text: String,
    },
    Compose {
        text: String,
    },
    EditField {
        id: String,
        text: String,
        caret: usize,
        anchor: usize,
    },
    Use {
        id: String,
    },
    SlideTo {
        id: String,
        at: f32,
    },
    FocusOn {
        id: String,
    },
    TouchTap {
        x: f32,
        y: f32,
    },
    TouchSwipe {
        from: (f32, f32),
        to: (f32, f32),
    },
    PadPress {
        button: PadButton,
    },
    Resize {
        metrics: DisplayMetrics,
    },
}

impl From<WasmInput> for UiInput {
    fn from(value: WasmInput) -> Self {
        match value {
            WasmInput::PointerMove { x, y } => Self::PointerMove { x, y },
            WasmInput::PointerDown { x, y, button } => Self::PointerDown { x, y, button },
            WasmInput::PointerUp { x, y, button } => Self::PointerUp { x, y, button },
            WasmInput::Scroll { x, y, dx, dy } => Self::Scroll { x, y, dx, dy },
            WasmInput::ScrollEnd { x, y } => Self::ScrollEnd { x, y },
            WasmInput::TouchDown { x, y } => Self::TouchDown { x, y },
            WasmInput::KeyPress { key, mods } => Self::KeyPress { key, mods },
            WasmInput::TextInput { text } => Self::TextInput(text),
            WasmInput::Compose { text } => Self::Compose(text),
            WasmInput::EditField {
                id,
                text,
                caret,
                anchor,
            } => Self::EditField {
                id,
                text,
                caret,
                anchor,
            },
            WasmInput::Use { id } => Self::Use { id },
            WasmInput::SlideTo { id, at } => Self::SlideTo { id, at },
            WasmInput::FocusOn { id } => Self::FocusOn { id },
            WasmInput::TouchTap { x, y } => Self::TouchTap { x, y },
            WasmInput::TouchSwipe { from, to } => Self::TouchSwipe { from, to },
            WasmInput::PadPress { button } => Self::PadPress(button),
            WasmInput::Resize { metrics } => Self::Resize(metrics),
        }
    }
}

/// Complete per-module WebAssembly UI runtime state owned in a thread-local cell.
struct WasmUi {
    ui: SelkiesUi,
    batch: PackedBatch,
    cpu_buf: Vec<u8>,
    out_buf: Vec<u8>,
    /// The interface in words as the page has them.
    said: Option<Words>,
    pending_commands: Vec<UiCommand>,
    elapsed_ms: u64,
    last_telemetry_ms: u64,
    is_secondary_display: bool,
}

impl WasmUi {
    /// Initializes a browser [`WasmUi`] instance from `config`.
    fn from_config(config: InitConfig) -> Self {
        let default_shell = UiShellId::parse(&config.shell).unwrap_or_default();
        let allowed: Vec<UiShellId> = config
            .allowed_shells
            .iter()
            .filter_map(|name| UiShellId::parse(name))
            .collect();
        let shell_policy = ShellPolicy {
            default_shell,
            allowed,
        }
        .normalized();
        let active_shell = shell_policy.admit(default_shell);

        let locale = config
            .locale
            .as_deref()
            .map_or(Locale::En, Locale::from_tag);
        if let Some(strings) = &config.strings {
            // A table that does not parse leaves the interface in English.
            let _ = install(locale, strings);
        }
        let presets = config
            .presets_json
            .as_deref()
            .and_then(|raw| PresetCatalog::from_json_bytes(raw.as_bytes()).ok())
            .unwrap_or_else(PresetCatalog::placeholders);
        let transport = parse_transport(config.transport.as_deref());
        let is_secondary = config.is_secondary_display.unwrap_or(false);

        let mut state = UiState::new();
        state.shell_policy = shell_policy.clone();
        state.active_shell = active_shell;
        state.presets = presets;
        state.theme_dark = config.dark;
        state.dashboard_open = false;
        state.drawer_open = false;
        state.modal = ModalKind::None;
        state.locale = locale;
        state.snapshot = SessionSnapshot {
            abi_version: UI_ABI_VERSION,
            status: ConnectionStatus::Connecting,
            transport,
            role: SessionRole::Controller,
            active_shell,
            shell_policy,
            display_mode: DisplayMode::Windowed,
            input_ownership: InputOwnership::Streaming,
            capabilities: ClientCapabilities::web(),
            viewer_grants: ViewerGrants::default(),
            recording_active: false,
            active_preset: None,
            telemetry: TelemetrySnapshot::default(),
        };
        state.recording.available = false;
        state.is_secondary_display = is_secondary;
        state.edge_swipe = config.edge_swipe;
        state.pelorus_enabled = config.pelorus.unwrap_or(false);

        let mut sanitized_insets = config.insets;
        for inset in &mut sanitized_insets {
            if !inset.is_finite() || *inset < 0.0 {
                *inset = 0.0;
            }
        }
        let metrics = DisplayMetrics {
            width: config.width.max(1),
            height: config.height.max(1),
            scale: sanitize_scale(config.scale),
            insets: sanitized_insets,
            touch: config.touch,
            dark_mode: config.dark,
        };

        let ui = SelkiesUi::new(state, metrics);
        Self {
            ui,
            batch: PackedBatch::new(),
            cpu_buf: Vec::new(),
            out_buf: Vec::new(),
            said: None,
            pending_commands: Vec::new(),
            elapsed_ms: 0,
            last_telemetry_ms: 0,
            is_secondary_display: is_secondary,
        }
    }

    /// Applies one host [`CoreEvent`], returning `false` when payload validation fails.
    fn apply_event(&mut self, event: CoreEvent) -> bool {
        match event {
            CoreEvent::ServerSettings { settings } => {
                for (key, value) in settings {
                    let setting_state = parse_server_setting(value);
                    self.ui
                        .state
                        .settings
                        .set_server_setting(key, setting_state);
                }
                if self.is_secondary_display {
                    self.ui.state.settings.set_server_setting(
                        "second_screen",
                        ServerSettingState {
                            value: Value::Bool(true),
                            ..Default::default()
                        },
                    );
                }
                self.ui.state.recording.available =
                    self.ui.state.snapshot.capabilities.supports_recording
                        && self
                            .ui
                            .state
                            .settings
                            .policy_flag("enable_recording", false);
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Role { role } => {
                let parsed = parse_role(&role);
                self.ui.state.snapshot.role = parsed;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::ViewerGrants { input, pad, roster } => {
                self.ui.state.snapshot.viewer_grants = ViewerGrants { input, pad };
                if let Some(entries) = roster {
                    self.ui.state.viewer_grants = entries
                        .into_iter()
                        .map(|entry| {
                            let label = if entry.label.trim().is_empty() {
                                entry.client_id.clone()
                            } else {
                                entry.label
                            };
                            ViewerGrantEntry {
                                client_id: entry.client_id,
                                label,
                                has_input: entry.has_input,
                                has_pad: entry.has_pad,
                                pad_slot: entry.pad_slot,
                            }
                        })
                        .collect();
                }
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Transport { transport } => {
                self.ui.state.snapshot.transport = parse_transport(Some(&transport));
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Connection { status } => {
                self.ui.state.snapshot.status = parse_connection_status(&status);
                self.ui.mark_dirty();
                true
            }
            CoreEvent::StreamStats {
                fps,
                encoded_fps,
                rtt_ms,
                jitter_ms,
                decode_ms,
                video_bitrate_kbps,
                audio_bitrate_kbps,
                packet_loss_pct,
                width,
                height,
                encode_ms,
                capture_ms,
                present_ms,
                lost_frames,
                frames_dropped,
                freezes,
                nacks,
                gpu_pct,
                cpu_pct,
                mem_pct,
            } => {
                self.ui.state.snapshot.telemetry = TelemetrySnapshot {
                    rtt_ms,
                    jitter_ms,
                    decode_ms,
                    fps,
                    video_bitrate_kbps,
                    audio_bitrate_kbps,
                    packet_loss_pct,
                    width,
                    height,
                };
                let timestamp_ms = if self.elapsed_ms > self.last_telemetry_ms {
                    self.elapsed_ms
                } else {
                    self.last_telemetry_ms.saturating_add(1000)
                };
                self.last_telemetry_ms = timestamp_ms;
                self.ui.state.telemetry.push(TelemetrySample {
                    timestamp_ms,
                    fps,
                    encoded_fps,
                    rtt_ms,
                    video_bitrate_kbps,
                    audio_bitrate_kbps,
                    capture_ms: capture_ms.unwrap_or(0.0),
                    encode_ms: encode_ms.unwrap_or(0.0),
                    wire_ms: (rtt_ms * 0.5).max(0.0),
                    decode_ms,
                    present_ms: present_ms.unwrap_or(0.0),
                    packet_loss_pct,
                    jitter_ms,
                    lost_frames: u64::from(lost_frames.unwrap_or(0)),
                    frames_dropped: u64::from(frames_dropped.unwrap_or(0)),
                    freezes: u64::from(freezes.unwrap_or(0)),
                    nacks: u64::from(nacks.unwrap_or(0)),
                    gpu_pct: gpu_pct.unwrap_or(0.0),
                    cpu_pct: cpu_pct.unwrap_or(0.0),
                    mem_pct: mem_pct.unwrap_or(0.0),
                });
                self.ui.mark_dirty();
                true
            }
            CoreEvent::PipelineStatus {
                video,
                audio,
                microphone,
                webcam,
                gamepad,
            } => {
                let pairs = [
                    ("video_enabled", video),
                    ("audio_enabled", audio),
                    ("microphone_enabled", microphone),
                    ("webcam_enabled", webcam),
                    ("gamepad_enabled", gamepad),
                ];
                for (key, maybe_enabled) in pairs {
                    if let Some(enabled) = maybe_enabled {
                        self.ui
                            .state
                            .settings
                            .set_client_override(key, Value::Bool(enabled), true);
                    }
                }
                self.ui.mark_dirty();
                true
            }
            CoreEvent::GamingMode { active } => {
                self.ui.state.settings.set_client_override(
                    "gaming_mode",
                    Value::Bool(active),
                    true,
                );
                if active {
                    // From whatever it came, the user is in the game.
                    let commands = self.ui.fold();
                    self.pending_commands.extend(commands);
                    if !self.ui.state.dashboard_open && self.ui.state.modal == ModalKind::None {
                        self.ui.state.snapshot.input_ownership = InputOwnership::GamingLock;
                    }
                } else if self.ui.state.snapshot.input_ownership == InputOwnership::GamingLock {
                    self.ui.state.snapshot.input_ownership = InputOwnership::Streaming;
                }
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Recording {
                active,
                available,
                elapsed_secs,
                file_name,
            } => {
                self.ui.state.recording.active = active;
                self.ui.state.snapshot.recording_active = active;
                if let Some(avail) = available {
                    self.ui.state.recording.available = avail;
                }
                if let Some(secs) = elapsed_secs {
                    self.ui.state.recording.elapsed_secs = secs;
                }
                if let Some(name) = file_name {
                    self.ui.state.recording.file_name = Some(name);
                }
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Presets { json } => {
                let Ok(catalog) = PresetCatalog::from_json_bytes(json.as_bytes()) else {
                    return false;
                };
                self.ui.state.presets = catalog;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::ToggleDashboard { keyboard } => {
                let commands = if keyboard {
                    self.ui.lead_keyboard()
                } else {
                    self.ui.toggle_beside()
                };
                self.pending_commands.extend(commands);
                self.ui.rebuild();
                true
            }
            CoreEvent::Device { device } => {
                self.ui.state.device = device;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Picks { values } => {
                for (key, value) in values {
                    self.ui.state.settings.set_client_override(key, value, true);
                }
                self.ui.mark_dirty();
                true
            }
            CoreEvent::PageNotices { notices } => {
                self.ui.state.page_notices = notices;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::PoorConnection { poor } => {
                self.ui.state.poor_connection = poor;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Screens { open, most } => {
                self.ui.state.screens = Some((open, most));
                self.ui.mark_dirty();
                true
            }
            CoreEvent::PageTools { tools } => {
                self.ui.state.page_tools = tools;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::MediaPlayers { players } => {
                self.ui.state.media_players = players;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Told {
                rows,
                tiles,
                meters,
            } => {
                self.ui.state.told = Some(PageFigures {
                    rows,
                    tiles,
                    meters,
                });
                self.ui.mark_dirty();
                true
            }
            CoreEvent::PlaceScreen { open } => {
                self.ui.state.screen_placement.open = open;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::TouchGamepad { open } => {
                self.ui.state.touch_gamepad_open = open;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Ease {
                reduced_motion,
                text_scale,
                more_contrast,
                less_glass,
            } => {
                self.ui.state.more_contrast = more_contrast;
                self.ui.state.less_glass = less_glass;
                self.ui.set_reduced_motion(reduced_motion);
                self.ui.state.text_scale = text_scale;
                true
            }
            CoreEvent::Toast { level, message } => {
                self.ui
                    .state
                    .push_toast(parse_toast_level(&level), message, DEFAULT_TOAST_TTL_MS);
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Theme { dark } => {
                self.ui.state.theme_dark = dark;
                self.ui.metrics.dark_mode = dark;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::DisplayMode { mode } => {
                let parsed = parse_display_mode(&mode);
                if self
                    .ui
                    .state
                    .snapshot
                    .capabilities
                    .allows_display_mode(parsed)
                {
                    let before = self.ui.state.snapshot.display_mode;
                    self.ui.state.snapshot.display_mode = parsed;
                    if parsed == DisplayMode::Fullscreen
                        && before != parsed
                        && self.ui.state.active_shell == UiShellId::Classic
                    {
                        let commands = self.ui.fold();
                        self.pending_commands.extend(commands);
                    }
                    self.ui.mark_dirty();
                }
                true
            }
            CoreEvent::StreamInfo {
                backend,
                capture,
                zero_copy,
                encoder_name,
                hardware_encode,
                decoder_name,
                hardware_decode,
                gpu_name,
                resolution_label,
            } => {
                self.ui.state.stream_info = StreamPipelineInfo {
                    backend,
                    capture,
                    zero_copy,
                    encoder_name,
                    hardware_encode,
                    decoder_name,
                    hardware_decode,
                    gpu_name,
                    resolution_label,
                };
                self.ui.mark_dirty();
                true
            }
            CoreEvent::MediaPlayer { player } => {
                self.ui.state.update_media_player(player);
                self.ui.mark_dirty();
                true
            }
            CoreEvent::GamepadButton {
                index,
                button,
                value,
            } => {
                self.ui
                    .state
                    .upsert_gamepad_button(index, usize::from(button), value);
                self.ui.mark_dirty();
                true
            }
            CoreEvent::GamepadAxis { index, axis, value } => {
                self.ui
                    .state
                    .upsert_gamepad_axis(index, usize::from(axis), value);
                self.ui.mark_dirty();
                true
            }
            CoreEvent::GamepadsSnapshot { pads } => {
                self.ui.state.replace_gamepads(pads);
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Clipboard {
                text,
                truncated,
                secret,
            } => {
                self.ui.state.take_copy(ClipboardState {
                    text,
                    truncated,
                    secret,
                });
                self.ui.mark_dirty();
                true
            }
            CoreEvent::FilesRefused { refused } => {
                self.ui.state.files_refused = refused;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::Diagnostics { text } => {
                self.ui.state.diagnostics_text = text;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::FilesList {
                cwd,
                entries,
                error,
            } => {
                self.ui.state.files.cwd = cwd;
                self.ui.state.files.entries = entries;
                self.ui.state.files.loading = false;
                self.ui.state.files.error = error;
                self.ui.mark_dirty();
                true
            }
            CoreEvent::AppsList {
                entries,
                jobs,
                error,
                command_enabled,
            } => {
                self.ui.state.apps.entries = entries;
                self.ui.state.apps.jobs = jobs;
                self.ui.state.apps.error = error;
                self.ui.state.apps.loading = false;
                self.ui.state.apps.command_enabled = command_enabled;
                self.ui.state.relink_app_icons();
                self.ui.mark_dirty();
                true
            }
            CoreEvent::AudioDevices {
                inputs,
                outputs,
                selected_input,
                selected_output,
                error,
            } => {
                self.ui.state.audio_devices = AudioDevicesState {
                    inputs,
                    outputs,
                    selected_input,
                    selected_output,
                    error,
                };
                self.ui.mark_dirty();
                true
            }
            CoreEvent::RestorePrefs {
                activator_x,
                activator_y,
                activator_edge,
                activator_auto_hide,
                handle_told,
                stats_mode,
                stats_x,
                stats_y,
                translucency,
                pelorus,
                touch_gamepad,
                gamepad_rumble,
            } => {
                let mut repositioned = false;
                if let Some(x) = activator_x
                    && x.is_finite()
                {
                    self.ui.state.activator.x_frac = x.clamp(0.02, 0.98);
                    repositioned = true;
                }
                if let Some(y) = activator_y
                    && y.is_finite()
                {
                    self.ui.state.activator.y_frac = y.clamp(0.02, 0.98);
                    repositioned = true;
                }
                if let Some(edge) = activator_edge {
                    self.ui.state.activator.edge = ActivatorEdge::parse(&edge);
                    repositioned = true;
                }
                if repositioned {
                    self.ui.state.activator.user_positioned = true;
                }
                if let Some(told) = handle_told {
                    self.ui.state.activator.untold = !told;
                }
                if let Some(auto_hide) = activator_auto_hide {
                    self.ui.state.activator.auto_hide = auto_hide;
                    self.ui.state.activator.wake();
                }
                if let Some(mode_num) = stats_mode {
                    self.ui.state.stats_overlay.mode = StatsOverlayMode::from_u8(mode_num);
                }
                if let Some(x) = stats_x
                    && x.is_finite()
                {
                    self.ui.state.stats_overlay.x_frac = x.clamp(0.0, 1.0);
                }
                if let Some(y) = stats_y
                    && y.is_finite()
                {
                    self.ui.state.stats_overlay.y_frac = y.clamp(0.0, 1.0);
                }
                if let Some(t) = translucency {
                    self.ui.state.translucency = t.min(100);
                }
                if let Some(enabled) = pelorus {
                    self.ui.state.pelorus_enabled = enabled;
                }
                if let Some(open) = touch_gamepad {
                    self.ui.state.touch_gamepad_open = open;
                    self.ui.state.touch_gamepad = if open {
                        TouchGamepadProfile::Modern
                    } else {
                        TouchGamepadProfile::Off
                    };
                }
                if let Some(rumble) = gamepad_rumble {
                    self.ui.state.gamepad_rumble = rumble;
                }
                self.ui.mark_dirty();
                let _ = self.ui.inspect();
                true
            }
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<WasmUi>> = const { RefCell::new(None) };
}

/// Returns the ABI version implemented by this WebAssembly bridge.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_abi_version() -> u32 {
    ABI_VERSION
}

/// Allocates a linear-memory byte buffer of `len` bytes for host-to-WASM JSON transfers.
///
/// Returns a null pointer when `len == 0` or allocation fails. Buffers returned by this function
/// must be released with [`selkies_ui_dealloc`] using the same `len`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_alloc(len: usize) -> *mut u8 {
    if len == 0 {
        return ptr::null_mut();
    }
    let Ok(layout) = Layout::from_size_align(len, 1) else {
        return ptr::null_mut();
    };
    // SAFETY: `len > 0` and alignment `1` is a valid non-zero power of two, so `layout` satisfies
    // `std::alloc::alloc`'s non-zero-size precondition.
    unsafe { alloc(layout) }
}

/// Releases a byte buffer previously allocated by [`selkies_ui_alloc`].
///
/// # Safety
///
/// When `ptr` is non-null and `len > 0`, `ptr` must have been returned by [`selkies_ui_alloc`]
/// with the exact same `len` and must not have been deallocated already.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn selkies_ui_dealloc(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    let Ok(layout) = Layout::from_size_align(len, 1) else {
        return;
    };
    // SAFETY: Caller upholds that `ptr` came from `selkies_ui_alloc(len)` with identical layout
    // and is no longer aliased.
    unsafe { dealloc(ptr, layout) };
}

/// Initializes the WebAssembly UI engine from a UTF-8 JSON [`InitConfig`] buffer.
///
/// Returns `1` on success and `0` on UTF-8 or JSON parse failure.
///
/// # Safety
///
/// When `len > 0`, `ptr` must be non-null and valid for reads of `len` contiguous bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn selkies_ui_init(ptr: *const u8, len: usize) -> u32 {
    // SAFETY: Caller guarantees `(ptr, len)` is readable for the duration of this call.
    let Some(raw) = (unsafe { read_host_str(ptr, len) }) else {
        return 0;
    };
    let Ok(config) = serde_json::from_str::<InitConfig>(raw) else {
        return 0;
    };
    #[cfg(target_family = "wasm")]
    selkies_ui::font::set_type(Box::new(page_type::PageType));
    let instance = WasmUi::from_config(config);
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        *guard = Some(instance);
        1
    })
}

/// Updates logical safe-area insets `[top, right, bottom, left]` in CSS pixels.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_set_insets(top: f32, right: f32, bottom: f32, left: f32) {
    let sanitize = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
    let next = [
        sanitize(top),
        sanitize(right),
        sanitize(bottom),
        sanitize(left),
    ];
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return;
        };
        if wasm_ui.ui.metrics.insets != next {
            let mut metrics = wasm_ui.ui.metrics;
            metrics.insets = next;
            let _ = wasm_ui.ui.handle_input(&UiInput::Resize(metrics));
        }
    });
}

/// Updates logical viewport dimensions, pixel scale, and touch flag.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_resize(w: u32, h: u32, scale: f32, touch: u32) {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return;
        };
        let metrics = DisplayMetrics {
            width: w.max(1),
            height: h.max(1),
            scale: sanitize_scale(scale),
            insets: wasm_ui.ui.metrics.insets,
            touch: touch != 0,
            dark_mode: wasm_ui.ui.metrics.dark_mode,
        };
        let _ = wasm_ui.ui.handle_input(&UiInput::Resize(metrics));
    });
}

/// Applies one JSON-encoded [`CoreEvent`] from `selkies-web-core`.
///
/// Returns `1` on success and `0` if the runtime is uninitialized or payload parsing/validation
/// fails.
///
/// # Safety
///
/// When `len > 0`, `ptr` must be non-null and valid for reads of `len` contiguous bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn selkies_ui_push_event(ptr: *const u8, len: usize) -> u32 {
    // SAFETY: Caller guarantees `(ptr, len)` is readable for the duration of this call.
    let Some(raw) = (unsafe { read_host_str(ptr, len) }) else {
        return 0;
    };
    let Ok(event) = serde_json::from_str::<CoreEvent>(raw) else {
        return 0;
    };
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        let taken = wasm_ui.apply_event(event);
        // What is asked next (what a point is on, whether the player shows) is asked of the scene.
        wasm_ui.ui.rebuild();
        u32::from(taken)
    })
}

/// Delivers one JSON-encoded [`UiInput`] event to the active shell and queues resulting commands.
///
/// Returns `1` on success and `0` if uninitialized or if the input JSON fails to parse.
///
/// # Safety
///
/// When `len > 0`, `ptr` must be non-null and valid for reads of `len` contiguous bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn selkies_ui_input(ptr: *const u8, len: usize) -> u32 {
    // SAFETY: Caller guarantees `(ptr, len)` is readable for the duration of this call.
    let Some(raw) = (unsafe { read_host_str(ptr, len) }) else {
        return 0;
    };
    let Ok(dto) = serde_json::from_str::<WasmInput>(raw) else {
        return 0;
    };
    let input = UiInput::from(dto);
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        let prev_translucency = wasm_ui.ui.state.translucency;
        let commands = wasm_ui.ui.handle_input(&input);
        wasm_ui.pending_commands.extend(commands);
        if wasm_ui.ui.state.translucency != prev_translucency {
            wasm_ui.pending_commands.push(UiCommand::SetSetting {
                key: "translucency".to_owned(),
                value: Value::from(wasm_ui.ui.state.translucency),
            });
        }
        1
    })
}

/// Advances UI animations and toast timers by `dt_ms` and returns the next wake delay in
/// milliseconds, or `-1` when completely idle (zero-poll invariant).
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_tick(dt_ms: u32, is_gpu: u32) -> i32 {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return -1;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return -1;
        };
        wasm_ui.elapsed_ms = wasm_ui.elapsed_ms.saturating_add(u64::from(dt_ms));
        let _ = wasm_ui.ui.tick(dt_ms, is_gpu != 0);
        if wasm_ui.ui.take_handle_told() {
            wasm_ui.pending_commands.push(UiCommand::HandleTold);
        }
        match wasm_ui.ui.next_wake_ms() {
            Some(ms) => i32::try_from(ms).unwrap_or(i32::MAX),
            None => -1,
        }
    })
}

/// Returns `1` when the UI state is dirty or animating and needs a repaint, else `0`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_changed() -> u32 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        u32::from(wasm_ui.ui.changed())
    })
}

/// Classifies logical coordinate `(x, y)` into [`HitResult`]:
/// `0 = PassThrough`, `1 = UiControl`, `2 = BackdropDismiss`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_hit_test(x: f32, y: f32) -> u32 {
    if !x.is_finite() || !y.is_finite() {
        return 0;
    }
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        match wasm_ui.ui.hit_test(x, y) {
            HitResult::PassThrough => 0,
            HitResult::UiControl => 1,
            HitResult::BackdropDismiss => 2,
        }
    })
}

/// Notes that a finger came down at `(x, y)`, and writes where its press counts as JSON into the
/// output buffer, returning its length.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_finger_down(x: f32, y: f32) -> usize {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut().filter(|_| x.is_finite() && y.is_finite()) else {
            return 0;
        };
        let at = wasm_ui.ui.finger_down(x, y);
        wasm_ui.out_buf = serde_json::to_vec(&at).unwrap_or_default();
        wasm_ui.out_buf.len()
    })
}

/// Notes that the finger is gone.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_finger_up() {
    STATE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(wasm_ui) = guard.as_mut()
        {
            wasm_ui.ui.finger_up();
        }
    });
}

/// Tells the interface of a press that was the session's. Returns `1` where it has to be drawn anew.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_pressed_beside() -> u32 {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        wasm_ui.ui.end_telling();
        u32::from(wasm_ui.ui.changed())
    })
}

/// Returns `1` when the UI overlay currently captures keyboard/gamepad input, else `0`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_input_captured() -> u32 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        u32::from(wasm_ui.ui.wants_keyboard_capture())
    })
}

/// Returns `1` while the interface is open, whoever has the keyboard, else `0`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_is_open() -> u32 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return 0;
        };
        u32::from(guard.as_ref().is_some_and(|wasm_ui| wasm_ui.ui.is_open()))
    })
}

/// Returns the active [`CursorKind`] hint for the host pointer:
/// `0 = default`, `1 = pointer`, `2 = grab`, `3 = grabbing`, `4 = ew-resize`, `5 = ns-resize`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_cursor() -> u32 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        match wasm_ui.ui.cursor_kind() {
            CursorKind::Default => 0,
            CursorKind::Pointer => 1,
            CursorKind::Grab => 2,
            CursorKind::Grabbing => 3,
            CursorKind::EwResize => 4,
            CursorKind::NsResize => 5,
            CursorKind::Text => 6,
        }
    })
}

/// Writes the field that is written in as JSON into the output buffer, returning its length, or
/// `0` where none is.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_field() -> usize {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        let written = wasm_ui
            .ui
            .field()
            .and_then(|field| serde_json::to_vec(&field).ok());
        wasm_ui.out_buf = written.unwrap_or_default();
        wasm_ui.out_buf.len()
    })
}

/// Writes the interface in words as JSON into the output buffer, returning its length, or `0`
/// where they are those it wrote last.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_words() -> usize {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        let words = wasm_ui.ui.words();
        if wasm_ui.said.as_ref() == Some(&words) {
            return 0;
        }
        wasm_ui.out_buf = serde_json::to_vec(&words).unwrap_or_default();
        wasm_ui.said = Some(words);
        wasm_ui.out_buf.len()
    })
}

/// Writes the stream's figures and settings as JSON into the output buffer, returning its length.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_diagnostics() -> usize {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        wasm_ui.out_buf = format!("{:#}", wasm_ui.ui.state.diagnostics()).into_bytes();
        wasm_ui.out_buf.len()
    })
}

/// Returns `1` when live telemetry overlays are visible and the host should subscribe to stats,
/// else `0`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_stats_active() -> u32 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        u32::from(wasm_ui.ui.stats_active())
    })
}

/// Returns `1` when an editable text field (such as a search bar or folder prompt) is active so
/// mobile browser hosts can summon the virtual keyboard, else `0`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_wants_text_input() -> u32 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        u32::from(wasm_ui.ui.wants_text_input())
    })
}

/// Returns `1` when the dashboard is open with an active remote MPRIS media player, else `0`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_media_panel_open() -> u32 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        u32::from(wasm_ui.ui.media_panel_open())
    })
}

/// Serializes and drains queued [`UiCommand`]s into the internal output buffer as a JSON array,
/// returning the written byte length (readable from [`selkies_ui_out_ptr`]).
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_take_commands() -> usize {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        // The page may have shut the interface over the box.
        wasm_ui
            .pending_commands
            .extend(wasm_ui.ui.take_written_copy());
        let bytes =
            serde_json::to_vec(&wasm_ui.pending_commands).unwrap_or_else(|_| b"[]".to_vec());
        wasm_ui.pending_commands.clear();
        wasm_ui.out_buf = bytes;
        wasm_ui.out_buf.len()
    })
}

/// Renders a GPU display list, packs it into linear memory via [`PackedBatch::pack`], and returns
/// a pointer to the `i32` header words.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_draw_gpu() -> *const i32 {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return ptr::null();
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return ptr::null();
        };
        let frame = wasm_ui.ui.draw_gpu();
        wasm_ui.batch.pack(&frame);
        wasm_ui.batch.words_ptr()
    })
}

/// Registers a decoded straight-alpha RGBA8 application icon for `name` and queues a GPU texture
/// upload for the next [`selkies_ui_draw_gpu`] call.
///
/// Returns the assigned GPU texture handle (`>= 100`), or `0` if the runtime is uninitialized or
/// if `name`, dimensions, or pixel buffer length are invalid.
///
/// # Safety
///
/// - When `name_len > 0`, `name_ptr` must be non-null and valid for reads of `name_len`
///   contiguous bytes.
/// - When `rgba_len > 0`, `rgba_ptr` must be non-null and valid for reads of `rgba_len`
///   contiguous bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn selkies_ui_upload_icon(
    name_ptr: *const u8,
    name_len: usize,
    width: u32,
    height: u32,
    rgba_ptr: *const u8,
    rgba_len: usize,
) -> u32 {
    if name_len == 0 || width == 0 || height == 0 || rgba_ptr.is_null() {
        return 0;
    }
    let Some(expected_len) = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
    else {
        return 0;
    };
    if rgba_len != expected_len {
        return 0;
    }
    // SAFETY: Caller guarantees `(name_ptr, name_len)` is readable for the duration of this call.
    let Some(name) = (unsafe { read_host_str(name_ptr, name_len) }) else {
        return 0;
    };
    if name.is_empty() {
        return 0;
    }
    // SAFETY: Caller guarantees `rgba_ptr` is non-null and valid for reading `rgba_len` bytes.
    let rgba_slice = unsafe { std::slice::from_raw_parts(rgba_ptr, rgba_len) };
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        let tex_id = wasm_ui
            .ui
            .state
            .register_app_icon(name, width, height, rgba_slice.to_vec());
        wasm_ui.ui.mark_dirty();
        tex_id
    })
}

/// Shows a decoded straight-alpha RGBA8 picture for the track that plays, or none where `width` or
/// `height` is 0.
///
/// Returns `1`, or `0` if the runtime is uninitialized or the pixel buffer is not of that size.
///
/// # Safety
///
/// When `rgba_len > 0`, `rgba_ptr` must be non-null and valid for reads of `rgba_len` contiguous
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn selkies_ui_set_cover(
    width: u32,
    height: u32,
    rgba_ptr: *const u8,
    rgba_len: usize,
) -> u32 {
    let expected = (u64::from(width) * u64::from(height)).checked_mul(4);
    if u64::try_from(rgba_len).ok() != expected || (rgba_len > 0 && rgba_ptr.is_null()) {
        return 0;
    }
    let pixels = if rgba_len == 0 {
        Vec::new()
    } else {
        // SAFETY: Caller guarantees `rgba_ptr` is valid for reading `rgba_len` bytes.
        unsafe { std::slice::from_raw_parts(rgba_ptr, rgba_len) }.to_vec()
    };
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        if pixels.is_empty() {
            wasm_ui.ui.state.cover = None;
        } else {
            wasm_ui.ui.state.set_cover(width, height, pixels);
        }
        wasm_ui.ui.mark_dirty();
        1
    })
}

/// Invalidates GPU-resident texture uploads (the dynamic `Alpha8` glyph atlas and cached RGBA8
/// application icons) after a WebGL context loss and marks the UI dirty so the next
/// [`selkies_ui_draw_gpu`] re-uploads all required textures.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_invalidate_gpu() {
    selkies_ui::font::invalidate_gpu_atlas();
    STATE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(wasm_ui) = guard.as_mut()
        {
            wasm_ui.ui.state.invalidate_icon_uploads();
            wasm_ui.ui.mark_dirty();
        }
    });
}

/// Has every text measured and drawn anew, after the page got a font it did not have before.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_letters_changed() {
    selkies_ui::font::letters_changed();
    STATE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(wasm_ui) = guard.as_mut()
        {
            wasm_ui.ui.mark_dirty();
        }
    });
}

/// Renders the current frame to an RGBA8 software framebuffer of `width` by `height` pixels and returns its byte length
/// (readable from [`selkies_ui_cpu_ptr`]).
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_draw_cpu(width: u32, height: u32) -> usize {
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        // The size is the page's, and is given back in memory as such.
        let size = (width.clamp(1, MOST_ACROSS), height.clamp(1, MOST_ACROSS));
        let surface = wasm_ui.ui.draw_cpu_sized(size);
        wasm_ui.cpu_buf = surface.pixels;
        wasm_ui.cpu_buf.len()
    })
}

/// Returns a pointer to the latest RGBA8 CPU framebuffer produced by [`selkies_ui_draw_cpu`], or
/// null when empty or uninitialized.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_cpu_ptr() -> *const u8 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return ptr::null();
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return ptr::null();
        };
        if wasm_ui.cpu_buf.is_empty() {
            ptr::null()
        } else {
            wasm_ui.cpu_buf.as_ptr()
        }
    })
}

/// Returns a pointer to the latest UTF-8 JSON output buffer produced by
/// [`selkies_ui_take_commands`] or [`selkies_ui_agent_dispatch`], or null when empty or
/// uninitialized.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_out_ptr() -> *const u8 {
    STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return ptr::null();
        };
        let Some(wasm_ui) = guard.as_ref() else {
            return ptr::null();
        };
        if wasm_ui.out_buf.is_empty() {
            ptr::null()
        } else {
            wasm_ui.out_buf.as_ptr()
        }
    })
}

/// Dispatches one NDJSON `--agent` command line against the live [`SelkiesUi`] runtime and writes
/// the formatted JSON reply into the output buffer, returning its byte length.
///
/// # Safety
///
/// When `len > 0`, `ptr` must be non-null and valid for reads of `len` contiguous bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn selkies_ui_agent_dispatch(ptr: *const u8, len: usize) -> usize {
    // SAFETY: Caller guarantees `(ptr, len)` is readable for the duration of this call.
    let maybe_line = unsafe { read_host_str(ptr, len) };
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        let reply = match maybe_line {
            Some(line) => dispatch_line(&mut wasm_ui.ui, line),
            None => AgentReply::Error {
                message: "invalid UTF-8 agent command buffer".to_owned(),
            },
        };
        let serialized = format_reply_line(&reply)
            .unwrap_or_else(|err| format!(r#"{{"reply":"error","message":{:?}}}"#, err));
        wasm_ui.out_buf = serialized.into_bytes();
        wasm_ui.out_buf.len()
    })
}

/// Borrows a UTF-8 string slice from host-provided linear memory.
///
/// # Safety
///
/// When `len > 0`, `ptr` must be non-null and valid for reads of `len` contiguous bytes for the
/// lifetime `'a`.
unsafe fn read_host_str<'a>(ptr: *const u8, len: usize) -> Option<&'a str> {
    if len == 0 {
        return Some("");
    }
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is non-null and valid for reading `len` bytes for `'a`.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(bytes).ok()
}

/// Parses either a structured [`ServerSettingState`] JSON object or a raw JSON scalar into a
/// [`ServerSettingState`].
fn parse_server_setting(value: Value) -> ServerSettingState {
    if let Value::Object(ref map) = value
        && map.contains_key("value")
        && let Ok(parsed) = serde_json::from_value::<ServerSettingState>(value.clone())
    {
        return parsed;
    }
    ServerSettingState {
        value,
        ..Default::default()
    }
}

/// Clamps non-finite, non-positive, or extreme scale factors to a safe range.
fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.5, 8.0)
    } else {
        1.0
    }
}

/// Parses a display mode identifier string into [`DisplayMode`].
fn parse_display_mode(raw: &str) -> DisplayMode {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("fullscreen") {
        DisplayMode::Fullscreen
    } else if trimmed.eq_ignore_ascii_case("seamless") {
        DisplayMode::Seamless
    } else {
        DisplayMode::Windowed
    }
}

/// Parses a transport identifier string into [`TransportKind`].
fn parse_transport(raw: Option<&str>) -> TransportKind {
    match raw.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("webrtc") => TransportKind::WebRtc,
        _ => TransportKind::WebSockets,
    }
}

/// Parses a role identifier string into [`SessionRole`].
fn parse_role(raw: &str) -> SessionRole {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("viewer") {
        SessionRole::Viewer
    } else if trimmed.eq_ignore_ascii_case("collaborator") {
        SessionRole::Collaborator
    } else {
        SessionRole::Controller
    }
}

/// Parses a connection status string into [`ConnectionStatus`].
fn parse_connection_status(raw: &str) -> ConnectionStatus {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("connected") {
        ConnectionStatus::Connected
    } else if trimmed.eq_ignore_ascii_case("connecting") {
        ConnectionStatus::Connecting
    } else if trimmed.eq_ignore_ascii_case("reconnecting") {
        ConnectionStatus::Reconnecting
    } else if trimmed.eq_ignore_ascii_case("failed") {
        ConnectionStatus::Failed
    } else {
        ConnectionStatus::Disconnected
    }
}

/// Parses a toast severity string into [`ToastLevel`].
fn parse_toast_level(raw: &str) -> ToastLevel {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("success") {
        ToastLevel::Success
    } else if trimmed.eq_ignore_ascii_case("warn") || trimmed.eq_ignore_ascii_case("warning") {
        ToastLevel::Warn
    } else if trimmed.eq_ignore_ascii_case("error") {
        ToastLevel::Error
    } else {
        ToastLevel::Info
    }
}

#[cfg(test)]
mod tests {
    use selkies_ui::input::{KeyCode, Modifiers};
    use selkies_ui::presets::PresetCatalog;

    use super::*;
    use crate::packer::{DRAW_CALL_WORDS, HEADER_WORDS, UPLOAD_WORDS};

    /// Helper that initializes the thread-local WASM UI state with a JSON string.
    fn init_with_json(json: &str) -> u32 {
        // SAFETY: `json` is a valid UTF-8 byte slice live for the call duration.
        unsafe { selkies_ui_init(json.as_ptr(), json.len()) }
    }

    /// Helper that pushes a JSON [`CoreEvent`] string.
    fn push_event_json(json: &str) -> u32 {
        // SAFETY: `json` is a valid UTF-8 byte slice live for the call duration.
        unsafe { selkies_ui_push_event(json.as_ptr(), json.len()) }
    }

    /// Helper that sends a JSON [`UiInput`] string.
    fn send_input_json(json: &str) -> u32 {
        // SAFETY: `json` is a valid UTF-8 byte slice live for the call duration.
        unsafe { selkies_ui_input(json.as_ptr(), json.len()) }
    }

    /// Helper that reads the current UTF-8 output buffer produced by `take_commands` or
    /// `agent_dispatch`.
    fn read_out_string(len: usize) -> String {
        if len == 0 {
            return String::new();
        }
        let ptr = selkies_ui_out_ptr();
        assert!(!ptr.is_null());
        // SAFETY: `ptr` points to `len` valid bytes inside `STATE`'s `out_buf` until next write.
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        std::str::from_utf8(slice)
            .expect("valid UTF-8 out buffer")
            .to_owned()
    }

    fn default_init_json() -> &'static str {
        r#"{
            "shell": "tactile",
            "allowed_shells": ["tactile", "aura", "vector01", "pulse"],
            "locale": "en-US",
            "width": 1280,
            "height": 720,
            "scale": 1.0,
            "touch": false,
            "dark": true,
            "transport": "websockets"
        }"#
    }

    #[test]
    fn abi_version_and_alloc_dealloc_work_cleanly() {
        assert_eq!(selkies_ui_abi_version(), ABI_VERSION);
        assert!(selkies_ui_alloc(0).is_null());

        let len = 64;
        let buf = selkies_ui_alloc(len);
        assert!(!buf.is_null());
        // SAFETY: `buf` was just allocated with `len` bytes.
        unsafe {
            std::ptr::write_bytes(buf, 0xAB, len);
            let slice = std::slice::from_raw_parts(buf, len);
            assert!(slice.iter().all(|&b| b == 0xAB));
            selkies_ui_dealloc(buf, len);
        }
        // SAFETY: Null pointer and zero length are explicit no-ops.
        unsafe {
            selkies_ui_dealloc(ptr::null_mut(), 0);
        }
    }

    #[test]
    fn init_rejects_bad_json_and_configures_web_capabilities() {
        assert_eq!(init_with_json("{not valid json"), 0);
        assert_eq!(init_with_json(default_init_json()), 1);

        // Starts closed (unobscured stream) with idle trigger visible.
        assert_eq!(selkies_ui_input_captured(), 0);
        assert_eq!(selkies_ui_changed(), 1);
        assert_eq!(selkies_ui_tick(16, 1), -1);

        // Top-left corner hits unobstructed stream; draggable activator hits UI.
        assert_eq!(selkies_ui_hit_test(10.0, 10.0), 0);
        let activator_center = STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            let el = wasm_ui.ui.scene().find("activator").expect("the handle");
            (el.rect[0] + el.rect[2] * 0.5, el.rect[1] + el.rect[3] * 0.5)
        });
        assert_eq!(
            selkies_ui_hit_test(activator_center.0, activator_center.1),
            1
        );

        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert!(!wasm_ui.ui.state.snapshot.capabilities.supports_seamless);
            assert!(!wasm_ui.ui.state.snapshot.capabilities.supports_sealskin_hub);
            assert!(!wasm_ui.ui.state.dashboard_open);
            assert_eq!(wasm_ui.ui.state.active_shell, UiShellId::Tactile);
        });
    }

    #[test]
    fn push_event_updates_session_state_telemetry_presets_and_toasts() {
        assert_eq!(init_with_json(default_init_json()), 1);

        let events = [
            r#"{"type":"connection","status":"connected"}"#,
            r#"{"type":"transport","transport":"webrtc"}"#,
            r#"{"type":"role","role":"viewer"}"#,
            r#"{"type":"viewer_grants","input":true,"pad":false,"roster":[{"client_id":"v1","label":"Guest 1","has_input":true,"has_pad":false}]}"#,
            r#"{"type":"server_settings","settings":{"enable_recording":false,"video_bitrate":{"value":6000,"locked":true}}}"#,
            r#"{"type":"stream_stats","fps":59.5,"rtt_ms":12.0,"jitter_ms":1.5,"decode_ms":2.2,"video_bitrate_kbps":8000,"audio_bitrate_kbps":128,"packet_loss_pct":0.1,"width":1920,"height":1080,"encode_ms":3.1,"capture_ms":1.2,"present_ms":0.9,"lost_frames":1,"frames_dropped":2,"freezes":0,"nacks":4,"gpu_pct":35.0,"cpu_pct":15.0,"mem_pct":42.0}"#,
            r#"{"type":"pipeline_status","video":true,"audio":false,"microphone":true,"webcam":false,"gamepad":true}"#,
            r#"{"type":"gaming_mode","active":true}"#,
            r#"{"type":"recording","active":true,"available":true,"elapsed_secs":42,"file_name":"clip.mp4"}"#,
            r#"{"type":"theme","dark":false}"#,
            r#"{"type":"toast","level":"success","message":"Connected"}"#,
        ];

        for ev in events {
            assert_eq!(push_event_json(ev), 1, "failed on event: {ev}");
        }

        // Invalid preset catalog returns 0; valid catalog returns 1.
        assert_eq!(
            push_event_json(r#"{"type":"presets","json":"{\"version\":99,\"presets\":[]}"}"#),
            0
        );
        let valid_presets = serde_json::to_string(&PresetCatalog::placeholders()).expect("presets");
        let presets_ev = serde_json::json!({
            "type": "presets",
            "json": valid_presets,
        })
        .to_string();
        assert_eq!(push_event_json(&presets_ev), 1);

        // Active toast causes tick to return a positive wake delay until it expires.
        let wake = selkies_ui_tick(500, 1);
        assert!(
            wake > 0,
            "expected positive wake for active toast, got {wake}"
        );
        assert_eq!(selkies_ui_tick(4000, 1), -1);

        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            let snap = &wasm_ui.ui.state.snapshot;
            assert_eq!(snap.status, ConnectionStatus::Connected);
            assert_eq!(snap.transport, TransportKind::WebRtc);
            assert_eq!(snap.role, SessionRole::Viewer);
            assert!(snap.viewer_grants.input);
            assert!(!snap.viewer_grants.pad);
            assert_eq!(snap.input_ownership, InputOwnership::GamingLock);
            assert_eq!(wasm_ui.ui.state.viewer_grants.len(), 1);
            assert_eq!(wasm_ui.ui.state.telemetry.len(), 1);
            assert!(wasm_ui.ui.state.recording.active);
            assert_eq!(wasm_ui.ui.state.recording.elapsed_secs, 42);
            assert_eq!(
                wasm_ui.ui.state.recording.file_name.as_deref(),
                Some("clip.mp4")
            );
            assert!(!wasm_ui.ui.state.theme_dark);
            assert!(
                wasm_ui
                    .ui
                    .state
                    .settings
                    .server_setting("video_bitrate")
                    .is_some_and(|s| s.locked)
            );
        });

        // Toggle dashboard opens overlay and flips input capture to 1.
        assert_eq!(push_event_json(r#"{"type":"toggle_dashboard"}"#), 1);
        assert_eq!(selkies_ui_input_captured(), 1);
    }

    #[test]
    fn input_queues_commands_and_take_commands_drains_json_array() {
        assert_eq!(init_with_json(default_init_json()), 1);

        // Ctrl+Shift+M toggles dashboard open and emits SetInputOwnership(OsdCaptured).
        let toggle_key = serde_json::to_string(&UiInput::KeyPress {
            key: KeyCode::Char('m'),
            mods: Modifiers {
                ctrl: true,
                shift: true,
                alt: false,
                meta: false,
            },
        })
        .expect("serialize key input");
        assert_eq!(send_input_json(&toggle_key), 1);
        assert_eq!(selkies_ui_input_captured(), 1);

        let len = selkies_ui_take_commands();
        let raw = read_out_string(len);
        let cmds: Vec<UiCommand> = serde_json::from_str(&raw).expect("parse drained commands");
        assert_eq!(
            cmds,
            vec![UiCommand::SetInputOwnership(InputOwnership::OsdCaptured)]
        );

        // Second drain returns an empty JSON array.
        let empty_len = selkies_ui_take_commands();
        assert_eq!(read_out_string(empty_len), "[]");
    }

    #[test]
    fn draw_gpu_and_draw_cpu_emit_valid_buffers_and_clear_dirty_when_settled() {
        assert_eq!(init_with_json(default_init_json()), 1);
        assert_eq!(push_event_json(r#"{"type":"toggle_dashboard"}"#), 1);
        // Settle the open spring (CPU snap) and reset process-global glyph atlas epoch.
        let _ = selkies_ui_tick(16, 0);
        selkies_ui_resize(640, 360, 1.0, 0);
        selkies_ui_invalidate_gpu();

        let header_ptr = selkies_ui_draw_gpu();
        assert!(!header_ptr.is_null());

        // SAFETY: `header_ptr` points to at least `HEADER_WORDS` valid `i32`s in `STATE`'s batch.
        let header = unsafe { std::slice::from_raw_parts(header_ptr, HEADER_WORDS) };
        let instance_count = header[1];
        let call_count = header[6];
        let upload_count = header[7];
        let release_count = header[8];
        assert!(instance_count > 0);
        assert!(call_count > 0);
        assert!(upload_count >= 1, "expected built-in font atlas upload");
        assert_eq!(release_count, 0);

        let total_words = HEADER_WORDS
            + (call_count as usize) * DRAW_CALL_WORDS
            + (upload_count as usize) * UPLOAD_WORDS
            + (release_count as usize);
        // SAFETY: The packed word buffer spans `total_words` contiguous `i32` entries.
        let words = unsafe { std::slice::from_raw_parts(header_ptr, total_words) };
        let upload_offset = HEADER_WORDS + (call_count as usize) * DRAW_CALL_WORDS;
        // Built-in bitmap font atlas is tex_id = 1, Full (1), Alpha8 (bpp = 1).
        assert_eq!(words[upload_offset], 1);
        assert_eq!(words[upload_offset + 1], 1);
        assert_eq!(words[upload_offset + 6], 1);
        assert_ne!(words[upload_offset + 7], 0);

        // Once settled with no active animations, draw_gpu clears the dirty flag.
        assert_eq!(selkies_ui_changed(), 0);

        // Invalidating GPU resources after context loss marks the UI dirty and forces a full
        // glyph atlas re-upload on the next draw.
        selkies_ui_invalidate_gpu();
        assert_eq!(selkies_ui_changed(), 1);
        let restored_ptr = selkies_ui_draw_gpu();
        assert!(!restored_ptr.is_null());
        // SAFETY: `restored_ptr` points to `HEADER_WORDS` valid `i32`s in `STATE`'s batch.
        let restored_header = unsafe { std::slice::from_raw_parts(restored_ptr, HEADER_WORDS) };
        assert!(
            restored_header[7] >= 1,
            "expected glyph atlas re-upload after GPU invalidation"
        );

        // CPU render produces a tightly packed RGBA8 framebuffer of the pixels asked for.
        let cpu_len = selkies_ui_draw_cpu(960, 540);
        assert_eq!(cpu_len, 960 * 540 * 4);
        let cpu_ptr = selkies_ui_cpu_ptr();
        assert!(!cpu_ptr.is_null());
        // SAFETY: `cpu_ptr` points to `cpu_len` valid RGBA8 bytes in `STATE`'s `cpu_buf`.
        let pixels = unsafe { std::slice::from_raw_parts(cpu_ptr, cpu_len) };
        assert!(pixels.iter().any(|&b| b != 0));
    }

    #[test]
    fn agent_dispatch_handles_hello_layout_and_errors() {
        assert_eq!(init_with_json(default_init_json()), 1);

        let hello_cmd = r#"{"cmd":"hello"}"#;
        // SAFETY: `hello_cmd` is a valid UTF-8 byte slice live for the call duration.
        let hello_len = unsafe { selkies_ui_agent_dispatch(hello_cmd.as_ptr(), hello_cmd.len()) };
        let hello_json = read_out_string(hello_len);
        let reply: AgentReply = serde_json::from_str(&hello_json).expect("parse hello reply");
        assert!(matches!(
            reply,
            AgentReply::Hello {
                abi_version: UI_ABI_VERSION,
                active_shell: UiShellId::Tactile,
                ..
            }
        ));

        let bad_cmd = "{not-json";
        // SAFETY: `bad_cmd` is a valid UTF-8 byte slice live for the call duration.
        let err_len = unsafe { selkies_ui_agent_dispatch(bad_cmd.as_ptr(), bad_cmd.len()) };
        let err_json = read_out_string(err_len);
        let err_reply: AgentReply = serde_json::from_str(&err_json).expect("parse error reply");
        assert!(matches!(err_reply, AgentReply::Error { .. }));
    }

    #[test]
    fn hit_test_cursor_stats_media_and_recording_availability_exports_match_runtime() {
        let init_json = r#"{
            "shell": "tactile",
            "allowed_shells": ["tactile", "aura"],
            "locale": "en-US",
            "width": 1280,
            "height": 720,
            "scale": 1.0,
            "touch": false,
            "dark": true,
            "transport": "websockets",
            "is_secondary_display": true,
            "pelorus": true
        }"#;
        assert_eq!(init_with_json(init_json), 1);

        // Recording stays disabled until server_settings proves enable_recording == true.
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert!(wasm_ui.ui.state.is_secondary_display);
            assert!(wasm_ui.ui.state.pelorus_enabled);
            assert!(!wasm_ui.ui.state.recording.available);
        });
        assert_eq!(
            push_event_json(r#"{"type":"server_settings","settings":{"enable_recording":true}}"#),
            1
        );
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert!(wasm_ui.ui.state.recording.available);
        });

        // Closed state: stats and media panel are inactive, cursor is default.
        assert_eq!(selkies_ui_stats_active(), 0);
        assert_eq!(selkies_ui_media_panel_open(), 0);
        assert_eq!(selkies_ui_cursor(), 0);

        // Hovering the activator yields Grab (2).
        let (act_x, act_y) = STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            let el = wasm_ui.ui.scene().find("activator").expect("the handle");
            (el.rect[0] + el.rect[2] * 0.5, el.rect[1] + el.rect[3] * 0.5)
        });
        let hover_json = serde_json::json!({
            "kind": "pointer_move",
            "x": act_x,
            "y": act_y,
        })
        .to_string();
        assert_eq!(send_input_json(&hover_json), 1);
        assert_eq!(selkies_ui_cursor(), 2);

        // Open dashboard via ToggleDashboard: GPU tick advances open_spring smoothly,
        // backdrop hits return BackdropDismiss (2), stats_active becomes 1.
        assert_eq!(push_event_json(r#"{"type":"toggle_dashboard"}"#), 1);
        assert_eq!(selkies_ui_stats_active(), 1);
        assert_eq!(selkies_ui_hit_test(10.0, 10.0), 2);
        let wake = selkies_ui_tick(16, 1);
        assert!(wake >= 0, "expected GPU spring animation wakeup");
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            let v = wasm_ui.ui.state.motion.open_spring.current;
            assert!(v > 0.0 && v < 1.0, "expected animated open_spring, got {v}");
        });

        // CPU tick snaps open_spring to target immediately.
        let _ = selkies_ui_tick(16, 0);
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(wasm_ui.ui.state.motion.open_spring.current, 1.0);
        });

        // Media player event sets media_panel_open() == 1 while dashboard is open.
        assert_eq!(
            push_event_json(
                r#"{"type":"media_player","player":{"id":"vlc","state":"playing","title":"Track A","artist":"Artist B","album":"Album","can_next":true,"can_previous":true,"can_seek":true,"shuffle":false,"repeat":"none","volume":0.8,"length_secs":180.0,"position_secs":10.0}}"#
            ),
            1
        );
        assert_eq!(selkies_ui_media_panel_open(), 0);
        assert_eq!(send_input_json(r#"{"kind":"use","id":"tab:4"}"#), 1);
        assert_eq!(
            selkies_ui_media_panel_open(),
            0,
            "a second screen leaves the player to the first"
        );
        STATE.with(|cell| {
            let mut guard = cell.borrow_mut();
            let wasm_ui = guard.as_mut().expect("initialized");
            wasm_ui.ui.state.is_secondary_display = false;
            wasm_ui.ui.rebuild();
        });
        assert_eq!(selkies_ui_media_panel_open(), 1);
    }

    #[test]
    fn extended_core_events_update_stream_info_gamepads_files_apps_clipboard_audio_and_prefs() {
        assert_eq!(init_with_json(default_init_json()), 1);

        let events = [
            r#"{"type":"stream_info","backend":"wayland","capture":"dmabuf","zero_copy":true,"encoder_name":"nvenc_h264","hardware_encode":true,"decoder_name":"WebCodecs","hardware_decode":true,"gpu_name":"RTX 4090","resolution_label":"1920x1080"}"#,
            r#"{"type":"gamepad_button","index":0,"button":0,"value":1.0}"#,
            r#"{"type":"gamepad_axis","index":0,"axis":1,"value":-0.5}"#,
            r#"{"type":"clipboard","text":"copied text","truncated":false,"secret":false}"#,
            r#"{"type":"files_list","cwd":"Documents","entries":[{"name":"readme.txt","path":"Documents/readme.txt","is_dir":false,"size":42,"mtime":"2026-01-01T00:00:00Z"}],"error":null}"#,
            r#"{"type":"apps_list","entries":[{"name":"firefox","full_name":"Firefox","description":"Browser","category":"WebBrowser","installed":true,"running_job":null}],"command_enabled":true}"#,
            r#"{"type":"audio_devices","inputs":[{"id":"mic1","label":"USB Mic"}],"outputs":[{"id":"spk1","label":"Headphones"}],"selected_input":"mic1","selected_output":"spk1"}"#,
            r#"{"type":"restore_prefs","activator_x":0.1,"activator_y":0.5,"activator_edge":"left","stats_mode":1,"stats_x":0.25,"stats_y":0.15,"translucency":76,"pelorus":true,"touch_gamepad":true,"gamepad_rumble":false}"#,
        ];

        for ev in events {
            assert_eq!(push_event_json(ev), 1, "failed on event: {ev}");
        }

        // Floating stats mode 1 keeps stats_active() == 1 even when dashboard is closed.
        assert_eq!(selkies_ui_stats_active(), 1);

        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            let st = &wasm_ui.ui.state;
            assert_eq!(st.stream_info.backend, "wayland");
            assert!(st.stream_info.zero_copy);
            assert_eq!(st.stream_info.gpu_name, "RTX 4090");
            assert_eq!(st.live_gamepads.len(), 1);
            assert_eq!(st.live_gamepads[0].buttons[0], 1.0);
            assert_eq!(st.live_gamepads[0].axes[1], -0.5);
            assert_eq!(st.clipboard.text, "copied text");
            assert_eq!(st.files.cwd, "Documents");
            assert!(!st.files.loading);
            assert_eq!(st.files.entries.len(), 1);
            assert_eq!(st.apps.entries.len(), 1);
            assert!(st.apps.command_enabled);
            assert_eq!(st.audio_devices.inputs.len(), 1);
            assert_eq!(st.audio_devices.selected_output, "spk1");
            assert!(st.activator.user_positioned);
            assert_eq!(st.activator.edge, ActivatorEdge::Left);
            assert_eq!(st.stats_overlay.mode, StatsOverlayMode::CompactStrip);
            assert_eq!(st.translucency, 76);
            assert!(st.pelorus_enabled);
            assert!(st.touch_gamepad_open);
            assert!(!st.gamepad_rumble);
        });

        assert_eq!(
            push_event_json(
                r#"{"type":"gamepads_snapshot","pads":[{"index":2,"name":"Pad 3","buttons":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"axes":[0,0,0,0]}]}"#
            ),
            1
        );
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(wasm_ui.ui.state.live_gamepads.len(), 1);
            assert_eq!(wasm_ui.ui.state.live_gamepads[0].index, 2);
        });
    }

    #[test]
    fn the_drawer_shuts_as_the_page_goes_to_a_mode_of_the_sessions() {
        let classic = default_init_json().replace(r#""shell": "tactile""#, r#""shell": "classic""#);
        assert!(classic.contains(r#""shell": "classic""#));
        assert_eq!(init_with_json(&classic), 1);
        for mode in [
            r#"{"type":"display_mode","mode":"fullscreen"}"#,
            r#"{"type":"gaming_mode","active":true}"#,
        ] {
            let _ = push_event_json(r#"{"type":"toggle_dashboard","keyboard":true}"#);
            assert_eq!((selkies_ui_is_open(), selkies_ui_input_captured()), (1, 1));
            assert_eq!(push_event_json(mode), 1);
            assert_eq!(
                (selkies_ui_is_open(), selkies_ui_input_captured()),
                (0, 0),
                "{mode}"
            );
        }
        // Told again of a fullscreen that lasts, it stays as the user opened it since.
        let _ = push_event_json(r#"{"type":"toggle_dashboard"}"#);
        let _ = push_event_json(r#"{"type":"display_mode","mode":"fullscreen"}"#);
        assert_eq!((selkies_ui_is_open(), selkies_ui_input_captured()), (1, 0));
    }

    #[test]
    fn resize_and_init_sanitize_zero_dimensions_and_display_mode_updates_snapshot() {
        let zero_init = r#"{
            "shell": "tactile",
            "allowed_shells": ["tactile"],
            "width": 0,
            "height": 0,
            "scale": 0.0,
            "touch": false,
            "dark": true
        }"#;
        assert_eq!(init_with_json(zero_init), 1);

        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(wasm_ui.ui.metrics.width, 1);
            assert_eq!(wasm_ui.ui.metrics.height, 1);
            assert_eq!(wasm_ui.ui.metrics.scale, 1.0);
        });

        selkies_ui_resize(0, 0, f32::NAN, 0);
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(wasm_ui.ui.metrics.width, 1);
            assert_eq!(wasm_ui.ui.metrics.height, 1);
            assert_eq!(wasm_ui.ui.metrics.scale, 1.0);
        });

        assert_eq!(selkies_ui_hit_test(f32::NAN, 10.0), 0);
        assert_eq!(selkies_ui_hit_test(10.0, f32::INFINITY), 0);

        assert_eq!(
            push_event_json(r#"{"type":"display_mode","mode":"fullscreen"}"#),
            1
        );
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(
                wasm_ui.ui.state.snapshot.display_mode,
                DisplayMode::Fullscreen
            );
        });

        // Seamless is disallowed on web capabilities and must not overwrite display_mode.
        assert_eq!(
            push_event_json(r#"{"type":"display_mode","mode":"seamless"}"#),
            1
        );
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(
                wasm_ui.ui.state.snapshot.display_mode,
                DisplayMode::Fullscreen
            );
        });

        assert_eq!(
            push_event_json(r#"{"type":"display_mode","mode":"windowed"}"#),
            1
        );
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(
                wasm_ui.ui.state.snapshot.display_mode,
                DisplayMode::Windowed
            );
        });
    }

    #[test]
    fn apps_list_jobs_error_icon_upload_relink_and_gpu_invalidation_work() {
        assert_eq!(init_with_json(default_init_json()), 1);

        let apps_ev = r#"{
            "type": "apps_list",
            "entries": [
                {
                    "name": "firefox",
                    "full_name": "Mozilla Firefox",
                    "description": "Web browser",
                    "category": "WebBrowser",
                    "icon": "firefox.png",
                    "installed": false,
                    "running_job": "7"
                }
            ],
            "jobs": [
                {
                    "id": 7,
                    "app": "firefox",
                    "op": "install",
                    "state": "running",
                    "phase": "download",
                    "progress": 0.42,
                    "code": null,
                    "lines": ["Fetching package..."],
                    "current": "42%"
                }
            ],
            "error": "transient notice",
            "command_enabled": true
        }"#;
        assert_eq!(push_event_json(apps_ev), 1);

        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            let apps = &wasm_ui.ui.state.apps;
            assert!(!apps.loading);
            assert!(apps.command_enabled);
            assert_eq!(apps.error.as_deref(), Some("transient notice"));
            assert_eq!(apps.entries.len(), 1);
            assert_eq!(apps.entries[0].icon, "firefox.png");
            assert_eq!(apps.entries[0].icon_tex_id, None);
            assert_eq!(apps.jobs.len(), 1);
            assert_eq!(apps.jobs[0].id, 7);
            assert_eq!(apps.jobs[0].progress, Some(0.42));
            assert_eq!(apps.jobs[0].lines, vec!["Fetching package...".to_owned()]);
            assert_eq!(apps.jobs[0].current, "42%");
        });

        // Invalid icon uploads return 0 without mutating state.
        let bad_pixels = [255_u8; 4];
        // SAFETY: Valid slices and explicit invalid arguments tested safely.
        unsafe {
            assert_eq!(
                selkies_ui_upload_icon(ptr::null(), 0, 2, 2, bad_pixels.as_ptr(), 16),
                0
            );
            assert_eq!(
                selkies_ui_upload_icon(b"firefox".as_ptr(), 7, 0, 2, bad_pixels.as_ptr(), 0),
                0
            );
            assert_eq!(
                selkies_ui_upload_icon(b"firefox".as_ptr(), 7, 2, 2, bad_pixels.as_ptr(), 4),
                0
            );
            assert_eq!(
                selkies_ui_upload_icon(b"firefox".as_ptr(), 7, 2, 2, ptr::null(), 16),
                0
            );
        }

        // Valid 2x2 RGBA8 upload assigns tex_id >= 100 and links the matching AppEntry.
        let rgba = [
            255_u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        // SAFETY: `b"firefox"` and `rgba` are valid contiguous byte buffers.
        let tex_id = unsafe {
            selkies_ui_upload_icon(b"firefox".as_ptr(), 7, 2, 2, rgba.as_ptr(), rgba.len())
        };
        assert!(tex_id >= 100, "expected icon tex_id >= 100, got {tex_id}");
        assert_eq!(selkies_ui_changed(), 1);

        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(wasm_ui.ui.state.apps.entries[0].icon_tex_id, Some(tex_id));
        });

        // Subsequent AppsList refresh relinks previously uploaded icon_tex_id cleanly.
        let refreshed_ev = r#"{
            "type": "apps_list",
            "entries": [
                {
                    "name": "firefox",
                    "full_name": "Mozilla Firefox",
                    "description": "Web browser",
                    "category": "WebBrowser",
                    "icon": "firefox.png",
                    "installed": true,
                    "running_job": null
                }
            ],
            "jobs": [],
            "error": null,
            "command_enabled": true
        }"#;
        assert_eq!(push_event_json(refreshed_ev), 1);
        STATE.with(|cell| {
            let guard = cell.borrow();
            let wasm_ui = guard.as_ref().expect("initialized");
            assert_eq!(wasm_ui.ui.state.apps.error, None);
            assert!(wasm_ui.ui.state.apps.entries[0].installed);
            assert_eq!(wasm_ui.ui.state.apps.entries[0].icon_tex_id, Some(tex_id));
        });

        // Draw GPU emits the RGBA8 icon upload and drains pending uploads.
        let has_icon_upload = |header_ptr: *const i32| -> bool {
            assert!(!header_ptr.is_null());
            // SAFETY: `header_ptr` points to a valid packed batch header in `STATE`.
            let header = unsafe { std::slice::from_raw_parts(header_ptr, HEADER_WORDS) };
            let call_count = header[6] as usize;
            let upload_count = header[7] as usize;
            let total_words =
                HEADER_WORDS + call_count * DRAW_CALL_WORDS + upload_count * UPLOAD_WORDS;
            // SAFETY: `header_ptr` spans at least `total_words` contiguous `i32` words.
            let words = unsafe { std::slice::from_raw_parts(header_ptr, total_words) };
            let upload_base = HEADER_WORDS + call_count * DRAW_CALL_WORDS;
            (0..upload_count).any(|idx| {
                let off = upload_base + idx * UPLOAD_WORDS;
                words[off] == tex_id as i32
                    && words[off + 1] == 1
                    && words[off + 4] == 2
                    && words[off + 5] == 2
                    && words[off + 6] == 4
                    && words[off + 7] != 0
            })
        };

        assert!(has_icon_upload(selkies_ui_draw_gpu()));

        // The picture of the track that plays is one more, and goes with a size of nothing.
        let cover = || {
            STATE.with(|cell| {
                let guard = cell.borrow();
                guard.as_ref().and_then(|wasm_ui| wasm_ui.ui.state.cover)
            })
        };
        // SAFETY: Each buffer is as long as is said.
        unsafe {
            assert_eq!(selkies_ui_set_cover(2, 2, rgba.as_ptr(), 4), 0);
            assert_eq!(selkies_ui_set_cover(2, 2, ptr::null(), 16), 0);
            assert_eq!(selkies_ui_set_cover(1 << 31, 1 << 31, ptr::null(), 0), 0);
            assert_eq!(cover(), None);
            assert_eq!(selkies_ui_set_cover(2, 2, rgba.as_ptr(), rgba.len()), 1);
            assert_eq!(cover().map(|(_, size)| size), Some([2, 2]));
            assert_eq!(selkies_ui_set_cover(0, 0, ptr::null(), 0), 1);
        }
        assert_eq!(cover(), None);

        // After WebGL context loss, selkies_ui_invalidate_gpu re-queues every cached icon.
        selkies_ui_invalidate_gpu();
        assert_eq!(selkies_ui_changed(), 1);
        assert!(has_icon_upload(selkies_ui_draw_gpu()));
    }
}
