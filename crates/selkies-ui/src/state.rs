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

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::anim::Spring;
use crate::batch::{UiTextureFormat, UiTextureUpload};
use crate::contract::{
    ConnectionStatus, DisplayMode, InputOwnership, Rect, SessionSnapshot, ShellPolicy,
    TransportKind, UiCommand, UiShellId,
};
use crate::field::CLIPBOARD_BOX;
use crate::i18n::{Locale, Translator};
use crate::playable::Playable;
use crate::presets::PresetCatalog;
use crate::room::{Room, RoomPerson};
use crate::settings::{ServerSettingState, SettingsStore};

/// Fixed ring-buffer sample capacity (10 minutes at 1 Hz) for [`TelemetryHistory`].
pub const TELEMETRY_HISTORY_CAPACITY: usize = 600;

/// Default keyboard chord for toggling native desktop input grab and releasing fullscreen.
pub const DEFAULT_GRAB_SHORTCUT: &str = "Ctrl+Alt+G";

/// Built-in preset keyboard chords offered by the native desktop grab/release hotkey selector.
pub const GRAB_SHORTCUT_PRESETS: [&str; 4] = [
    DEFAULT_GRAB_SHORTCUT,
    "Right Ctrl",
    "Ctrl+Shift+Alt",
    "Scroll Lock",
];

/// Clamps `val` to `[min, max]`, guarding against inverted bounds (`min > max`) and non-finite
/// floating-point values so layout and input math can never panic.
pub(crate) fn clamp_f32(val: f32, min: f32, max: f32) -> f32 {
    let lo = if min.is_finite() { min } else { 0.0 };
    let hi = if max.is_finite() { max.max(lo) } else { lo };
    if val.is_finite() {
        val.clamp(lo, hi)
    } else if val.is_infinite() && val.is_sign_positive() {
        hi
    } else {
        lo
    }
}

/// Single timestamped telemetry sample covering transport, pipeline, and host resource metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySample {
    /// Sample timestamp in milliseconds since session start or UNIX epoch.
    pub timestamp_ms: u64,
    /// Rendered frames per second.
    pub fps: f32,
    /// Frames per second the server encoded, where it says so.
    #[serde(default)]
    pub encoded_fps: Option<f32>,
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

    /// The server's frames per second over time, or nothing where it never said them.
    pub fn encoded_series(&self) -> Vec<f32> {
        let said = self.samples.iter().any(|one| one.encoded_fps.is_some());
        let of = |one: &TelemetrySample| one.encoded_fps.unwrap_or(0.0);
        let all = self.samples.iter().map(of);
        all.filter(|_| said).collect()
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
                duration_ms: latest.capture_ms,
            },
            PipelineStage {
                key: "encode",
                duration_ms: latest.encode_ms,
            },
            PipelineStage {
                key: "wire",
                duration_ms: latest.wire_ms,
            },
            PipelineStage {
                key: "decode",
                duration_ms: latest.decode_ms,
            },
            PipelineStage {
                key: "present",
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
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SealSkinAppCard {
    /// Unique SealSkin application identifier.
    pub id: String,
    /// Application display name.
    pub name: String,
    /// Catalog category name.
    pub category: String,
    /// Number of currently running instances of this application.
    pub running_count: u32,
    /// Optional SealSkin logo asset path or URI advertised by the catalog.
    #[serde(default)]
    pub logo_path: Option<String>,
    /// Whether the application supports NVIDIA GPU acceleration.
    #[serde(default)]
    pub nvidia_support: bool,
    /// Whether the application accepts direct URL launch handoffs.
    #[serde(default)]
    pub url_support: bool,
    /// Whether the application supports DRI3 hardware rendering.
    #[serde(default)]
    pub dri3_support: bool,
    /// Whether a session of it can keep its files in a home folder.
    #[serde(default)]
    pub keeps_home: bool,
    /// The endings of the files it opens.
    #[serde(default)]
    pub extensions: Vec<String>,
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
    /// The account's home folders, or `None` where it keeps none.
    #[serde(default)]
    pub homes: Option<Homes>,
    /// What the user has in hand to open, until a session or an application is picked for it.
    #[serde(default)]
    pub opening: Option<Opening>,
    /// Whether the next application opens in a collaboration room.
    #[serde(default)]
    pub in_room: bool,
}

/// A link or a file to open in a workspace.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Opening {
    /// The link, or the name of the file.
    pub name: String,
    /// Whether it is a link, which not every application opens.
    pub is_link: bool,
}

/// The folders in which a workspace keeps what its applications write.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Homes {
    /// Those the user named.
    pub names: Vec<String>,
    /// The one the next launch takes: `auto` for the application's own, `cleanroom` for one that goes
    /// with the session, or a name.
    pub picked: String,
}

/// A question about a home folder. The host takes it out again with the answer, the setting
/// `home_ask`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum HomeAsk {
    /// A launch would share it with a session that runs: `open` that, `launch` all the same, or
    /// `cancel`.
    InUse {
        /// The folder.
        home: String,
        /// The application that has it.
        app: String,
    },
    /// Whether to `delete` it and all it holds, or `cancel`.
    Delete {
        /// The folder.
        home: String,
    },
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

impl HubTab {
    /// Returns the zero-based tab index (`0..=3`) for animated sliding indicators.
    pub const fn index(self) -> usize {
        match self {
            HubTab::DirectHosts => 0,
            HubTab::SealSkinApps => 1,
            HubTab::RunningSessions => 2,
            HubTab::PairConnect => 3,
        }
    }
}

/// Direction of an animated GPU zoom transition between the Session Hub and a live stream.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubTransitionKind {
    /// No zoom transition is currently running.
    #[default]
    Idle,
    /// Expanding from a Hub card or preview tile into the fullscreen live stream surface.
    ZoomIn,
    /// Contracting from the fullscreen live stream surface back to its originating Hub card.
    ZoomOut,
}

/// Default duration (ms) for a GPU-accelerated Hub <-> Session zoom transition.
const HUB_ZOOM_DURATION_MS: f32 = 320.0;

/// GPU-animated zoom transition tracking seamless expansion from a clicked Hub card into a live
/// session and contraction back into the Hub on [`UiCommand::ReturnToHub`].
#[derive(Clone, Debug, PartialEq)]
pub struct HubTransition {
    /// Active transition direction (`Idle`, `ZoomIn`, or `ZoomOut`).
    pub kind: HubTransitionKind,
    /// Originating Hub card rectangle in logical viewport coordinates.
    pub origin_rect: Rect,
    /// Session identifier or application identifier targeted by this transition.
    pub session_id_or_app_id: String,
    /// Normalized linear progress in `[0.0, 1.0]`.
    pub progress: f32,
}

impl Default for HubTransition {
    fn default() -> Self {
        Self {
            kind: HubTransitionKind::Idle,
            origin_rect: Rect::default(),
            session_id_or_app_id: String::new(),
            progress: 1.0,
        }
    }
}

impl HubTransition {
    /// Starts a zoom-in transition expanding out of `origin_rect` for `session_id_or_app_id`.
    pub fn start_zoom_in(&mut self, origin_rect: Rect, session_id_or_app_id: impl Into<String>) {
        self.kind = HubTransitionKind::ZoomIn;
        self.origin_rect = origin_rect;
        self.session_id_or_app_id = session_id_or_app_id.into();
        self.progress = 0.0;
    }

    /// Starts a zoom-out transition contracting back into `origin_rect` for `session_id_or_app_id`.
    pub fn start_zoom_out(&mut self, origin_rect: Rect, session_id_or_app_id: impl Into<String>) {
        self.kind = HubTransitionKind::ZoomOut;
        if !origin_rect.is_empty() {
            self.origin_rect = origin_rect;
        }
        let target = session_id_or_app_id.into();
        if !target.is_empty() {
            self.session_id_or_app_id = target;
        }
        self.progress = 0.0;
    }

    /// Returns `true` while a zoom-in or zoom-out transition is actively animating.
    pub fn is_active(&self) -> bool {
        self.kind != HubTransitionKind::Idle && self.progress < 1.0
    }

    /// Returns smooth cubic-out eased progress in `[0.0, 1.0]`.
    pub fn eased_progress(&self) -> f32 {
        let t = clamp_f32(self.progress, 0.0, 1.0);
        let inv = 1.0 - t;
        1.0 - inv * inv * inv
    }

    /// Advances the transition by `dt_ms` milliseconds on GPU, or snaps immediately to idle on CPU
    /// software renderers to preserve the zero-poll idle invariant.
    ///
    /// Returns `true` while the transition is still actively animating on GPU.
    pub fn tick(&mut self, dt_ms: u32, is_gpu: bool) -> bool {
        if self.kind == HubTransitionKind::Idle {
            return false;
        }
        if !is_gpu {
            self.progress = 1.0;
            self.kind = HubTransitionKind::Idle;
            return false;
        }
        let step = (dt_ms as f32) / HUB_ZOOM_DURATION_MS;
        self.progress = (self.progress + step).min(1.0);
        if self.progress >= 1.0 {
            self.kind = HubTransitionKind::Idle;
            false
        } else {
            true
        }
    }

    /// Computes the interpolated live video surface rectangle inside `viewport` during an active
    /// zoom transition, or `None` when no transition is active.
    pub fn active_video_rect(&self, viewport: Rect) -> Option<Rect> {
        if self.kind == HubTransitionKind::Idle || viewport.is_empty() {
            return None;
        }
        let origin = if self.origin_rect.is_empty() {
            // Fallback centered 16:9 card when returning from a session without a recorded tile.
            let cw = ((viewport.w as f32) * 0.42).round().max(160.0) as i32;
            let ch = ((cw as f32) * 9.0 / 16.0)
                .round()
                .clamp(90.0, (viewport.h as f32) * 0.6) as i32;
            Rect::new(
                viewport.x + (viewport.w - cw) / 2,
                viewport.y + (viewport.h - ch) / 2,
                cw,
                ch,
            )
        } else {
            self.origin_rect
        };
        let t = self.eased_progress();
        let (from, to) = match self.kind {
            HubTransitionKind::ZoomIn => (origin, viewport),
            HubTransitionKind::ZoomOut => (viewport, origin),
            HubTransitionKind::Idle => return None,
        };
        let lerp_i32 =
            |a: i32, b: i32| -> i32 { ((a as f32) + ((b - a) as f32) * t).round() as i32 };
        Some(Rect::new(
            lerp_i32(from.x, to.x),
            lerp_i32(from.y, to.y),
            lerp_i32(from.w, to.w).max(1),
            lerp_i32(from.h, to.h).max(1),
        ))
    }
}

/// Complete state of the native Session Hub launcher.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HubState {
    /// Saved direct Selkies host entries.
    pub saved_hosts: Vec<SavedHost>,
    /// Whether the form has a saved host with the address of another server, to which its kept login
    /// does not go along.
    #[serde(default)]
    pub leaves_login: bool,
    /// Configured SealSkin workspace, when linked.
    pub sealskin: Option<SealSkinWorkspace>,
    /// Active hub navigation tab.
    pub active_tab: HubTab,
    /// Active GPU zoom-in / zoom-out transition between a Hub card and a live streaming session.
    #[serde(skip)]
    pub transition: HubTransition,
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

/// The lifetime of a toast that stays until what it says is over, in milliseconds.
const STAYS: u32 = u32::MAX;

/// How many notices show at once.
const MOST_TOASTS: usize = 4;
/// What the notices of the downloads and of the uploads are about.
pub const DOWNLOADS: &str = "downloads";
pub const UPLOADS: &str = "uploads";

/// Transient toast notification queued for display by the active UI shell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Toast {
    /// Its number, which no other has had.
    pub id: u64,
    /// Visual severity level.
    pub level: ToastLevel,
    /// Concise notification text.
    pub message: String,
    /// Remaining display lifetime in milliseconds.
    pub ttl_ms: u32,
    /// What can be done about it: the key of the button's name, and what it does.
    #[serde(default)]
    pub offer: Option<(String, UiCommand)>,
    /// What it stands for as long as that is so ([`UiState::say_while`]), else nothing.
    #[serde(default)]
    pub about: String,
}

/// The dialog that is open over the interface.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModalKind {
    /// None.
    #[default]
    None,
    /// The session's files.
    Files,
    /// The apps that can be put into the session.
    Apps,
    /// Finding a control by its name.
    CommandPalette,
    /// The stream's figures and settings as text.
    Diagnostics,
}

/// A server's certificate nobody has vouched for, which the user is asked about before anything is
/// sent to that server. The host that hands it in takes it out again with the answer, the setting
/// `certificate` as `trust` or `cancel`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CertificateAsk {
    /// The host's name or address, and its port, as they were connected to.
    pub address: String,
    /// The certificate's SHA-256 fingerprint in hexadecimal, with or without `sha256:` before it.
    pub fingerprint: String,
    /// Whether another certificate was trusted there before.
    pub changed: bool,
    /// Whether the user said they know why it changed, without which it cannot be trusted.
    pub sure: bool,
}

/// A link another program opened, which the user is asked about before anything is sent where it
/// leads. The host that hands it in takes it out again with the answer, the setting `link` as `open`
/// or `cancel`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinkAsk {
    /// Where it leads: scheme, host, port, and path, without what signs in.
    pub address: String,
    /// Whether it brings what signs in there.
    pub signs_in: bool,
    /// The application it has a SealSkin server start.
    pub starts: Option<String>,
    /// The page it has that application open, or the one its user picks where it names none.
    pub opens: Option<String>,
    /// Whether it leads into a room, which its user gives a name to be known by there.
    pub room: bool,
    /// Whether its user gave the address, rather than another program.
    pub typed: bool,
}

/// Text an input method has not finished, over the session's field it is written in.
#[derive(Clone, Debug, PartialEq)]
pub struct Unfinished {
    /// The text.
    pub text: String,
    /// The left end and the middle of the line it stands on, in logical pixels.
    pub at: [f32; 2],
    /// How tall that line is.
    pub line: f32,
    /// Whether the session told of its caret, beside which the text starts.
    pub told: bool,
}

/// What carries the session of a native program.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TransportUse {
    /// The one that was picked, or the one the server is in where none was.
    pub picked: String,
    /// The one that carries the session, which is another where the picked one cannot.
    pub carries: String,
    /// Whether it was to be WebTransport and is not.
    pub fell_back: bool,
    /// The one the server is in.
    pub mode: String,
}

/// What the notice of the agents at work is known by, on the page as in the client. Whoever is at the
/// desktop can hold them back at any time, so it is on top of the others and never makes room.
pub const AGENTS_NOTICE: &str = "agents";

/// What the notice of an agent's question to the user is known by. It waits for an answer, so it
/// never makes room either.
pub const AGENT_QUESTION: &str = "agent-question";

impl TransportUse {
    /// Whether the one that was picked is another than the server offers.
    #[must_use]
    pub fn is_not_offered(&self) -> bool {
        self.picked != self.carries && self.picked != self.mode
    }
}

/// A notice of the page's own, which the page shows and takes away.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageNotice {
    /// Its id, by which it is used and closed.
    pub id: String,
    /// How grave it is.
    pub level: ToastLevel,
    /// What it says.
    pub message: String,
    /// What somebody else wrote, shown whole and apart from the page's own words, or empty.
    pub quote: String,
    /// What is said under that, or empty.
    pub note: String,
    /// What its button is called, or empty where it has none.
    pub action: String,
    /// What its other button is called, or empty where it has none.
    pub other: String,
    /// What the switch says that also answers all later ones, or empty where it has none.
    pub always: String,
    /// Whether the user can take it away.
    pub closable: bool,
}

/// The folder a program of its own keeps the desktops, logins, and settings in, by its path.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeptPlace {
    pub folder: String,
    /// The folder beside the program that all of it can be moved into, with the tool `kept:beside`.
    pub beside: Option<String>,
    /// The folder beside the program that is not used, as other accounts could have filled it.
    pub refused: Option<String>,
    /// Whether that is because what is in it came from the internet.
    pub from_internet: bool,
}

/// Something the page itself can do, rather than the session: showing another display, or
/// pressing a key a phone's keyboard lacks.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageTool {
    /// The card it belongs to: `streams`, `displays`, `midi`, `clipboard`, `printing`, `keys`,
    /// `pelorus`, or `about`.
    pub card: String,
    /// Its id, by which it is used.
    pub id: String,
    /// What it is called, in the user's language.
    pub name: String,
    /// Whether it is on, or `None` where it only does something.
    pub on: Option<bool>,
    /// Whether it is a chord of the user's own, which can be taken away.
    pub own: bool,
}

/// A file, or a place for one, that an application in the session asks for. The host that hands it
/// in takes it out again with [`UiCommand::AnswerFilePrompt`], which carries only its id.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilePrompt {
    /// The dialog's name, which its answer carries.
    pub id: String,
    /// Whether a file is to be saved rather than opened.
    pub save: bool,
    /// Whether a folder is asked for.
    pub directory: bool,
    /// Whether several may be picked.
    pub multiple: bool,
    /// The name the file would be saved under.
    pub name: String,
    /// Whether the session's own files are shown to pick from, in place of this device's.
    pub in_session: bool,
    /// Which of them are picked, by their paths.
    pub picked: Vec<String>,
}

/// The field that is written in.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Editing {
    /// The field's id.
    pub id: String,
    /// Where the caret is, in bytes from the start of the text.
    pub caret: usize,
    /// Where the selection started, the caret's place where nothing is selected.
    pub anchor: usize,
    /// What an input method is still composing at the caret.
    pub composing: String,
}

/// Derived UI visibility and capability flags mirroring Selkies' `computeRenderableSettings`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RenderableFlags {
    /// Whether the video settings section is shown.
    pub video_settings: bool,
    /// Whether the audio settings section is shown.
    pub audio_settings: bool,
    /// Whether the display/screen settings section is shown.
    pub screen_settings: bool,
    /// Whether the telemetry/stats section is shown.
    pub stats: bool,
    /// Whether the clipboard panel is shown.
    pub clipboard: bool,
    /// Whether the host can take gamepads; one without a driver for them says so.
    pub host_gamepads: bool,
    /// Whether the host can take a camera; one that has none for its applications says so.
    pub host_webcam: bool,
    /// Whether the file manager entry is shown.
    pub files: bool,
    /// Whether uploading files to the remote desktop is permitted.
    pub file_upload: bool,
    /// Whether downloading files from the remote desktop is permitted.
    pub file_download: bool,
    /// Whether the remote applications launcher is shown.
    pub apps: bool,
    /// Whether the session sharing controls are shown.
    pub sharing: bool,
    /// Whether the shared viewer link slot is enabled.
    pub enable_shared: bool,
    /// Whether the player 2 link slot is enabled.
    pub enable_player2: bool,
    /// Whether the player 3 link slot is enabled.
    pub enable_player3: bool,
    /// Whether the player 4 link slot is enabled.
    pub enable_player4: bool,
    /// Whether the fullscreen toggle is shown.
    pub fullscreen: bool,
    /// Whether the gaming pointer-lock toggle is shown.
    pub gaming_mode: bool,
    /// The key palette.
    pub soft_buttons: bool,
    /// Whether touch trackpad mode controls are shown.
    pub trackpad: bool,
    /// Whether the on-screen keyboard trigger button is shown.
    pub keyboard_button: bool,
    /// Whether core media toggle buttons are shown.
    pub core_buttons: bool,
    /// Whether keyboard shortcut buttons are shown.
    pub shortcuts: bool,
    /// Whether the gamepad diagnostic visualizer is shown.
    pub gamepads: bool,
    /// Whether the primary UI chrome and activator are shown.
    pub chrome: bool,
    /// Whether remote MPRIS media player controls are enabled.
    pub media: bool,
    /// Whether virtual-machine power controls are available.
    pub machine: bool,
    /// Whether the Pelorus desktop assistant panel is available.
    pub pelorus: bool,
    /// Whether launching a secondary display window is available.
    pub second_screen: bool,
    /// Whether switching between WebSockets and WebRTC transports is enabled.
    pub enable_dual_mode: bool,
    /// Whether the CBR/CRF rate-control selector is shown.
    pub enable_rate_control: bool,
    /// Whether stream recording controls are shown (requires both capability and server enablement).
    pub recording: bool,
    /// Whether the video stream toggle is shown.
    pub video_toggle: bool,
    /// Whether the audio playback toggle is shown.
    pub audio_toggle: bool,
    /// Whether the microphone uplink toggle is shown.
    pub microphone_toggle: bool,
    /// Whether the webcam uplink toggle is shown.
    pub webcam_toggle: bool,
    /// Whether the gamepad forwarding toggle is shown.
    pub gamepad_toggle: bool,
    /// Whether this UI instance serves a secondary display (`#display2`).
    pub is_secondary_display: bool,
}

/// Viewport edge to which the draggable shell activator is snapped.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActivatorEdge {
    /// Snapped along the top viewport edge.
    Top,
    /// Snapped along the bottom viewport edge.
    #[default]
    Bottom,
    /// Snapped along the left viewport edge.
    Left,
    /// Snapped along the right viewport edge.
    Right,
    /// Free-floating anywhere inside the viewport safe area.
    Free,
}

impl ActivatorEdge {
    /// Canonical lowercase edge name persisted to host storage.
    pub const fn as_str(self) -> &'static str {
        match self {
            ActivatorEdge::Top => "top",
            ActivatorEdge::Bottom => "bottom",
            ActivatorEdge::Left => "left",
            ActivatorEdge::Right => "right",
            ActivatorEdge::Free => "free",
        }
    }

    /// Parses an edge identifier case-insensitively, defaulting to [`ActivatorEdge::Bottom`].
    pub fn parse(value: &str) -> Self {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("top") {
            ActivatorEdge::Top
        } else if trimmed.eq_ignore_ascii_case("left") {
            ActivatorEdge::Left
        } else if trimmed.eq_ignore_ascii_case("right") {
            ActivatorEdge::Right
        } else if trimmed.eq_ignore_ascii_case("free") {
            ActivatorEdge::Free
        } else {
            ActivatorEdge::Bottom
        }
    }
}

/// Idle duration (ms) before an auto-hiding activator begins fading out when closed.
pub const ACTIVATOR_AUTO_HIDE_DELAY_MS: u32 = 3_000;
/// Fade-out duration (ms) for an auto-hiding activator on GPU canvases.
const ACTIVATOR_FADE_OUT_MS: f32 = 320.0;
/// Fade-in duration (ms) when waking a hidden activator on GPU canvases.
const ACTIVATOR_FADE_IN_MS: f32 = 160.0;

/// Position and live drag tracking for the minimized shell activator handle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivatorState {
    /// Normalized horizontal anchor inside the safe viewport (`0.0..=1.0`).
    pub x_frac: f32,
    /// Normalized vertical anchor inside the safe viewport (`0.0..=1.0`).
    pub y_frac: f32,
    /// Current snapped viewport edge.
    pub edge: ActivatorEdge,
    /// `true` once the user has manually dragged the activator away from the shell default.
    #[serde(default)]
    pub user_positioned: bool,
    /// `true` when the minimized activator should fade out after brief inactivity and wake when
    /// tapped or hovered near its last anchored location.
    #[serde(default)]
    pub auto_hide: bool,
    /// Elapsed idle milliseconds since the last activator interaction while closed.
    #[serde(skip)]
    pub idle_ms: u32,
    /// Current visual opacity factor (`0.0` hidden ..= `1.0` fully visible).
    #[serde(skip)]
    pub visibility: f32,
    /// `true` while a pointer drag gesture is active on the activator.
    #[serde(skip)]
    pub dragging: bool,
    /// `true` for a user who was never told where the controls are.
    #[serde(skip)]
    pub untold: bool,
    /// For how many milliseconds yet the handle stands open and says what it is.
    #[serde(skip)]
    pub telling_ms: u32,
}

impl Default for ActivatorState {
    fn default() -> Self {
        Self {
            x_frac: 0.5,
            y_frac: 0.985,
            edge: ActivatorEdge::Bottom,
            user_positioned: false,
            auto_hide: false,
            idle_ms: 0,
            visibility: 1.0,
            dragging: false,
            untold: false,
            telling_ms: 0,
        }
    }
}

impl ActivatorState {
    /// Resets the auto-hide idle countdown and wakes the activator back to full visibility.
    pub fn wake(&mut self) {
        self.idle_ms = 0;
        self.visibility = 1.0;
    }

    /// Advances the auto-hide countdown and fade animation by `dt_ms`, returning `true` when
    /// visual opacity changed and a repaint is needed.
    ///
    /// While counting down the initial [`ACTIVATOR_AUTO_HIDE_DELAY_MS`] delay, opacity stays at
    /// `1.0` and this returns `false` so zero unnecessary frames render; [`Self::next_wake_ms`]
    /// returns the remaining delay so hosts sleep on a single timer instead of spinning rAF.
    pub fn tick_auto_hide(&mut self, dt_ms: u32, idle_eligible: bool, is_gpu: bool) -> bool {
        if !self.auto_hide || !idle_eligible {
            self.idle_ms = 0;
            if self.visibility >= 0.999 {
                self.visibility = 1.0;
                return false;
            }
            if !is_gpu {
                self.visibility = 1.0;
                return true;
            }
            let step = (dt_ms as f32) / ACTIVATOR_FADE_IN_MS;
            self.visibility = (self.visibility + step).min(1.0);
            return true;
        }

        if self.idle_ms < ACTIVATOR_AUTO_HIDE_DELAY_MS {
            self.idle_ms = self
                .idle_ms
                .saturating_add(dt_ms)
                .min(ACTIVATOR_AUTO_HIDE_DELAY_MS);
            if self.idle_ms < ACTIVATOR_AUTO_HIDE_DELAY_MS {
                return false;
            }
        }

        if self.visibility <= 0.001 {
            self.visibility = 0.0;
            return false;
        }
        if !is_gpu {
            self.visibility = 0.0;
            return true;
        }
        let step = (dt_ms as f32) / ACTIVATOR_FADE_OUT_MS;
        self.visibility = (self.visibility - step).max(0.0);
        true
    }

    /// Lets time pass for the handle that says what it is, and returns whether it closed.
    pub const fn tick_telling(&mut self, dt_ms: u32) -> bool {
        let was = self.telling_ms > 0;
        self.telling_ms = self.telling_ms.saturating_sub(dt_ms);
        was && self.telling_ms == 0
    }

    /// Returns the next wake delay in milliseconds required by auto-hide, or `None` when settled.
    pub fn next_wake_ms(&self, idle_eligible: bool) -> Option<u32> {
        if self.telling_ms > 0 {
            return Some(self.telling_ms);
        }
        if !self.auto_hide || !idle_eligible {
            return (self.visibility < 0.999).then_some(16);
        }
        if self.idle_ms < ACTIVATOR_AUTO_HIDE_DELAY_MS {
            return Some((ACTIVATOR_AUTO_HIDE_DELAY_MS - self.idle_ms).max(1));
        }
        (self.visibility > 0.001).then_some(16)
    }
    /// Returns the default `(x_frac, y_frac, edge)` anchor for `shell` before the user drags it.
    ///
    /// It is the same in every look: a desktop has its bars along the top and the foot, a window's
    /// buttons in the corners, and scroll bars on the right, so the side text starts from is what is
    /// left. The picture's mirror image has it on the right.
    pub const fn anchor_for_shell(shell: UiShellId) -> (f32, f32, ActivatorEdge) {
        match shell {
            UiShellId::Classic => (0.0, 0.5, ActivatorEdge::Left),
            _ => (0.0, 0.4, ActivatorEdge::Left),
        }
    }

    /// Returns the effective `(x_frac, y_frac, edge)` anchor, preserving user placement across
    /// shell switches once [`Self::user_positioned`] is `true`.
    pub const fn effective_position(&self, shell: UiShellId) -> (f32, f32, ActivatorEdge) {
        if self.user_positioned {
            (self.x_frac, self.y_frac, self.edge)
        } else {
            Self::anchor_for_shell(shell)
        }
    }

    /// Returns `true` when `edge` is a vertical viewport edge (`Left` or `Right`), allowing
    /// edge-snapping shells to orient their activator pill vertically along side edges.
    pub const fn is_vertical_edge(edge: ActivatorEdge) -> bool {
        matches!(edge, ActivatorEdge::Left | ActivatorEdge::Right)
    }

    /// Determines which viewport edge to snap the activator to given explicit safe-area pixel
    /// dimensions `(safe_w, safe_h)`, ensuring a consistent minimum `48 px` magnetic snap band on
    /// wide desktop monitors as well as narrow phones.
    pub fn snap_edge_in_safe(x_frac: f32, y_frac: f32, safe_w: f32, safe_h: f32) -> ActivatorEdge {
        let band_x = (48.0 / safe_w.max(1.0)).clamp(0.08, 0.16);
        let band_y = (48.0 / safe_h.max(1.0)).clamp(0.08, 0.16);
        Self::snap_edge_with_bands(x_frac, y_frac, band_x, band_y)
    }

    /// Resolves the closest matching edge within horizontal/vertical snap bands.
    fn snap_edge_with_bands(x_frac: f32, y_frac: f32, band_x: f32, band_y: f32) -> ActivatorEdge {
        let xf = clamp_f32(x_frac, 0.0, 1.0);
        let yf = clamp_f32(y_frac, 0.0, 1.0);
        let mut best: Option<(f32, ActivatorEdge)> = None;
        let mut consider = |dist: f32, edge: ActivatorEdge| {
            if best.is_none_or(|(best_d, _)| dist < best_d) {
                best = Some((dist, edge));
            }
        };
        if xf < band_x {
            consider(xf / band_x, ActivatorEdge::Left);
        }
        if xf > 1.0 - band_x {
            consider((1.0 - xf) / band_x, ActivatorEdge::Right);
        }
        if yf < band_y {
            consider(yf / band_y, ActivatorEdge::Top);
        }
        if yf > 1.0 - band_y {
            consider((1.0 - yf) / band_y, ActivatorEdge::Bottom);
        }
        best.map_or(ActivatorEdge::Free, |(_, edge)| edge)
    }
}

/// Presentation mode for the universal draggable floating telemetry overlay.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum StatsOverlayMode {
    /// Floating telemetry overlay hidden.
    #[default]
    Off = 0,
    /// Single-row translucent pill strip (`FPS`, `Mbps`, `RTT`, codec, CPU/GPU).
    CompactStrip = 1,
    /// Expanded floating telemetry panel with live sparklines, waterfall, and pipeline details.
    FullPanel = 2,
}

impl StatsOverlayMode {
    /// Converts a persisted numeric mode (`0`, `1`, `2`) into a [`StatsOverlayMode`].
    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => StatsOverlayMode::CompactStrip,
            2 => StatsOverlayMode::FullPanel,
            _ => StatsOverlayMode::Off,
        }
    }

    /// Returns the persisted numeric representation (`0`, `1`, or `2`).
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Advances `Off -> CompactStrip -> FullPanel -> Off`.
    pub const fn next(self) -> Self {
        match self {
            StatsOverlayMode::Off => StatsOverlayMode::CompactStrip,
            StatsOverlayMode::CompactStrip => StatsOverlayMode::FullPanel,
            StatsOverlayMode::FullPanel => StatsOverlayMode::Off,
        }
    }
}

/// Position, visibility mode, and drag state for the universal floating telemetry overlay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatsOverlayState {
    /// Active overlay presentation mode.
    pub mode: StatsOverlayMode,
    /// Normalized horizontal origin inside the safe viewport (`0.0..=1.0`).
    pub x_frac: f32,
    /// Normalized vertical origin inside the safe viewport (`0.0..=1.0`).
    pub y_frac: f32,
    /// `true` while the user is dragging the stats overlay header.
    #[serde(skip)]
    pub dragging: bool,
}

impl Default for StatsOverlayState {
    fn default() -> Self {
        Self {
            mode: StatsOverlayMode::Off,
            x_frac: 0.02,
            y_frac: 0.03,
            dragging: false,
        }
    }
}

/// Live capture, encode, and decode pipeline metadata reported by the host and server.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamPipelineInfo {
    /// Server display backend name (for example `"wayland"` or `"x11"`).
    pub backend: String,
    /// Capture path name (for example `"pipewire"`, `"dmabuf"`, or `"xshm"`).
    pub capture: String,
    /// Whether capture-to-encode runs zero-copy on GPU memory.
    pub zero_copy: bool,
    /// Active server encoder name (for example `"nvenc_h264"` or `"vaapi_av1"`).
    pub encoder_name: String,
    /// Whether video encoding uses hardware acceleration.
    pub hardware_encode: bool,
    /// Active client decoder name (for example `"WebCodecs H.264"` or `"FFmpeg VAAPI"`).
    pub decoder_name: String,
    /// Whether video decoding uses hardware acceleration.
    pub hardware_decode: bool,
    /// Server GPU adapter name, when reported.
    pub gpu_name: String,
    /// Human-readable active resolution and refresh label (for example `"1920x1080 @ 60 Hz"`).
    pub resolution_label: String,
}

/// Live remote MPRIS media-player state reported by the host (`None` when no player is active).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaPlayerInfo {
    /// Stable player bus or instance identifier.
    pub id: String,
    /// Whether it is the current one because the user picked it.
    #[serde(default)]
    pub picked: bool,
    /// Playback state (`"playing"`, `"paused"`, or `"stopped"`).
    pub state: String,
    /// Current track title.
    pub title: String,
    /// Current track artist name.
    pub artist: String,
    /// Current track album name.
    pub album: String,
    /// Where the picture of its track is for the system's media controls, empty where there is none:
    /// a native program's own file.
    #[serde(default)]
    pub artwork: String,
    /// Whether skipping to the next track is supported.
    pub can_next: bool,
    /// Whether skipping to the previous track is supported.
    pub can_previous: bool,
    /// Whether scrubbing track playback position is supported.
    pub can_seek: bool,
    /// Shuffle toggle state, when supported by the player.
    pub shuffle: Option<bool>,
    /// Repeat mode (`"none"`, `"track"`, `"playlist"`), when supported by the player.
    pub repeat: Option<String>,
    /// Normalized player volume in `[0.0, 1.0]`, when reported.
    pub volume: Option<f32>,
    /// Total track duration in seconds.
    pub length_secs: f32,
    /// Current playback position in seconds.
    pub position_secs: f32,
}

/// Live snapshot of one connected physical or virtual gamepad's buttons and analog axes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GamepadSnapshot {
    /// Zero-based host gamepad index.
    pub index: u32,
    /// Human-readable controller name reported by the browser or OS.
    pub name: String,
    /// Standard gamepad button values (`0.0..=1.0`) for indices `0..16`.
    pub buttons: [f32; 16],
    /// Standard analog stick axes (`-1.0..=1.0`) for `[lx, ly, rx, ry]`.
    pub axes: [f32; 4],
}

impl Default for GamepadSnapshot {
    fn default() -> Self {
        Self {
            index: 0,
            name: String::new(),
            buttons: [0.0; 16],
            axes: [0.0; 4],
        }
    }
}

/// Single remote file or directory entry returned by the file manager browse API.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Base file or directory name.
    pub name: String,
    /// Full remote path used for browse or download requests.
    pub path: String,
    /// `true` when this entry is a directory.
    pub is_dir: bool,
    /// File size in bytes, when known for regular files.
    pub size: Option<u64>,
    /// Formatted last-modified timestamp string.
    pub mtime: String,
}

/// Live remote file manager directory listing state.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FilesState {
    /// Currently browsed remote directory path.
    pub cwd: String,
    /// Live entries returned for [`Self::cwd`].
    pub entries: Vec<FileEntry>,
    /// `true` while a directory browse request is in flight.
    pub loading: bool,
    /// Last browse error message, if any.
    pub error: Option<String>,
    /// Whether hidden dot-prefixed entries are shown.
    #[serde(default)]
    pub show_hidden: bool,
    /// Whether the inline new-folder creation bar is currently open.
    #[serde(default)]
    pub new_folder_open: bool,
}

/// Single remote desktop application entry advertised by the server apps catalog.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AppEntry {
    /// Canonical application package or desktop identifier.
    pub name: String,
    /// Human-readable display title.
    pub full_name: String,
    /// Concise application summary.
    pub description: String,
    /// Catalog category name.
    pub category: String,
    /// Whether the application is installed on the remote host.
    pub installed: bool,
    /// Active install/remove/update job identifier, if one is running.
    pub running_job: Option<String>,
    /// Icon asset path or URL advertised by the catalog, when available.
    #[serde(default)]
    pub icon: String,
    /// Uploaded GPU texture handle (`>= 100`) registered via [`UiState::register_app_icon`].
    #[serde(default)]
    pub icon_tex_id: Option<u32>,
}

/// Live or completed background application package management job.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppJobInfo {
    /// Server-assigned numeric job identifier.
    pub id: u32,
    /// Canonical application identifier targeted by this job.
    pub app: String,
    /// Operation verb (`"install"`, `"remove"`, or `"update"`).
    pub op: String,
    /// Job lifecycle state (`"queued"`, `"running"`, `"done"`, `"failed"`, or `"canceled"`).
    pub state: String,
    /// Current human-readable phase label (for example `"downloading"` or `"unpacking"`).
    #[serde(default)]
    pub phase: Option<String>,
    /// Normalized completion progress in `[0.0, 1.0]`, when known.
    #[serde(default)]
    pub progress: Option<f32>,
    /// Process exit code once completed, when reported.
    #[serde(default)]
    pub code: Option<i32>,
    /// Recent console output lines captured from the package operation.
    #[serde(default)]
    pub lines: Vec<String>,
    /// Current live status or in-progress terminal line.
    #[serde(default)]
    pub current: String,
}

impl AppJobInfo {
    /// Returns `true` when this job is queued or actively running.
    pub fn is_active(&self) -> bool {
        self.state.eq_ignore_ascii_case("queued") || self.state.eq_ignore_ascii_case("running")
    }
}

/// Live remote application catalog state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppsState {
    /// Applications reported by the server or catalog metadata.
    pub entries: Vec<AppEntry>,
    /// Active and recent application install/update/remove jobs.
    #[serde(default)]
    pub jobs: Vec<AppJobInfo>,
    /// `true` while an application list refresh is in flight.
    pub loading: bool,
    /// The host the catalog and its icons are read from, where it is not the session's server.
    #[serde(default)]
    pub catalog_host: String,
    /// Last catalog fetch or protocol error message, if any.
    #[serde(default)]
    pub error: Option<String>,
    /// Whether the server permits launching/installing applications from the UI.
    pub command_enabled: bool,
    /// Active category filter string (`""` or `"__all"` shows all categories).
    pub category_filter: String,
    /// When `true`, limits the catalog view to installed applications only.
    #[serde(default)]
    pub installed_only: bool,
    /// Canonical name of the currently opened application detail view, if any.
    #[serde(default)]
    pub selected_app: Option<String>,
}

/// Decoded straight-alpha RGBA8 application icon stored for GPU texture upload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadedIcon {
    /// Icon width in pixels.
    pub width: u32,
    /// Icon height in pixels.
    pub height: u32,
    /// Tightly packed RGBA8 pixel bytes (`width * height * 4`).
    pub rgba: Vec<u8>,
    /// GPU upload epoch this texture was last uploaded under (`0` means pending upload).
    pub uploaded_epoch: u64,
}

/// Pure-Rust cache of decoded RGBA8 application icon textures queued for GPU upload.
///
/// Texture handles start at `100` so they never collide with reserved glyph atlas identifiers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IconTextureCache {
    /// Uploaded and pending RGBA8 icon textures keyed by stable texture handle (`>= 100`).
    pub textures: BTreeMap<u32, UploadedIcon>,
    /// Canonical application name to stable texture handle lookup table.
    pub by_app: BTreeMap<String, u32>,
    /// Texture handles queued for [`UiTextureUpload::Full`] emission on the next GPU frame.
    pub pending_uploads: Vec<u32>,
    /// Next texture handle to allocate (`>= 100`).
    pub next_tex_id: u32,
    /// Monotonic GPU context epoch incremented on context restore.
    pub epoch: u64,
}

impl Default for IconTextureCache {
    fn default() -> Self {
        Self {
            textures: BTreeMap::new(),
            by_app: BTreeMap::new(),
            pending_uploads: Vec::new(),
            next_tex_id: 100,
            epoch: 1,
        }
    }
}

/// First GPU texture handle reserved for Session Hub application logos and live session preview
/// screenshots so they never collide with the glyph atlas (`1`) or in-session app icons (`100..`).
pub const HUB_IMAGE_TEX_ID_BASE: u32 = 10_000;

/// Pure-Rust cache of decoded RGBA8 Hub textures (SealSkin application logos and live running
/// session desktop screenshots) queued for GPU upload while retaining CPU fallback thumbnails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HubImageCache {
    /// Uploaded and pending RGBA8 images keyed by stable texture handle (`>= 10_000`).
    pub textures: BTreeMap<u32, UploadedIcon>,
    /// SealSkin application identifier to stable logo texture handle lookup table.
    pub app_logos: BTreeMap<String, u32>,
    /// Running SealSkin session identifier to stable desktop screenshot handle lookup table.
    pub session_previews: BTreeMap<String, u32>,
    /// Texture handles queued for [`UiTextureUpload::Full`] emission on the next GPU frame.
    pub pending_uploads: Vec<u32>,
    /// Texture handles queued for GPU texture deletion on the next GPU frame.
    pub pending_releases: Vec<u32>,
    /// Next texture handle to allocate (`>= 10_000`).
    pub next_tex_id: u32,
    /// Monotonic GPU context epoch incremented on context restore.
    pub epoch: u64,
}

impl Default for HubImageCache {
    fn default() -> Self {
        Self {
            textures: BTreeMap::new(),
            app_logos: BTreeMap::new(),
            session_previews: BTreeMap::new(),
            pending_uploads: Vec::new(),
            pending_releases: Vec::new(),
            next_tex_id: HUB_IMAGE_TEX_ID_BASE,
            epoch: 1,
        }
    }
}

/// Single audio input or output device advertised by the host.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AudioDeviceEntry {
    /// Host device identifier.
    pub id: String,
    /// Human-readable device label.
    pub label: String,
}

/// Enumerated host audio input/output devices and currently selected identifiers.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AudioDevicesState {
    /// Available microphone / audio input devices.
    pub inputs: Vec<AudioDeviceEntry>,
    /// Available speaker / audio output devices.
    pub outputs: Vec<AudioDeviceEntry>,
    /// Currently selected audio input device identifier.
    pub selected_input: String,
    /// Currently selected audio output device identifier.
    pub selected_output: String,
    /// Why there are none to pick, in the host's words, or empty.
    #[serde(default)]
    pub error: String,
}

/// Synchronized remote clipboard preview state.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClipboardState {
    /// Latest non-secret clipboard preview text.
    pub text: String,
    /// `true` when [`Self::text`] was truncated for display.
    pub truncated: bool,
    /// `true` when the remote clipboard holds a secret value hidden from preview text.
    pub secret: bool,
}

/// Interactive directional placement picker state for launching `#display2`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScreenPlacementState {
    /// Whether the four-way secondary display placement overlay is open.
    pub open: bool,
    /// Availability mask for `[Up, Down, Left, Right]` placement directions.
    pub available_sides: [bool; 4],
}

impl Default for ScreenPlacementState {
    fn default() -> Self {
        Self {
            open: false,
            available_sides: [true; 4],
        }
    }
}

/// GPU-animated spring and hover motion state shared across all four shells and shared overlays.
///
/// On CPU software surfaces, [`UiMotion::tick`] snaps every spring directly to its target and
/// returns `false` so software mode strictly obeys the zero-poll idle invariant.
#[derive(Clone, Debug, PartialEq)]
pub struct UiMotion {
    /// Dashboard open (`1.0`) / closed (`0.0`) spring (stiffness 220, damping 28).
    pub open_spring: Spring,
    /// Activator hover glow (`0.0` resting -> `1.0` hovered; stiffness 320, damping 26).
    pub activator_hover: Spring,
    /// Per-setting toggle thumb slide springs (`0.0` off -> `1.0` on).
    pub toggle_springs: BTreeMap<String, Spring>,
    /// Per-element hover glow springs (`0.0` resting -> `1.0` hovered).
    pub hover_springs: BTreeMap<String, Spring>,
    /// Per-section accordion expansion springs (`0.0` collapsed -> `1.0` expanded).
    pub section_springs: BTreeMap<String, Spring>,
    /// Active popup menu reveal spring (`0.0` closed -> `1.0` open).
    pub popup_open: Spring,
    /// Active modal dialog reveal spring (`0.0` closed -> `1.0` open).
    pub dialog_open: Spring,
    /// Active modal dialog width spring for smooth Apps grid <-> detail transitions.
    pub dialog_w: Spring,
    /// Active modal dialog height spring for smooth Apps grid <-> detail transitions.
    pub dialog_h: Spring,
    /// Whether the last tick ran on an animated GPU renderer (false on CPU or reduced motion).
    pub gpu_animated: bool,
    /// Monotonic pulse phase in seconds; advances on GPU only while recording or actively moving.
    pub pulse_secs: f32,
}

impl Default for UiMotion {
    fn default() -> Self {
        Self {
            open_spring: Spring::with_tuning(0.0, 220.0, 28.0),
            activator_hover: Spring::with_tuning(0.0, 320.0, 26.0),
            toggle_springs: BTreeMap::new(),
            hover_springs: BTreeMap::new(),
            section_springs: BTreeMap::new(),
            popup_open: Spring::with_tuning(0.0, 340.0, 30.0),
            dialog_open: Spring::with_tuning(0.0, 280.0, 28.0),
            dialog_w: Spring::with_tuning(0.0, 240.0, 28.0),
            dialog_h: Spring::with_tuning(0.0, 240.0, 28.0),
            gpu_animated: false,
            pulse_secs: 0.0,
        }
    }
}

impl UiMotion {
    /// Returns the smooth accordion expansion factor (`0.0..=1.0`) for `section_id`.
    pub fn section_value(&self, section_id: &str, open: bool) -> f32 {
        if !self.gpu_animated {
            return if open { 1.0 } else { 0.0 };
        }
        self.section_springs
            .get(section_id)
            .map_or(if open { 1.0 } else { 0.0 }, |spring| {
                clamp_f32(spring.current, 0.0, 1.0)
            })
    }

    /// Starts or redirects an accordion section expansion spring toward `open`.
    pub fn set_section_target(&mut self, section_id: &str, open: bool) {
        let target = if open { 1.0 } else { 0.0 };
        if !self.gpu_animated {
            self.section_springs
                .entry(section_id.to_owned())
                .or_insert_with(|| Spring::with_tuning(target, 280.0, 30.0))
                .snap(target);
            return;
        }
        let initial = if open { 0.0 } else { 1.0 };
        self.section_springs
            .entry(section_id.to_owned())
            .or_insert_with(|| Spring::with_tuning(initial, 280.0, 30.0))
            .set_target(target);
    }
    /// Returns the smooth thumb slide position (`0.0..=1.0`) for toggle `key`, falling back to
    /// `target_on` when no spring has been animated yet.
    pub fn toggle_value(&self, key: &str, target_on: bool) -> f32 {
        self.toggle_springs
            .get(key)
            .map_or(if target_on { 1.0 } else { 0.0 }, |spring| {
                clamp_f32(spring.current, 0.0, 1.0)
            })
    }

    /// Starts or redirects a toggle thumb slide spring for `key` toward `target_on`.
    pub fn set_toggle_target(&mut self, key: &str, target_on: bool) {
        let target = if target_on { 1.0 } else { 0.0 };
        let initial = if target_on { 0.0 } else { 1.0 };
        self.toggle_springs
            .entry(key.to_owned())
            .or_insert_with(|| Spring::with_tuning(initial, 340.0, 28.0))
            .set_target(target);
    }

    /// Returns the smooth hover glow intensity (`0.0..=1.0`) for element `id`.
    pub fn hover_value(&self, id: &str) -> f32 {
        self.hover_springs
            .get(id)
            .map_or(0.0, |spring| clamp_f32(spring.current, 0.0, 1.0))
    }

    /// Updates hover spring targets so `hovered_id` animates toward `1.0` and all others decay to
    /// `0.0`.
    pub fn set_hovered(&mut self, hovered_id: Option<&str>) {
        for (id, spring) in &mut self.hover_springs {
            let target = if hovered_id == Some(id.as_str()) {
                1.0
            } else {
                0.0
            };
            spring.set_target(target);
        }
        if let Some(id) = hovered_id {
            self.hover_springs
                .entry(id.to_owned())
                .or_insert_with(|| Spring::with_tuning(0.0, 340.0, 28.0))
                .set_target(1.0);
        }
    }

    /// Advances all active springs by `dt_ms` milliseconds and returns `true` iff any spring is
    /// still moving or a visible GPU recording pulse requires another frame.
    pub fn tick(&mut self, dt_ms: u32, is_gpu: bool, recording_pulse: bool) -> bool {
        self.gpu_animated = is_gpu;
        let dt = dt_ms as f32;
        let mut moving = false;

        moving |= self.open_spring.tick(dt, is_gpu);
        moving |= self.activator_hover.tick(dt, is_gpu);
        moving |= self.popup_open.tick(dt, is_gpu);
        moving |= self.dialog_open.tick(dt, is_gpu);
        moving |= self.dialog_w.tick(dt, is_gpu);
        moving |= self.dialog_h.tick(dt, is_gpu);

        for spring in self.toggle_springs.values_mut() {
            moving |= spring.tick(dt, is_gpu);
        }
        for spring in self.hover_springs.values_mut() {
            moving |= spring.tick(dt, is_gpu);
        }
        for spring in self.section_springs.values_mut() {
            moving |= spring.tick(dt, is_gpu);
        }

        // Drop fully settled zeroed hover and section springs so the tables stay bounded.
        self.hover_springs
            .retain(|_, spring| !(spring.is_settled() && spring.target == 0.0));
        self.section_springs
            .retain(|_, spring| !(spring.is_settled() && spring.target == 0.0));

        if is_gpu && (recording_pulse || moving) {
            self.pulse_secs = (self.pulse_secs + (dt.max(0.0) / 1000.0)) % 3600.0;
        }

        // Return true strictly while at least one spring is still moving so settled UI never polls.
        is_gpu && moving
    }
}

/// One, for a scale nobody set.
const fn one() -> f32 {
    1.0
}

const fn default_true() -> bool {
    true
}

fn default_grab_shortcut() -> String {
    DEFAULT_GRAB_SHORTCUT.to_owned()
}

fn default_hub_transition_spring() -> Spring {
    Spring::with_tuning(0.0, 260.0, 26.0)
}

/// A figure, a row, or a meter of the stream as the page words it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Told {
    /// Which it is.
    pub key: String,
    /// Its name, where it brings one.
    #[serde(default)]
    pub name: String,
    /// What it reads.
    pub value: String,
    /// What there is to say of it.
    #[serde(default)]
    pub detail: String,
    /// Whether it is as it should be, where that can be said.
    #[serde(default)]
    pub good: Option<bool>,
    /// How much of a meter is full, from 0 to 1.
    #[serde(default)]
    pub share: Option<f32>,
}

/// The stream's figures as the page gathers and words them for all its layouts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PageFigures {
    /// What the stream runs on.
    pub rows: Vec<Told>,
    /// Its figures.
    pub tiles: Vec<Told>,
    /// The host's load.
    pub meters: Vec<Told>,
}

/// What the host's device can do and is, which decides what some settings offer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Device {
    /// Whether the host is a page in a browser.
    pub browser: bool,
    /// Whether it is a Mac.
    pub macos: bool,
    /// Whether its keyboard is one of Apple's, as an iPad's is too.
    pub apple: bool,
    /// Physical pixels per logical one.
    pub density: f64,
    /// The display's refresh in whole frames per second, once measured.
    pub refresh: Option<u32>,
    /// The transports the server offers, as the `transport` setting names them.
    pub modes: Vec<String>,
    /// Those of [`Self::modes`] this device cannot use, each with the key of the string that says why.
    pub barred: BTreeMap<String, String>,
    /// Whether it shows a 4:4:4 picture of the stream's codec.
    pub full_color: bool,
    /// Whether it shows a 10-bit picture of the stream's codec.
    pub ten_bit: bool,
    /// What a native program's decoders show, or `None` where the page answers for the browser's.
    pub playable: Option<Playable>,
    /// Whether it can send a webcam.
    pub webcam: bool,
    /// Whether it lets the speakers be chosen.
    pub speakers: bool,
    /// Whether it is used by touch.
    pub touch: bool,
    /// Whether it is a phone or a tablet.
    pub mobile: bool,
    /// The page's address as it is handed to others, or empty where the host is none.
    pub address: String,
    /// Whether a page is sent Opus though PCM is picked, for one of the session's pages plays no other.
    pub opus_for_pcm: bool,
    /// The encoders a page's browser does not play.
    pub unplayable: Vec<String>,
    /// Why the page does without the WebTransport its server is in, or empty where it does not.
    pub transport_note: String,
}

impl Default for Device {
    fn default() -> Self {
        Self {
            browser: false,
            macos: false,
            apple: false,
            density: 1.0,
            refresh: None,
            modes: vec!["websockets".to_owned(), "webrtc".to_owned()],
            barred: BTreeMap::new(),
            full_color: true,
            ten_bit: true,
            playable: None,
            webcam: true,
            speakers: true,
            touch: false,
            mobile: false,
            address: String::new(),
            opus_for_pcm: false,
            unplayable: Vec::new(),
            transport_note: String::new(),
        }
    }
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
    /// Server policy flags, and client overrides.
    pub settings: SettingsStore,
    /// 600-sample ring buffer of live stream telemetry.
    pub telemetry: TelemetryHistory,
    /// Connected viewer grant entries managed by the session controller.
    pub viewer_grants: Vec<ViewerGrantEntry>,
    /// Live session recording status.
    pub recording: RecordingState,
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
    /// Collapsible sidebar section ids currently expanded in [`UiShellId::Classic`].
    #[serde(default)]
    pub open_sections: BTreeSet<String>,
    /// Last non-classic shell active before switching to [`UiShellId::Classic`].
    #[serde(default)]
    pub previous_standard_shell: Option<UiShellId>,
    /// Whether the inline touch key palette is expanded in [`UiShellId::Classic`].
    #[serde(default)]
    pub classic_palette_open: bool,
    /// Native Session Hub state.
    pub hub: HubState,
    /// Currently open modal dialog, if any.
    pub modal: ModalKind,
    /// Active toast notification stack.
    pub toasts: Vec<Toast>,
    /// Active display language.
    pub locale: Locale,
    /// What the host's device can do.
    #[serde(default)]
    pub device: Device,
    /// The certificate the user is asked about.
    #[serde(skip)]
    pub certificate: Option<CertificateAsk>,
    /// The link the user is asked about.
    #[serde(skip)]
    pub link: Option<LinkAsk>,
    /// A question about a home folder of the workspace.
    pub home_ask: Option<HomeAsk>,
    /// Why the session's windows cannot be windows of their own now, as the last part of a key of
    /// the dictionary's `seamless`, or `None` where they can.
    #[serde(skip)]
    pub seamless_refusal: Option<String>,
    /// What carries the session, where the host says so rather than the settings.
    #[serde(skip)]
    pub transport_in_use: Option<TransportUse>,
    /// Whether what this server prints comes and opens unasked, where its user can be offered that.
    #[serde(skip)]
    pub prints_always: Option<bool>,
    /// How many displays of the session are open here, and how many it can have.
    #[serde(skip)]
    pub screens: Option<(usize, usize)>,
    /// The page's own notices, the newest last.
    #[serde(skip)]
    pub page_notices: Vec<PageNotice>,
    /// What the page itself can do.
    #[serde(default)]
    pub page_tools: Vec<PageTool>,
    /// Where the program keeps the user's things, where it says so.
    #[serde(default)]
    pub kept: Option<KeptPlace>,
    /// What was written for a chord and is none.
    pub refused_chord: Option<String>,
    /// The media players there are to pick from.
    #[serde(default)]
    pub media_players: Vec<AudioDeviceEntry>,
    /// The question that waits for its answer, or empty.
    #[serde(default)]
    pub asked: String,
    /// The files applications in the session ask for, the first of which shows.
    #[serde(default)]
    pub file_prompts: Vec<FilePrompt>,
    /// How many of the session's questions for files in a row the user said no to.
    pub file_refusals: u8,
    /// Whether the user lets this session ask for no more files.
    pub files_refused: bool,
    /// The diagnostics a page has collected, as they are copied and saved; empty until they are here.
    #[serde(skip)]
    pub diagnostics_text: String,
    /// What stands in each field, by its id.
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    /// The field that is written in, if one is.
    #[serde(skip)]
    pub editing: Option<Editing>,
    /// The desktop size set by hand that the size's fields were last given.
    #[serde(skip)]
    pub size_shown: (u32, u32),
    /// How much larger than usual the user wants text, 1 for as usual.
    #[serde(default = "one")]
    pub text_scale: f32,
    /// Whether the controls have a finger's sizes, which the device's main pointer decides and a
    /// single touch does not.
    #[serde(default)]
    pub finger_sized: bool,
    /// Whether a swipe from the screen's edge is the system's, so that the handle keeps off it.
    #[serde(default)]
    pub edge_swipe: bool,
    /// The id of the choice whose list is open, or empty.
    #[serde(default)]
    pub open_list: String,
    /// Whether the server finds this connection poor.
    #[serde(default)]
    pub poor_connection: bool,
    /// Whether the picture is hidden while the window has not got the keyboard.
    #[serde(skip)]
    pub covered: bool,
    /// Whether the user asked the device for more contrast.
    #[serde(skip)]
    pub more_contrast: bool,
    /// Whether the user asked the device for less that can be seen through.
    #[serde(skip)]
    pub less_glass: bool,
    /// The stream's figures as a page has them, or `None` in a native program, which has its own.
    #[serde(default)]
    pub told: Option<PageFigures>,
    /// The room around the session, where there is one.
    #[serde(skip)]
    pub room: Option<Box<Room>>,
    /// Position and drag tracking for the shell activator handle.
    #[serde(default)]
    pub activator: ActivatorState,
    /// Universal floating telemetry overlay configuration and position.
    #[serde(default)]
    pub stats_overlay: StatsOverlayState,
    /// Live stream pipeline backend, capture, encoder, and decoder metadata.
    #[serde(default)]
    pub stream_info: StreamPipelineInfo,
    /// Active remote MPRIS media player state, or `None` when idle.
    #[serde(default)]
    pub media_player: Option<MediaPlayerInfo>,
    /// The picture of its track: the texture, and its size.
    pub cover: Option<(u32, [u32; 2])>,
    /// Live connected gamepad button and analog axis snapshots.
    #[serde(default)]
    pub live_gamepads: Vec<GamepadSnapshot>,
    /// Whether a gamepad is what moves through the interface now.
    pub moved_by_pad: bool,
    /// Whether gamepad haptic rumble forwarding is enabled.
    #[serde(default = "default_true")]
    pub gamepad_rumble: bool,
    /// Whether the host on-screen touch gamepad overlay is open.
    #[serde(default)]
    pub touch_gamepad_open: bool,
    /// Live remote file manager directory listing.
    #[serde(default)]
    pub files: FilesState,
    /// Live remote application catalog.
    #[serde(default)]
    pub apps: AppsState,
    /// Enumerated client audio input and output devices.
    #[serde(default)]
    pub audio_devices: AudioDevicesState,
    /// Latest synchronized remote clipboard preview.
    #[serde(default)]
    pub clipboard: ClipboardState,
    /// Whether the user wrote in the clipboard's box since its text last came or was sent.
    #[serde(skip)]
    pub copy_written: bool,
    /// Directional placement picker for launching `#display2`.
    #[serde(default)]
    pub screen_placement: ScreenPlacementState,
    /// Whether the Pelorus desktop assistant is enabled for this session.
    #[serde(default)]
    pub pelorus_enabled: bool,
    /// Whether this UI instance is attached to a secondary display (`#display2`).
    #[serde(default)]
    pub is_secondary_display: bool,
    /// Active native desktop grab/ungrab and fullscreen-release shortcut chord.
    #[serde(default = "default_grab_shortcut")]
    pub grab_shortcut: String,
    /// GPU-animated spring and hover motion state (skipped during serialization).
    #[serde(skip)]
    pub motion: UiMotion,
    /// Semantic identifier of the currently pointer-hovered interactive element, if any.
    #[serde(skip)]
    pub hovered_id: Option<String>,
    /// What an input method is writing for the session.
    #[serde(skip)]
    pub unfinished: Option<Unfinished>,
    /// How many notices there were so far.
    pub toasts_made: u64,
    /// The graph the pointer is over, and how far along it, from 0 to 1.
    #[serde(skip)]
    pub read_graph: Option<(String, f32)>,
    /// The control that is off and was pointed at or pressed, whose hint is shown for why.
    #[serde(skip)]
    pub asked_why: Option<String>,
    /// Cached RGBA8 application icon textures and pending GPU upload queue.
    #[serde(skip)]
    pub icon_textures: IconTextureCache,
    /// Cached RGBA8 Session Hub app logos and live session preview screenshots (GPU + CPU).
    #[serde(skip)]
    pub hub_images: HubImageCache,
    /// Smooth GPU spring blending between Streaming (`0.0`) and Session Hub (`1.0`).
    #[serde(skip, default = "default_hub_transition_spring")]
    pub hub_transition: Spring,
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
            touch_gamepad: TouchGamepadProfile::Off,
            theme_dark: true,
            translucency: 85,
            dashboard_open: false,
            drawer_open: false,
            active_tab: 0,
            open_sections: BTreeSet::new(),
            previous_standard_shell: None,
            classic_palette_open: false,
            hub: HubState::default(),
            modal: ModalKind::None,
            toasts: Vec::new(),
            locale: Locale::En,
            device: Device::default(),
            certificate: None,
            link: None,
            home_ask: None,
            seamless_refusal: None,
            transport_in_use: None,
            prints_always: None,
            screens: None,
            page_notices: Vec::new(),
            page_tools: Vec::new(),
            kept: None,
            refused_chord: None,
            media_players: Vec::new(),
            asked: String::new(),
            file_prompts: Vec::new(),
            file_refusals: 0,
            files_refused: false,
            diagnostics_text: String::new(),
            fields: BTreeMap::new(),
            editing: None,
            size_shown: (0, 0),
            text_scale: 1.0,
            finger_sized: false,
            edge_swipe: false,
            open_list: String::new(),
            poor_connection: false,
            told: None,
            covered: false,
            more_contrast: false,
            less_glass: false,
            room: None,
            activator: ActivatorState::default(),
            stats_overlay: StatsOverlayState::default(),
            stream_info: StreamPipelineInfo::default(),
            media_player: None,
            cover: None,
            live_gamepads: Vec::new(),
            moved_by_pad: false,
            gamepad_rumble: true,
            touch_gamepad_open: false,
            files: FilesState::default(),
            apps: AppsState::default(),
            audio_devices: AudioDevicesState::default(),
            clipboard: ClipboardState::default(),
            copy_written: false,
            screen_placement: ScreenPlacementState::default(),
            pelorus_enabled: false,
            is_secondary_display: false,
            grab_shortcut: DEFAULT_GRAB_SHORTCUT.to_owned(),
            motion: UiMotion::default(),
            hovered_id: None,
            unfinished: None,
            toasts_made: 0,
            read_graph: None,
            asked_why: None,
            icon_textures: IconTextureCache::default(),
            hub_images: HubImageCache::default(),
            hub_transition: Spring::with_tuning(0.0, 260.0, 26.0),
        }
    }

    /// Registers decoded straight-alpha RGBA8 pixels for `app_name`, assigns a stable GPU texture
    /// handle (`>= 100`), links [`AppEntry::icon_tex_id`] on matching catalog entries, and queues
    /// a [`UiTextureUpload::Full`] upload for the next GPU frame.
    pub fn register_app_icon(
        &mut self,
        app_name: &str,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> u32 {
        let tex_id = if let Some(&existing) = self.icon_textures.by_app.get(app_name) {
            existing
        } else {
            let assigned = self.icon_textures.next_tex_id.max(100);
            self.icon_textures.next_tex_id = assigned.saturating_add(1);
            self.icon_textures
                .by_app
                .insert(app_name.to_owned(), assigned);
            assigned
        };

        self.icon_textures.textures.insert(
            tex_id,
            UploadedIcon {
                width,
                height,
                rgba,
                uploaded_epoch: 0,
            },
        );
        if !self.icon_textures.pending_uploads.contains(&tex_id) {
            self.icon_textures.pending_uploads.push(tex_id);
        }

        for entry in &mut self.apps.entries {
            if entry.name == app_name {
                entry.icon_tex_id = Some(tex_id);
            }
        }
        tex_id
    }

    /// Takes what the session has on its clipboard, which a page shows in the box it is written in:
    /// a text that can be selected there and changed, over whatever was being written.
    pub fn take_copy(&mut self, held: ClipboardState) {
        self.set_text(CLIPBOARD_BOX, if held.secret { "" } else { &held.text });
        self.copy_written = false;
        self.clipboard = held;
        if self.editing.as_ref().is_some_and(|e| e.id == CLIPBOARD_BOX) {
            self.edit(CLIPBOARD_BOX);
        }
    }

    /// The picture the user put on the session's clipboard last, by its texture and its size.
    pub fn sent_picture(&self) -> Option<(u32, [u32; 2])> {
        // The page hands it over under a name no application has.
        let texture = *self.icon_textures.by_app.get("\0picture")?;
        let image = self.icon_textures.textures.get(&texture)?;
        Some((texture, [image.width, image.height]))
    }

    /// Shows a picture of straight RGBA `pixels` for the track that plays.
    pub fn set_cover(&mut self, width: u32, height: u32, pixels: Vec<u8>) {
        // No application has a name like this.
        let texture = self.register_app_icon("\0cover", width, height, pixels);
        self.cover = Some((texture, [width, height]));
    }

    /// Forgets what the server of a session that is over said and asked, which the next one's user
    /// would take for its own.
    pub fn forget_session(&mut self) {
        self.file_prompts.clear();
        (self.file_refusals, self.files_refused) = (0, false);
        self.diagnostics_text.clear();
        self.files = FilesState {
            show_hidden: self.files.show_hidden,
            ..FilesState::default()
        };
        self.apps = AppsState {
            installed_only: self.apps.installed_only,
            ..AppsState::default()
        };
        self.take_copy(ClipboardState::default());
        self.stream_info = StreamPipelineInfo::default();
        self.media_player = None;
        self.media_players.clear();
        self.cover = None;
        self.recording = RecordingState {
            available: self.recording.available,
            ..RecordingState::default()
        };
        self.poor_connection = false;
        self.settings.release_all();
        let icons = &mut self.icon_textures;
        icons.by_app.clear();
        icons.pending_uploads.clear();
        let gone = std::mem::take(&mut icons.textures).into_keys();
        self.hub_images.pending_releases.extend(gone);
    }

    /// Re-links [`AppEntry::icon_tex_id`] from [`Self::icon_textures`] after a catalog refresh.
    pub fn relink_app_icons(&mut self) {
        for entry in &mut self.apps.entries {
            if let Some(&tex_id) = self.icon_textures.by_app.get(&entry.name) {
                entry.icon_tex_id = Some(tex_id);
            }
        }
    }

    /// Marks every cached icon texture as needing re-upload (for example after WebGL context loss
    /// and restoration).
    pub fn invalidate_icon_uploads(&mut self) {
        self.icon_textures.epoch = self.icon_textures.epoch.saturating_add(1).max(1);
        self.icon_textures.pending_uploads.clear();
        for (&tex_id, icon) in &mut self.icon_textures.textures {
            icon.uploaded_epoch = 0;
            self.icon_textures.pending_uploads.push(tex_id);
        }
    }

    /// Has every picture sent once more, to a graphics card that has none of them.
    pub fn send_pictures_again(&mut self) {
        self.invalidate_icon_uploads();
        let images = &mut self.hub_images;
        images.epoch = images.epoch.saturating_add(1).max(1);
        images.pending_releases.clear();
        images.pending_uploads = images.textures.keys().copied().collect();
        images.pending_uploads.sort_unstable();
        for image in images.textures.values_mut() {
            image.uploaded_epoch = 0;
        }
    }

    /// Drains queued icon textures into [`UiTextureUpload::Full`] records for GPU upload.
    pub fn drain_pending_icon_uploads(&mut self) -> Vec<UiTextureUpload> {
        let pending = std::mem::take(&mut self.icon_textures.pending_uploads);
        let epoch = self.icon_textures.epoch.max(1);
        let mut uploads = Vec::with_capacity(pending.len());
        for tex_id in pending {
            if let Some(icon) = self.icon_textures.textures.get_mut(&tex_id) {
                let expected_len = (icon.width as usize)
                    .saturating_mul(icon.height as usize)
                    .saturating_mul(4);
                if icon.width > 0 && icon.height > 0 && icon.rgba.len() == expected_len {
                    icon.uploaded_epoch = epoch;
                    uploads.push(UiTextureUpload::Full {
                        id: tex_id,
                        width: icon.width,
                        height: icon.height,
                        format: UiTextureFormat::Rgba8,
                        pixels: icon.rgba.clone(),
                    });
                }
            }
        }
        uploads
    }

    /// Registers a decoded straight-alpha RGBA8 logo thumbnail for SealSkin application `app_id`,
    /// queuing a [`UiTextureUpload::Full`] upload for GPU canvases and retaining the RGBA8 buffer
    /// as a CPU fallback thumbnail for [`crate::runtime::SelkiesUi::draw_cpu`].
    pub fn set_hub_app_logo(
        &mut self,
        app_id: &str,
        width: u32,
        height: u32,
        rgba_pixels: Vec<u8>,
    ) -> u32 {
        let tex_id = if let Some(&existing) = self.hub_images.app_logos.get(app_id) {
            existing
        } else {
            let assigned = self.hub_images.next_tex_id.max(HUB_IMAGE_TEX_ID_BASE);
            self.hub_images.next_tex_id = assigned.saturating_add(1);
            self.hub_images
                .app_logos
                .insert(app_id.to_owned(), assigned);
            assigned
        };
        self.hub_images.pending_releases.retain(|&id| id != tex_id);
        self.hub_images.textures.insert(
            tex_id,
            UploadedIcon {
                width,
                height,
                rgba: rgba_pixels,
                uploaded_epoch: 0,
            },
        );
        if !self.hub_images.pending_uploads.contains(&tex_id) {
            self.hub_images.pending_uploads.push(tex_id);
        }
        tex_id
    }

    /// Registers a decoded straight-alpha RGBA8 live desktop preview screenshot for running
    /// SealSkin session `session_id`, queuing a [`UiTextureUpload::Full`] upload for GPU canvases
    /// and retaining the RGBA8 buffer as a CPU fallback thumbnail.
    pub fn set_hub_session_preview(
        &mut self,
        session_id: &str,
        width: u32,
        height: u32,
        rgba_pixels: Vec<u8>,
    ) -> u32 {
        let tex_id = if let Some(&existing) = self.hub_images.session_previews.get(session_id) {
            existing
        } else {
            let assigned = self.hub_images.next_tex_id.max(HUB_IMAGE_TEX_ID_BASE);
            self.hub_images.next_tex_id = assigned.saturating_add(1);
            self.hub_images
                .session_previews
                .insert(session_id.to_owned(), assigned);
            assigned
        };
        self.hub_images.pending_releases.retain(|&id| id != tex_id);
        self.hub_images.textures.insert(
            tex_id,
            UploadedIcon {
                width,
                height,
                rgba: rgba_pixels,
                uploaded_epoch: 0,
            },
        );
        if !self.hub_images.pending_uploads.contains(&tex_id) {
            self.hub_images.pending_uploads.push(tex_id);
        }
        tex_id
    }

    /// Shows a picture of straight RGBA `pixels` for the camera of `who` in the room, in the texture
    /// of the one before.
    pub fn set_room_face(&mut self, who: &str, width: u32, height: u32, pixels: Vec<u8>) {
        let images = &mut self.hub_images;
        let Some(room) = self.room.as_deref_mut() else {
            return;
        };
        let Some(person) = room.people.iter_mut().find(|person| person.token == who) else {
            return;
        };
        let texture = person.face.map_or_else(
            || {
                let assigned = images.next_tex_id.max(HUB_IMAGE_TEX_ID_BASE);
                images.next_tex_id = assigned.saturating_add(1);
                assigned
            },
            |(texture, _)| texture,
        );
        person.face = Some((texture, [width, height]));
        images.textures.insert(
            texture,
            UploadedIcon {
                width,
                height,
                rgba: pixels,
                uploaded_epoch: 0,
            },
        );
        if !images.pending_uploads.contains(&texture) {
            images.pending_uploads.push(texture);
        }
    }

    /// Takes the people of the room as they are now; whose camera is off or who is gone has no picture
    /// any more.
    pub fn set_room_people(&mut self, people: Vec<RoomPerson>) {
        let Some(room) = self.room.as_deref_mut() else {
            return;
        };
        let before = std::mem::replace(&mut room.people, people);
        for old in before {
            let now = room
                .people
                .iter_mut()
                .find(|person| person.token == old.token);
            match (now, old.face) {
                (Some(now), face) if now.camera => (now.face, now.speaks) = (face, old.speaks),
                (now, face) => {
                    if let Some(now) = now {
                        now.speaks = old.speaks && now.mic;
                    }
                    let Some((texture, _)) = face else {
                        continue;
                    };
                    self.hub_images.textures.remove(&texture);
                    self.hub_images.pending_uploads.retain(|&id| id != texture);
                    self.hub_images.pending_releases.push(texture);
                }
            }
        }
    }

    /// Forgets the room, with the pictures of everybody in it.
    pub fn leave_room(&mut self) {
        self.keep_room_logos(&BTreeSet::new());
        self.set_room_people(Vec::new());
        self.room = None;
        for field in [crate::room::LINE, crate::room::NAME] {
            self.set_text(field, "");
        }
    }

    /// Forgets the logos of the applications of a room but for those `listed` ([`crate::room::logo_of`]).
    pub fn keep_room_logos(&mut self, listed: &BTreeSet<String>) {
        let images = &mut self.hub_images;
        let mut gone = Vec::new();
        images.app_logos.retain(|id, texture| {
            let stays = !crate::room::is_logo(id) || listed.contains(id);
            if !stays {
                gone.push(*texture);
            }
            stays
        });
        for texture in gone {
            images.textures.remove(&texture);
            images.pending_uploads.retain(|&id| id != texture);
            images.pending_releases.push(texture);
        }
    }

    /// Removes the cached desktop preview texture for `session_id` and schedules GPU release.
    pub fn remove_hub_session_preview(&mut self, session_id: &str) {
        if let Some(tex_id) = self.hub_images.session_previews.remove(session_id) {
            self.hub_images.textures.remove(&tex_id);
            self.hub_images.pending_uploads.retain(|&id| id != tex_id);
            if !self.hub_images.pending_releases.contains(&tex_id) {
                self.hub_images.pending_releases.push(tex_id);
            }
        }
    }

    /// Returns the valid `(texture_id, image)` pair for SealSkin application `app_id`, if cached.
    pub fn hub_app_logo(&self, app_id: &str) -> Option<(u32, &UploadedIcon)> {
        let &tex_id = self.hub_images.app_logos.get(app_id)?;
        let img = self.hub_images.textures.get(&tex_id)?;
        let expected = (img.width as usize)
            .saturating_mul(img.height as usize)
            .saturating_mul(4);
        (img.width > 0 && img.height > 0 && img.rgba.len() == expected).then_some((tex_id, img))
    }

    /// Returns the valid `(texture_id, image)` pair for running session `session_id`, if cached.
    pub fn hub_session_preview(&self, session_id: &str) -> Option<(u32, &UploadedIcon)> {
        let &tex_id = self.hub_images.session_previews.get(session_id)?;
        let img = self.hub_images.textures.get(&tex_id)?;
        let expected = (img.width as usize)
            .saturating_mul(img.height as usize)
            .saturating_mul(4);
        (img.width > 0 && img.height > 0 && img.rgba.len() == expected).then_some((tex_id, img))
    }

    /// Drains queued Hub logo and session screenshot textures into [`UiTextureUpload::Full`]
    /// records for the active GPU frame.
    pub fn drain_pending_hub_image_uploads(&mut self) -> Vec<UiTextureUpload> {
        let pending = std::mem::take(&mut self.hub_images.pending_uploads);
        let epoch = self.hub_images.epoch.max(1);
        let mut uploads = Vec::with_capacity(pending.len());
        for tex_id in pending {
            if let Some(img) = self.hub_images.textures.get_mut(&tex_id) {
                let expected_len = (img.width as usize)
                    .saturating_mul(img.height as usize)
                    .saturating_mul(4);
                if img.width > 0 && img.height > 0 && img.rgba.len() == expected_len {
                    img.uploaded_epoch = epoch;
                    uploads.push(UiTextureUpload::Full {
                        id: tex_id,
                        width: img.width,
                        height: img.height,
                        format: UiTextureFormat::Rgba8,
                        pixels: img.rgba.clone(),
                    });
                }
            }
        }
        uploads
    }

    /// Drains released Hub texture identifiers so the GPU backend can free deleted screenshots.
    pub fn drain_pending_hub_image_releases(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.hub_images.pending_releases)
    }

    /// Moves the hub's coming and going, and the zoom between it and a session, on by `dt_ms`, and
    /// returns whether either still moves.
    pub fn tick_hub_springs(&mut self, dt_ms: u32, is_gpu: bool) -> bool {
        let dt = dt_ms as f32;
        let mut moving = false;
        moving |= self.hub_transition.tick(dt, is_gpu);
        moving |= self.hub.transition.tick(dt_ms, is_gpu);
        is_gpu && moving
    }

    /// Returns the application title advertised by the server's `ui_title` setting, or
    /// `"Selkies"` when unset or blank.
    pub fn app_title(&self) -> &str {
        self.settings
            .server_setting("ui_title")
            .and_then(|s| s.value.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Selkies")
    }

    /// Returns whether the brand logo should be shown in the sidebar header (`ui_show_logo`).
    pub fn show_logo(&self) -> bool {
        self.settings
            .server_setting("ui_show_logo")
            .and_then(|s| s.value.as_bool())
            .unwrap_or(true)
    }

    /// Returns `true` when `key` is unlocked and exposes more than one selectable value.
    pub fn is_setting_visible(&self, key: &str) -> bool {
        self.settings
            .server_setting(key)
            .is_none_or(ServerSettingState::is_renderable)
    }

    /// Computes all UI visibility and capability flags mirroring Selkies'
    /// `computeRenderableSettings`.
    pub fn renderable(&self) -> RenderableFlags {
        let shown = |key: &str| {
            self.settings
                .server_setting(key)
                .is_none_or(|s| s.value != Value::Bool(false))
        };
        let enabled_explicit = |key: &str| {
            self.settings
                .server_setting(key)
                .is_some_and(|s| s.value == Value::Bool(true))
        };
        let setting_ok = |key: &str| self.is_setting_visible(key);

        let transfers = self
            .settings
            .server_setting("file_transfers")
            .and_then(|s| s.value.as_array());
        let file_upload =
            transfers.is_none_or(|arr| arr.iter().any(|v| v.as_str() == Some("upload")));
        let file_download =
            transfers.is_none_or(|arr| arr.iter().any(|v| v.as_str() == Some("download")));

        RenderableFlags {
            video_settings: shown("ui_sidebar_show_video_settings"),
            audio_settings: shown("ui_sidebar_show_audio_settings"),
            screen_settings: shown("ui_sidebar_show_screen_settings"),
            stats: shown("ui_sidebar_show_stats"),
            clipboard: shown("ui_sidebar_show_clipboard")
                && shown("clipboard_enabled")
                && shown("enable_clipboard"),
            host_gamepads: shown("gamepads_available"),
            host_webcam: shown("webcam_available"),
            files: shown("ui_sidebar_show_files"),
            file_upload,
            file_download,
            apps: shown("ui_sidebar_show_apps"),
            sharing: shown("ui_sidebar_show_sharing") && shown("enable_sharing"),
            enable_shared: shown("enable_shared"),
            enable_player2: shown("enable_player2"),
            enable_player3: shown("enable_player3"),
            enable_player4: shown("enable_player4"),
            fullscreen: shown("ui_sidebar_show_fullscreen"),
            gaming_mode: shown("ui_sidebar_show_gaming_mode"),
            soft_buttons: shown("ui_sidebar_show_soft_buttons"),
            trackpad: shown("ui_sidebar_show_trackpad"),
            keyboard_button: shown("ui_sidebar_show_keyboard_button"),
            core_buttons: shown("ui_show_core_buttons"),
            shortcuts: shown("ui_sidebar_show_shortcuts"),
            gamepads: shown("ui_sidebar_show_gamepads"),
            chrome: shown("ui_show_sidebar"),
            media: shown("media_player"),
            machine: enabled_explicit("vm_controls"),
            pelorus: self.pelorus_enabled || enabled_explicit("pelorus"),
            second_screen: enabled_explicit("second_screen"),
            enable_dual_mode: enabled_explicit("enable_dual_mode"),
            enable_rate_control: shown("enable_rate_control"),
            recording: self.snapshot.capabilities.supports_recording
                && enabled_explicit("enable_recording"),
            video_toggle: true,
            audio_toggle: shown("enable_audio") && setting_ok("audio_enabled"),
            microphone_toggle: shown("enable_mic") && setting_ok("microphone_enabled"),
            webcam_toggle: shown("enable_webcam")
                && shown("ui_sidebar_show_webcam")
                && setting_ok("webcam_enabled"),
            gamepad_toggle: shown("enable_gamepad")
                && shown("gamepads_available")
                && setting_ok("gamepad_enabled"),
            is_secondary_display: self.is_secondary_display,
        }
    }

    /// Updates the live MPRIS media player state and pushes a `"Now Playing"` toast whenever an
    /// active playing track changes to a new non-empty title.
    pub fn update_media_player(&mut self, next: Option<MediaPlayerInfo>) {
        self.media_player = next;
    }

    /// Inserts or updates a single button reading (`0.0..=1.0`) on the gamepad with `index`.
    pub fn upsert_gamepad_button(&mut self, index: u32, button: usize, value: f32) {
        if button >= 16 {
            return;
        }
        let clamped = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Some(pad) = self.live_gamepads.iter_mut().find(|p| p.index == index) {
            pad.buttons[button] = clamped;
        } else {
            let mut pad = GamepadSnapshot {
                index,
                name: format!("Controller {}", index + 1),
                ..Default::default()
            };
            pad.buttons[button] = clamped;
            self.live_gamepads.push(pad);
            self.live_gamepads.sort_by_key(|p| p.index);
        }
    }

    /// Inserts or updates a single analog axis reading (`-1.0..=1.0`) on the gamepad with `index`.
    pub fn upsert_gamepad_axis(&mut self, index: u32, axis: usize, value: f32) {
        if axis >= 4 {
            return;
        }
        let clamped = if value.is_finite() {
            value.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        if let Some(pad) = self.live_gamepads.iter_mut().find(|p| p.index == index) {
            pad.axes[axis] = clamped;
        } else {
            let mut pad = GamepadSnapshot {
                index,
                name: format!("Controller {}", index + 1),
                ..Default::default()
            };
            pad.axes[axis] = clamped;
            self.live_gamepads.push(pad);
            self.live_gamepads.sort_by_key(|p| p.index);
        }
    }

    /// Replaces the entire live gamepad list, keeping entries sorted by controller index.
    ///
    /// Returns `true` when the snapshot list changed so callers can redraw the gamepad preview
    /// only on actual input updates.
    pub fn replace_gamepads(&mut self, mut pads: Vec<GamepadSnapshot>) -> bool {
        pads.sort_by_key(|p| p.index);
        if self.live_gamepads == pads {
            return false;
        }
        self.live_gamepads = pads;
        true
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
        if admitted == UiShellId::Classic && self.active_shell != UiShellId::Classic {
            self.previous_standard_shell = Some(self.active_shell);
        }
        self.active_shell = admitted;
        self.snapshot.active_shell = admitted;
        true
    }

    /// Returns the standard shell to switch back to when leaving [`UiShellId::Classic`],
    /// preferring the last non-classic shell used before entering Classic.
    pub fn exit_classic_target(&self) -> Option<UiShellId> {
        if !self.shell_policy.can_switch() {
            return None;
        }
        let allowed = self.shell_policy.normalized().allowed;
        if let Some(prev) = self.previous_standard_shell
            && prev != UiShellId::Classic
            && allowed.contains(&prev)
        {
            return Some(prev);
        }
        allowed.into_iter().find(|&s| s != UiShellId::Classic)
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

    /// Returns `true` when the native desktop grab/release hotkey selector should be shown.
    ///
    /// Strictly gated on native non-mobile capabilities and server lock visibility so web and
    /// mobile layouts remain unchanged.
    pub fn show_grab_shortcut_selector(&self) -> bool {
        self.snapshot.capabilities.is_native
            && !self.snapshot.capabilities.is_mobile
            && self.is_setting_visible("grab_shortcut")
    }

    /// Returns `true` when `preset` matches the active [`UiState::grab_shortcut`] chord
    /// case-insensitively.
    pub fn is_grab_shortcut_preset_active(&self, preset: &str) -> bool {
        self.grab_shortcut.trim().eq_ignore_ascii_case(preset)
    }

    /// Returns `true` when [`UiState::grab_shortcut`] holds a non-empty user-defined chord outside
    /// [`GRAB_SHORTCUT_PRESETS`].
    pub fn is_custom_grab_shortcut(&self) -> bool {
        let trimmed = self.grab_shortcut.trim();
        !trimmed.is_empty()
            && !GRAB_SHORTCUT_PRESETS
                .iter()
                .any(|&preset| preset.eq_ignore_ascii_case(trimmed))
    }

    /// Updates [`UiState::grab_shortcut`] and client overrides unless locked by server policy,
    /// returning the outbound [`UiCommand::SetSetting`] command.
    pub fn set_grab_shortcut(&mut self, shortcut: &str) -> Option<UiCommand> {
        let trimmed = shortcut.trim();
        if trimmed.is_empty()
            || self
                .settings
                .server_setting("grab_shortcut")
                .is_some_and(|s| s.locked)
        {
            return None;
        }
        trimmed.clone_into(&mut self.grab_shortcut);
        let value = json!(trimmed);
        self.settings
            .set_client_override("grab_shortcut", value.clone(), true);
        Some(UiCommand::SetSetting {
            key: "grab_shortcut".to_owned(),
            value,
        })
    }

    /// Updates a named setting in [`UiState::settings`], synchronizing mirrored state fields such
    /// as [`UiState::grab_shortcut`], and returns [`UiCommand::SetSetting`] unless locked.
    pub fn set_setting(&mut self, key: &str, value: Value) -> Option<UiCommand> {
        if self.settings.server_setting(key).is_some_and(|s| s.locked) {
            return None;
        }
        if key == "grab_shortcut" {
            let shortcut = value.as_str()?;
            return self.set_grab_shortcut(shortcut);
        }
        self.settings.set_client_override(key, value.clone(), true);
        Some(UiCommand::SetSetting {
            key: key.to_owned(),
            value,
        })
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

    /// The stream's figures and settings, to hand to who looks for a fault. Neither the address nor
    /// a name, a file, or what is on the clipboard is in it.
    pub fn diagnostics(&self) -> Value {
        const PRIVATE: [&str; 3] = ["token", "password", "ui_title"];
        let settings: serde_json::Map<String, Value> = self
            .settings
            .server_settings()
            .filter(|(key, _)| !PRIVATE.iter().any(|word| key.contains(word)))
            .map(|(key, held)| {
                (
                    key.clone(),
                    self.settings
                        .client_override(key)
                        .unwrap_or(&held.value)
                        .clone(),
                )
            })
            .collect();
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "status": self.snapshot.status,
            "transport": self.snapshot.transport,
            "device": self.device,
            "stream": self.stream_info,
            "telemetry": self.snapshot.telemetry,
            "settings": settings,
        })
    }

    /// Appends a transient toast notification and returns its assigned identifier.
    pub fn push_toast(
        &mut self,
        level: ToastLevel,
        message: impl Into<String>,
        ttl_ms: u32,
    ) -> u64 {
        self.toasts_made += 1;
        let next_id = self.toasts_made;
        self.toasts.push(Toast {
            id: next_id,
            level,
            message: message.into(),
            ttl_ms,
            offer: None,
            about: String::new(),
        });
        // A server that sends notices without end shows the last few, beside what is so.
        let passing = |toast: &Toast| toast.about.is_empty();
        let mut over = self.toasts.len().saturating_sub(MOST_TOASTS);
        self.toasts.retain(|toast| {
            let goes = over > 0 && passing(toast) && toast.id != next_id;
            over -= usize::from(goes);
            !goes
        });
        next_id
    }

    /// Shows a notice with a button called by the string `name` that does `command`.
    pub fn push_offer(&mut self, message: impl Into<String>, name: &str, command: UiCommand) {
        let id = self.push_toast(ToastLevel::Info, message, 20_000);
        if let Some(toast) = self.toasts.iter_mut().find(|toast| toast.id == id) {
            toast.offer = Some((name.to_owned(), command));
        }
    }

    /// Says over the picture that the connection is lost and opened again, for as long as that is
    /// so: the last picture stands meanwhile.
    pub fn say_lost(&mut self, lost: bool) {
        self.say_while("lost", lost.then_some("client.lost"), None);
    }

    /// Says the string `key` for as long as what it is `about` is so, which ends with none, and
    /// what can be done: the key of the button's name, and what it does.
    pub fn say_while(&mut self, about: &str, key: Option<&str>, offer: Option<(&str, UiCommand)>) {
        let words = key.map(|key| self.translator().t(key).to_owned());
        self.toasts.retain(|toast| toast.about != about);
        if let Some(words) = words {
            self.stand(about, ToastLevel::Warn, words, offer);
        }
    }

    /// Says how far what is under way is, the [`DOWNLOADS`] or the [`UPLOADS`], in the place where that
    /// was said before, until `words` are none.
    pub fn say_moving(&mut self, about: &str, words: Option<String>) {
        let Some(words) = words else {
            self.toasts.retain(|toast| toast.about != about);
            return;
        };
        match (self.toasts.iter_mut()).find(|toast| toast.about == about) {
            Some(toast) => toast.message = words,
            None => self.stand(about, ToastLevel::Info, words, None),
        }
    }

    /// Puts up the one notice there is `about` something, which stays until that is over.
    fn stand(
        &mut self,
        about: &str,
        level: ToastLevel,
        words: String,
        offer: Option<(&str, UiCommand)>,
    ) {
        self.toasts.retain(|toast| toast.about != about);
        let id = self.push_toast(level, words, STAYS);
        if let Some(toast) = self.toasts.iter_mut().find(|toast| toast.id == id) {
            about.clone_into(&mut toast.about);
            toast.offer = offer.map(|(name, command)| (name.to_owned(), command));
        }
    }

    /// Says that WebRTC cannot reach the server from this network, until a session is there again
    /// ([`Self::say_lost`]): with a button that has the server stream over WebSockets where this
    /// client may have it, and who can help where it may not.
    pub fn say_blocked(&mut self, leave: bool) {
        let translator = self.translator();
        let title = translator.t("notifications.webrtcFailedTitle");
        let (words, offer) = if leave {
            let command = UiCommand::SetSetting {
                key: "leave_webrtc".to_owned(),
                value: Value::Bool(true),
            };
            let button = "notifications.switchToWebsockets";
            (title.to_owned(), Some((button, command)))
        } else {
            let help = translator.t("notifications.webrtcFailedNoSwitch");
            (format!("{title}. {help}"), None)
        };
        self.stand("lost", ToastLevel::Error, words, offer);
    }

    /// Has `delta_ms` pass for the notices up to the one `newest`, and takes away those whose time is
    /// over.
    pub fn tick_toasts(&mut self, delta_ms: u32, newest: u64) {
        self.toasts.retain_mut(|toast| {
            if toast.id <= newest {
                toast.ttl_ms = toast.ttl_ms.saturating_sub(delta_ms);
            }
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
    fn a_transport_the_server_does_not_offer_is_told_from_one_that_failed() {
        let in_use = |picked: &str, carries: &str, mode: &str| TransportUse {
            picked: picked.to_owned(),
            carries: carries.to_owned(),
            fell_back: false,
            mode: mode.to_owned(),
        };
        assert!(in_use("webtransport", "websockets", "websockets").is_not_offered());
        assert!(!in_use("websockets", "websockets", "webtransport").is_not_offered());
        assert!(!in_use("webtransport", "websockets", "webtransport").is_not_offered());
    }

    #[test]
    fn a_lost_connection_is_said_until_it_is_back() {
        let mut state = UiState::new();
        state.push_toast(ToastLevel::Info, "other", 3_000);
        state.say_lost(true);
        state.say_lost(true);
        state.tick_toasts(3_600_000, u64::MAX);
        assert_eq!(state.toasts.len(), 1, "once, and after an hour still");
        state.push_toast(ToastLevel::Info, "other", 3_000);
        state.say_lost(false);
        assert_eq!(state.toasts.len(), 1, "the other one stays its time");
        assert_eq!(state.toasts[0].message, "other");
    }

    #[test]
    fn how_far_a_download_is_stands_in_one_place_until_it_is_there() {
        let mut state = UiState::new();
        state.say_moving(DOWNLOADS, Some("10%".to_owned()));
        state.push_toast(ToastLevel::Info, "other", 3_000);
        state.say_moving(DOWNLOADS, Some("20%".to_owned()));
        state.say_moving(UPLOADS, None);
        state.tick_toasts(2_000, u64::MAX);
        let words = |state: &UiState| {
            let toasts = state.toasts.iter();
            toasts
                .map(|toast| toast.message.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(words(&state), ["20%", "other"]);
        state.tick_toasts(3_600_000, u64::MAX);
        assert_eq!(words(&state), ["20%"]);
        state.say_moving(DOWNLOADS, None);
        assert!(state.toasts.is_empty());
    }

    #[test]
    fn a_blocked_webrtc_is_said_with_the_way_out_until_a_session_is_there() {
        for leave in [true, false] {
            let mut state = UiState::new();
            state.say_lost(true);
            state.say_blocked(leave);
            state.tick_toasts(3_600_000, u64::MAX);
            let toast = state.toasts.last().expect("a notice");
            assert_eq!(toast.level, ToastLevel::Error);
            assert_eq!(toast.offer.is_some(), leave);
            assert!(!toast.message.contains("notifications."), "it is in words");
            state.say_lost(false);
            assert!(state.toasts.is_empty());
        }
    }

    #[test]
    fn telemetry_history_ring_buffer_caps_at_600_and_builds_transport_tiles() {
        let mut history = TelemetryHistory::new();
        assert_eq!(history.capacity(), TELEMETRY_HISTORY_CAPACITY);
        assert!(history.is_empty());

        for idx in 0..650_u64 {
            history.push(TelemetrySample {
                timestamp_ms: idx * 1000,
                fps: 60.0,
                encoded_fps: None,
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
        state.tick_toasts(1000, u64::MAX);
        assert_eq!(state.toasts.len(), 1);
        state.tick_toasts(2000, u64::MAX);
        assert!(state.toasts.is_empty());
    }

    #[test]
    fn app_title_renderable_flags_and_allowed_lists_follow_server_settings() {
        let mut state = UiState::new();
        assert_eq!(state.app_title(), "Selkies");

        state.settings.set_server_setting(
            "ui_title",
            ServerSettingState {
                value: json!("  Studio Workstation  "),
                ..Default::default()
            },
        );
        assert_eq!(state.app_title(), "Studio Workstation");

        // Recording must stay false until server explicitly advertises enable_recording=true.
        state.snapshot.capabilities = ClientCapabilities::web();
        assert!(!state.renderable().recording);
        state.settings.set_server_setting(
            "enable_recording",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        assert!(state.renderable().recording);
        state.snapshot.capabilities.supports_recording = false;
        assert!(!state.renderable().recording);

        // File transfer directions and locked visibility checks.
        state.settings.set_server_setting(
            "file_transfers",
            ServerSettingState {
                value: json!(["download"]),
                ..Default::default()
            },
        );
        let flags = state.renderable();
        assert!(!flags.file_upload);
        assert!(flags.file_download);

        state.settings.set_server_setting(
            "video_crf",
            ServerSettingState {
                value: json!(25),
                min: Some(25.0),
                max: Some(25.0),
                ..Default::default()
            },
        );
        assert!(!state.is_setting_visible("video_crf"));
    }

    #[test]
    fn live_gamepads_clamp_inputs_and_stay_sorted() {
        let mut state = UiState::new();
        // Live gamepad updates clamp ranges and stay sorted by index.
        state.upsert_gamepad_button(1, 0, 1.5);
        state.upsert_gamepad_axis(0, 0, -2.0);
        state.upsert_gamepad_axis(0, 1, 0.75);
        assert_eq!(state.live_gamepads.len(), 2);
        assert_eq!(state.live_gamepads[0].index, 0);
        assert_eq!(state.live_gamepads[0].axes[0], -1.0);
        assert_eq!(state.live_gamepads[0].axes[1], 0.75);
        assert_eq!(state.live_gamepads[1].index, 1);
        assert_eq!(state.live_gamepads[1].buttons[0], 1.0);
    }

    #[test]
    fn gpu_motion_springs_animate_and_settle_while_cpu_snaps_instantly() {
        let mut motion = UiMotion::default();
        motion.open_spring.set_target(1.0);
        motion.set_toggle_target("audio_enabled", true);
        motion.set_hovered(Some("btn:test"));

        // GPU mode advances smoothly over multiple frames and settles to zero-poll false.
        assert!(motion.tick(16, true, false));
        assert!(motion.open_spring.current > 0.0 && motion.open_spring.current < 1.0);
        assert!(motion.toggle_value("audio_enabled", true) > 0.0);
        assert!(motion.hover_value("btn:test") > 0.0);

        let mut steps = 0_u32;
        while motion.tick(16, true, false) && steps < 240 {
            steps += 1;
        }
        assert!(!motion.tick(16, true, false));
        assert!((motion.open_spring.current - 1.0).abs() < 0.01);

        // CPU mode snaps instantly on the first tick and never requests another frame.
        motion.open_spring.set_target(0.0);
        motion.set_toggle_target("audio_enabled", false);
        assert!(!motion.tick(16, false, false));
        assert_eq!(motion.open_spring.current, 0.0);
        assert_eq!(motion.toggle_value("audio_enabled", false), 0.0);
    }

    #[test]
    fn activator_edge_snapping_and_safe_clamp_handle_all_edges_and_extremes() {
        assert!(ActivatorState::is_vertical_edge(ActivatorEdge::Left));
        assert!(ActivatorState::is_vertical_edge(ActivatorEdge::Right));
        assert!(!ActivatorState::is_vertical_edge(ActivatorEdge::Top));
        assert!(!ActivatorState::is_vertical_edge(ActivatorEdge::Bottom));
        assert!(!ActivatorState::is_vertical_edge(ActivatorEdge::Free));

        assert_eq!(clamp_f32(5.0, 10.0, 2.0), 10.0);
        assert_eq!(clamp_f32(f32::NAN, 1.0, 5.0), 1.0);
        assert_eq!(clamp_f32(f32::INFINITY, 1.0, 5.0), 5.0);
        assert_eq!(clamp_f32(f32::NEG_INFINITY, 1.0, 5.0), 1.0);
    }

    #[test]
    fn grab_shortcut_defaults_syncs_and_gates_by_capabilities() {
        let mut state = UiState::new();
        assert_eq!(state.grab_shortcut, DEFAULT_GRAB_SHORTCUT);
        assert_eq!(state.grab_shortcut, "Ctrl+Alt+G");
        assert!(state.is_grab_shortcut_preset_active("Ctrl+Alt+G"));
        assert!(!state.is_custom_grab_shortcut());

        // Hidden on web and mobile; shown on desktop native.
        state.snapshot.capabilities = ClientCapabilities::web();
        assert!(!state.show_grab_shortcut_selector());
        state.snapshot.capabilities = ClientCapabilities::mobile_native();
        assert!(!state.show_grab_shortcut_selector());
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        assert!(state.show_grab_shortcut_selector());

        // Local updates via set_setting synchronize grab_shortcut and emit SetSetting.
        let cmd = state
            .set_setting("grab_shortcut", json!("Right Ctrl"))
            .expect("set_setting grab_shortcut");
        assert_eq!(state.grab_shortcut, "Right Ctrl");
        assert!(state.is_grab_shortcut_preset_active("Right Ctrl"));
        assert_eq!(
            cmd,
            UiCommand::SetSetting {
                key: "grab_shortcut".to_owned(),
                value: json!("Right Ctrl"),
            }
        );

        // Custom user-bound chord is preserved and annotated cleanly.
        let custom_cmd = state
            .set_setting("grab_shortcut", json!("Ctrl+Alt+F12"))
            .expect("custom grab shortcut");
        assert_eq!(state.grab_shortcut, "Ctrl+Alt+F12");
        assert!(state.is_custom_grab_shortcut());
        assert_eq!(
            custom_cmd,
            UiCommand::SetSetting {
                key: "grab_shortcut".to_owned(),
                value: json!("Ctrl+Alt+F12"),
            }
        );
    }
}
