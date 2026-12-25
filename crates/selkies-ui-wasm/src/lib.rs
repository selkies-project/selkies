/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! WebAssembly C-ABI bridge exposing the pure-Rust `selkies-ui` engine to browser hosts.
//!
//! This crate exports a compact, zero-`wasm-bindgen` C-ABI surface over linear memory so
//! `web/selkies-web-core` can mount any allowed pure-Rust UI shell (`tactile`, `aura`,
//! `vector01`, or `pulse`) above a WebGL 2 or 2D software canvas. Control-plane updates from
//! `selkies-web-core` cross into Rust as JSON [`CoreEvent`] payloads, normalized input arrives as
//! [`selkies_ui::input::UiInput`] JSON, outbound [`UiCommand`]s are drained as a JSON array via
//! [`selkies_ui_take_commands`], and GPU display lists are exposed directly as a flat `i32`
//! buffer by [`packer::PackedBatch`].

pub mod packer;

use std::alloc::{Layout, alloc, dealloc};
use std::cell::RefCell;
use std::ptr;

use selkies_ui::agent::{AgentReply, dispatch_line, format_reply_line};
use selkies_ui::contract::{
    ClientCapabilities, ConnectionStatus, DisplayMode, InputOwnership, SessionRole,
    SessionSnapshot, ShellPolicy, TelemetrySnapshot, TransportKind, UI_ABI_VERSION, UiCommand,
    UiShellId, ViewerGrants,
};
use selkies_ui::i18n::Locale;
use selkies_ui::input::{DisplayMetrics, KeyCode, Modifiers, MouseButton, PadButton, UiInput};
use selkies_ui::presets::PresetCatalog;
use selkies_ui::runtime::SelkiesUi;
use selkies_ui::settings::ServerSettingState;
use selkies_ui::state::{ModalKind, TelemetrySample, ToastLevel, UiState, ViewerGrantEntry};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::packer::PackedBatch;

/// The current C-ABI version exported by the `selkies-ui-wasm` module.
pub const ABI_VERSION: u32 = UI_ABI_VERSION;

/// Default display lifetime in milliseconds for host-pushed toast notifications.
const DEFAULT_TOAST_TTL_MS: u32 = 3500;

/// Configuration payload parsed by [`selkies_ui_init`] when mounting the WebAssembly UI engine.
#[derive(Clone, Debug, Deserialize)]
pub struct InitConfig {
    /// Requested default shell identifier (`"tactile"`, `"aura"`, `"vector01"`, or `"pulse"`).
    pub shell: String,
    /// Ordered allow-list of shell identifiers permitted for live switching in this session.
    #[serde(default)]
    pub allowed_shells: Vec<String>,
    /// Optional BCP-47 or underscore language tag (defaults to English).
    #[serde(default)]
    pub locale: Option<String>,
    /// Logical viewport width in pixels.
    pub width: u32,
    /// Logical viewport height in pixels.
    pub height: u32,
    /// Backing device pixel ratio (`>= 1.0`).
    pub scale: f32,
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
    /// Toggles the main dashboard overlay open or closed.
    ToggleDashboard,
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
}

/// JSON input DTO matching `web/selkies-dashboard/src/rust-ui/wasm-bridge.ts::WasmUiInput`.
///
/// Uses struct variants for `text_input` and `pad_press` so serde's internally tagged enum
/// representation deserializes cleanly without primitive-newtype limitations.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WasmInput {
    PointerMove { x: f32, y: f32 },
    PointerDown { x: f32, y: f32, button: MouseButton },
    PointerUp { x: f32, y: f32, button: MouseButton },
    Scroll { x: f32, y: f32, dx: f32, dy: f32 },
    KeyPress { key: KeyCode, mods: Modifiers },
    TextInput { text: String },
    TouchTap { x: f32, y: f32 },
    TouchSwipe { from: (f32, f32), to: (f32, f32) },
    PadPress { button: PadButton },
    Resize { metrics: DisplayMetrics },
}

impl From<WasmInput> for UiInput {
    fn from(value: WasmInput) -> Self {
        match value {
            WasmInput::PointerMove { x, y } => Self::PointerMove { x, y },
            WasmInput::PointerDown { x, y, button } => Self::PointerDown { x, y, button },
            WasmInput::PointerUp { x, y, button } => Self::PointerUp { x, y, button },
            WasmInput::Scroll { x, y, dx, dy } => Self::Scroll { x, y, dx, dy },
            WasmInput::KeyPress { key, mods } => Self::KeyPress { key, mods },
            WasmInput::TextInput { text } => Self::TextInput(text),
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
        state.recording.available = state.snapshot.capabilities.supports_recording;

        let metrics = DisplayMetrics {
            width: config.width,
            height: config.height,
            scale: sanitize_scale(config.scale),
            insets: [0.0; 4],
            touch: config.touch,
            dark_mode: config.dark,
        };

        let ui = SelkiesUi::new(state, metrics);
        Self {
            ui,
            batch: PackedBatch::new(),
            cpu_buf: Vec::new(),
            out_buf: Vec::new(),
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
                        && self.ui.state.settings.policy_flag("enable_recording", true);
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
            CoreEvent::ToggleDashboard => {
                self.ui.state.dashboard_open = !self.ui.state.dashboard_open;
                if !self.ui.state.dashboard_open {
                    self.ui.state.drawer_open = false;
                    self.ui.state.modal = ModalKind::None;
                }
                self.ui.state.snapshot.input_ownership = if self.ui.state.dashboard_open {
                    InputOwnership::OsdCaptured
                } else {
                    InputOwnership::Streaming
                };
                self.ui.mark_dirty();
                let _ = self.ui.inspect();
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
    let instance = WasmUi::from_config(config);
    STATE.with(|cell| {
        *cell.borrow_mut() = Some(instance);
    });
    1
}

/// Updates logical viewport dimensions, pixel scale, touch flag, and dark-mode polarity.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_resize(w: u32, h: u32, scale: f32, touch: u32, dark: u32) {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(wasm_ui) = guard.as_mut() else {
            return;
        };
        let is_dark = dark != 0;
        let metrics = DisplayMetrics {
            width: w,
            height: h,
            scale: sanitize_scale(scale),
            insets: wasm_ui.ui.metrics.insets,
            touch: touch != 0,
            dark_mode: is_dark,
        };
        wasm_ui.ui.state.theme_dark = is_dark;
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
        let mut guard = cell.borrow_mut();
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        u32::from(wasm_ui.apply_event(event))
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
        let mut guard = cell.borrow_mut();
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        let commands = wasm_ui.ui.handle_input(&input);
        wasm_ui.pending_commands.extend(commands);
        1
    })
}

/// Advances UI animations and toast timers by `dt_ms` and returns the next wake delay in
/// milliseconds, or `-1` when completely idle (zero-poll invariant).
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_tick(dt_ms: u32, is_gpu: u32) -> i32 {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(wasm_ui) = guard.as_mut() else {
            return -1;
        };
        wasm_ui.elapsed_ms = wasm_ui.elapsed_ms.saturating_add(u64::from(dt_ms));
        let _ = wasm_ui.ui.tick(dt_ms, is_gpu != 0);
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
        let guard = cell.borrow();
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        u32::from(wasm_ui.ui.changed())
    })
}

/// Returns `1` if logical coordinate `(x, y)` hits any rendered UI region or element in the latest
/// inspection tree, else `0`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_hit_test(x: f32, y: f32) -> u32 {
    STATE.with(|cell| {
        let guard = cell.borrow();
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        let tree = wasm_ui.ui.last_tree();
        let hits_element = tree.hit_test_any(x, y).is_some();
        let hits_region = tree
            .regions
            .iter()
            .any(|region| rect_contains(region.rect, x, y));
        u32::from(hits_element || hits_region)
    })
}

/// Returns `1` when the UI overlay or a modal dialog captures keyboard/gamepad input, else `0`.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_input_captured() -> u32 {
    STATE.with(|cell| {
        let guard = cell.borrow();
        let Some(wasm_ui) = guard.as_ref() else {
            return 0;
        };
        u32::from(wasm_ui.ui.state.dashboard_open || wasm_ui.ui.state.modal != ModalKind::None)
    })
}

/// Serializes and drains queued [`UiCommand`]s into the internal output buffer as a JSON array,
/// returning the written byte length (readable from [`selkies_ui_out_ptr`]).
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_take_commands() -> usize {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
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
        let mut guard = cell.borrow_mut();
        let Some(wasm_ui) = guard.as_mut() else {
            return ptr::null();
        };
        let frame = wasm_ui.ui.draw_gpu();
        wasm_ui.batch.pack(&frame);
        wasm_ui.batch.words_ptr()
    })
}

/// Invalidates GPU-resident texture uploads (such as the dynamic `Alpha8` glyph atlas) after a
/// WebGL context loss and marks the UI dirty so the next [`selkies_ui_draw_gpu`] re-uploads all
/// required textures.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_invalidate_gpu() {
    selkies_ui::font::invalidate_gpu_atlas();
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some(wasm_ui) = guard.as_mut() {
            wasm_ui.ui.mark_dirty();
        }
    });
}

/// Renders the current frame to an RGBA8 software framebuffer and returns its byte length
/// (readable from [`selkies_ui_cpu_ptr`]).
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_draw_cpu() -> usize {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(wasm_ui) = guard.as_mut() else {
            return 0;
        };
        let surface = wasm_ui.ui.draw_cpu();
        wasm_ui.cpu_buf = surface.pixels;
        wasm_ui.cpu_buf.len()
    })
}

/// Returns a pointer to the latest RGBA8 CPU framebuffer produced by [`selkies_ui_draw_cpu`], or
/// null when empty or uninitialized.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_cpu_ptr() -> *const u8 {
    STATE.with(|cell| {
        let guard = cell.borrow();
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
        let guard = cell.borrow();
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
        let mut guard = cell.borrow_mut();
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

/// Clamps non-finite or non-positive scale factors to `1.0`.
fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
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

/// Returns `true` when `(x, y)` lies inside rectangle `[rx, ry, rw, rh]`.
fn rect_contains(rect: [f32; 4], x: f32, y: f32) -> bool {
    rect[2] > 0.0
        && rect[3] > 0.0
        && x >= rect[0]
        && y >= rect[1]
        && x <= rect[0] + rect[2]
        && y <= rect[1] + rect[3]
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

        // Top-left corner hits unobstructed stream; bottom-center gesture pill hits UI.
        assert_eq!(selkies_ui_hit_test(10.0, 10.0), 0);
        assert_eq!(selkies_ui_hit_test(640.0, 694.0), 1);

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
        selkies_ui_resize(640, 360, 1.0, 0, 1);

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

        // CPU render produces a tightly packed RGBA8 framebuffer of 640 * 360 * 4 bytes.
        let cpu_len = selkies_ui_draw_cpu();
        assert_eq!(cpu_len, 640 * 360 * 4);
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
}
