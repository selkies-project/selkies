/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Unified pure-Rust UI state model shared across all Selkies UI shells and the Session Hub.
//!
//! [`UiState`] holds the host [`SessionSnapshot`], active shell and [`ShellPolicy`], loaded
//! [`PresetCatalog`], [`SettingsStore`], fixed-capacity 600-sample [`TelemetryHistory`], viewer
//! grant roster, recording status, OSD and touch-gamepad settings, SealSkin/direct [`HubState`],
//! modals, toasts, and active [`Locale`]. State transitions enforce deployment invariants such as
//! [`ShellPolicy`] locking and [`crate::contract::ClientCapabilities::allows_display_mode`].

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::contract::{
    ConnectionStatus, DisplayMode, InputOwnership, SessionSnapshot, ShellPolicy, TransportKind,
    UiCommand, UiShellId,
};
use crate::i18n::{Locale, Translator};
use crate::presets::PresetCatalog;
use crate::settings::SettingsStore;

/// Fixed ring-buffer sample capacity (10 minutes at 1 Hz) for [`TelemetryHistory`].
pub const TELEMETRY_HISTORY_CAPACITY: usize = 600;

/// Single timestamped telemetry sample covering transport, pipeline, and host resource metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySample {
    /// Sample timestamp in milliseconds since session start or UNIX epoch.
    pub timestamp_ms: u64,
    /// Rendered frames per second.
    pub fps: f32,
    /// Network round-trip time in milliseconds.
    pub rtt_ms: f32,
    /// Incoming video bitrate in kilobits per second.
    pub video_bitrate_kbps: u32,
    /// Incoming audio bitrate in kilobits per second.
    pub audio_bitrate_kbps: u32,
    /// Server screen capture latency in milliseconds.
    pub capture_ms: f32,
    /// Server video encode duration in milliseconds.
    pub encode_ms: f32,
    /// Network transit latency in milliseconds.
    pub wire_ms: f32,
    /// Client video decode duration in milliseconds.
    pub decode_ms: f32,
    /// Client frame-arrival-to-present latency in milliseconds.
    pub present_ms: f32,
    /// Observed packet loss percentage in `[0.0, 100.0]`.
    pub packet_loss_pct: f32,
    /// Inter-arrival network jitter in milliseconds.
    pub jitter_ms: f32,
    /// Cumulative lost frame count.
    pub lost_frames: u64,
    /// Cumulative dropped frame count.
    pub frames_dropped: u64,
    /// Cumulative playback freeze count.
    pub freezes: u64,
    /// Cumulative WebRTC NACK retransmission request count.
    pub nacks: u64,
    /// Host GPU utilization percentage (`0.0..=100.0`).
    pub gpu_pct: f32,
    /// Host CPU utilization percentage (`0.0..=100.0`).
    pub cpu_pct: f32,
    /// Host memory utilization percentage (`0.0..=100.0`).
    pub mem_pct: f32,
}

/// One formatted metric tile rendered in transport-specific telemetry grids.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TelemetryTile {
    /// Canonical metric key matching `web/selkies-web-core/lib/stream-stats-view.ts`.
    pub key: &'static str,
    /// Terse i18n lookup key for the tile's label.
    pub label_key: &'static str,
    /// Formatted numeric reading.
    pub value: String,
    /// Short display unit (`"ms"`, `"Mbps"`, `"%"`, `"MB"`, or `""`).
    pub unit: &'static str,
    /// Whether the tile currently warrants visual warning emphasis.
    pub warn: bool,
}

/// One stage of the five-step end-to-end frame latency waterfall.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PipelineStage {
    /// Stage identifier (`"capture"`, `"encode"`, `"wire"`, `"decode"`, `"present"`).
    pub key: &'static str,
    /// Short display label.
    pub label: &'static str,
    /// Stage duration in milliseconds.
    pub duration_ms: f32,
}

/// Fixed-capacity ring buffer of [`TelemetrySample`] records with `O(1)` push and view builders.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetryHistory {
    capacity: usize,
    samples: VecDeque<TelemetrySample>,
}

impl Default for TelemetryHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryHistory {
    /// Creates an empty telemetry history with the standard 600-sample capacity.
    pub fn new() -> Self {
        Self::with_capacity(TELEMETRY_HISTORY_CAPACITY)
    }

    /// Creates an empty telemetry history bounded to `capacity` samples (at least 1).
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            samples: VecDeque::with_capacity(cap),
        }
    }

    /// Appends `sample` in `O(1)` time, evicting the oldest sample when at capacity.
    pub fn push(&mut self, sample: TelemetrySample) {
        if self.samples.len() >= self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// Returns the number of stored samples.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Returns `true` when no telemetry samples have been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Returns the fixed maximum number of samples retained by this buffer.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Clears all stored samples.
    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// Returns the most recently pushed telemetry sample, if any.
    pub fn latest(&self) -> Option<&TelemetrySample> {
        self.samples.back()
    }

    /// Returns the underlying ring buffer in chronological order.
    pub fn samples(&self) -> &VecDeque<TelemetrySample> {
        &self.samples
    }

    /// Extracts the chronological FPS series for sparkline and graph rendering.
    pub fn fps_series(&self) -> Vec<f32> {
        self.samples.iter().map(|sample| sample.fps).collect()
    }

    /// Extracts the chronological RTT latency series in milliseconds.
    pub fn latency_series(&self) -> Vec<f32> {
        self.samples.iter().map(|sample| sample.rtt_ms).collect()
    }

    /// Builds the 12 WebSockets telemetry tiles matching `stream-stats-view.ts`.
    pub fn ws_tiles(&self) -> [TelemetryTile; 12] {
        let latest = self.latest().copied().unwrap_or_default();
        let has_data = !self.is_empty();
        let peak_mbps = self.peak_video_mbps();
        let received_mb = self.estimated_received_mb();
        let pipeline_ms = latest.capture_ms + latest.encode_ms;
        let send_ms = pipeline_ms + latest.wire_ms;
        let video_mbps = latest.video_bitrate_kbps as f32 / 1000.0;

        [
            tile_ms(
                "encode_ms",
                "sections.stats.tiles.encode_ms",
                latest.encode_ms,
                has_data,
                false,
            ),
            tile_ms(
                "pipeline_ms",
                "sections.stats.tiles.pipeline_ms",
                pipeline_ms,
                has_data,
                false,
            ),
            tile_ms(
                "send_ms",
                "sections.stats.tiles.send_ms",
                send_ms,
                has_data,
                false,
            ),
            tile_ms(
                "decode_ms",
                "sections.stats.tiles.decode_ms",
                latest.decode_ms,
                has_data,
                false,
            ),
            tile_ms(
                "present_ms",
                "sections.stats.tiles.present_ms",
                latest.present_ms,
                has_data,
                false,
            ),
            tile_ms(
                "audio_buffer_ms",
                "sections.stats.tiles.audio_buffer_ms",
                latest.jitter_ms,
                has_data,
                false,
            ),
            tile_f32(
                "video_mbps",
                "sections.stats.tiles.video_mbps",
                video_mbps,
                "Mbps",
                has_data,
                false,
            ),
            tile_f32(
                "peak_mbps",
                "sections.stats.tiles.peak_mbps",
                peak_mbps,
                "Mbps",
                has_data,
                false,
            ),
            tile_f32(
                "received_mb",
                "sections.stats.tiles.received_mb",
                received_mb,
                "MB",
                has_data,
                false,
            ),
            tile_u64(
                "lost_frames",
                "sections.stats.tiles.lost_frames",
                latest.lost_frames,
                has_data,
                latest.lost_frames > 0,
            ),
            tile_u64(
                "frames_not_shown",
                "sections.stats.tiles.frames_not_shown",
                latest.frames_dropped,
                has_data,
                latest.frames_dropped > 0,
            ),
            tile_u64(
                "keyframe_requests",
                "sections.stats.tiles.keyframe_requests",
                latest.nacks,
                has_data,
                false,
            ),
        ]
    }

    /// Builds the 16 WebRTC telemetry tiles matching `stream-stats-view.ts`.
    pub fn webrtc_tiles(&self) -> [TelemetryTile; 16] {
        let latest = self.latest().copied().unwrap_or_default();
        let has_data = !self.is_empty();
        let peak_mbps = self.peak_video_mbps();
        let received_mb = self.estimated_received_mb();
        let pipeline_ms = latest.capture_ms + latest.encode_ms;
        let send_ms = pipeline_ms + latest.wire_ms;
        let video_mbps = latest.video_bitrate_kbps as f32 / 1000.0;

        [
            tile_ms(
                "encode_ms",
                "sections.stats.tiles.encode_ms",
                latest.encode_ms,
                has_data,
                false,
            ),
            tile_ms(
                "pipeline_ms",
                "sections.stats.tiles.pipeline_ms",
                pipeline_ms,
                has_data,
                false,
            ),
            tile_ms(
                "send_ms",
                "sections.stats.tiles.send_ms",
                send_ms,
                has_data,
                false,
            ),
            tile_ms(
                "decode_ms",
                "sections.stats.tiles.decode_ms",
                latest.decode_ms,
                has_data,
                false,
            ),
            tile_ms(
                "jitter_buffer_ms",
                "sections.stats.tiles.jitter_buffer_ms",
                latest.jitter_ms,
                has_data,
                latest.jitter_ms > 50.0,
            ),
            tile_ms(
                "present_ms",
                "sections.stats.tiles.present_ms",
                latest.present_ms,
                has_data,
                false,
            ),
            tile_ms(
                "audio_buffer_ms",
                "sections.stats.tiles.audio_buffer_ms",
                latest.jitter_ms,
                has_data,
                false,
            ),
            tile_f32(
                "video_mbps",
                "sections.stats.tiles.video_mbps",
                video_mbps,
                "Mbps",
                has_data,
                false,
            ),
            tile_f32(
                "peak_mbps",
                "sections.stats.tiles.peak_mbps",
                peak_mbps,
                "Mbps",
                has_data,
                false,
            ),
            tile_f32(
                "received_mb",
                "sections.stats.tiles.received_mb",
                received_mb,
                "MB",
                has_data,
                false,
            ),
            tile_f32(
                "packet_loss_percent",
                "sections.stats.tiles.packet_loss_percent",
                latest.packet_loss_pct,
                "%",
                has_data,
                latest.packet_loss_pct >= 1.0,
            ),
            tile_u64(
                "frames_dropped",
                "sections.stats.tiles.frames_dropped",
                latest.frames_dropped,
                has_data,
                latest.frames_dropped > 0,
            ),
            tile_u64(
                "frames_not_shown",
                "sections.stats.tiles.frames_not_shown",
                latest.lost_frames,
                has_data,
                latest.lost_frames > 0,
            ),
            tile_u64(
                "freezes",
                "sections.stats.tiles.freezes",
                latest.freezes,
                has_data,
                latest.freezes > 0,
            ),
            tile_u64(
                "nacks",
                "sections.stats.tiles.nacks",
                latest.nacks,
                has_data,
                false,
            ),
            tile_u64(
                "keyframe_requests",
                "sections.stats.tiles.keyframe_requests",
                latest.freezes.saturating_add(latest.nacks),
                has_data,
                false,
            ),
        ]
    }

    /// Returns the transport-appropriate telemetry tiles (12 for WebSockets, 16 for WebRTC).
    pub fn tiles_for_transport(&self, transport: TransportKind) -> Vec<TelemetryTile> {
        match transport {
            TransportKind::WebSockets => self.ws_tiles().to_vec(),
            TransportKind::WebRtc => self.webrtc_tiles().to_vec(),
        }
    }

    /// Returns the five end-to-end latency waterfall stages (`capture`, `encode`, `wire`,
    /// `decode`, `present`) from the latest sample.
    pub fn pipeline_waterfall(&self) -> [PipelineStage; 5] {
        let latest = self.latest().copied().unwrap_or_default();
        [
            PipelineStage {
                key: "capture",
                label: "Capture",
                duration_ms: latest.capture_ms,
            },
            PipelineStage {
                key: "encode",
                label: "Encode",
                duration_ms: latest.encode_ms,
            },
            PipelineStage {
                key: "wire",
                label: "Wire",
                duration_ms: latest.wire_ms,
            },
            PipelineStage {
                key: "decode",
                label: "Decode",
                duration_ms: latest.decode_ms,
            },
            PipelineStage {
                key: "present",
                label: "Present",
                duration_ms: latest.present_ms,
            },
        ]
    }

    fn peak_video_mbps(&self) -> f32 {
        self.samples
            .iter()
            .map(|sample| sample.video_bitrate_kbps)
            .max()
            .unwrap_or(0) as f32
            / 1000.0
    }

    fn estimated_received_mb(&self) -> f32 {
        let total_kilobits: u64 = self
            .samples
            .iter()
            .map(|sample| {
                u64::from(sample.video_bitrate_kbps) + u64::from(sample.audio_bitrate_kbps)
            })
            .sum();
        total_kilobits as f32 / 8_000.0
    }
}

fn tile_ms(
    key: &'static str,
    label_key: &'static str,
    val: f32,
    has_data: bool,
    warn: bool,
) -> TelemetryTile {
    tile_f32(key, label_key, val, "ms", has_data, warn)
}

fn tile_f32(
    key: &'static str,
    label_key: &'static str,
    val: f32,
    unit: &'static str,
    has_data: bool,
    warn: bool,
) -> TelemetryTile {
    TelemetryTile {
        key,
        label_key,
        value: if has_data {
            format!("{val:.1}")
        } else {
            "-".to_owned()
        },
        unit,
        warn: has_data && warn,
    }
}

fn tile_u64(
    key: &'static str,
    label_key: &'static str,
    val: u64,
    has_data: bool,
    warn: bool,
) -> TelemetryTile {
    TelemetryTile {
        key,
        label_key,
        value: if has_data {
            val.to_string()
        } else {
            "-".to_owned()
        },
        unit: "",
        warn: has_data && warn,
    }
}

/// Connected viewer entry managed by the session controller's collaboration grants UI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ViewerGrantEntry {
    /// Unique server-assigned client identifier.
    pub client_id: String,
    /// Human-readable viewer label shown in the grants roster.
    pub label: String,
    /// Whether this viewer currently holds keyboard and pointer input rights.
    pub has_input: bool,
    /// Whether this viewer currently holds gamepad input rights.
    pub has_pad: bool,
    /// Assigned virtual gamepad slot (`1..=4`), when `has_pad` is `true`.
    pub pad_slot: Option<u8>,
}

/// Live stream recording status tracked across UI shells.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecordingState {
    /// Whether a recording is currently in progress.
    pub active: bool,
    /// Elapsed recording duration in whole seconds.
    pub elapsed_secs: u32,
    /// Output file name for the active or last recording, when known.
    pub file_name: Option<String>,
    /// Whether recording is permitted and supported in this session.
    pub available: bool,
}

/// Performance overlay verbosity rendered directly over the live video surface.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerfOsdLevel {
    /// No overlay drawn over the video stream.
    #[default]
    Off,
    /// Minimal FPS counter badge.
    CompactFps,
    /// Single-row telemetry bar (FPS, bitrate, RTT, pipeline latency).
    TelemetryBar,
    /// Expanded telemetry panel with real-time sparklines.
    FullGraph,
}

/// Virtual on-screen touch-gamepad layout profile.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchGamepadProfile {
    /// Touch gamepad hidden.
    #[default]
    Off,
    /// Classic 8-bit D-pad and two face buttons.
    EightBit,
    /// 16-bit D-pad, four face buttons, and shoulder triggers.
    SixteenBit,
    /// Modern dual-analog layout with triggers and bumpers.
    Modern,
}

/// Saved direct Selkies server bookmark stored by the native Session Hub.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SavedHost {
    /// Stable local bookmark identifier.
    pub id: String,
    /// User-facing host name.
    pub name: String,
    /// Target Selkies server URL.
    pub url: String,
    /// Preferred streaming transport protocol.
    pub transport: TransportKind,
    /// Optional TOFU TLS certificate fingerprint (`sha256:...`).
    pub tls_fingerprint: Option<String>,
    /// Last successful connection timestamp in epoch milliseconds.
    pub last_connected_ms: Option<u64>,
}

/// Authentication mechanism configured for a SealSkin workspace.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SealSkinAuthKind {
    /// End-user Application Key token authentication.
    #[default]
    ApplicationKey,
    /// Key-File E2EE v2 encrypted credential bundle.
    KeyFileE2eeV2,
}

/// Launchable application entry published by a SealSkin server catalog.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SealSkinAppCard {
    /// Unique SealSkin application identifier.
    pub id: String,
    /// Application display name.
    pub name: String,
    /// Catalog category name.
    pub category: String,
    /// Number of currently running instances of this application.
    pub running_count: u32,
}

/// Active SealSkin session that can be monitored or reattached from the Session Hub.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunningSessionCard {
    /// Unique SealSkin session identifier.
    pub session_id: String,
    /// Backing SealSkin application identifier.
    pub app_id: String,
    /// Display name of the running application.
    pub app_name: String,
    /// Short lifecycle status string (for example `"running"` or `"starting"`).
    pub status: String,
    /// Whether this client can attach to the running session.
    pub can_reattach: bool,
}

/// Progress state for an in-flight SealSkin application launch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LaunchProgress {
    /// Identifier of the active launch operation.
    pub launch_id: String,
    /// Display name of the application being launched.
    pub app_name: String,
    /// Current human-readable launch stage.
    pub stage: String,
    /// Completion percentage (`0..=100`).
    pub pct: u8,
    /// Error message if the launch failed.
    pub error: Option<String>,
}

/// Connected SealSkin workspace state rendered in the native Session Hub.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SealSkinWorkspace {
    /// Base URL of the SealSkin server.
    pub server_url: String,
    /// Active authentication method.
    pub auth_kind: SealSkinAuthKind,
    /// Whether the workspace API client is authenticated and reachable.
    pub connected: bool,
    /// Available applications in the user's catalog.
    pub apps: Vec<SealSkinAppCard>,
    /// Currently running sessions visible to the user.
    pub running: Vec<RunningSessionCard>,
    /// Active application launch progress, if any.
    pub active_launch: Option<LaunchProgress>,
}

/// Active section tab inside the native Session Hub.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubTab {
    /// Direct Selkies host bookmarks.
    #[default]
    DirectHosts,
    /// SealSkin application catalog.
    SealSkinApps,
    /// Active SealSkin sessions available to reattach.
    RunningSessions,
    /// Pairing code, QR scanner, or manual URL connection view.
    PairConnect,
}

/// Complete state of the native Session Hub launcher.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HubState {
    /// Saved direct Selkies host entries.
    pub saved_hosts: Vec<SavedHost>,
    /// Configured SealSkin workspace, when linked.
    pub sealskin: Option<SealSkinWorkspace>,
    /// Currently highlighted list or card index for keyboard/gamepad navigation.
    pub selected_index: usize,
    /// Active hub navigation tab.
    pub active_tab: HubTab,
}

/// Severity level for transient UI toast notifications.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToastLevel {
    /// Neutral informational notice.
    #[default]
    Info,
    /// Positive confirmation message.
    Success,
    /// Recoverable warning notice.
    Warn,
    /// Error requiring user attention.
    Error,
}

/// Transient toast notification queued for display by the active UI shell.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Toast {
    /// Monotonic toast identifier.
    pub id: u64,
    /// Visual severity level.
    pub level: ToastLevel,
    /// Concise notification text.
    pub message: String,
    /// Remaining display lifetime in milliseconds.
    pub ttl_ms: u32,
}

/// Active modal dialog overlay presented above the current UI shell.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModalKind {
    /// No modal overlay is open.
    #[default]
    None,
    /// Remote file browser and transfer manager.
    Files,
    /// Native or portal file selection dialog.
    FileDialog,
    /// Printed document queue and print dialog.
    Print,
    /// Remote desktop application launcher.
    Apps,
    /// Pelorus desktop agent dialog.
    Pelorus,
    /// Keyboard-driven Command Palette control search.
    CommandPalette,
    /// Session diagnostics viewer and JSON exporter.
    Diagnostics,
    /// Pairing QR code display or camera scan modal.
    PairQr,
    /// Quality preset picker modal.
    Presets,
}

/// Root unified UI state shared by TACTILE, AURA, VECTOR-01, PULSE, and the Session Hub.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiState {
    /// Latest host-published streaming session snapshot.
    pub snapshot: SessionSnapshot,
    /// Active shell allow-list and fallback policy.
    pub shell_policy: ShellPolicy,
    /// Currently active pure-Rust UI shell.
    pub active_shell: UiShellId,
    /// Loaded quality preset catalog (placeholders until overridden by a catalog file).
    pub presets: PresetCatalog,
    /// Identifier of the currently applied quality preset, if any.
    pub active_preset_id: Option<String>,
    /// Server policy flags, client overrides, and debounced setting queue.
    pub settings: SettingsStore,
    /// 600-sample ring buffer of live stream telemetry.
    pub telemetry: TelemetryHistory,
    /// Connected viewer grant entries managed by the session controller.
    pub viewer_grants: Vec<ViewerGrantEntry>,
    /// Live session recording status.
    pub recording: RecordingState,
    /// Active performance overlay verbosity level.
    pub perf_osd: PerfOsdLevel,
    /// Active virtual touch-gamepad layout profile.
    pub touch_gamepad: TouchGamepadProfile,
    /// Whether dark theme styling is enabled.
    pub theme_dark: bool,
    /// Surface translucency percentage (`0..=100`).
    pub translucency: u8,
    /// Whether the main dashboard or command deck overlay is open.
    pub dashboard_open: bool,
    /// Whether a compact side or bottom drawer is expanded.
    pub drawer_open: bool,
    /// Currently selected category tab index.
    pub active_tab: usize,
    /// Current search filter text in the Command Palette or Knob Matrix.
    pub palette_query: String,
    /// Native Session Hub state.
    pub hub: HubState,
    /// Currently open modal dialog, if any.
    pub modal: ModalKind,
    /// Active toast notification stack.
    pub toasts: Vec<Toast>,
    /// Active display language.
    pub locale: Locale,
}

impl Default for UiState {
    fn default() -> Self {
        Self::new()
    }
}

impl UiState {
    /// Creates a new [`UiState`] seeded with placeholder presets, dark theme, and English locale.
    pub fn new() -> Self {
        let snapshot = SessionSnapshot::default();
        let shell_policy = snapshot.shell_policy.normalized();
        let active_shell = shell_policy.admit(snapshot.active_shell);
        let recording_available = snapshot.capabilities.supports_recording;
        Self {
            snapshot,
            shell_policy,
            active_shell,
            presets: PresetCatalog::placeholders(),
            active_preset_id: None,
            settings: SettingsStore::new(),
            telemetry: TelemetryHistory::new(),
            viewer_grants: Vec::new(),
            recording: RecordingState {
                active: false,
                elapsed_secs: 0,
                file_name: None,
                available: recording_available,
            },
            perf_osd: PerfOsdLevel::Off,
            touch_gamepad: TouchGamepadProfile::Off,
            theme_dark: true,
            translucency: 85,
            dashboard_open: false,
            drawer_open: false,
            active_tab: 0,
            palette_query: String::new(),
            hub: HubState::default(),
            modal: ModalKind::None,
            toasts: Vec::new(),
            locale: Locale::En,
        }
    }

    /// Synchronizes this UI state with a fresh host [`SessionSnapshot`].
    ///
    /// Enforces [`ShellPolicy`] admission on the active shell and keeps recording availability and
    /// active preset state aligned with the snapshot.
    pub fn apply_snapshot(&mut self, snapshot: SessionSnapshot) {
        self.shell_policy = snapshot.shell_policy.normalized();
        self.active_shell = self.shell_policy.admit(snapshot.active_shell);
        self.recording.active = snapshot.recording_active;
        self.recording.available = snapshot.capabilities.supports_recording;
        self.active_preset_id.clone_from(&snapshot.active_preset);
        self.snapshot = snapshot;
        self.snapshot.active_shell = self.active_shell;
    }

    /// Switches the active UI shell to `id` when permitted by [`ShellPolicy`].
    ///
    /// Returns `false` without mutating `active_shell` when switching is disabled by a
    /// single-shell policy (`!shell_policy.can_switch()`) or when `id` is not admitted by
    /// `shell_policy.admit(id)`.
    pub fn switch_shell(&mut self, id: UiShellId) -> bool {
        if !self.shell_policy.can_switch() {
            return false;
        }
        let admitted = self.shell_policy.admit(id);
        if admitted != id {
            return false;
        }
        self.active_shell = admitted;
        self.snapshot.active_shell = admitted;
        true
    }

    /// Applies a quality preset from [`UiState::presets`] and returns the [`UiCommand`]s to send.
    ///
    /// Emits [`UiCommand::ApplyPreset`] followed by [`UiCommand::SetSetting`] entries for each
    /// non-locked setting carried by the preset. Returns an empty vector when `preset_id` does not
    /// exist in the loaded catalog.
    pub fn apply_preset(&mut self, preset_id: &str) -> Vec<UiCommand> {
        let Some(preset) = self.presets.find(preset_id).cloned() else {
            return Vec::new();
        };

        self.active_preset_id = Some(preset.id.clone());
        self.snapshot.active_preset = Some(preset.id.clone());

        let mut commands = Vec::new();
        commands.push(UiCommand::ApplyPreset(preset.id.clone()));

        let mut push_setting = |key: &str, value: serde_json::Value| {
            let locked = self
                .settings
                .server_setting(key)
                .is_some_and(|state| state.locked);
            if !locked {
                self.settings.set_client_override(key, value.clone(), true);
                commands.push(UiCommand::SetSetting {
                    key: key.to_owned(),
                    value,
                });
            }
        };

        if let Some(bitrate) = preset.video_bitrate_kbps {
            push_setting("video_bitrate", json!(bitrate));
        }
        if let Some(fps) = preset.framerate {
            push_setting("framerate", json!(fps));
        }
        if let Some(crf) = preset.crf {
            push_setting("video_crf", json!(crf));
        }
        if let Some(encoder) = preset.encoder {
            push_setting("encoder", json!(encoder));
        }
        if let Some(paint_over) = preset.use_paint_over_quality {
            push_setting("use_paint_over_quality", json!(paint_over));
        }
        if let Some(ten_bit) = preset.ten_bit {
            push_setting("video_10bit", json!(ten_bit));
        }
        if let Some(chroma_444) = preset.chroma_444 {
            push_setting("video_fullcolor", json!(chroma_444));
        }

        commands
    }

    /// Updates the display presentation mode when supported by host capabilities.
    ///
    /// Enforces [`crate::contract::ClientCapabilities::allows_display_mode`], returning `None`
    /// without mutating state when a host (such as web or mobile) disallows `mode`.
    pub fn set_display_mode(&mut self, mode: DisplayMode) -> Option<UiCommand> {
        if !self.snapshot.capabilities.allows_display_mode(mode) {
            return None;
        }
        self.snapshot.display_mode = mode;
        Some(UiCommand::SetDisplayMode(mode))
    }

    /// Returns `true` when the Session Hub should be shown instead of the active stream shell.
    ///
    /// Always `false` on hosts without hub support (such as browser WebAssembly builds). On native
    /// hosts, returns `true` when input ownership is [`InputOwnership::Hub`] or while disconnected,
    /// connecting, or failed.
    pub fn is_in_hub(&self) -> bool {
        self.snapshot.capabilities.supports_sealskin_hub
            && (self.snapshot.input_ownership == InputOwnership::Hub
                || !matches!(
                    self.snapshot.status,
                    ConnectionStatus::Connected | ConnectionStatus::Reconnecting
                ))
    }

    /// Returns a [`Translator`] configured for the active [`UiState::locale`].
    pub const fn translator(&self) -> Translator {
        Translator::new(self.locale)
    }

    /// Appends a transient toast notification and returns its assigned identifier.
    pub fn push_toast(
        &mut self,
        level: ToastLevel,
        message: impl Into<String>,
        ttl_ms: u32,
    ) -> u64 {
        let next_id = self
            .toasts
            .iter()
            .map(|toast| toast.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.toasts.push(Toast {
            id: next_id,
            level,
            message: message.into(),
            ttl_ms,
        });
        next_id
    }

    /// Advances toast lifetimes by `delta_ms` and removes expired entries.
    pub fn tick_toasts(&mut self, delta_ms: u32) {
        self.toasts.retain_mut(|toast| {
            toast.ttl_ms = toast.ttl_ms.saturating_sub(delta_ms);
            toast.ttl_ms > 0
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::ClientCapabilities;
    use crate::settings::ServerSettingState;

    #[test]
    fn telemetry_history_ring_buffer_caps_at_600_and_builds_transport_tiles() {
        let mut history = TelemetryHistory::new();
        assert_eq!(history.capacity(), TELEMETRY_HISTORY_CAPACITY);
        assert!(history.is_empty());

        for idx in 0..650_u64 {
            history.push(TelemetrySample {
                timestamp_ms: idx * 1000,
                fps: 60.0,
                rtt_ms: 14.5,
                video_bitrate_kbps: 8000,
                audio_bitrate_kbps: 128,
                capture_ms: 1.5,
                encode_ms: 3.2,
                wire_ms: 7.0,
                decode_ms: 2.1,
                present_ms: 1.8,
                packet_loss_pct: 0.2,
                jitter_ms: 1.4,
                lost_frames: 1,
                frames_dropped: 2,
                freezes: 0,
                nacks: 3,
                gpu_pct: 32.0,
                cpu_pct: 18.0,
                mem_pct: 45.0,
            });
        }

        assert_eq!(history.len(), 600);
        assert_eq!(
            history.samples().front().expect("front").timestamp_ms,
            50_000
        );
        assert_eq!(history.latest().expect("latest").timestamp_ms, 649_000);
        assert_eq!(history.fps_series().len(), 600);
        assert_eq!(history.latency_series().len(), 600);

        let ws = history.ws_tiles();
        assert_eq!(ws.len(), 12);
        assert_eq!(ws[0].key, "encode_ms");

        let rtc = history.webrtc_tiles();
        assert_eq!(rtc.len(), 16);
        assert_eq!(rtc[4].key, "jitter_buffer_ms");
        assert_eq!(rtc[10].key, "packet_loss_percent");

        let waterfall = history.pipeline_waterfall();
        assert_eq!(waterfall.len(), 5);
        assert_eq!(waterfall[0].key, "capture");
        assert_eq!(waterfall[4].key, "present");
        assert!((waterfall[1].duration_ms - 3.2).abs() < f32::EPSILON);
    }

    #[test]
    fn ui_state_enforces_shell_policy_and_display_mode_capabilities() {
        let mut state = UiState::new();
        state.shell_policy = ShellPolicy::locked(UiShellId::Aura);
        state.active_shell = UiShellId::Aura;
        assert!(!state.switch_shell(UiShellId::Pulse));
        assert_eq!(state.active_shell, UiShellId::Aura);

        state.shell_policy = ShellPolicy {
            default_shell: UiShellId::Tactile,
            allowed: vec![UiShellId::Tactile, UiShellId::Vector01],
        };
        assert!(state.switch_shell(UiShellId::Vector01));
        assert_eq!(state.active_shell, UiShellId::Vector01);
        assert!(!state.switch_shell(UiShellId::Pulse));
        assert_eq!(state.active_shell, UiShellId::Vector01);

        // Web and mobile disallow Seamless; desktop native permits it.
        state.snapshot.capabilities = ClientCapabilities::web();
        assert!(state.set_display_mode(DisplayMode::Seamless).is_none());
        assert_eq!(state.snapshot.display_mode, DisplayMode::Windowed);

        state.snapshot.capabilities = ClientCapabilities::mobile_native();
        assert!(state.set_display_mode(DisplayMode::Seamless).is_none());

        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        assert_eq!(
            state.set_display_mode(DisplayMode::Seamless),
            Some(UiCommand::SetDisplayMode(DisplayMode::Seamless))
        );
        assert_eq!(state.snapshot.display_mode, DisplayMode::Seamless);
    }

    #[test]
    fn apply_preset_emits_commands_skipping_locked_settings() {
        let mut state = UiState::new();
        state.settings.set_server_setting(
            "video_bitrate",
            ServerSettingState {
                value: json!(5000),
                locked: true,
                ..Default::default()
            },
        );

        let commands = state.apply_preset("placeholder_crisp");
        assert_eq!(state.active_preset_id.as_deref(), Some("placeholder_crisp"));
        assert!(commands.contains(&UiCommand::ApplyPreset("placeholder_crisp".to_owned())));
        assert!(!commands.iter().any(|cmd| matches!(
            cmd,
            UiCommand::SetSetting { key, .. } if key == "video_bitrate"
        )));
        assert!(commands.iter().any(|cmd| matches!(
            cmd,
            UiCommand::SetSetting { key, value } if key == "framerate" && value == &json!(60)
        )));

        assert!(state.apply_preset("nonexistent_preset").is_empty());
    }

    #[test]
    fn is_in_hub_and_toast_lifecycle_work_across_platforms() {
        let mut state = UiState::new();
        state.snapshot.capabilities = ClientCapabilities::web();
        state.snapshot.status = ConnectionStatus::Disconnected;
        assert!(!state.is_in_hub());

        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.status = ConnectionStatus::Disconnected;
        assert!(state.is_in_hub());

        state.snapshot.status = ConnectionStatus::Connected;
        state.snapshot.input_ownership = InputOwnership::Streaming;
        assert!(!state.is_in_hub());

        state.snapshot.input_ownership = InputOwnership::Hub;
        assert!(state.is_in_hub());

        let id = state.push_toast(ToastLevel::Success, "Connected", 3000);
        assert_eq!(id, 1);
        state.tick_toasts(1000);
        assert_eq!(state.toasts.len(), 1);
        state.tick_toasts(2000);
        assert!(state.toasts.is_empty());
    }
}
