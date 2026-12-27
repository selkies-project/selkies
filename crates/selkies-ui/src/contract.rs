/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shared, platform-agnostic UI contracts exchanged between Selkies Rust UI shells and their host
//! runtimes (`selkies-web-core` over WebAssembly or `selkies-client-core` on native targets).
//!
//! All types here depend only on `std`, `serde`, and `serde_json` so both native builds and
//! `wasm32` builds compile the same wire and ABI definitions without pulling in platform APIs.
//!
//! Host-to-UI state flows as [`SessionSnapshot`] values carrying connection state, telemetry,
//! capabilities, viewer grants, and [`ShellPolicy`]. UI-to-host intent flows as typed
//! [`UiCommand`] messages. Seamless mode exchanges remote window metadata through
//! [`SeamlessWindowEvent`] and drives remote window actions through [`WmAction`].

use std::fmt;

use serde::{Deserialize, Serialize};

/// ABI version shared between Selkies UI shells and their host bridges.
///
/// Hosts populate [`SessionSnapshot::abi_version`] with this constant so a version mismatch
/// between a bundled WebAssembly shell and a host page fails visibly rather than silently
/// misinterpreting fields.
pub const UI_ABI_VERSION: u32 = 1;

/// Identifier for one of the built-in pure-Rust UI shells.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiShellId {
    /// Minimalist, gaming-oriented quick-action shell.
    #[default]
    Pulse,
    /// Physical, high-contrast control deck shell.
    Tactile,
    /// Technical, dense telemetry and vector grid shell.
    Vector01,
    /// Translucent, ambient floating overlay shell.
    Aura,
}

impl UiShellId {
    /// Every built-in Rust UI shell in canonical display order.
    pub const ALL: [UiShellId; 4] = [
        UiShellId::Pulse,
        UiShellId::Tactile,
        UiShellId::Vector01,
        UiShellId::Aura,
    ];

    /// Canonical lowercase identifier used in configuration and wire messages.
    pub const fn as_str(self) -> &'static str {
        match self {
            UiShellId::Pulse => "pulse",
            UiShellId::Tactile => "tactile",
            UiShellId::Vector01 => "vector01",
            UiShellId::Aura => "aura",
        }
    }

    /// Parses a shell identifier case-insensitively after trimming surrounding ASCII whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("pulse") {
            Some(UiShellId::Pulse)
        } else if trimmed.eq_ignore_ascii_case("tactile") {
            Some(UiShellId::Tactile)
        } else if trimmed.eq_ignore_ascii_case("vector01") {
            Some(UiShellId::Vector01)
        } else if trimmed.eq_ignore_ascii_case("aura") {
            Some(UiShellId::Aura)
        } else {
            None
        }
    }
}

impl fmt::Display for UiShellId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deployment policy governing which Rust UI shells a session may activate and switch between.
///
/// There is no hot-swapping between the legacy `selkies-dashboard` web client and the Rust
/// `selkies-ui` engine: a session boots into one engine or the other. `ShellPolicy` governs live
/// switching solely among allowed Rust shells inside `selkies-ui`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShellPolicy {
    /// Shell selected when the session starts or when a requested shell is not allowed.
    pub default_shell: UiShellId,
    /// Ordered allow-list of Rust shells permitted for this session.
    pub allowed: Vec<UiShellId>,
}

impl Default for ShellPolicy {
    fn default() -> Self {
        Self::allow_all(UiShellId::default())
    }
}

impl ShellPolicy {
    /// Creates a policy permitting every built-in Rust shell with `default_shell` active first.
    pub fn allow_all(default_shell: UiShellId) -> Self {
        Self {
            default_shell,
            allowed: UiShellId::ALL.to_vec(),
        }
        .normalized()
    }

    /// Creates a single-shell policy that locks the session to `shell` and disables switching.
    pub fn locked(shell: UiShellId) -> Self {
        Self {
            default_shell: shell,
            allowed: vec![shell],
        }
    }

    /// Returns a normalized copy with duplicate entries removed and `default_shell` guaranteed to
    /// appear in `allowed`.
    ///
    /// When `allowed` is empty, the normalized list falls back to `[default_shell]` so the policy
    /// stays fail-closed. When `allowed` is non-empty and omits `default_shell`, `default_shell`
    /// is prepended so the fallback target is always admitted.
    pub fn normalized(&self) -> Self {
        let mut deduped = Vec::with_capacity(self.allowed.len().max(1));
        for &shell in &self.allowed {
            if !deduped.contains(&shell) {
                deduped.push(shell);
            }
        }
        if deduped.is_empty() {
            deduped.push(self.default_shell);
        } else if !deduped.contains(&self.default_shell) {
            deduped.insert(0, self.default_shell);
        }
        Self {
            default_shell: self.default_shell,
            allowed: deduped,
        }
    }

    /// Returns `true` only when more than one distinct Rust shell is allowed.
    ///
    /// A single allowed shell disables live shell switching in every UI shell and host bridge.
    pub fn can_switch(&self) -> bool {
        self.normalized().allowed.len() > 1
    }

    /// Admits `requested` when it appears in the normalized allow-list, or falls back to
    /// `default_shell`.
    pub fn admit(&self, requested: UiShellId) -> UiShellId {
        let policy = self.normalized();
        if policy.allowed.contains(&requested) {
            requested
        } else {
            policy.default_shell
        }
    }
}

/// Which subsystem currently owns keyboard, pointer, and gamepad input events.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputOwnership {
    /// Connection hub or launcher owns input before a stream is active.
    Hub,
    /// Remote desktop session receives input normally.
    #[default]
    Streaming,
    /// Pointer lock and raw relative input are active for gaming.
    GamingLock,
    /// On-screen UI overlay captures input and suppresses remote forwarding.
    OsdCaptured,
}

/// Surface presentation mode for the remote desktop stream.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    /// Single host window showing the full remote desktop frame.
    #[default]
    Windowed,
    /// Fullscreen host surface showing the full remote desktop frame.
    Fullscreen,
    /// Virtual-carved multi-window mode presenting remote windows as chromeless local surfaces.
    Seamless,
}

/// Active media and control transport between client and server.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum TransportKind {
    /// Single-port WebSocket transport (default Selkies transport).
    #[default]
    #[serde(rename = "websockets")]
    WebSockets,
    /// Opt-in peer-to-peer or TURN-relayed WebRTC transport.
    #[serde(rename = "webrtc")]
    WebRtc,
}

/// Authorization role assigned to the connected client by the server.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    /// Full session control over stream settings, files, recording, and input.
    #[default]
    Controller,
    /// Shared input access without administrative or destructive controls.
    Collaborator,
    /// Read-only viewer unless granted explicit input or gamepad permissions.
    Viewer,
}

/// Platform capabilities advertised by the host runtime to every UI shell.
///
/// Shells hide or disable controls whose backing capability is `false` so one UI codebase works
/// consistently across web browsers, desktop native clients, and mobile native clients.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClientCapabilities {
    /// `true` when running inside a native client binary rather than a browser tab.
    pub is_native: bool,
    /// `true` when running on a mobile touch platform (Android or iOS).
    pub is_mobile: bool,
    /// `true` when the host can present virtual-carved Seamless windows (false on web and mobile).
    pub supports_seamless: bool,
    /// `true` when the host can enumerate and span multiple local monitors.
    pub supports_multi_monitor: bool,
    /// `true` when the host includes the Sealskin connection hub.
    pub supports_sealskin_hub: bool,
    /// `true` when the host can scan pairing or connection QR codes via camera.
    pub supports_qr_scan: bool,
    /// `true` when the host exposes server-side or local stream recording controls.
    pub supports_recording: bool,
}

impl Default for ClientCapabilities {
    fn default() -> Self {
        Self::web()
    }
}

impl ClientCapabilities {
    /// Capability profile for the browser WebAssembly host over `selkies-web-core`.
    pub const fn web() -> Self {
        Self {
            is_native: false,
            is_mobile: false,
            supports_seamless: false,
            supports_multi_monitor: false,
            supports_sealskin_hub: false,
            supports_qr_scan: false,
            supports_recording: true,
        }
    }

    /// Capability profile for desktop native clients (Linux, Windows, and macOS).
    pub const fn desktop_native() -> Self {
        Self {
            is_native: true,
            is_mobile: false,
            supports_seamless: true,
            supports_multi_monitor: true,
            supports_sealskin_hub: true,
            supports_qr_scan: false,
            supports_recording: true,
        }
    }

    /// Capability profile for mobile native clients (Android and iOS).
    ///
    /// Mobile clients always omit Seamless mode (`supports_seamless == false`).
    pub const fn mobile_native() -> Self {
        Self {
            is_native: true,
            is_mobile: true,
            supports_seamless: false,
            supports_multi_monitor: false,
            supports_sealskin_hub: true,
            supports_qr_scan: true,
            supports_recording: true,
        }
    }

    /// Returns whether this host can enter `mode`.
    pub const fn allows_display_mode(self, mode: DisplayMode) -> bool {
        match mode {
            DisplayMode::Windowed | DisplayMode::Fullscreen => true,
            DisplayMode::Seamless => self.supports_seamless,
        }
    }
}

/// Precedence layer that determined a setting's effective value, ordered from highest to lowest.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingPrecedence {
    /// Locked by server policy; the client cannot override it.
    Locked,
    /// Explicitly chosen by the user on the client.
    ExplicitClient,
    /// Overridden by a server runtime configuration change.
    ServerOverride,
    /// Applied conditionally from a profile, device class, or environment rule.
    Conditional,
    /// Baseline server default when no higher layer applies.
    ServerDefault,
}

/// High-level lifecycle state of the streaming connection.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    /// No active connection to a Selkies server.
    #[default]
    Disconnected,
    /// Handshake or initial media negotiation is in progress.
    Connecting,
    /// Transport is up and streaming media and control messages.
    Connected,
    /// Transport dropped and the host is attempting to recover the session.
    Reconnecting,
    /// Connection failed and requires user intervention.
    Failed,
}

/// Per-viewer interactive grants issued by the session controller.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ViewerGrants {
    /// Whether the viewer is currently allowed to send pointer and keyboard input.
    pub input: bool,
    /// Whether the viewer is currently allowed to send gamepad input.
    pub pad: bool,
}

/// Live stream health metrics rendered by UI shells and HUD overlays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    /// Round-trip network latency in milliseconds.
    pub rtt_ms: f32,
    /// Inter-arrival network jitter in milliseconds.
    pub jitter_ms: f32,
    /// Average client video decode time per frame in milliseconds.
    pub decode_ms: f32,
    /// Current rendered frames per second.
    pub fps: f32,
    /// Current incoming video bitrate in kilobits per second.
    pub video_bitrate_kbps: u32,
    /// Current incoming audio bitrate in kilobits per second.
    pub audio_bitrate_kbps: u32,
    /// Observed packet loss percentage in `[0.0, 100.0]`.
    pub packet_loss_pct: f32,
    /// Current remote stream width in pixels.
    pub width: u32,
    /// Current remote stream height in pixels.
    pub height: u32,
}

/// Complete, serializable state snapshot published from the host runtime to a UI shell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Contract ABI version; always [`UI_ABI_VERSION`] for this crate.
    pub abi_version: u32,
    /// Current transport connection lifecycle status.
    pub status: ConnectionStatus,
    /// Active transport protocol.
    pub transport: TransportKind,
    /// Effective authorization role for this client.
    pub role: SessionRole,
    /// Currently active Rust UI shell.
    pub active_shell: UiShellId,
    /// Shell allow-list and default shell policy.
    pub shell_policy: ShellPolicy,
    /// Current surface presentation mode.
    pub display_mode: DisplayMode,
    /// Current input routing owner.
    pub input_ownership: InputOwnership,
    /// Host platform capabilities.
    pub capabilities: ClientCapabilities,
    /// Dynamic input and gamepad grants for viewer sessions.
    pub viewer_grants: ViewerGrants,
    /// Whether stream recording is currently active.
    pub recording_active: bool,
    /// Identifier of the currently applied quality preset, if any.
    pub active_preset: Option<String>,
    /// Latest stream performance metrics.
    pub telemetry: TelemetrySnapshot,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            abi_version: UI_ABI_VERSION,
            status: ConnectionStatus::Disconnected,
            transport: TransportKind::WebSockets,
            role: SessionRole::Controller,
            active_shell: UiShellId::default(),
            shell_policy: ShellPolicy::default(),
            display_mode: DisplayMode::Windowed,
            input_ownership: InputOwnership::Hub,
            capabilities: ClientCapabilities::web(),
            viewer_grants: ViewerGrants::default(),
            recording_active: false,
            active_preset: None,
            telemetry: TelemetrySnapshot::default(),
        }
    }
}

/// Media or peripheral stream toggleable from a UI shell.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    /// Remote desktop video stream.
    Video,
    /// Remote desktop audio playback stream.
    Audio,
    /// Client microphone uplink stream.
    Microphone,
    /// Client gamepad input forwarding.
    Gamepad,
    /// Bidirectional clipboard synchronization.
    Clipboard,
}

/// Typed command emitted by any UI shell back to its host runtime.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum UiCommand {
    /// Requests switching to another Rust shell permitted by [`ShellPolicy`].
    SwitchShell(UiShellId),
    /// Requests changing the display presentation mode.
    SetDisplayMode(DisplayMode),
    /// Requests applying a quality preset by its catalog identifier.
    ApplyPreset(String),
    /// Updates a named session setting with a JSON value.
    SetSetting {
        /// Canonical setting key.
        key: String,
        /// New JSON value for the setting.
        value: serde_json::Value,
    },
    /// Enables or disables a media or peripheral stream.
    ToggleStream {
        /// Stream to toggle.
        kind: StreamKind,
        /// Target enabled state.
        enabled: bool,
    },
    /// Starts (`true`) or stops (`false`) session recording.
    SetRecording(bool),
    /// Requests an input ownership transition.
    SetInputOwnership(InputOwnership),
    /// Sends a window management action to `selkies-wm` in Seamless mode.
    WmAction(WmAction),
    /// Disconnects the current streaming session.
    Disconnect,
    /// Sends an MPRIS media-player control action (`play`, `pause`, `next`, `previous`, `stop`,
    /// `seek`, `shuffle`, `repeat`, or `volume`).
    MediaControl {
        /// Media action verb forwarded to the host media bridge.
        action: String,
        /// Optional action parameter (such as seek seconds or volume level).
        value: Option<serde_json::Value>,
    },
    /// Launches a secondary display window placed relative to the primary display.
    LaunchSecondDisplay {
        /// Placement direction (`"up"`, `"down"`, `"left"`, `"right"`, or `"auto"`).
        direction: String,
    },
    /// Shows (`true`) or hides (`false`) the on-screen touch gamepad overlay.
    SetTouchGamepad(bool),
    /// Enables (`true`) or disables (`false`) gamepad haptic rumble forwarding.
    SetGamepadRumble(bool),
    /// Requests a directory listing from the server file manager for `path`.
    BrowseFiles {
        /// Remote directory path to browse.
        path: String,
    },
    /// Requests downloading the remote file at `path`.
    DownloadFile {
        /// Remote file path to download.
        path: String,
    },
    /// Requests downloading the remote directory at `path` as a ZIP archive.
    DownloadFolder {
        /// Remote directory path to archive and download.
        path: String,
    },
    /// Requests creating a new directory at `path` in the remote file manager.
    CreateFolder {
        /// Full remote path of the directory to create.
        path: String,
    },
    /// Triggers the host file upload flow into the remote session's default directory.
    UploadFile,
    /// Triggers the host file upload flow targeting a specific remote `directory`.
    UploadFileTo {
        /// Destination remote directory path for uploaded files.
        directory: String,
    },
    /// Sends an application catalog operation (`refresh`, `launch`, `install`, `remove`,
    /// `update`, `cancel`, or `clear`).
    AppsAction {
        /// Application lifecycle operation name.
        op: String,
        /// Target application identifier, when applicable.
        app: Option<String>,
        /// Target background job identifier, when cancelling a running job.
        job_id: Option<String>,
    },
    /// Requests the host to fetch, decode, and upload RGBA icons for the named catalog apps.
    RequestAppIcons {
        /// Canonical application names whose icons should be loaded.
        names: Vec<String>,
    },
    /// Presses the virtual machine's `keys` (Ctrl+Alt+Del), or its `reset` or `power` button.
    Machine(String),
    /// Answers a file an application in the session asks for: `device` picks it on this device,
    /// `cancel` refuses.
    AnswerFilePrompt {
        /// The prompt's name.
        id: String,
        /// The answer.
        answer: String,
    },
    /// Copies (`copy`) or saves (`download`) the stream's figures and settings as JSON.
    Diagnostics(String),
    /// Uses one of the page's own tools, by its id.
    PageTool(String),
    /// Presses the button of one of the page's own notices, by its id.
    UsePageNotice(String),
    /// Turns on the switch of one that answers all later ones as well.
    AlwaysUsePageNotice(String),
    /// Takes one of them away.
    ClosePageNotice(String),
    /// Puts text on this device's clipboard.
    CopyText(String),
    /// Copies a session sharing link for `slot` (`"shared"`, `"player2"`, `"player3"`,
    /// `"player4"`).
    CopyShareLink {
        /// Sharing slot identifier.
        slot: String,
    },
    /// Selects a client audio input or output device by host device identifier.
    SelectAudioDevice {
        /// Device direction (`"input"` or `"output"`).
        kind: String,
        /// Host-reported device identifier.
        device_id: String,
    },
    /// Requests copying a redacted secret clipboard entry to the local clipboard.
    CopyClipboardSecret,
    /// Updates the remote clipboard with plain text from the UI.
    SetClipboardText(String),
    /// Persists the universal floating telemetry overlay mode and normalized position.
    SetStatsOverlay {
        /// Overlay mode (`0` off, `1` compact strip, `2` full panel).
        mode: u8,
        /// Normalized horizontal position in `[0.0, 1.0]`.
        x_frac: f32,
        /// Normalized vertical position in `[0.0, 1.0]`.
        y_frac: f32,
    },
    /// Persists the user-positioned activator handle coordinates and snapped edge.
    SaveActivatorPosition {
        /// Normalized horizontal coordinate in `[0.0, 1.0]`.
        x_frac: f32,
        /// Normalized vertical coordinate in `[0.0, 1.0]`.
        y_frac: f32,
        /// Snapped edge name (`"top"`, `"bottom"`, `"left"`, `"right"`, or `"free"`).
        edge: String,
    },
    /// Requests connecting to a direct Selkies server URL from the native Session Hub.
    HubConnectDirect {
        /// Target Selkies server URL.
        url: String,
        /// Optional username or account hint for authentication.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
    },
    /// Keeps a host among the saved ones, or changes the one with its `id`; `connect` opens a
    /// session on it as well.
    HubSaveHost {
        /// The host: `id`, `name`, `url`, `username`, and `password`.
        host: serde_json::Value,
        /// Whether it is kept.
        save: bool,
        /// Whether a session is opened on it.
        connect: bool,
    },
    /// Forgets a saved host and its password.
    HubRemoveHost {
        /// The host's name in the program.
        id: String,
    },
    /// Requests launching a SealSkin catalog application from the native Session Hub.
    HubLaunchApp {
        /// Unique SealSkin application identifier to launch.
        app_id: String,
    },
    /// Requests attaching to a running SealSkin session from the native Session Hub.
    HubAttachSession {
        /// Unique SealSkin session identifier to attach to.
        session_id: String,
    },
    /// Requests stopping a running SealSkin session from the native Session Hub.
    HubStopSession {
        /// Unique SealSkin session identifier to stop.
        session_id: String,
    },
    /// Has the next launches of the workspace keep their files in `home`: `auto`, `cleanroom`, or
    /// the name of a home folder.
    HubPickHome {
        /// The pick.
        home: String,
    },
    /// Makes a home folder in the workspace.
    HubCreateHome {
        /// Its name.
        name: String,
    },
    /// Asks whether to delete a home folder of the workspace.
    HubDeleteHome {
        /// Its name.
        name: String,
    },
    /// Takes a link in hand, to open in the workspace.
    HubOpenLink {
        /// The link.
        url: String,
    },
    /// Asks the user for a file to open in the workspace.
    HubChooseFile,
    /// Puts away what was in hand to open.
    HubOpenNothing,
    /// Opens what is in hand in a running session, and that session with it.
    HubOpenIn {
        /// The session the user picked.
        session_id: String,
    },
    /// Requests pairing or connecting to a SealSkin workspace or QR pairing target.
    HubPairSealSkin {
        /// SealSkin server URL or pairing URI target.
        target: String,
    },
    /// Returns from a live streaming session to the native Session Hub while keeping the remote
    /// SealSkin or Selkies session alive so the user can inspect, stop, or resume it.
    ReturnToHub,
    /// Requests minimizing the native desktop host window from the integrated Hub header.
    WindowMinimize,
    /// Requests toggling maximize or restore on the native desktop host window.
    WindowToggleMaximize,
    /// Requests closing the native desktop host window.
    WindowClose,
    /// Requests initiating an OS window drag gesture from empty space in the integrated Hub header.
    WindowStartDrag,
    /// Triggers a manual refresh of the SealSkin catalog, running sessions, and screenshots.
    HubRefresh,
}

/// Signed integer rectangle in logical remote-desktop coordinates.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    /// Left coordinate in logical pixels.
    pub x: i32,
    /// Top coordinate in logical pixels.
    pub y: i32,
    /// Width in logical pixels.
    pub w: i32,
    /// Height in logical pixels.
    pub h: i32,
}

impl Rect {
    /// Constructs a rectangle from origin and dimensions.
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    /// Returns `true` when the rectangle has non-positive width or height.
    pub const fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    /// Converts a logical floating-point `[x, y, w, h]` rectangle into an integer [`Rect`].
    pub fn from_f32(rect: [f32; 4]) -> Self {
        let round = |v: f32| -> i32 {
            if v.is_finite() {
                v.round().clamp(i32::MIN as f32, i32::MAX as f32) as i32
            } else {
                0
            }
        };
        Self {
            x: round(rect[0]),
            y: round(rect[1]),
            w: round(rect[2]).max(0),
            h: round(rect[3]).max(0),
        }
    }

    /// Converts this integer rectangle into a logical floating-point `[x, y, w, h]` tuple.
    pub const fn to_f32(self) -> [f32; 4] {
        [self.x as f32, self.y as f32, self.w as f32, self.h as f32]
    }
}

/// Surface role of a remote window replicated in Seamless mode.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeamlessWindowKind {
    /// Standard top-level application window.
    #[default]
    Toplevel,
    /// Transient popup, menu, or tooltip anchored to a parent window.
    Popup,
    /// Unmanaged override-redirect surface (for example an X11 dropdown or splash).
    OverrideRedirect,
    /// Desktop notification surface.
    Notification,
}

/// Metadata describing one remote window in virtual-carved Seamless mode.
///
/// Local Seamless host windows have no native OS title bars: each local window is a chromeless
/// surface that carves its rectangle directly out of the single decoded remote desktop frame so
/// remote decorations, client-side decorations, popups, and menus stay pixel-accurate.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SeamlessWindowMeta {
    /// Stable remote window identifier assigned by `selkies-wm`.
    pub id: u32,
    /// Parent remote window identifier for popups and transient dialogs, if any.
    pub parent: Option<u32>,
    /// Semantic surface role of the remote window.
    pub kind: SeamlessWindowKind,
    /// Bounding rectangle in remote desktop coordinates to carve from the stream frame.
    pub rect: Rect,
    /// Stacking order index (higher values appear above lower values).
    pub z_order: u32,
    /// Window title text for taskbars, switchers, and accessibility labels.
    pub title: String,
    /// Application identifier (`app_id` on Wayland or `WM_CLASS` on X11).
    pub app_id: String,
    /// Content hash of the window icon asset, when available.
    pub icon_hash: Option<String>,
    /// Whether the window currently holds keyboard focus.
    pub focused: bool,
    /// Whether the window is minimized on the remote desktop.
    pub minimized: bool,
    /// Whether the window is maximized on the remote desktop.
    pub maximized: bool,
    /// Whether the window is fullscreen on the remote desktop.
    pub fullscreen: bool,
    /// Whether the remote window draws no server-side frame decorations.
    pub undecorated: bool,
}

/// Window-tree synchronization message pushed from `selkies-wm` to a Seamless client.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SeamlessWindowEvent {
    /// Complete authoritative snapshot of every visible and tracked remote window.
    Full {
        /// Monotonic frame sequence number associated with this layout.
        frame_seq: u64,
        /// Every window currently tracked by `selkies-wm`.
        windows: Vec<SeamlessWindowMeta>,
    },
    /// Incremental update inserting or updating changed windows and removing closed ones.
    Delta {
        /// Monotonic frame sequence number associated with this diff.
        frame_seq: u64,
        /// Windows created or updated since the previous event.
        upsert: Vec<SeamlessWindowMeta>,
        /// Window identifiers removed since the previous event.
        remove: Vec<u32>,
    },
}

/// Window management action sent from a Seamless client back to `selkies-wm`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", content = "data", rename_all = "snake_case")]
pub enum WmAction {
    /// Notifies the server of the active display presentation mode.
    SetMode(DisplayMode),
    /// Focuses and raises the remote window with the given identifier.
    Activate(u32),
    /// Raises the remote window without necessarily changing keyboard focus.
    Raise(u32),
    /// Requests moving or resizing a remote window to `rect`.
    Geometry {
        /// Target remote window identifier.
        id: u32,
        /// Requested rectangle in remote desktop coordinates.
        rect: Rect,
    },
    /// Minimizes the remote window with the given identifier.
    Minimize(u32),
    /// Toggles or applies maximize on the remote window with the given identifier.
    Maximize(u32),
    /// Requests closing the remote window with the given identifier.
    Close(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_id_parses_and_formats_all_variants() {
        for shell in UiShellId::ALL {
            assert_eq!(UiShellId::parse(shell.as_str()), Some(shell));
            assert_eq!(
                UiShellId::parse(&format!("  {}  ", shell.as_str().to_uppercase())),
                Some(shell)
            );
            assert_eq!(shell.to_string(), shell.as_str());
        }
        assert_eq!(UiShellId::parse("dashboard"), None);
        assert_eq!(UiShellId::parse(""), None);
    }

    #[test]
    fn shell_policy_single_shell_disables_switching() {
        let locked = ShellPolicy::locked(UiShellId::Aura);
        assert!(!locked.can_switch());
        assert_eq!(locked.admit(UiShellId::Tactile), UiShellId::Aura);
        assert_eq!(locked.admit(UiShellId::Aura), UiShellId::Aura);

        let duplicated = ShellPolicy {
            default_shell: UiShellId::Pulse,
            allowed: vec![UiShellId::Pulse, UiShellId::Pulse],
        };
        assert!(!duplicated.can_switch());
        assert_eq!(duplicated.normalized().allowed, vec![UiShellId::Pulse]);
    }

    #[test]
    fn shell_policy_normalization_deduplicates_and_includes_default() {
        let empty = ShellPolicy {
            default_shell: UiShellId::Vector01,
            allowed: Vec::new(),
        };
        let norm_empty = empty.normalized();
        assert_eq!(norm_empty.allowed, vec![UiShellId::Vector01]);
        assert!(!norm_empty.can_switch());
        assert_eq!(empty.admit(UiShellId::Tactile), UiShellId::Vector01);

        let missing_default = ShellPolicy {
            default_shell: UiShellId::Tactile,
            allowed: vec![UiShellId::Aura, UiShellId::Pulse, UiShellId::Aura],
        };
        let norm = missing_default.normalized();
        assert_eq!(
            norm.allowed,
            vec![UiShellId::Tactile, UiShellId::Aura, UiShellId::Pulse]
        );
        assert!(norm.can_switch());
        assert_eq!(norm.admit(UiShellId::Aura), UiShellId::Aura);
        assert_eq!(norm.admit(UiShellId::Vector01), UiShellId::Tactile);
    }

    #[test]
    fn client_capabilities_omit_seamless_on_web_and_mobile() {
        let web = ClientCapabilities::web();
        assert!(!web.is_native);
        assert!(!web.is_mobile);
        assert!(!web.supports_seamless);
        assert!(!web.allows_display_mode(DisplayMode::Seamless));
        assert!(web.allows_display_mode(DisplayMode::Windowed));

        let mobile = ClientCapabilities::mobile_native();
        assert!(mobile.is_native);
        assert!(mobile.is_mobile);
        assert!(!mobile.supports_seamless);
        assert!(mobile.supports_qr_scan);
        assert!(mobile.supports_sealskin_hub);
        assert!(!mobile.allows_display_mode(DisplayMode::Seamless));

        let desktop = ClientCapabilities::desktop_native();
        assert!(desktop.is_native);
        assert!(!desktop.is_mobile);
        assert!(desktop.supports_seamless);
        assert!(desktop.supports_multi_monitor);
        assert!(desktop.allows_display_mode(DisplayMode::Seamless));
    }

    #[test]
    fn session_snapshot_and_commands_round_trip_json() {
        let snapshot = SessionSnapshot {
            abi_version: UI_ABI_VERSION,
            status: ConnectionStatus::Connected,
            transport: TransportKind::WebRtc,
            role: SessionRole::Viewer,
            active_shell: UiShellId::Vector01,
            shell_policy: ShellPolicy {
                default_shell: UiShellId::Vector01,
                allowed: vec![UiShellId::Vector01, UiShellId::Pulse],
            },
            display_mode: DisplayMode::Fullscreen,
            input_ownership: InputOwnership::GamingLock,
            capabilities: ClientCapabilities::desktop_native(),
            viewer_grants: ViewerGrants {
                input: true,
                pad: false,
            },
            recording_active: true,
            active_preset: Some("placeholder_balanced".to_string()),
            telemetry: TelemetrySnapshot {
                rtt_ms: 12.5,
                jitter_ms: 1.2,
                decode_ms: 2.8,
                fps: 60.0,
                video_bitrate_kbps: 8000,
                audio_bitrate_kbps: 128,
                packet_loss_pct: 0.0,
                width: 1920,
                height: 1080,
            },
        };
        let encoded = serde_json::to_string(&snapshot).expect("serialize snapshot");
        let decoded: SessionSnapshot =
            serde_json::from_str(&encoded).expect("deserialize snapshot");
        assert_eq!(decoded, snapshot);

        let commands = vec![
            UiCommand::SwitchShell(UiShellId::Pulse),
            UiCommand::SetDisplayMode(DisplayMode::Seamless),
            UiCommand::ApplyPreset("placeholder_crisp".to_string()),
            UiCommand::SetSetting {
                key: "video_bitrate".to_string(),
                value: serde_json::json!(12000),
            },
            UiCommand::ToggleStream {
                kind: StreamKind::Microphone,
                enabled: true,
            },
            UiCommand::SetRecording(true),
            UiCommand::SetInputOwnership(InputOwnership::OsdCaptured),
            UiCommand::WmAction(WmAction::Geometry {
                id: 7,
                rect: Rect::new(40, 60, 1280, 720),
            }),
            UiCommand::Disconnect,
            UiCommand::MediaControl {
                action: "seek".to_string(),
                value: Some(serde_json::json!(42.5)),
            },
            UiCommand::LaunchSecondDisplay {
                direction: "right".to_string(),
            },
            UiCommand::SetTouchGamepad(true),
            UiCommand::SetGamepadRumble(false),
            UiCommand::BrowseFiles {
                path: "/home/user".to_string(),
            },
            UiCommand::DownloadFile {
                path: "/home/user/report.pdf".to_string(),
            },
            UiCommand::DownloadFolder {
                path: "/home/user/docs".to_string(),
            },
            UiCommand::CreateFolder {
                path: "/home/user/new-folder".to_string(),
            },
            UiCommand::UploadFile,
            UiCommand::UploadFileTo {
                directory: "/home/user/uploads".to_string(),
            },
            UiCommand::AppsAction {
                op: "install".to_string(),
                app: Some("firefox".to_string()),
                job_id: None,
            },
            UiCommand::RequestAppIcons {
                names: vec!["firefox".to_string(), "blender".to_string()],
            },
            UiCommand::CopyShareLink {
                slot: "player2".to_string(),
            },
            UiCommand::SelectAudioDevice {
                kind: "output".to_string(),
                device_id: "default".to_string(),
            },
            UiCommand::CopyClipboardSecret,
            UiCommand::SetClipboardText("hello selkies".to_string()),
            UiCommand::SetStatsOverlay {
                mode: 2,
                x_frac: 0.04,
                y_frac: 0.06,
            },
            UiCommand::SaveActivatorPosition {
                x_frac: 0.5,
                y_frac: 0.985,
                edge: "bottom".to_string(),
            },
            UiCommand::HubConnectDirect {
                url: "https://workstation.lan:8080".to_string(),
                username: Some("alice".to_string()),
            },
            UiCommand::HubLaunchApp {
                app_id: "firefox".to_string(),
            },
            UiCommand::HubAttachSession {
                session_id: "sess-ff-01".to_string(),
            },
            UiCommand::HubStopSession {
                session_id: "sess-ff-01".to_string(),
            },
            UiCommand::HubPairSealSkin {
                target: "https://sealskin.example.net".to_string(),
            },
            UiCommand::ReturnToHub,
            UiCommand::WindowMinimize,
            UiCommand::WindowToggleMaximize,
            UiCommand::WindowClose,
            UiCommand::WindowStartDrag,
            UiCommand::HubRefresh,
        ];
        for cmd in commands {
            let json = serde_json::to_string(&cmd).expect("serialize command");
            let parsed: UiCommand = serde_json::from_str(&json).expect("deserialize command");
            assert_eq!(parsed, cmd);
        }
    }

    #[test]
    fn seamless_events_and_setting_precedence_round_trip_json() {
        let meta = SeamlessWindowMeta {
            id: 42,
            parent: Some(10),
            kind: SeamlessWindowKind::Popup,
            rect: Rect::new(120, 80, 320, 240),
            z_order: 5,
            title: "Menu".to_string(),
            app_id: "org.example.app".to_string(),
            icon_hash: Some("sha256:abcd".to_string()),
            focused: true,
            minimized: false,
            maximized: false,
            fullscreen: false,
            undecorated: true,
        };
        let full = SeamlessWindowEvent::Full {
            frame_seq: 99,
            windows: vec![meta.clone()],
        };
        let delta = SeamlessWindowEvent::Delta {
            frame_seq: 100,
            upsert: vec![meta],
            remove: vec![1, 2],
        };
        for event in [full, delta] {
            let json = serde_json::to_string(&event).expect("serialize seamless event");
            let parsed: SeamlessWindowEvent =
                serde_json::from_str(&json).expect("deserialize seamless event");
            assert_eq!(parsed, event);
        }

        assert!(SettingPrecedence::Locked < SettingPrecedence::ExplicitClient);
        assert!(SettingPrecedence::ExplicitClient < SettingPrecedence::ServerOverride);
        assert!(SettingPrecedence::ServerOverride < SettingPrecedence::Conditional);
        assert!(SettingPrecedence::Conditional < SettingPrecedence::ServerDefault);
    }
}
