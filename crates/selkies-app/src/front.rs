/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Platform-agnostic application front-controller bridging `selkies-ui`, `selkies-client-core`,
//! `selkies-sealskin`, the encrypted vault, and native window/peripheral hosts.
//!
//! [`FrontController`] manages [`FrontMode`] (`Hub`, `Connecting`, `Streaming`, `Error`),
//! owns [`SelkiesUi`], [`GrabController`], [`DualMonitorTopology`], [`StillOverlayCompositor`],
//! [`ClipboardBridge`], [`GamepadStateTracker`], [`ClientVault`], and [`FilePinStore`], and runs
//! live WebSockets streaming + video decoding + authenticated REST calls on an internal Tokio
//! runtime without ever blocking the UI/window event loop.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use png::{
    ColorType as PngColorType, Decoder as PngDecoder, Limits as PngLimits,
    Transformations as PngTransformations,
};
use selkies_client_core::decode::{
    AutoVideoDecoder, DecodedFrame, StillOverlayCompositor, VideoDecoder as _,
};
use selkies_client_core::http::{BrowseResponse, RecordingStatus, SelkiesHttpClient};
use selkies_client_core::input::{
    GamepadStateTracker, GrabController, RateControlMode, RumbleCommand, encoder,
};
use selkies_client_core::monitors::{DisplayGeometry, DualMonitorTopology, PRIMARY_DISPLAY_ID};
use selkies_client_core::transport::NativeTransport;
use selkies_client_core::ws::WsTransport;
use selkies_client_core::{
    AudioPacket, AuthConfig, ClientConfig, DisplayPosition, PathPacingHint, TlsPinStore, TlsPolicy,
    TransportEvent,
};
use selkies_sealskin::{
    Application, ApplicationKey, LaunchRequest, LaunchSimpleRequest, LaunchUrlRequest,
    PairingPayload, ParsedKeyFile, SealSkinClient, ServerProfile, SessionInfo,
    parse_pairing_payload,
};
use selkies_ui::contract::{
    ClientCapabilities, ConnectionStatus, DisplayMode, InputOwnership, SessionRole,
    SessionSnapshot, ShellPolicy, StreamKind, TelemetrySnapshot, TransportKind, UI_ABI_VERSION,
    UiCommand, UiShellId, ViewerGrants,
};
use selkies_ui::input::{DisplayMetrics, UiInput};
use selkies_ui::runtime::SelkiesUi;
use selkies_ui::settings::ServerSettingState;
use selkies_ui::state::{
    FileEntry, HubTransitionKind, LaunchProgress as UiLaunchProgress, RunningSessionCard,
    SavedHost, SealSkinAppCard, SealSkinAuthKind, SealSkinWorkspace, TelemetrySample, ToastLevel,
    UiState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::sync::mpsc;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::clipboard_io::ClipboardBridge;
use crate::vault::{
    ActivatorPosition, ClientVault, FilePinStore, SealSkinProfileRecord, SealSkinSecret,
    parse_grab_shortcut,
};

/// Interval between background live session screenshot refreshes while the Hub is visible.
const HUB_PREVIEW_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Minimum cooldown between automatic `REQUEST_KEYFRAME` recovery messages after decode errors.
const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_secs(1);

/// Maximum allowed width or height (in pixels) for decoded Hub logos and session screenshots.
const MAX_PREVIEW_IMAGE_DIMENSION: u32 = 2048;

/// Maximum decoded image memory budget (32 MiB) for a single SealSkin logo or preview image.
const MAX_PREVIEW_DECODE_MEMORY_BYTES: usize = 32 * 1024 * 1024;

/// Eight-byte PNG signature header.
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Two-byte JPEG Start-Of-Image (SOI) marker.
const JPEG_MAGIC: &[u8; 2] = &[0xFF, 0xD8];

/// High-level lifecycle mode of [`FrontController`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FrontMode {
    /// Native Session Hub is shown for selecting direct hosts or SealSkin apps.
    #[default]
    Hub,
    /// Transport connection and initial handshake are in flight.
    Connecting,
    /// Active remote desktop session is streaming media and control events.
    Streaming,
    /// Connection or session failed with a user-visible message.
    Error(String),
}

/// Prepared SealSkin launcher parameters passed from CLI (`--sealskin`) or URL/file handoff.
///
/// The coordinator wires the live `SealSkinClient` directly onto this configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealSkinLaunchConfig {
    /// Base URL of the SealSkin server.
    pub server_url: String,
    /// Optional Application Key credential (`--app-key`).
    pub app_key: Option<String>,
    /// Optional path to a SealSkin Key-File E2EE v2 bundle (`--key-file`).
    pub key_file: Option<PathBuf>,
    /// Optional SealSkin application identifier to launch immediately (`--launch`).
    pub launch_app_id: Option<String>,
    /// Optional URL to open inside the launched application (`--open-url`).
    pub open_url: Option<String>,
}

impl SealSkinLaunchConfig {
    /// Converts this launch configuration into a [`selkies_sealskin::ServerProfile`].
    #[must_use]
    pub fn to_server_profile(&self, name: impl Into<String>) -> selkies_sealskin::ServerProfile {
        selkies_sealskin::ServerProfile::new(name, &self.server_url)
    }
}

/// Platform host side-effect emitted by [`FrontController`] for desktop/mobile window loops.
#[derive(Clone, Debug)]
pub enum WindowAction {
    /// Enter (`true`) or exit (`false`) native OS fullscreen.
    SetFullscreen(bool),
    /// Enable (`true`) or release (`false`) cursor/keyboard grab on the native window.
    SetGrab(bool),
    /// Update the borderless chrome title text.
    UpdateWindowTitle(String),
    /// Update the grab-hotkey badge label rendered in borderless chrome.
    UpdateGrabShortcutLabel(String),
    /// Spawn a secondary OS window connected to `display2`.
    LaunchSecondDisplay {
        /// Placement relative to `primary`.
        direction: DisplayPosition,
        /// Ready-to-connect `display2` client configuration.
        config: ClientConfig,
    },
    /// Push an inbound Opus audio packet to [`crate::audio_io::AudioEngine`].
    PushAudioPacket(AudioPacket),
    /// Deliver a congestion/starvation hint to [`crate::audio_io::AudioEngine`].
    AudioPacingHint(PathPacingHint),
    /// Enable or mute local audio playback.
    SetAudioPlayback(bool),
    /// Enable or disable microphone uplink capture.
    SetMicCapture {
        /// Target capture state.
        enabled: bool,
        /// Channel receiving encoded 48 kHz mono Opus frames when `enabled` is `true`.
        mic_tx: Option<mpsc::Sender<Bytes>>,
    },
    /// Switch active OS audio input or output device.
    SelectAudioDevice {
        /// `"input"` or `"output"`.
        kind: String,
        /// Host device identifier.
        device_id: String,
    },
    /// Enable or disable physical gamepad polling.
    SetGamepadEnabled(bool),
    /// Enable or disable physical gamepad rumble haptics.
    SetGamepadRumble(bool),
    /// Trigger a dual-motor rumble effect on a physical gamepad slot.
    TriggerRumble(RumbleCommand),
    /// Minimize the primary desktop window.
    Minimize,
    /// Toggle maximized state on the primary desktop window.
    ToggleMaximize,
    /// Initiate an OS window move drag from an integrated Hub title-bar press.
    StartDrag,
    /// Request closing the host window.
    RequestClose,
}

/// Outbound command queued to the background Tokio streaming session task.
#[derive(Debug)]
enum SessionCommand {
    SendControl(String),
    SendSettings(Map<String, Value>),
    BrowseFiles(String),
    CreateFolder(String),
    DownloadFile(String),
    SetRecording(bool),
    Disconnect,
}

/// Asynchronous event delivered from the background Tokio session task to [`FrontController`].
#[derive(Debug)]
enum SessionUpdate {
    Connected {
        endpoint: String,
    },
    ConnectionFailed(String),
    ConnectionChanged(ConnectionStatus),
    RoleChanged(SessionRole),
    ViewerGrantsChanged(ViewerGrants),
    ServerSettings(Map<String, Value>),
    StillUpdate(selkies_client_core::StillTileUpdate),
    AudioPacket(AudioPacket),
    PacingHint(PathPacingHint),
    Telemetry(TelemetrySnapshot),
    ClipboardText {
        text: String,
        truncated: bool,
        secret: bool,
    },
    CursorUpdate(String),
    GamepadRumble(RumbleCommand),
    ControlText(String),
    Notice(String),
    FilesBrowsed {
        path: String,
        result: std::result::Result<BrowseResponse, String>,
    },
    FolderCreated {
        path: String,
        result: std::result::Result<(), String>,
    },
    FileDownloaded {
        path: String,
        result: std::result::Result<usize, String>,
    },
    RecordingUpdated(std::result::Result<RecordingStatus, String>),
}

/// Asynchronous event delivered from background SealSkin API tasks to [`FrontController`].
#[derive(Debug)]
enum SealSkinUpdate {
    WorkspaceRefreshed {
        apps: Vec<Application>,
        sessions: Vec<SessionInfo>,
    },
    WorkspaceError(String),
    AppLogoDecoded {
        app_id: String,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    SessionPreviewDecoded {
        session_id: String,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    LaunchReady {
        app_id: String,
        session_id: Option<String>,
        config: ClientConfig,
    },
    LaunchFailed {
        app_id: String,
        error: String,
    },
    SessionStopped {
        session_id: String,
        result: std::result::Result<(), String>,
    },
}

/// Active background streaming session channels.
struct ActiveSession {
    config: ClientConfig,
    cmd_tx: mpsc::Sender<SessionCommand>,
    mic_tx: mpsc::Sender<Bytes>,
    update_rx: mpsc::Receiver<SessionUpdate>,
    video_rx: mpsc::Receiver<DecodedFrame>,
}

/// Platform-agnostic application runtime combining `selkies-ui`, `selkies-client-core`, vault,
/// grab controller, dual-monitor topology, still-screen compositor, clipboard, and gamepads.
pub struct FrontController {
    /// Current lifecycle mode (`Hub`, `Connecting`, `Streaming`, `Error`).
    pub mode: FrontMode,
    /// Shared pure-Rust UI runtime.
    pub ui: SelkiesUi,
    /// Configurable keyboard grab and fullscreen-release state machine.
    pub grab: GrabController,
    /// Dual-monitor geometry, DPI, and letterbox coordinate mapper.
    pub topology: DualMonitorTopology,
    /// Lossless `0x08` PNG still-screen overlay compositor.
    pub still_overlay: StillOverlayCompositor,
    /// Bidirectional clipboard bridge with echo suppression.
    pub clipboard: ClipboardBridge,
    /// Multi-slot virtual gamepad state tracker.
    pub gamepad_tracker: GamepadStateTracker,
    /// Encrypted local configuration and credential vault.
    pub vault: ClientVault,
    /// Persistent TOFU SHA-256 TLS pin store shared by WebSockets and HTTP clients.
    pub pin_store: Arc<FilePinStore>,
    /// Latest decoded RGBA8 video frame ready for compositing.
    pub latest_video: Option<DecodedFrame>,
    /// Pending SealSkin launch configuration when started via `--sealskin` or handoff.
    pub sealskin_launch: Option<SealSkinLaunchConfig>,
    runtime: Arc<Runtime>,
    session: Option<ActiveSession>,
    sealskin_client: Option<Arc<SealSkinClient>>,
    sealskin_sessions: Vec<SessionInfo>,
    active_sealskin_session_id: Option<String>,
    last_preview_refresh: Instant,
    sealskin_tx: mpsc::Sender<SealSkinUpdate>,
    sealskin_rx: mpsc::Receiver<SealSkinUpdate>,
    pending_actions: Vec<WindowAction>,
    stream_title: String,
    started_at: Instant,
    next_session_id: u64,
}

impl std::fmt::Debug for FrontController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrontController")
            .field("mode", &self.mode)
            .field("stream_title", &self.stream_title)
            .field("has_session", &self.session.is_some())
            .field("grabbed", &self.grab.is_grabbed())
            .finish()
    }
}

impl FrontController {
    /// Initializes a [`FrontController`] from an already-opened [`ClientVault`], initial
    /// [`DisplayMetrics`], and platform [`ClientCapabilities`].
    pub fn new(
        vault: ClientVault,
        metrics: DisplayMetrics,
        capabilities: ClientCapabilities,
    ) -> Result<Self, String> {
        let pin_store = Arc::new(
            vault
                .open_pin_store()
                .map_err(|e| format!("failed to open TLS pin store: {e}"))?,
        );
        let runtime = Arc::new(
            RuntimeBuilder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("selkies-client-io")
                .build()
                .map_err(|e| format!("failed to create Tokio runtime: {e}"))?,
        );

        let shortcut = vault.grab_shortcut();
        let grab_label = shortcut.display_label();
        let grab = GrabController::new(shortcut, false);

        let mut ui_state = UiState::new();
        ui_state.active_shell = vault.prefs.active_shell;
        ui_state.shell_policy = ShellPolicy::allow_all(vault.prefs.active_shell);
        ui_state.theme_dark = vault.prefs.theme_dark;
        let _ = ui_state.set_grab_shortcut(&grab_label);
        if let Some(pos) = &vault.prefs.activator_pos {
            ui_state.activator.x_frac = pos.x_frac;
            ui_state.activator.y_frac = pos.y_frac;
            ui_state.activator.edge = pos.parsed_edge();
            ui_state.activator.user_positioned = true;
        }
        ui_state
            .hub
            .saved_hosts
            .clone_from(&vault.prefs.saved_hosts);
        if let Some(first_ss) = vault.prefs.sealskin_profiles.first() {
            ui_state.hub.sealskin = Some(SealSkinWorkspace {
                server_url: first_ss.url.clone(),
                auth_kind: first_ss.auth_kind,
                connected: false,
                apps: Vec::new(),
                running: Vec::new(),
                active_launch: None,
            });
        }
        ui_state.snapshot = SessionSnapshot {
            abi_version: UI_ABI_VERSION,
            status: ConnectionStatus::Disconnected,
            transport: TransportKind::WebSockets,
            role: SessionRole::Controller,
            active_shell: vault.prefs.active_shell,
            shell_policy: ui_state.shell_policy.clone(),
            display_mode: DisplayMode::Windowed,
            input_ownership: InputOwnership::Hub,
            capabilities,
            viewer_grants: ViewerGrants::default(),
            recording_active: false,
            active_preset: None,
            telemetry: TelemetrySnapshot::default(),
        };
        ui_state.recording.available = capabilities.supports_recording;

        let ui = SelkiesUi::new(ui_state, metrics);
        let primary_geom = DisplayGeometry::from_logical(
            PRIMARY_DISPLAY_ID,
            metrics.width,
            metrics.height,
            metrics.scale,
        );

        let (sealskin_tx, sealskin_rx) = mpsc::channel::<SealSkinUpdate>(128);

        Ok(Self {
            mode: FrontMode::Hub,
            ui,
            grab,
            topology: DualMonitorTopology::new(primary_geom),
            still_overlay: StillOverlayCompositor::new(),
            clipboard: ClipboardBridge::new(),
            gamepad_tracker: GamepadStateTracker::default(),
            vault,
            pin_store,
            latest_video: None,
            sealskin_launch: None,
            runtime,
            session: None,
            sealskin_client: None,
            sealskin_sessions: Vec::new(),
            active_sealskin_session_id: None,
            last_preview_refresh: Instant::now(),
            sealskin_tx,
            sealskin_rx,
            pending_actions: Vec::new(),
            stream_title: "Selkies Hub".to_owned(),
            started_at: Instant::now(),
            next_session_id: 1,
        })
    }

    /// Returns the shared Tokio runtime handle for spawning auxiliary tasks (such as `display2`).
    #[must_use]
    pub fn runtime(&self) -> Arc<Runtime> {
        Arc::clone(&self.runtime)
    }

    /// Returns the human-readable window title for borderless chrome.
    #[must_use]
    pub fn stream_title(&self) -> &str {
        &self.stream_title
    }

    /// Returns `true` when an active streaming session exists or is connecting.
    #[must_use]
    pub const fn has_active_session(&self) -> bool {
        self.session.is_some()
    }

    /// Drains pending [`WindowAction`] side-effects for the platform window loop to apply.
    pub fn drain_window_actions(&mut self) -> Vec<WindowAction> {
        std::mem::take(&mut self.pending_actions)
    }

    /// Applies an explicit CLI or handoff [`UiShellId`] override to the active UI state.
    pub fn set_active_shell(&mut self, shell: UiShellId) {
        self.ui.state.active_shell = shell;
        self.ui.state.snapshot.active_shell = shell;
        self.ui.mark_dirty();
    }

    /// Rebinds the keyboard grab shortcut live, updates [`GrabController`], emits a chrome badge
    /// update, and persists the preference in [`ClientVault`].
    pub fn set_grab_shortcut_spec(&mut self, spec: &str) {
        let parsed = parse_grab_shortcut(spec);
        let label = parsed.display_label();
        self.grab.set_shortcut(parsed);
        let _ = self.ui.state.set_grab_shortcut(&label);
        self.ui.mark_dirty();
        self.vault.prefs.grab_shortcut.clone_from(&label);
        let _ = self.vault.save_prefs();
        self.pending_actions
            .push(WindowAction::UpdateGrabShortcutLabel(label));
    }

    /// Configures a live [`SealSkinClient`] from `config`, refreshes the catalog and running
    /// sessions asynchronously, and immediately launches `config.launch_app_id` if specified.
    pub fn configure_sealskin(&mut self, config: SealSkinLaunchConfig) {
        match self.build_sealskin_profile(&config) {
            Ok((profile, auth_kind, secret_to_store)) => {
                let record = SealSkinProfileRecord {
                    id: "cli-sealskin".to_owned(),
                    name: profile.name.clone(),
                    url: profile.url.clone(),
                    auth_kind,
                    tls_fingerprint: profile.tls_fingerprint.clone(),
                };
                let _ = self.vault.upsert_sealskin_profile(record, secret_to_store);
                let server_url = profile.url.clone();
                self.activate_sealskin_profile(
                    profile,
                    auth_kind,
                    config.launch_app_id.clone(),
                    config.open_url.clone(),
                );
                self.ui.state.push_toast(
                    ToastLevel::Info,
                    format!("Connecting to SealSkin at {server_url}..."),
                    3000,
                );
            }
            Err(err) => {
                self.ui.state.push_toast(
                    ToastLevel::Error,
                    format!("SealSkin configuration error: {err}"),
                    5000,
                );
            }
        }
        self.sealskin_launch = Some(config);
        self.ui.mark_dirty();
    }

    fn build_sealskin_profile(
        &self,
        config: &SealSkinLaunchConfig,
    ) -> Result<(ServerProfile, SealSkinAuthKind, Option<SealSkinSecret>), String> {
        let mut profile = ServerProfile::new("SealSkin", &config.server_url);
        let mut auth_kind = SealSkinAuthKind::ApplicationKey;
        let mut secret_to_store: Option<SealSkinSecret> = None;

        if let Some(key_path) = &config.key_file {
            let raw = std::fs::read_to_string(key_path)
                .map_err(|e| format!("failed to read key file {}: {e}", key_path.display()))?;
            match ParsedKeyFile::parse(&raw).map_err(|e| e.to_string())? {
                ParsedKeyFile::KeyFile(kf) => {
                    profile = ServerProfile::from_key_file("SealSkin", *kf);
                    auth_kind = SealSkinAuthKind::KeyFileE2eeV2;
                    secret_to_store = Some(SealSkinSecret {
                        app_key: None,
                        key_file_path: Some(key_path.display().to_string()),
                        key_file_payload: Some(raw),
                    });
                }
                ParsedKeyFile::AppKey(exported) => {
                    let url_override = exported.resolve_base_url();
                    profile = ServerProfile::from_application_key(
                        exported.name.as_deref().unwrap_or("SealSkin"),
                        exported.application_key,
                        url_override.as_deref(),
                    )
                    .map_err(|e| e.to_string())?;
                    auth_kind = SealSkinAuthKind::ApplicationKey;
                    secret_to_store = Some(SealSkinSecret {
                        app_key: None,
                        key_file_path: Some(key_path.display().to_string()),
                        key_file_payload: Some(raw),
                    });
                }
            }
        } else if let Some(raw_key) = &config.app_key {
            let parsed = ApplicationKey::parse(raw_key).map_err(|e| e.to_string())?;
            let url_override =
                (!config.server_url.trim().is_empty()).then_some(config.server_url.as_str());
            profile = ServerProfile::from_application_key("SealSkin", parsed, url_override)
                .map_err(|e| e.to_string())?;
            auth_kind = SealSkinAuthKind::ApplicationKey;
            secret_to_store = Some(SealSkinSecret {
                app_key: Some(raw_key.clone()),
                key_file_path: None,
                key_file_payload: None,
            });
        }

        if matches!(profile.tls_policy, TlsPolicy::SystemRoots) && profile.tls_fingerprint.is_none()
        {
            profile.tls_policy = TlsPolicy::Tofu {
                store: Arc::clone(&self.pin_store) as Arc<dyn TlsPinStore>,
            };
        }

        Ok((profile, auth_kind, secret_to_store))
    }

    fn activate_sealskin_profile(
        &mut self,
        mut profile: ServerProfile,
        auth_kind: SealSkinAuthKind,
        auto_launch_app: Option<String>,
        auto_open_url: Option<String>,
    ) {
        if matches!(profile.tls_policy, TlsPolicy::SystemRoots) && profile.tls_fingerprint.is_none()
        {
            profile.tls_policy = TlsPolicy::Tofu {
                store: Arc::clone(&self.pin_store) as Arc<dyn TlsPinStore>,
            };
        }
        let server_url = profile.url.clone();
        self.ui.state.hub.sealskin = Some(SealSkinWorkspace {
            server_url,
            auth_kind,
            connected: false,
            apps: Vec::new(),
            running: Vec::new(),
            active_launch: None,
        });
        self.ui.state.hub.active_tab = selkies_ui::state::HubTab::SealSkinApps;

        match SealSkinClient::new(profile) {
            Ok(client) => {
                let client = Arc::new(client);
                self.sealskin_client = Some(Arc::clone(&client));
                self.spawn_sealskin_refresh(Arc::clone(&client));
                if let Some(app_id) = auto_launch_app {
                    self.spawn_sealskin_launch(client, app_id, auto_open_url);
                }
            }
            Err(err) => {
                self.ui.state.push_toast(
                    ToastLevel::Error,
                    format!("SealSkin client init failed: {err}"),
                    5000,
                );
            }
        }
    }

    fn spawn_sealskin_refresh(&self, client: Arc<SealSkinClient>) {
        let tx = self.sealskin_tx.clone();
        self.runtime.spawn(async move {
            let apps = client.list_applications().await;
            let sessions = client.list_sessions().await;
            match (apps, sessions) {
                (Ok(apps), Ok(sessions)) => {
                    let _ = tx
                        .send(SealSkinUpdate::WorkspaceRefreshed { apps, sessions })
                        .await;
                }
                (Err(err), _) | (_, Err(err)) => {
                    let _ = tx
                        .send(SealSkinUpdate::WorkspaceError(err.to_string()))
                        .await;
                }
            }
        });
    }

    fn spawn_app_logo_fetches(&self, client: &Arc<SealSkinClient>, apps: &[SealSkinAppCard]) {
        for app in apps {
            let Some(logo_path) = app
                .logo_path
                .as_deref()
                .filter(|path| !path.trim().is_empty())
            else {
                continue;
            };
            if self.ui.state.hub_app_logo(&app.id).is_some() {
                continue;
            }
            let client = Arc::clone(client);
            let tx = self.sealskin_tx.clone();
            let app_id = app.id.clone();
            let path = logo_path.to_owned();
            self.runtime.spawn(async move {
                let Ok(bytes) = client.fetch_asset(&path).await else {
                    return;
                };
                match decode_image_to_rgba8(&bytes) {
                    Ok((width, height, rgba)) => {
                        let _ = tx
                            .send(SealSkinUpdate::AppLogoDecoded {
                                app_id,
                                width,
                                height,
                                rgba,
                            })
                            .await;
                    }
                    Err(err) => {
                        log::debug!(target: "front", "failed to decode app logo for {app_id}: {err}");
                    }
                }
            });
        }
    }

    fn spawn_session_previews_fetch(&self, client: &Arc<SealSkinClient>) {
        for sess in &self.sealskin_sessions {
            if sess.status.eq_ignore_ascii_case("stopped") {
                continue;
            }
            let client = Arc::clone(client);
            let tx = self.sealskin_tx.clone();
            let session_id = sess.session_id.clone();
            self.runtime.spawn(async move {
                let Ok(bytes) = client.session_screenshot(&session_id).await else {
                    return;
                };
                match decode_image_to_rgba8(&bytes) {
                    Ok((width, height, rgba)) => {
                        let _ = tx
                            .send(SealSkinUpdate::SessionPreviewDecoded {
                                session_id,
                                width,
                                height,
                                rgba,
                            })
                            .await;
                    }
                    Err(err) => {
                        log::debug!(
                            target: "front",
                            "failed to decode screenshot for session {session_id}: {err}"
                        );
                    }
                }
            });
        }
    }

    /// Periodically refreshes live SealSkin session preview screenshots every 15 seconds while
    /// the Session Hub is active and running sessions exist.
    pub fn poll_hub_preview_refresh(&mut self) {
        if self.mode != FrontMode::Hub {
            return;
        }
        let Some(client) = self.sealskin_client.clone() else {
            return;
        };
        if self.sealskin_sessions.is_empty() {
            return;
        }
        if self.last_preview_refresh.elapsed() < HUB_PREVIEW_REFRESH_INTERVAL {
            return;
        }
        self.last_preview_refresh = Instant::now();
        self.spawn_session_previews_fetch(&client);
    }

    /// Returns to the Session Hub without disconnecting the active remote streaming session.
    ///
    /// Starts a [`HubTransitionKind::ZoomOut`] animation preserving any previously recorded card
    /// origin rectangle, switches input ownership to [`InputOwnership::Hub`], releases local
    /// cursor/keyboard grab while emitting `kr`, and refreshes SealSkin sessions and screenshots.
    pub fn return_to_hub(&mut self) {
        let origin_rect = self.ui.state.hub.transition.origin_rect;
        let active_session_id = self
            .active_sealskin_session_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| self.ui.state.hub.transition.session_id_or_app_id.clone());
        self.ui
            .state
            .hub
            .transition
            .start_zoom_out(origin_rect, active_session_id);
        self.ui.state.hub_transition.set_target(1.0);
        self.mode = FrontMode::Hub;
        self.ui.state.snapshot.input_ownership = InputOwnership::Hub;
        self.ui.state.dashboard_open = false;
        self.ui.mark_dirty();

        let release_verb = self
            .grab
            .on_focus_lost()
            .unwrap_or_else(encoder::key_release_all);
        self.send_control(release_verb);
        self.pending_actions.push(WindowAction::SetGrab(false));

        if let Some(client) = self.sealskin_client.clone() {
            self.last_preview_refresh = Instant::now();
            self.spawn_sealskin_refresh(client);
        }
    }

    /// Resumes an already-connected background streaming session from the Session Hub without
    /// tearing down or reconnecting the underlying WebSocket transport.
    pub fn resume_active_session(&mut self) {
        if !self.has_active_session() {
            return;
        }
        self.mode = FrontMode::Streaming;
        self.ui.state.snapshot.input_ownership = InputOwnership::Streaming;
        self.ui.state.dashboard_open = false;
        self.ui.state.hub_transition.set_target(0.0);
        if self.ui.state.hub.transition.kind != HubTransitionKind::ZoomIn {
            let origin_rect = self.ui.state.hub.transition.origin_rect;
            let target = self
                .active_sealskin_session_id
                .clone()
                .filter(|id| !id.is_empty())
                .or_else(|| {
                    let prev = &self.ui.state.hub.transition.session_id_or_app_id;
                    (!prev.is_empty()).then(|| prev.clone())
                })
                .unwrap_or_else(|| "active_session".to_owned());
            self.ui
                .state
                .hub
                .transition
                .start_zoom_in(origin_rect, target);
        }
        self.ui.mark_dirty();
    }

    /// Synchronizes the primary display's physical stream resolution in [`Self::topology`] with
    /// incoming decoded video frame dimensions so absolute pointer mapping stays pixel-accurate.
    pub fn sync_primary_stream_size(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let primary = self.topology.primary();
        if primary.physical_width == width && primary.physical_height == height {
            return;
        }
        let scale = primary.scale_factor;
        let dpi = primary.scaling_dpi;
        let secondary = self.topology.secondary().cloned();
        let secondary_pos = self.topology.secondary_position();
        let mut updated = DisplayGeometry::from_physical(PRIMARY_DISPLAY_ID, width, height, scale);
        updated.scaling_dpi = dpi;
        let mut topology = DualMonitorTopology::new(updated);
        if let Some(sec) = secondary {
            topology.attach_secondary(sec, secondary_pos);
        }
        self.topology = topology;
    }

    fn spawn_sealskin_launch(
        &mut self,
        client: Arc<SealSkinClient>,
        app_id: String,
        open_url: Option<String>,
    ) {
        if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
            ws.active_launch = Some(UiLaunchProgress {
                launch_id: "pending".to_owned(),
                app_name: app_id.clone(),
                stage: "Starting remote session...".to_owned(),
                pct: 20,
                error: None,
            });
        }
        self.ui.mark_dirty();

        let tx = self.sealskin_tx.clone();
        let req = match open_url {
            Some(url) => LaunchRequest::Url(LaunchUrlRequest {
                app_id: app_id.clone(),
                url,
                homedir: None,
                extra: Map::new(),
            }),
            None => LaunchRequest::Simple(LaunchSimpleRequest {
                app_id: app_id.clone(),
                homedir: None,
                resolution: None,
                extra: Map::new(),
            }),
        };
        self.runtime.spawn(async move {
            match client
                .launch_and_poll(&req, Duration::from_millis(500), Duration::from_secs(90))
                .await
            {
                Ok(result) => {
                    let session_id = Some(result.session_id.clone());
                    let handoff = client.launch_result_handoff(&result, None);
                    match client.prepare_session_config(&handoff).await {
                        Ok(cfg) => {
                            let _ = tx
                                .send(SealSkinUpdate::LaunchReady {
                                    app_id,
                                    session_id,
                                    config: cfg,
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(SealSkinUpdate::LaunchFailed {
                                    app_id,
                                    error: err.to_string(),
                                })
                                .await;
                        }
                    }
                }
                Err(err) => {
                    let _ = tx
                        .send(SealSkinUpdate::LaunchFailed {
                            app_id,
                            error: err.to_string(),
                        })
                        .await;
                }
            }
        });
    }

    /// Starts an asynchronous WebSockets streaming session using `config` with persistent TOFU
    /// certificate pinning via [`Self::pin_store`].
    pub fn connect_direct(&mut self, mut config: ClientConfig) {
        self.disconnect();

        if matches!(config.tls_policy, TlsPolicy::SystemRoots) && config.tls_fingerprint.is_none() {
            config.tls_policy = TlsPolicy::Tofu {
                store: Arc::clone(&self.pin_store) as Arc<dyn selkies_client_core::TlsPinStore>,
            };
        }

        self.topology.update_display_size(
            PRIMARY_DISPLAY_ID,
            self.ui.metrics.width,
            self.ui.metrics.height,
            self.ui.metrics.scale,
        );
        let (aligned_w, aligned_h) = self.topology.primary().aligned_stream_size();
        config.initial_width = aligned_w;
        config.initial_height = aligned_h;
        config.display_scale = self.topology.primary().scale_factor;

        let endpoint_label = config.endpoint.clone();
        self.stream_title = format!("Selkies - {endpoint_label}");
        self.mode = FrontMode::Connecting;
        self.ui.state.snapshot.status = ConnectionStatus::Connecting;
        self.ui.state.snapshot.transport = config.transport;
        self.ui.state.snapshot.input_ownership = InputOwnership::Streaming;
        self.ui.state.dashboard_open = false;
        self.ui.mark_dirty();
        self.pending_actions
            .push(WindowAction::UpdateWindowTitle(self.stream_title.clone()));

        let (cmd_tx, cmd_rx) = mpsc::channel::<SessionCommand>(256);
        let (mic_tx, mic_rx) = mpsc::channel::<Bytes>(64);
        let (update_tx, update_rx) = mpsc::channel::<SessionUpdate>(512);
        let (video_tx, video_rx) = mpsc::channel::<DecodedFrame>(4);

        let session_config = config.clone();
        self.next_session_id = self.next_session_id.saturating_add(1);
        self.runtime.spawn(async move {
            run_background_session(session_config, cmd_rx, mic_rx, update_tx, video_tx).await;
        });

        self.session = Some(ActiveSession {
            config,
            cmd_tx,
            mic_tx,
            update_rx,
            video_rx,
        });
    }

    /// Gracefully disconnects any active session and returns to [`FrontMode::Hub`].
    pub fn disconnect(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = session.cmd_tx.try_send(SessionCommand::Disconnect);
        }
        self.active_sealskin_session_id = None;
        self.latest_video = None;
        self.still_overlay.clear();
        self.mode = FrontMode::Hub;
        "Selkies Hub".clone_into(&mut self.stream_title);
        self.ui.state.snapshot.status = ConnectionStatus::Disconnected;
        self.ui.state.snapshot.input_ownership = InputOwnership::Hub;
        self.ui.state.dashboard_open = false;
        self.ui.state.recording.active = false;
        self.ui.mark_dirty();
        self.pending_actions.push(WindowAction::SetGrab(false));
        self.pending_actions.push(WindowAction::SetMicCapture {
            enabled: false,
            mic_tx: None,
        });
        self.pending_actions
            .push(WindowAction::UpdateWindowTitle(self.stream_title.clone()));
    }

    /// Sends one raw Selkies control-plane verb to the active session (non-blocking).
    pub fn send_control(&self, verb: String) {
        if let Some(session) = &self.session {
            let _ = session.cmd_tx.try_send(SessionCommand::SendControl(verb));
        }
    }

    /// Sends a structured `SETTINGS,{json}` map to the active session (non-blocking).
    pub fn send_settings(&self, settings: Map<String, Value>) {
        if let Some(session) = &self.session {
            let _ = session
                .cmd_tx
                .try_send(SessionCommand::SendSettings(settings));
        }
    }

    /// Routes a normalized [`UiInput`] through [`SelkiesUi`] and executes every emitted
    /// [`UiCommand`].
    pub fn handle_ui_input(&mut self, input: &UiInput) {
        let commands = self.ui.handle_input(input);
        for cmd in commands {
            self.execute_ui_command(cmd);
        }
    }

    /// Updates primary display logical geometry and sends a Selkies `r,<w>x<h>` resize request
    /// when streaming.
    pub fn on_window_resized(&mut self, logical_w: u32, logical_h: u32, scale_factor: f32) {
        let mut metrics = self.ui.metrics;
        metrics.width = logical_w.max(1);
        metrics.height = logical_h.max(1);
        metrics.scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        self.handle_ui_input(&UiInput::Resize(metrics));

        self.topology.update_display_size(
            PRIMARY_DISPLAY_ID,
            metrics.width,
            metrics.height,
            metrics.scale,
        );

        if self.mode == FrontMode::Streaming {
            let (ew, eh) = self.topology.primary().aligned_stream_size();
            self.send_control(encoder::resize(ew, eh));
        }
    }

    /// Executes a single [`UiCommand`] emitted by [`SelkiesUi`].
    pub fn execute_ui_command(&mut self, cmd: UiCommand) {
        match cmd {
            UiCommand::SwitchShell(shell) => {
                self.vault.prefs.active_shell = shell;
                let _ = self.vault.save_prefs();
            }
            UiCommand::SetDisplayMode(mode) => {
                let fs = mode == DisplayMode::Fullscreen;
                self.grab.set_fullscreen(fs);
                self.pending_actions.push(WindowAction::SetFullscreen(fs));
            }
            UiCommand::ApplyPreset(preset_id) => {
                self.ui.state.active_preset_id = Some(preset_id.clone());
                self.ui.state.snapshot.active_preset = Some(preset_id);
            }
            UiCommand::SetSetting { key, value } => {
                self.handle_setting_command(&key, value);
            }
            UiCommand::ToggleStream { kind, enabled } => match kind {
                StreamKind::Video => {
                    self.send_control(if enabled {
                        "START_VIDEO".to_owned()
                    } else {
                        "STOP_VIDEO".to_owned()
                    });
                }
                StreamKind::Audio => {
                    self.pending_actions
                        .push(WindowAction::SetAudioPlayback(enabled));
                    self.send_control(if enabled {
                        "START_AUDIO".to_owned()
                    } else {
                        "STOP_AUDIO".to_owned()
                    });
                }
                StreamKind::Microphone => {
                    let mic_tx = self.session.as_ref().map(|s| s.mic_tx.clone());
                    self.pending_actions.push(WindowAction::SetMicCapture {
                        enabled,
                        mic_tx: if enabled { mic_tx } else { None },
                    });
                }
                StreamKind::Gamepad => {
                    self.pending_actions
                        .push(WindowAction::SetGamepadEnabled(enabled));
                    if !enabled {
                        for verb in self.gamepad_tracker.disconnect_all() {
                            self.send_control(verb);
                        }
                    }
                }
                StreamKind::Clipboard => {
                    self.clipboard.set_enabled(enabled);
                }
            },
            UiCommand::SetRecording(active) => {
                if let Some(session) = &self.session {
                    let _ = session
                        .cmd_tx
                        .try_send(SessionCommand::SetRecording(active));
                }
            }
            UiCommand::SetInputOwnership(ownership) => {
                self.ui.state.snapshot.input_ownership = ownership;
                match ownership {
                    InputOwnership::GamingLock => {
                        self.pending_actions.push(WindowAction::SetGrab(true));
                    }
                    InputOwnership::Hub | InputOwnership::OsdCaptured => {
                        if self.grab.is_grabbed() {
                            if let Some(kr) = self.grab.on_focus_lost() {
                                self.send_control(kr);
                            }
                            self.pending_actions.push(WindowAction::SetGrab(false));
                        }
                    }
                    InputOwnership::Streaming => {
                        if self.mode == FrontMode::Hub && self.has_active_session() {
                            self.resume_active_session();
                        }
                    }
                }
            }
            UiCommand::WmAction(action) => {
                if let Ok(json) = serde_json::to_string(&action) {
                    self.send_control(format!("wm,{json}"));
                }
            }
            UiCommand::Disconnect => {
                self.disconnect();
            }
            UiCommand::MediaControl { action, value } => {
                let verb = match value {
                    Some(v) => format!("media,{action},{v}"),
                    None => format!("media,{action}"),
                };
                self.send_control(verb);
            }
            UiCommand::LaunchSecondDisplay { direction } => {
                let pos = parse_display_position(&direction);
                if let Some(session) = &self.session {
                    let mut cfg = session.config.clone();
                    selkies_client_core::monitors::SECONDARY_DISPLAY_ID
                        .clone_into(&mut cfg.display_id);
                    cfg.display_position = Some(pos);
                    self.pending_actions
                        .push(WindowAction::LaunchSecondDisplay {
                            direction: pos,
                            config: cfg,
                        });
                } else {
                    self.ui.state.push_toast(
                        ToastLevel::Warn,
                        "Connect a primary session before launching Display 2",
                        2800,
                    );
                }
            }
            UiCommand::SetTouchGamepad(open) => {
                self.ui.state.touch_gamepad_open = open;
            }
            UiCommand::SetGamepadRumble(enabled) => {
                self.ui.state.gamepad_rumble = enabled;
                self.pending_actions
                    .push(WindowAction::SetGamepadRumble(enabled));
            }
            UiCommand::BrowseFiles { path } => {
                self.ui.state.files.loading = true;
                self.ui.state.files.error = None;
                if let Some(session) = &self.session {
                    let _ = session.cmd_tx.try_send(SessionCommand::BrowseFiles(path));
                }
            }
            UiCommand::DownloadFile { path } => {
                if let Some(session) = &self.session {
                    let _ = session.cmd_tx.try_send(SessionCommand::DownloadFile(path));
                }
            }
            UiCommand::DownloadFolder { path } => {
                self.ui.state.push_toast(
                    ToastLevel::Info,
                    format!("Folder archive download requested for {path}"),
                    2500,
                );
            }
            UiCommand::CreateFolder { path } => {
                if let Some(session) = &self.session {
                    let _ = session.cmd_tx.try_send(SessionCommand::CreateFolder(path));
                }
            }
            UiCommand::UploadFile | UiCommand::UploadFileTo { .. } => {
                self.ui.state.push_toast(
                    ToastLevel::Info,
                    "Drag and drop a file onto the window to upload it",
                    3000,
                );
            }
            UiCommand::AppsAction { op, app, job_id } => {
                let verb = match (app, job_id) {
                    (Some(a), Some(j)) => format!("apps,{op},{a},{j}"),
                    (Some(a), None) => format!("apps,{op},{a}"),
                    (None, Some(j)) => format!("apps,{op},,{j}"),
                    (None, None) => format!("apps,{op}"),
                };
                self.send_control(verb);
            }
            UiCommand::RequestAppIcons { .. } => {}
            UiCommand::CopyShareLink { slot } => {
                if let Some(session) = &self.session {
                    let link = format!("{}#{}", session.config.endpoint, slot);
                    self.clipboard.on_remote_text(&link, false);
                    self.ui.state.push_toast(
                        ToastLevel::Success,
                        format!("Copied {slot} link to clipboard"),
                        2200,
                    );
                }
            }
            UiCommand::SelectAudioDevice { kind, device_id } => {
                self.pending_actions
                    .push(WindowAction::SelectAudioDevice { kind, device_id });
            }
            UiCommand::CopyClipboardSecret => {
                if self.clipboard.copy_secret_to_local() {
                    self.ui.state.push_toast(
                        ToastLevel::Success,
                        "Copied secret clipboard entry locally",
                        2000,
                    );
                }
            }
            UiCommand::SetClipboardText(text) => {
                for verb in self.clipboard.encode_explicit_text(&text) {
                    self.send_control(verb);
                }
            }
            UiCommand::SetStatsOverlay { .. } => {}
            UiCommand::SaveActivatorPosition {
                x_frac,
                y_frac,
                edge,
            } => {
                self.vault.prefs.activator_pos = Some(ActivatorPosition {
                    x_frac,
                    y_frac,
                    edge,
                });
                let _ = self.vault.save_prefs();
            }
            UiCommand::HubConnectDirect { url, username } => {
                let mut cfg = ClientConfig::new(url.clone());
                if let Some(saved) = self.vault.prefs.saved_hosts.iter().find(|h| h.url == url) {
                    cfg.auth = self.vault.host_auth(&saved.id);
                    cfg.transport = saved.transport;
                    cfg.tls_fingerprint.clone_from(&saved.tls_fingerprint);
                } else if let Some(user) = username {
                    cfg.auth = AuthConfig::Basic {
                        username: user,
                        password: String::new(),
                    };
                }
                self.connect_direct(cfg);
            }
            UiCommand::HubLaunchApp { app_id } => {
                if let Some(client) = self.sealskin_client.clone() {
                    let open_url = self
                        .sealskin_launch
                        .as_ref()
                        .and_then(|cfg| cfg.open_url.clone());
                    self.spawn_sealskin_launch(client, app_id, open_url);
                } else {
                    self.ui.state.push_toast(
                        ToastLevel::Warn,
                        "Pair a SealSkin server before launching catalog apps",
                        3000,
                    );
                }
            }
            UiCommand::HubAttachSession { session_id } => {
                if self.has_active_session()
                    && self.active_sealskin_session_id.as_deref() == Some(session_id.as_str())
                {
                    self.resume_active_session();
                } else if let Some(client) = self.sealskin_client.clone() {
                    if let Some(info) = self
                        .sealskin_sessions
                        .iter()
                        .find(|s| s.session_id == session_id)
                        .cloned()
                    {
                        let tx = self.sealskin_tx.clone();
                        let label = info.app_name.clone().unwrap_or_else(|| session_id.clone());
                        let sid = info.session_id.clone();
                        self.runtime.spawn(async move {
                            let handoff = client.session_handoff(&info, None);
                            match client.prepare_session_config(&handoff).await {
                                Ok(cfg) => {
                                    let _ = tx
                                        .send(SealSkinUpdate::LaunchReady {
                                            app_id: label,
                                            session_id: Some(sid),
                                            config: cfg,
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(SealSkinUpdate::LaunchFailed {
                                            app_id: label,
                                            error: err.to_string(),
                                        })
                                        .await;
                                }
                            }
                        });
                    } else {
                        self.ui.state.push_toast(
                            ToastLevel::Warn,
                            format!("Session {session_id} is no longer listed"),
                            3000,
                        );
                    }
                } else {
                    self.ui.state.push_toast(
                        ToastLevel::Warn,
                        "Pair a SealSkin server before attaching to sessions",
                        3000,
                    );
                }
            }
            UiCommand::HubStopSession { session_id } => {
                if let Some(client) = self.sealskin_client.clone() {
                    let tx = self.sealskin_tx.clone();
                    self.runtime.spawn(async move {
                        let result = client
                            .stop_session(&session_id)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx
                            .send(SealSkinUpdate::SessionStopped { session_id, result })
                            .await;
                    });
                }
            }
            UiCommand::ReturnToHub => {
                self.return_to_hub();
            }
            UiCommand::WindowMinimize => {
                self.pending_actions.push(WindowAction::Minimize);
            }
            UiCommand::WindowToggleMaximize => {
                self.pending_actions.push(WindowAction::ToggleMaximize);
            }
            UiCommand::WindowStartDrag => {
                self.pending_actions.push(WindowAction::StartDrag);
            }
            UiCommand::WindowClose => {
                self.pending_actions.push(WindowAction::RequestClose);
            }
            UiCommand::HubRefresh => {
                if let Some(client) = self.sealskin_client.clone() {
                    self.last_preview_refresh = Instant::now();
                    self.spawn_sealskin_refresh(client);
                }
            }
            UiCommand::HubPairSealSkin { target } => match parse_pairing_payload(&target) {
                Ok(payload @ PairingPayload::DirectSelkies { .. }) => {
                    if let Ok(cfg) = payload.into_direct_client_config() {
                        self.connect_direct(cfg);
                    }
                }
                Ok(payload) => {
                    let auth_kind = match &payload {
                        PairingPayload::SealSkinServer {
                            key_file: Some(_), ..
                        } => SealSkinAuthKind::KeyFileE2eeV2,
                        _ => SealSkinAuthKind::ApplicationKey,
                    };
                    match payload.into_server_profile("SealSkin") {
                        Ok(profile) => {
                            let record = SealSkinProfileRecord {
                                id: format!(
                                    "sealskin-{}",
                                    self.vault.prefs.sealskin_profiles.len() + 1
                                ),
                                name: profile.name.clone(),
                                url: profile.url.clone(),
                                auth_kind,
                                tls_fingerprint: profile.tls_fingerprint.clone(),
                            };
                            let secret = match auth_kind {
                                SealSkinAuthKind::ApplicationKey => SealSkinSecret {
                                    app_key: Some(target.clone()),
                                    key_file_path: None,
                                    key_file_payload: None,
                                },
                                SealSkinAuthKind::KeyFileE2eeV2 => SealSkinSecret {
                                    app_key: None,
                                    key_file_path: None,
                                    key_file_payload: Some(target.clone()),
                                },
                            };
                            let _ = self.vault.upsert_sealskin_profile(record, Some(secret));
                            self.activate_sealskin_profile(profile, auth_kind, None, None);
                        }
                        Err(err) => {
                            self.ui.state.push_toast(
                                ToastLevel::Error,
                                format!("Pairing target invalid: {err}"),
                                4000,
                            );
                        }
                    }
                }
                Err(err) => {
                    self.ui.state.push_toast(
                        ToastLevel::Error,
                        format!("Unable to parse pairing target: {err}"),
                        4000,
                    );
                }
            },
        }
    }

    fn handle_setting_command(&mut self, key: &str, value: Value) {
        match key {
            "grab_shortcut" => {
                if let Some(spec) = value.as_str() {
                    self.set_grab_shortcut_spec(spec);
                }
            }
            "theme_dark" => {
                if let Some(dark) = value.as_bool() {
                    self.vault.prefs.theme_dark = dark;
                    self.ui.state.theme_dark = dark;
                    let _ = self.vault.save_prefs();
                }
            }
            "hub_connect_host" => {
                if let Some(obj) = value.as_object() {
                    let host_id = obj.get("id").and_then(Value::as_str).unwrap_or_default();
                    let url = obj.get("url").and_then(Value::as_str).unwrap_or_default();
                    if !url.is_empty() {
                        let mut cfg = ClientConfig::new(url);
                        cfg.auth = self.vault.host_auth(host_id);
                        if let Some(saved) = self
                            .vault
                            .prefs
                            .saved_hosts
                            .iter()
                            .find(|h| h.id == host_id)
                        {
                            cfg.transport = saved.transport;
                            cfg.tls_fingerprint.clone_from(&saved.tls_fingerprint);
                        }
                        self.connect_direct(cfg);
                    }
                }
            }
            "sealskin_launch_app" => {
                if let Some(app_id) = value.as_str() {
                    if let Some(cfg) = self.sealskin_launch.as_mut() {
                        cfg.launch_app_id = Some(app_id.to_owned());
                    }
                    self.ui.state.push_toast(
                        ToastLevel::Info,
                        format!("SealSkin launch queued for {app_id}"),
                        2500,
                    );
                }
            }
            "framerate" => {
                if let Some(fps) = value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    self.send_control(encoder::target_fps(fps));
                }
                self.forward_single_setting(key, value);
            }
            "video_bitrate" => {
                if let Some(kbps) = value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    self.send_control(encoder::video_bitrate(kbps));
                }
                self.forward_single_setting(key, value);
            }
            "audio_bitrate" => {
                if let Some(kbps) = value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    self.send_control(encoder::audio_bitrate(kbps));
                }
                self.forward_single_setting(key, value);
            }
            "encoder" => {
                if let Some(enc) = value.as_str() {
                    self.send_control(encoder::encoder_verb(enc));
                }
                self.forward_single_setting(key, value);
            }
            "rate_control_mode" => {
                if let Some(mode_str) = value.as_str() {
                    let rc = if mode_str.eq_ignore_ascii_case("crf") {
                        RateControlMode::Crf
                    } else {
                        RateControlMode::Cbr
                    };
                    self.send_control(encoder::rate_control_mode(rc));
                }
                self.forward_single_setting(key, value);
            }
            "video_crf" => {
                if let Some(crf) = value.as_u64().and_then(|v| u8::try_from(v).ok()) {
                    self.send_control(encoder::crf(crf));
                }
                self.forward_single_setting(key, value);
            }
            "scaling_dpi" => {
                if let Some(dpi) = value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    let _ = self.topology.set_display_dpi(PRIMARY_DISPLAY_ID, dpi);
                    self.send_control(encoder::scaling_dpi(dpi));
                }
                self.forward_single_setting(key, value);
            }
            _ => {
                self.forward_single_setting(key, value);
            }
        }
    }

    fn forward_single_setting(&self, key: &str, value: Value) {
        let mut map = Map::new();
        map.insert(key.to_owned(), value);
        self.send_settings(map);
    }

    /// Drains inbound decoded video frames and transport/HTTP updates from the background session,
    /// returning `true` if visuals changed and the host should redraw.
    pub fn poll_session_events(&mut self) -> bool {
        let mut needs_redraw = false;
        let mut updates = Vec::new();
        let mut newest_frame: Option<DecodedFrame> = None;

        if let Some(session) = self.session.as_mut() {
            while let Ok(frame) = session.video_rx.try_recv() {
                newest_frame = Some(frame);
            }
            while let Ok(update) = session.update_rx.try_recv() {
                updates.push(update);
            }
        }

        if let Some(frame) = newest_frame {
            self.sync_primary_stream_size(frame.width, frame.height);
            self.latest_video = Some(frame);
            needs_redraw = true;
        }

        for update in updates {
            if self.apply_session_update(update) {
                needs_redraw = true;
            }
        }

        let mut ss_updates = Vec::new();
        while let Ok(update) = self.sealskin_rx.try_recv() {
            ss_updates.push(update);
        }
        for update in ss_updates {
            if self.apply_sealskin_update(update) {
                needs_redraw = true;
            }
        }

        needs_redraw
    }

    fn apply_sealskin_update(&mut self, update: SealSkinUpdate) -> bool {
        match update {
            SealSkinUpdate::WorkspaceRefreshed { apps, sessions } => {
                let mut counts: BTreeMap<String, u32> = BTreeMap::new();
                for sess in &sessions {
                    if let Some(app_id) = &sess.app_id {
                        *counts.entry(app_id.clone()).or_insert(0) += 1;
                    }
                }
                let app_cards: Vec<SealSkinAppCard> = apps
                    .into_iter()
                    .map(|app| {
                        let running_count = counts.get(&app.id).copied().unwrap_or(0);
                        SealSkinAppCard {
                            id: app.id.clone(),
                            name: if app.name.is_empty() {
                                app.id
                            } else {
                                app.name
                            },
                            category: app.category.unwrap_or_else(|| "Apps".to_owned()),
                            running_count,
                            logo_path: app.icon,
                            nvidia_support: app.nvidia_support,
                            url_support: app.supports_url,
                            dri3_support: app.dri3_support,
                        }
                    })
                    .collect();
                let running_cards: Vec<RunningSessionCard> = sessions
                    .iter()
                    .map(|sess| RunningSessionCard {
                        session_id: sess.session_id.clone(),
                        app_id: sess.app_id.clone().unwrap_or_default(),
                        app_name: sess
                            .app_name
                            .clone()
                            .or_else(|| sess.app_id.clone())
                            .unwrap_or_else(|| sess.session_id.clone()),
                        status: if sess.status.is_empty() {
                            "running".to_owned()
                        } else {
                            sess.status.clone()
                        },
                        can_reattach: !sess.status.eq_ignore_ascii_case("stopped"),
                    })
                    .collect();
                let previous_ids: Vec<String> = self
                    .sealskin_sessions
                    .iter()
                    .map(|s| s.session_id.clone())
                    .collect();
                for old_id in previous_ids {
                    if !sessions.iter().any(|s| s.session_id == old_id) {
                        self.ui.state.remove_hub_session_preview(&old_id);
                    }
                }
                self.sealskin_sessions = sessions;
                self.last_preview_refresh = Instant::now();
                if let Some(client) = self.sealskin_client.clone() {
                    self.spawn_app_logo_fetches(&client, &app_cards);
                    self.spawn_session_previews_fetch(&client);
                }
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.connected = true;
                    ws.apps = app_cards;
                    ws.running = running_cards;
                }
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::AppLogoDecoded {
                app_id,
                width,
                height,
                rgba,
            } => {
                self.ui.state.set_hub_app_logo(&app_id, width, height, rgba);
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::SessionPreviewDecoded {
                session_id,
                width,
                height,
                rgba,
            } => {
                self.ui
                    .state
                    .set_hub_session_preview(&session_id, width, height, rgba);
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::WorkspaceError(err) => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.connected = false;
                }
                self.ui
                    .state
                    .push_toast(ToastLevel::Error, format!("SealSkin error: {err}"), 4500);
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::LaunchReady {
                app_id,
                session_id,
                config,
            } => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.active_launch = None;
                }
                self.ui.state.push_toast(
                    ToastLevel::Success,
                    format!("SealSkin session ready for {app_id}"),
                    2500,
                );
                self.connect_direct(config);
                self.active_sealskin_session_id = session_id;
                true
            }
            SealSkinUpdate::LaunchFailed { app_id, error } => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.active_launch = Some(UiLaunchProgress {
                        launch_id: String::new(),
                        app_name: app_id.clone(),
                        stage: "Failed".to_owned(),
                        pct: 0,
                        error: Some(error.clone()),
                    });
                }
                self.ui.state.push_toast(
                    ToastLevel::Error,
                    format!("Failed to launch {app_id}: {error}"),
                    5000,
                );
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::SessionStopped { session_id, result } => {
                match result {
                    Ok(()) => {
                        self.ui.state.push_toast(
                            ToastLevel::Info,
                            format!("Stopped session {session_id}"),
                            2500,
                        );
                        if let Some(client) = self.sealskin_client.clone() {
                            self.spawn_sealskin_refresh(client);
                        }
                    }
                    Err(err) => {
                        self.ui.state.push_toast(
                            ToastLevel::Error,
                            format!("Failed to stop {session_id}: {err}"),
                            4000,
                        );
                    }
                }
                self.ui.mark_dirty();
                true
            }
        }
    }

    /// Polls local clipboard changes and sends any new UTF-8 clipboard text to the remote server.
    pub fn poll_local_clipboard(&mut self) {
        if self.mode != FrontMode::Streaming {
            return;
        }
        let verbs = self.clipboard.poll_local_changes();
        for verb in verbs {
            self.send_control(verb);
        }
    }

    fn apply_session_update(&mut self, update: SessionUpdate) -> bool {
        match update {
            SessionUpdate::Connected { endpoint } => {
                self.mode = FrontMode::Streaming;
                self.ui.state.snapshot.status = ConnectionStatus::Connected;
                self.ui.state.snapshot.input_ownership = InputOwnership::Streaming;
                if self.ui.state.hub.transition.kind == HubTransitionKind::Idle
                    && !self.ui.state.hub.transition.origin_rect.is_empty()
                {
                    let origin = self.ui.state.hub.transition.origin_rect;
                    let target = self
                        .active_sealskin_session_id
                        .clone()
                        .filter(|id| !id.is_empty())
                        .unwrap_or_else(|| {
                            self.ui.state.hub.transition.session_id_or_app_id.clone()
                        });
                    self.ui.state.hub.transition.start_zoom_in(origin, target);
                }
                self.ui.state.push_toast(
                    ToastLevel::Success,
                    format!("Connected to {endpoint}"),
                    2500,
                );
                self.ui.mark_dirty();
                // Record bookmark in vault if not already present.
                let already_saved = self
                    .vault
                    .prefs
                    .saved_hosts
                    .iter()
                    .any(|h| h.url == endpoint);
                if !already_saved {
                    let host = SavedHost {
                        id: format!("host-{}", self.vault.prefs.saved_hosts.len() + 1),
                        name: endpoint.clone(),
                        url: endpoint,
                        transport: self.ui.state.snapshot.transport,
                        tls_fingerprint: None,
                        last_connected_ms: None,
                    };
                    let _ = self.vault.upsert_host(host, None);
                    self.ui
                        .state
                        .hub
                        .saved_hosts
                        .clone_from(&self.vault.prefs.saved_hosts);
                }
                true
            }
            SessionUpdate::ConnectionFailed(err) => {
                self.session = None;
                self.mode = FrontMode::Error(err.clone());
                self.ui.state.snapshot.status = ConnectionStatus::Failed;
                self.ui.state.snapshot.input_ownership = InputOwnership::Hub;
                self.ui.state.push_toast(
                    ToastLevel::Error,
                    format!("Connection failed: {err}"),
                    5000,
                );
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::ConnectionChanged(status) => {
                self.ui.state.snapshot.status = status;
                match status {
                    ConnectionStatus::Connected => {
                        self.mode = FrontMode::Streaming;
                    }
                    ConnectionStatus::Disconnected => {
                        self.mode = FrontMode::Hub;
                        self.ui.state.snapshot.input_ownership = InputOwnership::Hub;
                    }
                    ConnectionStatus::Failed => {
                        self.mode = FrontMode::Error("session closed unexpectedly".to_owned());
                        self.ui.state.snapshot.input_ownership = InputOwnership::Hub;
                    }
                    ConnectionStatus::Connecting | ConnectionStatus::Reconnecting => {}
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::RoleChanged(role) => {
                self.ui.state.snapshot.role = role;
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::ViewerGrantsChanged(grants) => {
                self.ui.state.snapshot.viewer_grants = grants;
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::ServerSettings(map) => {
                let parsed = parse_server_settings_map(&map);
                self.ui.state.settings.apply_server_settings(parsed);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::StillUpdate(still) => {
                if let Err(err) = self.still_overlay.apply(&still) {
                    log::debug!(target: "front", "ignoring still-overlay update error: {err}");
                    false
                } else {
                    true
                }
            }
            SessionUpdate::AudioPacket(pkt) => {
                self.pending_actions
                    .push(WindowAction::PushAudioPacket(pkt));
                false
            }
            SessionUpdate::PacingHint(hint) => {
                self.pending_actions
                    .push(WindowAction::AudioPacingHint(hint));
                false
            }
            SessionUpdate::Telemetry(snap) => {
                self.ui.state.snapshot.telemetry = snap;
                let elapsed = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(0);
                self.ui.state.telemetry.push(TelemetrySample {
                    timestamp_ms: elapsed,
                    fps: snap.fps,
                    rtt_ms: snap.rtt_ms,
                    video_bitrate_kbps: snap.video_bitrate_kbps,
                    audio_bitrate_kbps: snap.audio_bitrate_kbps,
                    decode_ms: snap.decode_ms,
                    packet_loss_pct: snap.packet_loss_pct,
                    jitter_ms: snap.jitter_ms,
                    ..TelemetrySample::default()
                });
                if snap.width > 0 && snap.height > 0 {
                    self.ui.state.stream_info.resolution_label =
                        format!("{}x{} @ {:.0} fps", snap.width, snap.height, snap.fps);
                }
                if self.ui.stats_active() {
                    self.ui.mark_dirty();
                    true
                } else {
                    false
                }
            }
            SessionUpdate::ClipboardText {
                text,
                truncated,
                secret,
            } => {
                self.clipboard.on_remote_text(&text, secret);
                self.ui.state.clipboard.text = if secret { String::new() } else { text };
                self.ui.state.clipboard.truncated = truncated;
                self.ui.state.clipboard.secret = secret;
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::CursorUpdate(cursor) => {
                log::debug!(target: "front", "received cursor update ({} bytes)", cursor.len());
                false
            }
            SessionUpdate::ControlText(text) => {
                log::debug!(target: "front", "received control text ({} bytes)", text.len());
                false
            }
            SessionUpdate::GamepadRumble(cmd) => {
                self.pending_actions.push(WindowAction::TriggerRumble(cmd));
                false
            }
            SessionUpdate::Notice(msg) => {
                self.ui.state.push_toast(ToastLevel::Info, msg, 3000);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::FilesBrowsed { path, result } => {
                self.ui.state.files.loading = false;
                match result {
                    Ok(resp) => {
                        self.ui.state.files.cwd = if resp.path.is_empty() {
                            path
                        } else {
                            resp.path
                        };
                        self.ui.state.files.error = None;
                        self.ui.state.files.entries = resp
                            .entries
                            .into_iter()
                            .map(|e| FileEntry {
                                name: e.name,
                                path: e.path,
                                is_dir: e.is_dir,
                                size: e.size,
                                mtime: e.mtime,
                            })
                            .collect();
                    }
                    Err(err) => {
                        self.ui.state.files.error = Some(err);
                    }
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::FolderCreated { path, result } => {
                match result {
                    Ok(()) => {
                        self.ui.state.push_toast(
                            ToastLevel::Success,
                            format!("Created folder {path}"),
                            2500,
                        );
                    }
                    Err(err) => {
                        self.ui.state.push_toast(
                            ToastLevel::Error,
                            format!("Folder creation failed: {err}"),
                            4000,
                        );
                    }
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::FileDownloaded { path, result } => {
                match result {
                    Ok(bytes) => {
                        self.ui.state.push_toast(
                            ToastLevel::Success,
                            format!("Downloaded {path} ({bytes} bytes)"),
                            3000,
                        );
                    }
                    Err(err) => {
                        self.ui.state.push_toast(
                            ToastLevel::Error,
                            format!("Download failed: {err}"),
                            4000,
                        );
                    }
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::RecordingUpdated(result) => {
                match result {
                    Ok(status) => {
                        self.ui.state.recording.active = status.active;
                        self.ui.state.snapshot.recording_active = status.active;
                        self.ui.state.recording.file_name = status.path;
                        self.ui.state.recording.elapsed_secs = status.duration_s.max(0.0) as u32;
                    }
                    Err(err) => {
                        self.ui.state.push_toast(
                            ToastLevel::Error,
                            format!("Recording error: {err}"),
                            4000,
                        );
                    }
                }
                self.ui.mark_dirty();
                true
            }
        }
    }
}

/// Converts a Selkies server `SETTINGS` JSON object into `selkies-ui`'s `ServerSettingState` map.
fn parse_server_settings_map(raw: &Map<String, Value>) -> BTreeMap<String, ServerSettingState> {
    let mut out = BTreeMap::new();
    for (key, val) in raw {
        if let Some(obj) = val.as_object()
            && obj.contains_key("value")
        {
            let state = ServerSettingState {
                value: obj.get("value").cloned().unwrap_or(Value::Null),
                locked: obj.get("locked").and_then(Value::as_bool).unwrap_or(false),
                overridden: obj
                    .get("overridden")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                allowed: obj.get("allowed").and_then(Value::as_array).cloned(),
                min: obj.get("min").and_then(Value::as_f64),
                max: obj.get("max").and_then(Value::as_f64),
            };
            out.insert(key.clone(), state);
        } else {
            out.insert(
                key.clone(),
                ServerSettingState {
                    value: val.clone(),
                    ..ServerSettingState::default()
                },
            );
        }
    }
    out
}

/// Decodes a PNG or JPEG image payload into tightly packed straight-alpha RGBA8 pixels.
///
/// Detects PNG via its 8-byte signature (`\x89PNG\r\n\x1a\n`, expanding indexed palettes,
/// grayscale, grayscale+alpha, and RGB into RGBA8 via `png::Decoder`) and JPEG via its SOI marker
/// (`0xFF 0xD8`, decoding directly into RGBA8 via `zune_jpeg::JpegDecoder`). Rejects empty,
/// unrecognized, zero-dimension, and oversized (`> 2048px`) images before allocating buffers.
pub fn decode_image_to_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if bytes.is_empty() {
        return Err("empty image payload".to_owned());
    }

    if bytes.starts_with(PNG_MAGIC) {
        return decode_png_preview_rgba8(bytes);
    }

    if bytes.starts_with(JPEG_MAGIC) {
        return decode_jpeg_preview_rgba8(bytes);
    }

    Err("unsupported image format (expected PNG or JPEG)".to_owned())
}

fn validate_preview_dimensions(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err(format!("invalid zero image dimensions {width}x{height}"));
    }
    if width > MAX_PREVIEW_IMAGE_DIMENSION || height > MAX_PREVIEW_IMAGE_DIMENSION {
        return Err(format!(
            "image dimensions {width}x{height} exceed maximum {MAX_PREVIEW_IMAGE_DIMENSION}px"
        ));
    }
    let pixel_count = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .ok_or_else(|| "image pixel count overflow".to_owned())?;
    let rgba_bytes = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "image RGBA byte size overflow".to_owned())?;
    if rgba_bytes > MAX_PREVIEW_DECODE_MEMORY_BYTES {
        return Err(format!(
            "decoded RGBA size {rgba_bytes} exceeds limit {MAX_PREVIEW_DECODE_MEMORY_BYTES}"
        ));
    }
    Ok(pixel_count)
}

fn decode_png_preview_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let limits = PngLimits {
        bytes: MAX_PREVIEW_DECODE_MEMORY_BYTES,
    };
    let mut decoder = PngDecoder::new_with_limits(Cursor::new(bytes), limits);
    decoder.set_transformations(PngTransformations::EXPAND | PngTransformations::STRIP_16);

    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("PNG header decode error: {err}"))?;
    let info = reader.info();
    let _ = validate_preview_dimensions(info.width, info.height)?;

    let out_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer size overflow".to_owned())?;
    if out_size > MAX_PREVIEW_DECODE_MEMORY_BYTES {
        return Err(format!(
            "PNG decoded buffer size {out_size} exceeds limit {MAX_PREVIEW_DECODE_MEMORY_BYTES}"
        ));
    }

    let mut raw = vec![0u8; out_size];
    let frame = reader
        .next_frame(&mut raw)
        .map_err(|err| format!("PNG frame decode error: {err}"))?;
    let pixel_count = validate_preview_dimensions(frame.width, frame.height)?;
    let data = &raw[..frame.buffer_size()];
    let rgba_len = pixel_count * 4;

    let rgba = match frame.color_type {
        PngColorType::Rgba => {
            if data.len() != rgba_len {
                return Err("PNG RGBA output length mismatch".to_owned());
            }
            data.to_vec()
        }
        PngColorType::Rgb => {
            if data.len() != pixel_count * 3 {
                return Err("PNG RGB output length mismatch".to_owned());
            }
            let mut out = Vec::with_capacity(rgba_len);
            for rgb in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        PngColorType::Grayscale => {
            if data.len() != pixel_count {
                return Err("PNG grayscale output length mismatch".to_owned());
            }
            let mut out = Vec::with_capacity(rgba_len);
            for &g in data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        PngColorType::GrayscaleAlpha => {
            if data.len() != pixel_count * 2 {
                return Err("PNG grayscale-alpha output length mismatch".to_owned());
            }
            let mut out = Vec::with_capacity(rgba_len);
            for ga in data.as_chunks::<2>().0 {
                out.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            out
        }
        PngColorType::Indexed => {
            return Err("unexpected unexpanded indexed PNG payload".to_owned());
        }
    };

    Ok((frame.width, frame.height, rgba))
}

fn decode_jpeg_preview_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let max_dim = usize::try_from(MAX_PREVIEW_IMAGE_DIMENSION)
        .map_err(|_| "preview dimension limit exceeds usize".to_owned())?;
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(max_dim)
        .set_max_height(max_dim);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|err| format!("JPEG header decode error: {err}"))?;
    if let Some((w, h)) = decoder.dimensions() {
        let width = u32::try_from(w).map_err(|_| "JPEG width exceeds u32".to_owned())?;
        let height = u32::try_from(h).map_err(|_| "JPEG height exceeds u32".to_owned())?;
        let _ = validate_preview_dimensions(width, height)?;
    }

    let rgba = decoder
        .decode()
        .map_err(|err| format!("JPEG pixel decode error: {err}"))?;
    let (w, h) = decoder
        .dimensions()
        .ok_or_else(|| "JPEG decoder returned no dimensions".to_owned())?;
    let width = u32::try_from(w).map_err(|_| "JPEG width exceeds u32".to_owned())?;
    let height = u32::try_from(h).map_err(|_| "JPEG height exceeds u32".to_owned())?;
    let pixel_count = validate_preview_dimensions(width, height)?;
    if rgba.len() != pixel_count * 4 {
        return Err(format!(
            "JPEG RGBA length mismatch: got {}, expected {}",
            rgba.len(),
            pixel_count * 4
        ));
    }

    Ok((width, height, rgba))
}

/// Parses a UI direction string (`"left"`, `"right"`, `"up"`, `"down"`) into [`DisplayPosition`].
#[must_use]
pub fn parse_display_position(direction: &str) -> DisplayPosition {
    if direction.eq_ignore_ascii_case("left") {
        DisplayPosition::Left
    } else if direction.eq_ignore_ascii_case("up") {
        DisplayPosition::Up
    } else if direction.eq_ignore_ascii_case("down") {
        DisplayPosition::Down
    } else {
        DisplayPosition::Right
    }
}

/// Background Tokio task owning `WsTransport`, `AutoVideoDecoder`, and `SelkiesHttpClient`.
async fn run_background_session(
    config: ClientConfig,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    mut mic_rx: mpsc::Receiver<Bytes>,
    update_tx: mpsc::Sender<SessionUpdate>,
    video_tx: mpsc::Sender<DecodedFrame>,
) {
    let endpoint = config.endpoint.clone();
    let http_client = SelkiesHttpClient::new(&config).ok();
    let transport = match WsTransport::connect(config).await {
        Ok(ws) => Arc::new(ws),
        Err(err) => {
            let _ = update_tx
                .send(SessionUpdate::ConnectionFailed(err.to_string()))
                .await;
            return;
        }
    };

    let _ = update_tx.send(SessionUpdate::Connected { endpoint }).await;

    // Dedicated video decode + inbound transport event loop.
    let rx_transport = Arc::clone(&transport);
    let rx_updates = update_tx.clone();
    let reader_task = tokio::spawn(async move {
        let mut decoder = AutoVideoDecoder::new();
        let mut last_keyframe_req: Option<Instant> = None;
        while let Some(ev) = rx_transport.recv_event().await {
            match ev {
                TransportEvent::VideoFrame(frame) => {
                    let frame_id = frame.frame_id;
                    let t0 = Instant::now();
                    match decoder.decode_video(&frame) {
                        Ok(Some(decoded)) => {
                            let decode_ms = t0.elapsed().as_secs_f32() * 1000.0;
                            let _ = rx_transport.send_frame_ack(frame_id, decode_ms).await;
                            let _ = video_tx.try_send(decoded);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            log::debug!(target: "decode", "video frame decode error: {err}");
                            if last_keyframe_req
                                .is_none_or(|prev| prev.elapsed() >= KEYFRAME_REQUEST_COOLDOWN)
                            {
                                last_keyframe_req = Some(Instant::now());
                                let _ =
                                    rx_transport.send_control(encoder::request_keyframe()).await;
                            }
                        }
                    }
                }
                TransportEvent::JpegStripe(stripe) => {
                    let frame_id = stripe.frame_id;
                    let t0 = Instant::now();
                    if let Ok(decoded) = decoder.decode_jpeg_stripe(&stripe) {
                        let decode_ms = t0.elapsed().as_secs_f32() * 1000.0;
                        let _ = rx_transport.send_frame_ack(frame_id, decode_ms).await;
                        let _ = video_tx.try_send(decoded);
                    }
                }
                TransportEvent::StillUpdate(still) => {
                    let _ = rx_updates.try_send(SessionUpdate::StillUpdate(still));
                }
                TransportEvent::AudioPacket(pkt) => {
                    let _ = rx_updates.try_send(SessionUpdate::AudioPacket(pkt));
                }
                TransportEvent::PacingHint(hint) => {
                    let _ = rx_updates.try_send(SessionUpdate::PacingHint(hint));
                }
                TransportEvent::Telemetry(snap) => {
                    let _ = rx_updates.try_send(SessionUpdate::Telemetry(snap));
                }
                TransportEvent::ConnectionChanged(status) => {
                    let _ = rx_updates
                        .send(SessionUpdate::ConnectionChanged(status))
                        .await;
                }
                TransportEvent::RoleChanged(role) => {
                    let _ = rx_updates.send(SessionUpdate::RoleChanged(role)).await;
                }
                TransportEvent::ViewerGrantsChanged(grants) => {
                    let _ = rx_updates
                        .send(SessionUpdate::ViewerGrantsChanged(grants))
                        .await;
                }
                TransportEvent::ServerSettings(map) => {
                    let _ = rx_updates.send(SessionUpdate::ServerSettings(map)).await;
                }
                TransportEvent::ClipboardText {
                    text,
                    truncated,
                    secret,
                } => {
                    let _ = rx_updates.try_send(SessionUpdate::ClipboardText {
                        text,
                        truncated,
                        secret,
                    });
                }
                TransportEvent::CursorUpdate(cursor) => {
                    let _ = rx_updates.try_send(SessionUpdate::CursorUpdate(cursor));
                }
                TransportEvent::GamepadRumble {
                    slot,
                    strong,
                    weak,
                    duration_ms,
                } => {
                    let _ = rx_updates.try_send(SessionUpdate::GamepadRumble(RumbleCommand {
                        slot,
                        strong,
                        weak,
                        duration_ms,
                    }));
                }
                TransportEvent::ControlText(text) => {
                    let _ = rx_updates.try_send(SessionUpdate::ControlText(text));
                }
                TransportEvent::Notice(msg) => {
                    let _ = rx_updates.try_send(SessionUpdate::Notice(msg));
                }
            }
        }
    });

    // Outbound command + microphone Opus uplink loop.
    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SessionCommand::SendControl(text)) => {
                        let _ = transport.send_control(text).await;
                    }
                    Some(SessionCommand::SendSettings(map)) => {
                        let _ = transport.send_settings(map).await;
                    }
                    Some(SessionCommand::BrowseFiles(path)) => {
                        if let Some(http) = http_client.clone() {
                            let tx = update_tx.clone();
                            tokio::spawn(async move {
                                let res = http.browse_files(&path).await.map_err(|e| e.to_string());
                                let _ = tx.send(SessionUpdate::FilesBrowsed { path, result: res }).await;
                            });
                        }
                    }
                    Some(SessionCommand::CreateFolder(path)) => {
                        if let Some(http) = http_client.clone() {
                            let tx = update_tx.clone();
                            tokio::spawn(async move {
                                let res = http.mkdir(&path).await.map_err(|e| e.to_string());
                                let _ = tx.send(SessionUpdate::FolderCreated { path, result: res }).await;
                            });
                        }
                    }
                    Some(SessionCommand::DownloadFile(path)) => {
                        if let Some(http) = http_client.clone() {
                            let tx = update_tx.clone();
                            tokio::spawn(async move {
                                let res = http
                                    .download_file(&path)
                                    .await
                                    .map(|b| b.len())
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(SessionUpdate::FileDownloaded { path, result: res }).await;
                            });
                        }
                    }
                    Some(SessionCommand::SetRecording(active)) => {
                        if let Some(http) = http_client.clone() {
                            let tx = update_tx.clone();
                            tokio::spawn(async move {
                                let res = if active {
                                    http.start_recording(None, Some(PRIMARY_DISPLAY_ID)).await
                                } else {
                                    http.stop_recording().await
                                }
                                .map_err(|e| e.to_string());
                                let _ = tx.send(SessionUpdate::RecordingUpdated(res)).await;
                            });
                        }
                    }
                    Some(SessionCommand::Disconnect) | None => {
                        let _ = transport.close().await;
                        break;
                    }
                }
            }
            mic = mic_rx.recv() => {
                if let Some(opus) = mic {
                    let _ = transport.send_mic_opus(opus).await;
                }
            }
        }
    }

    reader_task.abort();
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use selkies_client_core::input::{GrabPreset, GrabShortcut};
    use selkies_ui::input::ViewportPreset;
    use serde_json::json;

    use super::*;

    static NEXT_FRONT_DIR: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let n = NEXT_FRONT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "selkies-app-front-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn front_controller_persists_shell_theme_and_live_grab_shortcut_rebinding() {
        let dir = TempDirGuard::new("prefs");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");

        assert_eq!(front.mode, FrontMode::Hub);
        assert_eq!(
            front.grab.shortcut(),
            GrabShortcut::from_preset(GrabPreset::CtrlAltG)
        );

        front.execute_ui_command(UiCommand::SwitchShell(UiShellId::Vector01));
        front.execute_ui_command(UiCommand::SetSetting {
            key: "grab_shortcut".to_owned(),
            value: json!("Right Ctrl"),
        });
        front.execute_ui_command(UiCommand::SetSetting {
            key: "theme_dark".to_owned(),
            value: json!(false),
        });
        front.execute_ui_command(UiCommand::SaveActivatorPosition {
            x_frac: 0.05,
            y_frac: 0.5,
            edge: "left".to_owned(),
        });

        assert_eq!(
            front.grab.shortcut(),
            GrabShortcut::from_preset(GrabPreset::RightCtrl)
        );
        let actions = front.drain_window_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            WindowAction::UpdateGrabShortcutLabel(lbl) if lbl == "Right Ctrl"
        )));

        // Reopen vault from disk to verify persistence.
        let reloaded = ClientVault::open(&dir.0).expect("reload vault");
        assert_eq!(reloaded.prefs.active_shell, UiShellId::Vector01);
        assert!(!reloaded.prefs.theme_dark);
        assert_eq!(reloaded.prefs.grab_shortcut, "Right Ctrl");
        assert_eq!(
            reloaded
                .prefs
                .activator_pos
                .as_ref()
                .map(|p| p.edge.as_str()),
            Some("left")
        );
    }

    #[test]
    fn front_controller_handles_server_settings_telemetry_and_sealskin_config() {
        let dir = TempDirGuard::new("events");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");

        front.configure_sealskin(SealSkinLaunchConfig {
            server_url: "https://ss.example.com".to_owned(),
            app_key: Some("ssk_demo_secret123".to_owned()),
            key_file: None,
            launch_app_id: Some("firefox".to_owned()),
            open_url: None,
        });
        assert!(front.ui.state.hub.sealskin.is_some());
        assert!(front.sealskin_client.is_some());

        let mut map = Map::new();
        map.insert(
            "enable_recording".to_owned(),
            json!({"value": true, "locked": false}),
        );
        assert!(front.apply_session_update(SessionUpdate::ServerSettings(map)));
        assert!(
            front
                .ui
                .state
                .settings
                .policy_flag("enable_recording", false)
        );

        assert!(front.apply_session_update(SessionUpdate::ClipboardText {
            text: "hello remote".to_owned(),
            truncated: false,
            secret: false,
        }));
        assert_eq!(front.ui.state.clipboard.text, "hello remote");
    }

    fn encode_test_png(width: u32, height: u32, color_type: PngColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, width, height);
            enc.set_color(color_type);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("write PNG header");
            writer.write_image_data(data).expect("write PNG pixels");
        }
        out
    }

    /// Synthesizes a valid minimal 8x8 baseline YCbCr 4:4:4 JPEG for unit tests.
    fn encode_test_solid_jpeg_8x8() -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        // SOI + APP0 (JFIF 1.01)
        out.extend_from_slice(&[0xFF, 0xD8]);
        out.extend_from_slice(&[
            0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
            0x00, 0x01, 0x00, 0x00,
        ]);
        // DQT table 0 (all 1s)
        out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
        out.extend_from_slice(&[1u8; 64]);
        // SOF0: 8x8, 3 components (Y, Cb, Cr), 1x1 sampling each
        out.extend_from_slice(&[
            0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x08, 0x00, 0x08, 0x03, 0x01, 0x11, 0x00, 0x02,
            0x11, 0x00, 0x03, 0x11, 0x00,
        ]);
        // DHT DC table 0: symbol 0 -> 1-bit code 0
        out.extend_from_slice(&[
            0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);
        // DHT AC table 0: symbol 0x00 (EOB) -> 1-bit code 0
        out.extend_from_slice(&[
            0xFF, 0xC4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);
        // SOS: 3 components using DC0/AC0, followed by 6 zero bits (DC=0, EOB for Y/Cb/Cr) + EOI
        out.extend_from_slice(&[
            0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x00, 0x3F, 0x00,
            0x00, 0xFF, 0xD9,
        ]);
        out
    }

    #[test]
    fn decode_image_to_rgba8_decodes_png_jpeg_and_rejects_invalid_or_oversized() {
        // Empty and unknown bytes fail cleanly.
        assert!(decode_image_to_rgba8(&[]).is_err());
        assert!(decode_image_to_rgba8(b"not-an-image").is_err());

        // PNG RGB expands to opaque RGBA8.
        let rgb_png = encode_test_png(2, 1, PngColorType::Rgb, &[10, 20, 30, 40, 50, 60]);
        let (w, h, rgba) = decode_image_to_rgba8(&rgb_png).expect("decode RGB PNG");
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![10, 20, 30, 255, 40, 50, 60, 255]);

        // PNG Grayscale expands to opaque RGBA8.
        let gray_png = encode_test_png(1, 2, PngColorType::Grayscale, &[128, 255]);
        let (gw, gh, grgba) = decode_image_to_rgba8(&gray_png).expect("decode grayscale PNG");
        assert_eq!((gw, gh), (1, 2));
        assert_eq!(grgba, vec![128, 128, 128, 255, 255, 255, 255, 255]);

        // Oversized (> 2048px) PNG header is rejected cleanly before pixel allocation.
        let mut oversized_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut oversized_png, 2049, 1);
            enc.set_color(PngColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("write oversized header");
            writer
                .write_image_data(&vec![0u8; 2049 * 4])
                .expect("write oversized row");
        }
        assert!(decode_image_to_rgba8(&oversized_png).is_err());

        // Baseline JPEG decodes directly into RGBA8.
        let jpeg = encode_test_solid_jpeg_8x8();
        let (jw, jh, jrgba) = decode_image_to_rgba8(&jpeg).expect("decode 8x8 JPEG");
        assert_eq!((jw, jh), (8, 8));
        assert_eq!(jrgba.len(), 8 * 8 * 4);
        assert!(jrgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    }

    #[test]
    fn return_to_hub_keeps_session_alive_and_triggers_zoom_out_and_resume() {
        let dir = TempDirGuard::new("return-hub");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");

        // Attach a mock active session + latest video frame.
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(16);
        let (mic_tx, _mic_rx) = mpsc::channel::<Bytes>(4);
        let (_update_tx, update_rx) = mpsc::channel::<SessionUpdate>(16);
        let (_video_tx, video_rx) = mpsc::channel::<DecodedFrame>(4);
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            video_rx,
        });
        front.active_sealskin_session_id = Some("sess-42".to_owned());
        front.mode = FrontMode::Streaming;
        front.ui.state.snapshot.status = ConnectionStatus::Connected;
        front.ui.state.snapshot.input_ownership = InputOwnership::Streaming;
        front.ui.state.hub.transition.origin_rect =
            selkies_ui::contract::Rect::new(40, 80, 320, 180);
        front.latest_video = Some(DecodedFrame {
            width: 1920,
            height: 1080,
            stride: 1920 * 4,
            format: selkies_client_core::decode::PixelFormat::Rgba8,
            pixels: vec![0u8; 1920 * 1080 * 4],
            frame_id: 7,
            pts_us: 0,
            backend: selkies_client_core::decode::DecoderBackend::SoftwareOpenH264,
        });

        front.return_to_hub();

        assert_eq!(front.mode, FrontMode::Hub);
        assert_eq!(front.ui.state.snapshot.input_ownership, InputOwnership::Hub);
        assert!(front.has_active_session());
        assert!(front.latest_video.is_some());
        assert_eq!(
            front.ui.state.hub.transition.kind,
            HubTransitionKind::ZoomOut
        );
        assert_eq!(
            front.ui.state.hub.transition.origin_rect,
            selkies_ui::contract::Rect::new(40, 80, 320, 180)
        );
        assert_eq!(
            front.ui.state.hub.transition.session_id_or_app_id,
            "sess-42"
        );

        // Verify `kr` release was queued and cursor grab was released.
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(SessionCommand::SendControl(ref verb)) if verb == "kr"
        ));
        let actions = front.drain_window_actions();
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, WindowAction::SetGrab(false)))
        );

        // Resuming via `UiCommand::SetInputOwnership(Streaming)` switches back with ZoomIn.
        front.execute_ui_command(UiCommand::SetInputOwnership(InputOwnership::Streaming));
        assert_eq!(front.mode, FrontMode::Streaming);
        assert_eq!(
            front.ui.state.hub.transition.kind,
            HubTransitionKind::ZoomIn
        );
        assert!(front.has_active_session());
    }

    #[test]
    fn poll_session_events_syncs_topology_stream_size_from_decoded_frames() {
        let dir = TempDirGuard::new("stream-size-sync");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");

        let (cmd_tx, _cmd_rx) = mpsc::channel::<SessionCommand>(4);
        let (mic_tx, _mic_rx) = mpsc::channel::<Bytes>(4);
        let (_update_tx, update_rx) = mpsc::channel::<SessionUpdate>(4);
        let (video_tx, video_rx) = mpsc::channel::<DecodedFrame>(4);
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            video_rx,
        });

        video_tx
            .try_send(DecodedFrame {
                width: 1920,
                height: 1080,
                stride: 1920 * 4,
                format: selkies_client_core::decode::PixelFormat::Rgba8,
                pixels: vec![0u8; 1920 * 1080 * 4],
                frame_id: 1,
                pts_us: 0,
                backend: selkies_client_core::decode::DecoderBackend::SoftwareOpenH264,
            })
            .expect("enqueue frame");

        assert!(front.poll_session_events());
        assert_eq!(front.topology.primary().physical_width, 1920);
        assert_eq!(front.topology.primary().physical_height, 1080);

        // Center of a 1280x720 window now maps directly to the center of the 1920x1080 stream.
        let center = front
            .topology
            .map_letterboxed_window_to_stream(PRIMARY_DISPLAY_ID, 640.0, 360.0, 1280.0, 720.0)
            .expect("map window center");
        assert!((center.stream_x - 960).abs() <= 1);
        assert!((center.stream_y - 540).abs() <= 1);
    }
}
