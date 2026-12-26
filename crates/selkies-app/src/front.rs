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
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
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
    FileEntry, LaunchProgress as UiLaunchProgress, RunningSessionCard, SavedHost, SealSkinAppCard,
    SealSkinAuthKind, SealSkinWorkspace, TelemetrySample, ToastLevel, UiState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::sync::mpsc;

use crate::clipboard_io::ClipboardBridge;
use crate::vault::{
    ActivatorPosition, ClientVault, FilePinStore, SealSkinProfileRecord, SealSkinSecret,
    parse_grab_shortcut,
};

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
    LaunchReady {
        app_id: String,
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

        let (sealskin_tx, sealskin_rx) = mpsc::channel::<SealSkinUpdate>(64);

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
                    let handoff = client.launch_result_handoff(&result, None);
                    match client.prepare_session_config(&handoff).await {
                        Ok(cfg) => {
                            let _ = tx
                                .send(SealSkinUpdate::LaunchReady {
                                    app_id,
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
                    InputOwnership::Streaming => {}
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
                if let Some(client) = self.sealskin_client.clone() {
                    if let Some(info) = self
                        .sealskin_sessions
                        .iter()
                        .find(|s| s.session_id == session_id)
                        .cloned()
                    {
                        let tx = self.sealskin_tx.clone();
                        let label = info.app_name.clone().unwrap_or_else(|| session_id.clone());
                        self.runtime.spawn(async move {
                            let handoff = client.session_handoff(&info, None);
                            match client.prepare_session_config(&handoff).await {
                                Ok(cfg) => {
                                    let _ = tx
                                        .send(SealSkinUpdate::LaunchReady {
                                            app_id: label,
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
                self.mode = FrontMode::Hub;
                self.ui.state.snapshot.input_ownership = InputOwnership::Hub;
                self.ui.mark_dirty();
                if let Some(kr) = self.grab.on_focus_lost() {
                    self.send_control(kr);
                }
                self.pending_actions.push(WindowAction::SetGrab(false));
                if let Some(client) = self.sealskin_client.clone() {
                    self.spawn_sealskin_refresh(client);
                }
            }
            UiCommand::WindowMinimize
            | UiCommand::WindowToggleMaximize
            | UiCommand::WindowStartDrag => {}
            UiCommand::WindowClose => {
                self.pending_actions.push(WindowAction::RequestClose);
            }
            UiCommand::HubRefresh => {
                if let Some(client) = self.sealskin_client.clone() {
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
                self.sealskin_sessions = sessions;
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.connected = true;
                    ws.apps = app_cards;
                    ws.running = running_cards;
                }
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
            SealSkinUpdate::LaunchReady { app_id, config } => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.active_launch = None;
                }
                self.ui.state.push_toast(
                    ToastLevel::Success,
                    format!("SealSkin session ready for {app_id}"),
                    2500,
                );
                self.connect_direct(config);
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
}
