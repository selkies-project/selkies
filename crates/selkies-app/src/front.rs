/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Platform-agnostic application front-controller bridging `selkies-ui`, `selkies-client-core`,
//! `selkies-sealskin`, the encrypted vault, and native window/peripheral hosts.
//!
//! [`FrontController`] manages [`FrontMode`] (`Hub`, `Connecting`, `Streaming`, `Error`),
//! owns [`SelkiesUi`], [`GrabController`], [`MonitorTopology`], [`StillOverlayCompositor`],
//! [`ClipboardBridge`], [`GamepadStateTracker`], [`ClientVault`], and [`FilePinStore`], runs live
//! WebSockets transport and authenticated REST calls on an internal Tokio runtime, and decodes
//! video frames on a dedicated OS thread into a latest-frame slot without ever blocking Tokio
//! workers or the UI/window event loop.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{
    STANDARD as BASE64_STANDARD, STANDARD_NO_PAD as BASE64_STANDARD_NO_PAD,
};
use bytes::Bytes;
use parking_lot::Mutex;
use png::{
    ColorType as PngColorType, Decoder as PngDecoder, Limits as PngLimits,
    Transformations as PngTransformations,
};
use selkies_client_core::audio::{Ear, Voices};
use selkies_client_core::carrier::{self, Carrier};
use selkies_client_core::decode::{Abilities, DecodedFrame, StillOverlayCompositor, StreamFormat};
use selkies_client_core::display::RemoteDisplay;
use selkies_client_core::http::{
    BrowseResponse, RecordingStatus, SelkiesHttpClient, Source, parse_base_endpoint,
};
use selkies_client_core::input::copies::send_copies;
use selkies_client_core::input::{
    Backlog, GamepadStateTracker, GrabController, RateControlMode, RumbleCommand, Waits, encoder,
};
use selkies_client_core::monitors::{
    DISPLAYS, DisplayGeometry, HostDisplays, MonitorTopology, PRIMARY_DISPLAY_ID, displays_of,
    host_displays,
};
use selkies_client_core::picture::{Pictures, Told};
use selkies_client_core::seamless::{Answer, answer, late_mask};
use selkies_client_core::stills::{Ready as ReadyStills, Stills};
use selkies_client_core::transport::NativeTransport;
use selkies_client_core::{
    AuthConfig, ClientConfig, ClientCoreError, Counted, DisplayPosition, InUse, TlsPinStore,
    TlsPolicy, TransportChoice, TransportEvent, UntrustedCertificate, Wire,
};
use selkies_sealskin::{
    Application, ApplicationKey, LaunchFileRequest, LaunchRequest, LaunchSimpleRequest,
    LaunchUrlRequest, PairingPayload, ParsedKeyFile, SealSkinClient, SealSkinError, ServerProfile,
    SessionInfo, Uploaded, homes, homes::Home, parse_pairing_payload,
};
use selkies_ui::act;
use selkies_ui::contract::{
    ClientCapabilities, ConnectionStatus, DisplayMode, InputOwnership, SessionRole,
    SessionSnapshot, ShellPolicy, StreamKind, TelemetrySnapshot, TransportKind, UI_ABI_VERSION,
    UiCommand, UiShellId, ViewerGrants,
};
use selkies_ui::input::{DisplayMetrics, UiInput};
use selkies_ui::panels::hub::typed_host;
use selkies_ui::room::{Room, is_logo, logo_of};
use selkies_ui::rules::seamless_key;
use selkies_ui::runtime::SelkiesUi;
use selkies_ui::settings::ServerSettingState;
use selkies_ui::state::{
    AGENT_QUESTION, AGENTS_NOTICE, AppEntry, AppJobInfo, AudioDeviceEntry, CertificateAsk,
    FileEntry, FilePrompt, HomeAsk, Homes, HubTab, HubTransitionKind,
    LaunchProgress as UiLaunchProgress, LinkAsk, MediaPlayerInfo, ModalKind, Opening,
    RunningSessionCard, SavedHost, SealSkinAppCard, SealSkinAuthKind, SealSkinWorkspace,
    StatsOverlayMode, TelemetrySample, ToastLevel, TransportUse, UiState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

mod heard;
mod keeping;
mod menu;
mod midi;
mod newer;
mod offers;
mod palette;
mod playing;
mod pointer;
mod seen;
mod sound;
mod tells;

use playing::{Asked, FORMAT_SETTINGS};
pub use pointer::{CursorImage, draw_over};
pub use seen::{Seen, rate_of};
use tells::Tells;

use crate::audio_io::{RoomMic, Unheard};
use crate::clipboard_io::{
    ClipboardBridge, ClipboardPolicy, ClipboardSession, Failure, Shown, Way,
};
use crate::consent;
use crate::copied::{self, Asks, CopiedFile, Copies, Taken};
use crate::failure::{Unopened, shown};
use crate::keep::{clear_downloads, cut, downloads, keep};
use crate::kept::Leaving;
use crate::painter::{LatestPicture, Painter};
use crate::picked::PickedFile;
use crate::place::WindowPlace;
use crate::printing::{NotTaken, Printing};
use crate::sent;
use crate::standing::{self, Server};
use crate::text_size::TextSize;
use crate::vault::{
    ActivatorPosition, ClientVault, FilePinStore, SealSkinProfileRecord, SealSkinSecret,
    parse_grab_shortcut, same_server,
};
use prints::Said;

mod agents;
mod capture;
mod coming;
mod cover;
#[cfg(test)]
mod kept;
mod paste;
mod prints;
mod room;

use capture::{Capture, Carried};
use coming::{Coming, Underway};

/// How long the interface shows why no session was opened, in milliseconds: it says what to do.
const FAILURE_STAYS_MS: u32 = 15_000;

/// How long the session's updates are taken in at a time, on the window's thread.
const HEARS: Duration = Duration::from_millis(8);
/// How long a server may take to answer that it sends masks: one from before the mode never does.
const SEAMLESS_ANSWER: Duration = Duration::from_secs(3);

/// Seamless mode as the session and the host stand, and what a switch for it shows.
#[derive(Debug, Default)]
pub struct Seamless {
    /// Whether the user wants the session in seamless click-through overlay mode.
    pub wanted: bool,
    /// `true` once the server confirmed frame-attached seamless chop mode (`{"kind":"chop"}`).
    pub chop_active: bool,
    /// When the server was asked for the mode, until it answers.
    asked: Option<Instant>,
    /// Panel edge (`"top"` or `"bottom"`) last sent to the remote desktop shell, re-sent on
    /// transport reconnect so a restarted server keeps the bar opposite the host taskbar.
    pub panel_edge: Option<&'static str>,
    /// When the connection was lost, while another is being opened.
    lost: Option<Instant>,
    /// The host's reason why it cannot, a key as the server's are.
    host_refusal: Option<&'static str>,
    /// The reason the server gave last.
    server_refusal: Option<String>,
}

/// Interval between background live session screenshot refreshes while the Hub is visible.
const HUB_PREVIEW_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Maximum allowed width or height (in pixels) for decoded Hub logos and session screenshots.
const MAX_PREVIEW_IMAGE_DIMENSION: u32 = 2048;

/// Maximum decoded image memory budget (32 MiB) for a single SealSkin logo or preview image.
const MAX_PREVIEW_DECODE_MEMORY_BYTES: usize = 32 * 1024 * 1024;

/// Maximum allowed cursor width or height (in pixels) accepted from remote `cursor,{...}` updates.
const MAX_REMOTE_CURSOR_DIMENSION: u32 = 512;

/// Maximum width (in pixels) for live video frames downscaled into immediate Hub session previews.
const MAX_HUB_PREVIEW_WIDTH: u32 = 640;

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

/// Decoded remote server cursor update emitted to the native window host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteCursorUpdate {
    /// Custom RGBA8 cursor bitmap with validated dimensions (`1..=512`) and clamped hotspot.
    Custom {
        /// Server-assigned cache handle (`0` when unkeyed).
        handle: u64,
        /// Cursor bitmap width in pixels (`1..=512`).
        width: u16,
        /// Cursor bitmap height in pixels (`1..=512`).
        height: u16,
        /// Horizontal hotspot offset in pixels (`0..width`).
        hot_x: u16,
        /// Vertical hotspot offset in pixels (`0..height`).
        hot_y: u16,
        /// Tightly packed straight-alpha RGBA8 pixels (`width * height * 4` bytes).
        rgba: Vec<u8>,
    },
    /// Hide the OS cursor while the pointer hovers over the remote stream.
    Hidden,
    /// Restore the default OS arrow cursor (for example when returning to the Hub or disconnecting).
    Default,
}

/// Platform host side-effect emitted by [`FrontController`] for desktop/mobile window loops.
#[derive(Clone, Debug)]
pub enum WindowAction {
    /// Enter (`true`) or exit (`false`) native OS fullscreen.
    SetFullscreen(bool),
    /// Begin or end gaming mode.
    SetGaming(bool),
    /// Enable (`true`) or release (`false`) cursor/keyboard grab on the native window.
    SetGrab(bool),
    /// Apply a decoded remote cursor bitmap, hide the stream cursor, or restore the default cursor.
    SetRemoteCursor(RemoteCursorUpdate),
    /// Update the borderless chrome title text.
    UpdateWindowTitle(String),
    /// Update the grab-hotkey badge label rendered in borderless chrome.
    UpdateGrabShortcutLabel(String),
    /// Open a window for the display beside the primary this configuration names.
    LaunchDisplay(Box<ClientConfig>),
    /// Show a page in the user's browser.
    OpenPage(String),
    /// Hold the modifier of this place, or let go of it.
    HoldKey(String),
    /// Bring the window that shows this display to the front.
    ShowDisplay(String),
    /// Enable or mute local audio playback.
    SetAudioPlayback(bool),
    /// Set how loud the session plays, from 0 to 1.
    SetVolume(f32),
    /// Silence the session without stopping its stream.
    SetMuted(bool),
    /// Put text on this device's clipboard.
    CopyText(String),
    /// Ask the user for files to send into a folder of the session.
    PickFiles {
        /// The folder, by its path in the session.
        folder: String,
    },
    /// Ask the user for a file to open in the workspace.
    PickToOpen,
    /// Ask the user for the files, or the place, an application's dialog wants.
    PickFor(FilePrompt),
    /// Enable or disable microphone uplink capture.
    SetMicCapture {
        /// Target capture state.
        enabled: bool,
        /// Channel receiving encoded 48 kHz mono Opus frames when `enabled` is `true`.
        mic_tx: Option<mpsc::Sender<Bytes>>,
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

/// A server's certificate that neither the system nor the user has vouched for, and what was being
/// done as it came. Nothing has been sent to that server.
#[derive(Clone, Debug)]
pub struct CertificateQuestion {
    /// Address, fingerprint, and whether another certificate was trusted there before.
    pub certificate: UntrustedCertificate,
    waits: Waiting,
}

/// A picture the hub shows of what a SealSkin server has.
enum HubPicture {
    Logo { app_id: String, path: String },
    Preview { session_id: String },
}

impl HubPicture {
    /// Whose it is, for the log, which gets no session's name: with it the session is reached.
    fn whose(&self) -> &str {
        match self {
            Self::Logo { app_id, .. } => app_id,
            Self::Preview { .. } => "a session",
        }
    }

    /// Fetches it, and makes it no larger than it is shown.
    async fn fetch(&self, client: &SealSkinClient) -> Result<SealSkinUpdate, String> {
        let (bytes, most) = match self {
            Self::Logo { path, .. } => (client.fetch_asset(path).await, MAX_LOGO_WIDTH),
            Self::Preview { session_id } => (
                client.session_screenshot(session_id).await,
                MAX_HUB_PREVIEW_WIDTH,
            ),
        };
        let bytes = bytes.map_err(|err| match err {
            // An answer's own words name the path, and with it the session.
            SealSkinError::HttpStatus { status, .. } => format!("HTTP {status}"),
            other => other.to_string(),
        })?;
        let (width, height, rgba) = small_picture(&bytes, most)?;
        Ok(match self {
            Self::Logo { app_id, .. } => SealSkinUpdate::AppLogoDecoded {
                app_id: app_id.clone(),
                width,
                height,
                rgba,
            },
            Self::Preview { session_id } => SealSkinUpdate::SessionPreviewDecoded {
                session_id: session_id.clone(),
                width,
                height,
                rgba,
            },
        })
    }
}

/// Reads a picture, no wider than `most`: its width, its height, and its pixels.
fn small_picture(bytes: &[u8], most: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let (width, height, rgba) = decode_image_to_rgba8(bytes)?;
    let small = downscale_rgba(width, height, &rgba, most);
    small.ok_or_else(|| "a picture without a size".to_owned())
}

/// What goes on once a certificate is trusted.
#[derive(Clone, Debug)]
enum Waiting {
    Session(Box<ClientConfig>),
    SealSkinWorkspace,
    SealSkinLaunch(Launch),
}

/// What is to be opened in a SealSkin server's session.
#[derive(Clone, Debug)]
pub enum Opens {
    /// A link.
    Link(String),
    /// A file of this device.
    File(PickedFile),
}

impl Opens {
    /// What the user knows it by.
    fn name(&self) -> String {
        match self {
            Self::Link(url) => url.clone(),
            Self::File(file) => file.name(),
        }
    }
}

/// Uploads a file of this device for a session to take, and tells of its way.
async fn upload(
    client: &SealSkinClient,
    picked: &PickedFile,
    tx: &Tells<SealSkinUpdate>,
) -> selkies_sealskin::Result<Uploaded> {
    let name = picked.name();
    let unread = |err: std::io::Error| SealSkinError::Protocol(format!("{name}: {err}"));
    let picked = picked.clone();
    let opened = tokio::task::spawn_blocking(move || picked.open()).await;
    let file = opened.map_err(std::io::Error::other).and_then(|file| file);
    let file = tokio::fs::File::from_std(file.map_err(unread)?);
    let about = file.metadata().await.map_err(unread)?;
    if !about.is_file() {
        return Err(SealSkinError::Protocol(format!("{name}: not a file")));
    }
    let size = about.len();
    let tell = |sent: u64| {
        let pct = (sent * 100).checked_div(size).unwrap_or(100) as u8;
        // One that finds no place is followed by the next.
        let _ = tx.try_send(SealSkinUpdate::Uploading {
            name: name.clone(),
            pct,
        });
    };
    client.upload(&name, size, file, tell).await
}

/// An application to start at a SealSkin server.
#[derive(Clone, Debug)]
struct Launch {
    app_id: String,
    opens: Option<Opens>,
    /// Whether it takes its home folder though a running session has it.
    shares_home: bool,
    /// Whether it opens in a collaboration room.
    in_room: bool,
}

/// What waits for the answer to a [`HomeAsk`].
enum HomeQuestion {
    InUse { launch: Launch, session_id: String },
    Delete(String),
}

/// Where a link leads that another program opened.
#[derive(Clone, Debug)]
pub enum Linked {
    Session(Box<ClientConfig>),
    SealSkin(SealSkinLaunchConfig),
}

impl Launch {
    const fn of(app_id: String, opens: Option<Opens>) -> Self {
        Self {
            app_id,
            opens,
            shares_home: false,
            in_room: false,
        }
    }

    /// What its request says besides the application, its home, and what it opens.
    fn extra(&self) -> Map<String, Value> {
        let mut extra = Map::new();
        if let Some(timezone) = crate::timezone::here() {
            extra.insert("timezone".to_owned(), timezone.into());
        }
        if self.in_room {
            extra.insert("launch_in_room_mode".to_owned(), true.into());
        }
        extra
    }
}

impl Linked {
    /// The address as the user is to see it, or `None` where it is none to connect to.
    fn address(&self) -> Option<url::Url> {
        let address = match self {
            Self::Session(config) => &config.endpoint,
            Self::SealSkin(config) => &config.server_url,
        };
        let mut address = url::Url::parse(address.trim()).ok()?;
        let known = matches!(address.scheme(), "http" | "https" | "ws" | "wss");
        (known && address.has_host()).then_some(())?;
        address.set_username("").ok()?;
        address.set_password(None).ok()?;
        address.set_query(None);
        address.set_fragment(None);
        Some(address)
    }
}

/// Outbound command queued to the background Tokio streaming session task.
#[derive(Debug)]
enum SessionCommand {
    SendControl(String),
    SendSettings(Map<String, Value>),
    BrowseFiles(String),
    CreateFolder(String),
    /// The path of a file, and its size where that is known.
    DownloadFile(String, Option<u64>),
    DownloadFolder(String),
    FetchAppsCatalog {
        catalog_url: Option<String>,
    },
    FetchAppIcon {
        name: String,
        icon: String,
        catalog_url: Option<String>,
    },
    SetRecording(bool),
    ChooseTransport(TransportChoice),
    Disconnect,
}

impl Waits for SessionCommand {
    fn verb(&self) -> Option<&str> {
        match self {
            Self::SendControl(verb) => Some(verb),
            _ => None,
        }
    }

    fn of(verb: String) -> Self {
        Self::SendControl(verb)
    }
}

/// One application entry parsed from a Selkies proot-apps YAML catalog (`metadata.yml`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct CatalogAppRecord {
    name: String,
    full_name: String,
    description: String,
    category: String,
    icon: String,
}

/// Asynchronous event delivered from the background Tokio session task to [`FrontController`].
#[derive(Debug)]
enum SessionUpdate {
    /// What carries the session, for the camera's thread to send through.
    Carried(Carried),
    Connected {
        endpoint: String,
    },
    /// The page of the server's assistant, for a browser.
    Assistant(String),
    ConnectionFailed(Unopened),
    /// WebRTC found no path, at the first try or again after a session that had one.
    Blocked {
        /// Whether the server may be had stream over WebSockets instead.
        leave: bool,
        /// Whether it was the first try, which ends there.
        ended: bool,
    },
    UntrustedCertificate(UntrustedCertificate),
    ConnectionChanged(ConnectionStatus),
    InUse(InUse),
    RoleChanged(SessionRole),
    /// Every place to control the session is taken, so this client watches.
    OnlyWatches,
    ViewerGrantsChanged(ViewerGrants),
    ServerSettings(Counted<Map<String, Value>>),
    /// No decoder here shows the stream.
    Undecodable(StreamFormat),
    Stills(ReadyStills),
    Telemetry(TelemetrySnapshot),
    Clipboard(Shown),
    CursorUpdate(Counted<String>),
    GamepadRumble(RumbleCommand),
    ControlText(Counted<String>),
    Notice(String),
    FilesBrowsed {
        path: String,
        result: std::result::Result<BrowseResponse, String>,
    },
    FolderCreated(std::result::Result<(), String>),
    /// How far the download of a file is.
    FileComing {
        name: String,
        coming: Coming,
    },
    /// How far the upload of what the user sent is, or that it is over.
    FilesGoing {
        name: String,
        coming: Option<Coming>,
    },
    FileDownloaded {
        name: String,
        result: std::result::Result<PathBuf, String>,
    },
    /// What came of the files of the copy `id`, for this device's clipboard.
    CopiedFilesTaken {
        id: u64,
        taken: Taken,
        /// How often the clipboard had changed as the user asked for them.
        since: u64,
    },
    /// A printed document is here, with how many bytes, was somebody else's by then, or did not come.
    PrintTaken(std::result::Result<Option<(PathBuf, u64)>, NotTaken>),
    /// The picture of a track, by its id, or that there is none to show.
    Cover(String, Option<cover::Fetched>),
    /// No program opened a document that is here.
    NotOpened(PathBuf),
    /// The server the user lets print unasked has shown that it is that one, or has not.
    LetPrint(std::result::Result<Server, NotTaken>),
    /// Files went up into a folder, or did not.
    FilesSent {
        folder: String,
        name: String,
        result: std::result::Result<String, String>,
    },
    /// An application's file dialog was answered, or could not be.
    DialogAnswered(std::result::Result<(), String>),
    /// Where the user wants the file the application of a save dialog writes.
    SaveChosen {
        id: String,
        to: PickedFile,
    },
    AppsCatalogLoaded(std::result::Result<Vec<CatalogAppRecord>, String>),
    AppIconDecoded {
        name: String,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    RecordingUpdated(std::result::Result<RecordingStatus, String>),
}

/// Asynchronous event delivered from background SealSkin API tasks to [`FrontController`].
#[derive(Debug)]
enum SealSkinUpdate {
    WorkspaceRefreshed {
        apps: Vec<Application>,
        sessions: Vec<SessionInfo>,
        homes: Option<Vec<String>>,
    },
    /// How far a file is on its way to the server.
    Uploading {
        name: String,
        pct: u8,
    },
    /// A session took what was to be opened in it.
    OpenedIn(String),
    /// The home folders after one was made or deleted, or why that failed.
    Homes(std::result::Result<Vec<String>, String>),
    /// A running session has the home folder of a launch.
    HomeInUse {
        launch: Launch,
        session: Box<SessionInfo>,
    },
    WorkspaceError(String),
    UntrustedCertificate(CertificateQuestion),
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
        config: Box<ClientConfig>,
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

/// Active background streaming session channels and latest decoded video slot.
struct ActiveSession {
    config: ClientConfig,
    cmd_tx: mpsc::Sender<SessionCommand>,
    mic_tx: mpsc::Sender<Bytes>,
    update_rx: mpsc::Receiver<SessionUpdate>,
    latest_video: LatestPicture,
    /// Where a task of this program's reports to, as the session's own does.
    update_tx: Tells<SessionUpdate>,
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
    pub topology: MonitorTopology,
    /// The primary display as its window would have it, whatever size its stream has now.
    window: DisplayGeometry,
    /// The displays the server says are attached, and how many it has room for.
    server_displays: Vec<String>,
    displays_max: usize,
    /// Where those displays are, and what input the session takes.
    pub(crate) host: HostDisplays,
    /// Lossless `0x08` PNG still-screen overlay compositor.
    /// Shared with the thread that draws while it brings the still picture to the graphics card.
    pub still_overlay: Arc<StillOverlayCompositor>,
    /// Bidirectional clipboard bridge with echo suppression.
    pub clipboard: ClipboardBridge,
    /// Multi-slot virtual gamepad state tracker.
    pub gamepad_tracker: GamepadStateTracker,
    /// Encrypted local configuration and credential vault.
    pub vault: ClientVault,
    /// Persistent TOFU SHA-256 TLS pin store shared by WebSockets and HTTP clients.
    pub pin_store: Arc<FilePinStore>,
    /// Latest decoded RGBA8 video frame ready for compositing.
    /// The newest picture, while this thread has a use for it ([`Painter::takes_pictures`]).
    pub latest_video: Option<Arc<DecodedFrame>>,
    /// The picture that was counted last.
    counted: u64,
    /// Counts the pictures and still tiles shown, so that a host sees a new one.
    pub pictures: u64,
    /// Whether anybody can see the primary's picture, as its server knows it.
    pub seen: Seen,
    /// What the server said of itself.
    heard: heard::Heard,
    offers: offers::Offers,
    newer: newer::Newer,
    menu: menu::Menu,
    /// The folder beside the program that everything can be moved into.
    beside: Option<PathBuf>,
    /// What is done with everything that is kept once the program has ended.
    leaving: Option<Leaving>,
    /// The session's pointer, where this program draws it.
    pointer: pointer::Pointer,
    /// The turns a second of the primary's screen, once the system told.
    refresh: Option<f64>,
    /// Seamless mode.
    pub seamless: Seamless,
    /// Pending SealSkin launch configuration when started via `--sealskin` or handoff.
    pub sealskin_launch: Option<SealSkinLaunchConfig>,
    /// The certificate its user is asked about, and what waits for the answer.
    pub certificate_question: Option<CertificateQuestion>,
    /// The link its user is asked about.
    link_question: Option<Linked>,
    /// What the user has in hand to open in the workspace.
    in_hand: Option<Opens>,
    /// What waits for a word about a home folder.
    home_question: Option<HomeQuestion>,
    /// What carries the session, beside what the user chose, for the interface to show.
    pub transport_in_use: Option<InUse>,
    /// The session WebRTC found no path for, to be opened over WebSockets if its user says so.
    blocked: Option<Box<ClientConfig>>,
    /// Where the session's text caret is: its display, and its place there in the stream's pixels.
    pub session_caret: Option<(String, [f32; 4])>,
    /// Whether the user of a phone wants its on-screen keyboard for the session.
    pub soft_keyboard: bool,
    /// What the session's tasks know of the thread that draws.
    pub painter: Arc<Painter>,
    /// What takes the sound of the session.
    pub ear: Ear,
    /// What takes the voices of the room around it.
    pub voices: Voices,
    /// The microphone as that room has it.
    pub room_mic: RoomMic,
    /// Whether the interface was open when it was last told of the session.
    interface_open: bool,
    /// The page of the server's assistant, where it has one a browser can open.
    assistant: Option<String>,
    /// The notice of why no session was opened.
    failure: Option<u64>,
    /// The places of the modifiers the palette holds.
    pub(crate) soft_held: Vec<&'static str>,
    midi: midi::Devices,
    /// How large the system shows text, once it was asked.
    text_size: Option<TextSize>,
    cover: cover::Cover,
    /// When the chord of the palette that is held is let go of, and by what.
    chord_end: Option<(Instant, Vec<String>)>,
    /// Whether a window of the session has the focus.
    focused: bool,
    /// The keys behind a paste whose copy is on its way, each with the display it was typed at, the
    /// primary where there is none.
    held_keys: Mutex<paste::Held<Option<String>>>,
    /// The files last copied in the session, until the user asks for them.
    copied_files: Copies,
    /// The session's printed documents, which wait for the user's word or are on their way here.
    printing: Printing,
    /// The last notice of each [`Said`], and how many it stands for.
    said: BTreeMap<Said, (u64, u32)>,
    runtime: Arc<Runtime>,
    session: Option<ActiveSession>,
    /// What the session's queue had no room for.
    backlog: Mutex<Backlog<SessionCommand>>,
    sealskin_client: Option<Arc<SealSkinClient>>,
    sealskin_sessions: Vec<SessionInfo>,
    active_sealskin_session_id: Option<String>,
    last_preview_refresh: Instant,
    sealskin_tx: Tells<SealSkinUpdate>,
    sealskin_rx: mpsc::Receiver<SealSkinUpdate>,
    pending_actions: Vec<WindowAction>,
    capture: Capture,
    rooms: room::Rooms,
    stream_title: String,
    started_at: Instant,
    next_session_id: u64,
    /// What was asked of the server for its stream to be shown here, until it answers.
    settling: Option<Asked>,
    /// Where the files of accepted save dialogs go, by the dialogs' names.
    saves: BTreeMap<String, PickedFile>,
    /// The dialogs of this session that its user picks for just now.
    picking: BTreeSet<String>,
    downloads: Underway,
    uploads: Underway,
    /// Held by each refusal that is on its way.
    refusing: Arc<()>,
    /// Whether the agents are paused or stopped.
    agents_held: bool,
    /// The id of the question an agent has for the user, or empty.
    agent_asks: String,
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

/// The player a server's message describes, or `None` where none plays.
fn player_of(message: &Value) -> Option<MediaPlayerInfo> {
    let word = |key: &str| {
        message
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let on = |key: &str| message.get(key) == Some(&Value::Bool(true));
    let amount = |key: &str| {
        message
            .get(key)
            .and_then(Value::as_f64)
            .map(|v| v.max(0.0) as f32)
    };
    let state = word("state");
    matches!(state.as_str(), "playing" | "paused" | "stopped").then(|| MediaPlayerInfo {
        id: word("player"),
        picked: on("picked"),
        state,
        title: word("title"),
        artist: word("artist"),
        album: word("album"),
        artwork: String::new(),
        can_next: on("can_next"),
        can_previous: on("can_previous"),
        can_seek: on("can_seek") && amount("length") > Some(0.0),
        shuffle: message.get("shuffle").and_then(Value::as_bool),
        repeat: message
            .get("repeat")
            .and_then(Value::as_str)
            .map(str::to_owned),
        volume: amount("volume"),
        length_secs: amount("length").unwrap_or(0.0),
        position_secs: amount("position").unwrap_or(0.0),
    })
}

/// The caret a server tells of (`<display>,<x>,<y>,<w>,<h>`), or `None` where it has none.
fn caret_of(told: &str) -> Option<(String, [f32; 4])> {
    let (display, place) = told.split_once(',')?;
    let mut sides = place.split(',').map(|side| side.parse::<f32>().ok());
    let mut side = || sides.next().flatten().filter(|side| side.is_finite());
    let place = [side()?, side()?, side()?, side()?];
    Some((display.to_owned(), place))
}

/// What passes with the session, or is kept elsewhere, and so is not a setting to keep.
const PASSING: &[&str] = &[
    capture::ANSWER,
    heard::MACHINE_AGAIN,
    heard::DEMAND,
    newer::OPEN,
    "certificate",
    "keep_login",
    "color_scheme",
    "copied_files",
    "gaming_mode",
    "grab_shortcut",
    "home_ask",
    "link",
    "print_always",
    "print_document",
    "print_forget",
    "theme_dark",
    "viewer_grant_input",
    "viewer_grant_pad",
    "show_virtual_keyboard",
    "webcam_enabled",
];

/// What has the program sound as the user left it.
fn sound_as_left(state: &UiState) -> Vec<WindowAction> {
    vec![
        WindowAction::SetVolume(state.number("audio_volume") as f32 / 100.0),
        WindowAction::SetMuted(state.on("audio_muted")),
    ]
}

/// How many names of a server's list of applications are taken.
const MOST_APPS: usize = 4_096;
/// How many media players to pick from are, of which a session has a few.
const MOST_PLAYERS: usize = 64;
/// How many of its jobs are, the newest where there are more.
const MOST_JOBS: usize = 256;
/// How many bytes of each line and word of a job are kept.
const LONGEST_LINE: usize = 1_000;
/// How many pictures of a SealSkin server are fetched at once, and how many of a list at most.
const PICTURES_AT_ONCE: usize = 4;
const MOST_PICTURES: usize = 1_024;
/// How long one of them may take.
const PICTURE_TIME: Duration = Duration::from_secs(30);
/// How wide the logo of an application is kept.
const MAX_LOGO_WIDTH: u32 = 256;
/// How many questions for files wait for their answers; an application asks one at a time.
const MOST_PROMPTS: usize = 16;

/// The picks of the devices the sound is taken from and played on.
const SOUND_INPUT: &str = "sound_input";
const SOUND_OUTPUT: &str = "sound_output";
/// Whether a controller shakes.
const RUMBLE: &str = "gamepad_rumble";
/// The exact pixels of a still screen, which a server may take without naming the setting.
const STILL: &str = "video_lossless_still";
/// Whether the controllers here are handed to a session, which is no word for its server.
const PADS: &str = "gamepad_enabled";

/// Gives the interface a setting the user picked in an earlier session.
fn restore_pick(state: &mut UiState, key: &str, value: &Value) {
    let part = |at: usize| value.get(at).and_then(Value::as_f64).unwrap_or(0.0);
    let id = || value.as_str().unwrap_or_default().to_owned();
    match key {
        "translucency" => {
            let percent = value.as_u64().and_then(|v| u8::try_from(v).ok());
            state.translucency = percent.unwrap_or(state.translucency);
        }
        SOUND_INPUT => state.audio_devices.selected_input = id(),
        SOUND_OUTPUT => state.audio_devices.selected_output = id(),
        RUMBLE => state.gamepad_rumble = value != &Value::Bool(false),
        "activator_auto_hide" => state.activator.auto_hide = value == &Value::Bool(true),
        "stats_overlay" => {
            state.stats_overlay.mode = StatsOverlayMode::from_u8(part(0) as u8);
            state.stats_overlay.x_frac = part(1).clamp(0.0, 1.0) as f32;
            state.stats_overlay.y_frac = part(2).clamp(0.0, 1.0) as f32;
        }
        _ => state.settings.set_client_override(key, value.clone(), true),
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
        ui_state.activator.untold = !vault.prefs.handle_told;
        ui_state
            .hub
            .saved_hosts
            .clone_from(&vault.prefs.saved_hosts);
        if let Some(saved) = vault.prefs.sealskin_profiles.last() {
            ui_state.hub.sealskin = Some(SealSkinWorkspace {
                server_url: saved.url.clone(),
                auth_kind: saved.auth_kind,
                connected: false,
                apps: Vec::new(),
                running: Vec::new(),
                active_launch: None,
                homes: None,
                opening: None,
                in_room: false,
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

        #[cfg(not(target_family = "wasm"))]
        {
            selkies_ui::font::set_type(Box::new(crate::system_type::SystemType::default()));
            let language = sys_locale::get_locale().unwrap_or_default();
            ui_state.locale = selkies_ui::i18n::Locale::from_tag(&language);
        }
        ui_state.device.macos = cfg!(target_os = "macos");
        ui_state.edge_swipe = cfg!(any(target_os = "android", target_os = "ios"));
        ui_state.device.density = f64::from(metrics.scale);
        ui_state.device.modes = ["websockets", "webtransport", "webrtc"]
            .map(str::to_owned)
            .to_vec();
        ui_state.device.webcam = crate::camera::SUPPORTED;
        for (key, value) in &vault.prefs.picks {
            restore_pick(&mut ui_state, key, value);
        }

        let mut pending_actions = sound_as_left(&ui_state);
        if !ui_state.gamepad_rumble {
            pending_actions.push(WindowAction::SetGamepadRumble(false));
        }
        if vault.prefs.picks.get(PADS) == Some(&Value::Bool(false)) {
            pending_actions.push(WindowAction::SetGamepadEnabled(false));
        }
        let ui = SelkiesUi::new(ui_state, metrics);
        let primary_geom = DisplayGeometry::from_logical(
            PRIMARY_DISPLAY_ID,
            metrics.width,
            metrics.height,
            metrics.scale,
        );

        let painter = Arc::<Painter>::default();
        let (sealskin_tx, sealskin_rx) = tells::channel::<SealSkinUpdate>(128, &painter);
        let copied_files = Copies::new(vault.data_dir().join("copied"));
        // macOS asks its user before a program sees the downloads, so there it waits for the first.
        if !cfg!(any(target_os = "macos", test)) {
            runtime.spawn_blocking(clear_downloads);
        }

        let mut front = Self {
            mode: FrontMode::Hub,
            ui,
            grab,
            topology: MonitorTopology::new(primary_geom.clone()),
            window: primary_geom,
            server_displays: Vec::new(),
            host: HostDisplays::default(),
            displays_max: DISPLAYS,
            still_overlay: Arc::default(),
            clipboard: ClipboardBridge::new(),
            gamepad_tracker: GamepadStateTracker::default(),
            vault,
            pin_store,
            latest_video: None,
            counted: 0,
            pictures: 0,
            seen: Seen::default(),
            heard: heard::Heard::default(),
            offers: offers::Offers::default(),
            newer: newer::Newer::default(),
            menu: menu::Menu::default(),
            beside: None,
            leaving: None,
            pointer: pointer::Pointer::default(),
            refresh: None,
            seamless: Seamless::default(),
            sealskin_launch: None,
            certificate_question: None,
            link_question: None,
            home_question: None,
            in_hand: None,
            transport_in_use: None,
            blocked: None,
            session_caret: None,
            soft_keyboard: false,
            interface_open: false,
            chord_end: None,
            soft_held: Vec::new(),
            text_size: None,
            midi: midi::Devices::default(),
            cover: cover::Cover::default(),
            assistant: None,
            failure: None,
            focused: false,
            held_keys: Mutex::default(),
            copied_files,
            printing: Printing::default(),
            said: BTreeMap::new(),
            runtime,
            session: None,
            backlog: Mutex::default(),
            sealskin_client: None,
            sealskin_sessions: Vec::new(),
            active_sealskin_session_id: None,
            last_preview_refresh: Instant::now(),
            sealskin_tx,
            sealskin_rx,
            pending_actions,
            capture: Capture::default(),
            rooms: room::Rooms::new(&painter),
            stream_title: "Selkies Hub".to_owned(),
            started_at: Instant::now(),
            next_session_id: 1,
            painter,
            ear: Ear::default(),
            voices: Voices::default(),
            room_mic: RoomMic::default(),
            settling: None,
            saves: BTreeMap::new(),
            picking: BTreeSet::new(),
            downloads: Underway::new(),
            uploads: Underway::new(),
            refusing: Arc::default(),
            agents_held: false,
            agent_asks: String::new(),
        };
        if !front.vault.keeps() {
            let words = front.ui.state.translator().t("client.notKept").to_owned();
            front.ui.state.push_toast(ToastLevel::Warn, words, 10_000);
        }
        Ok(front)
    }

    /// Returns the shared Tokio runtime handle for spawning auxiliary tasks (such as `display2`).
    #[must_use]
    pub fn runtime(&self) -> Arc<Runtime> {
        Arc::clone(&self.runtime)
    }

    /// Keeps where the window is, for the next start.
    pub fn keep_window(&mut self, place: Option<WindowPlace>) {
        if self.vault.prefs.window != place {
            self.vault.prefs.window = place;
            let _ = self.vault.save_prefs();
        }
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

    /// What the session that runs was opened with, to open it again.
    #[must_use]
    pub fn open_session(&self) -> Option<ClientConfig> {
        self.session.as_ref().map(|session| session.config.clone())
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

    /// Goes where a link leads that another program opened, once its user says so: any web page can
    /// open one, and what is typed and copied here goes to the server it names. Only the address of
    /// a saved host needs no word, whichever display, role, or slot the link names there, where it
    /// brings nothing to sign in with. While one is asked about, another is dropped.
    pub fn open_link(&mut self, mut link: Linked) {
        if self.link_question.is_some() {
            log::warn!(target: "front", "a link was dropped: another one waits for its answer");
            return;
        }
        if link.address().is_none() {
            self.notice(ToastLevel::Error, "client.badAddress", "");
            return;
        }
        if let Linked::Session(config) = &mut link {
            config.read_address();
        }
        if let Linked::Session(config) = &link
            && config.auth == AuthConfig::None
            && let Some(address) = config.place()
        {
            let hosts = &self.vault.prefs.saved_hosts;
            let same =
                |host: &&SavedHost| ClientConfig::new(&host.url).place().as_ref() == Some(&address);
            if let Some(host) = hosts.iter().find(same) {
                let mut config = config.as_ref().clone();
                config.auth = self.vault.host_auth(&host.id);
                config.transport = host.transport;
                config.tls_fingerprint.clone_from(&host.tls_fingerprint);
                self.connect_direct(config);
                return;
            }
        }
        if matches!(&link, Linked::Session(config) if room::link_of(config).is_some()) {
            self.suggest_room_name();
        }
        self.link_question = Some(link);
        self.ui.mark_dirty();
    }

    /// Opens the link asked about, or leaves it.
    fn answer_link(&mut self, open: bool) {
        if self.link_question.is_none() {
            self.answer_door(open);
            return;
        }
        let link = self.link_question.take().filter(|_| open);
        self.ui.mark_dirty();
        match link {
            Some(Linked::Session(config)) => match room::link_of(&config) {
                Some(link) => {
                    let name = self.room_name();
                    self.go_to_room(*config, link, name);
                }
                None => self.connect_direct(*config),
            },
            Some(Linked::SealSkin(config)) => self.configure_sealskin(config),
            None => {}
        }
    }

    /// Configures a live [`SealSkinClient`] from `config`, refreshes the catalog and running
    /// sessions asynchronously, and immediately launches `config.launch_app_id` if specified.
    ///
    /// Where `config` brings no key, the workspace kept for the same server is opened with its own.
    pub fn configure_sealskin(&mut self, config: SealSkinLaunchConfig) {
        let kept = self.kept_workspace(&config);
        let built = match &kept {
            Some(saved) => profile_of(saved, self.vault.sealskin_secret(&saved.id))
                .map(|profile| (profile, saved.auth_kind, None)),
            None => self.build_sealskin_profile(&config),
        };
        match built {
            Ok((profile, auth_kind, secret_to_store)) => {
                let record = kept.unwrap_or_else(|| SealSkinProfileRecord {
                    id: "cli-sealskin".to_owned(),
                    name: profile.name.clone(),
                    url: profile.url.clone(),
                    auth_kind,
                    tls_fingerprint: profile.tls_fingerprint.clone(),
                });
                let _ = self.vault.upsert_sealskin_profile(record, secret_to_store);
                let server_url = profile.url.clone();
                self.activate_sealskin_profile(
                    profile,
                    auth_kind,
                    config.launch_app_id.clone(),
                    config.open_url.clone(),
                );
                self.notice(ToastLevel::Info, "client.connecting", &server_url);
            }
            Err(err) => {
                self.notice(ToastLevel::Error, "client.failed", &err);
            }
        }
        self.sealskin_launch = Some(config);
        self.ui.mark_dirty();
    }

    /// The workspace used last on the server `config` names, where that brings no key and one is
    /// kept.
    fn kept_workspace(&self, config: &SealSkinLaunchConfig) -> Option<SealSkinProfileRecord> {
        if config.app_key.is_some() || config.key_file.is_some() {
            return None;
        }
        let profiles = self.vault.prefs.sealskin_profiles.iter().rev();
        let mut there = profiles.filter(|saved| same_server(&saved.url, &config.server_url));
        let kept = there.find(|saved| self.vault.sealskin_secret(&saved.id).is_some());
        kept.cloned()
    }

    /// Opens the workspace used last again, with the key kept for it.
    pub fn open_saved_workspace(&mut self) {
        let Some(saved) = self.vault.prefs.sealskin_profiles.last().cloned() else {
            return;
        };
        let secret = self.vault.sealskin_secret(&saved.id);
        let tab = self.ui.state.hub.active_tab;
        match profile_of(&saved, secret) {
            Ok(profile) => self.activate_sealskin_profile(profile, saved.auth_kind, None, None),
            Err(err) => self.notice(ToastLevel::Error, "client.failed", &err),
        }
        // Nobody asked to see it just now.
        self.ui.state.hub.active_tab = tab;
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
            homes: None,
            opening: None,
            in_room: false,
        });
        (self.home_question, self.in_hand) = (None, None);
        self.ui.state.hub.active_tab = HubTab::SealSkinApps;

        match SealSkinClient::new(profile) {
            Ok(client) => {
                let client = Arc::new(client);
                self.sealskin_client = Some(Arc::clone(&client));
                self.spawn_sealskin_refresh(Arc::clone(&client));
                let opens = auto_open_url.map(Opens::Link);
                if let Some(app_id) = auto_launch_app {
                    self.spawn_sealskin_launch(client, Launch::of(app_id, opens));
                } else if let Some(opens) = opens {
                    self.take_in_hand(opens);
                }
            }
            Err(err) => {
                self.notice(ToastLevel::Error, "client.failed", &err.to_string());
            }
        }
    }

    fn spawn_sealskin_refresh(&self, client: Arc<SealSkinClient>) {
        let tx = self.sealskin_tx.clone();
        self.runtime.spawn(async move {
            let apps = client.list_applications().await;
            let sessions = client.list_sessions().await;
            let homes = client.kept_homes().await;
            match (apps, sessions, homes) {
                (Ok(apps), Ok(sessions), Ok(homes)) => {
                    let refreshed = SealSkinUpdate::WorkspaceRefreshed {
                        apps,
                        sessions,
                        homes,
                    };
                    let _ = tx.send(refreshed).await;
                }
                (Err(err), ..) | (_, Err(err), _) | (.., Err(err)) => {
                    if let Some(certificate) = err.untrusted().cloned() {
                        let question = CertificateQuestion {
                            certificate,
                            waits: Waiting::SealSkinWorkspace,
                        };
                        let _ = tx
                            .send(SealSkinUpdate::UntrustedCertificate(question))
                            .await;
                        return;
                    }
                    let _ = tx
                        .send(SealSkinUpdate::WorkspaceError(err.to_string()))
                        .await;
                }
            }
        });
    }

    fn spawn_app_logo_fetches(&self, client: &Arc<SealSkinClient>, apps: &[SealSkinAppCard]) {
        let logo = |app: &SealSkinAppCard| {
            let path = app.logo_path.clone().filter(|path| !path.trim().is_empty());
            let known = self.ui.state.hub_app_logo(&app.id).is_some();
            path.filter(|_| !known).map(|path| HubPicture::Logo {
                app_id: app.id.clone(),
                path,
            })
        };
        self.spawn_picture_fetches(client, apps.iter().filter_map(logo));
    }

    fn spawn_session_previews_fetch(&self, client: &Arc<SealSkinClient>) {
        let running = self.sealskin_sessions.iter();
        let running = running.filter(|session| !session.status.eq_ignore_ascii_case("stopped"));
        let preview = |session: &SessionInfo| HubPicture::Preview {
            session_id: session.session_id.clone(),
        };
        self.spawn_picture_fetches(client, running.map(preview));
    }

    /// Fetches pictures a few at a time, since how many there are is the server's to say.
    fn spawn_picture_fetches(
        &self,
        client: &Arc<SealSkinClient>,
        wanted: impl Iterator<Item = HubPicture>,
    ) {
        let mut wanted: Vec<HubPicture> = wanted.take(MOST_PICTURES).collect();
        wanted.reverse();
        let tasks = wanted.len().min(PICTURES_AT_ONCE);
        let wanted = Arc::new(Mutex::new(wanted));
        for _ in 0..tasks {
            let (client, wanted) = (Arc::clone(client), Arc::clone(&wanted));
            let tx = self.sealskin_tx.clone();
            self.runtime.spawn(async move {
                loop {
                    let Some(picture) = wanted.lock().pop() else {
                        return;
                    };
                    let fetched = tokio::time::timeout(PICTURE_TIME, picture.fetch(&client)).await;
                    match fetched.unwrap_or_else(|_| Err("nothing came".to_owned())) {
                        Ok(update) => {
                            let _ = tx.send(update).await;
                        }
                        Err(err) => {
                            log::warn!(target: "front", "no picture of {}: {err}", picture.whose())
                        }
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
        self.end_seamless();
        let origin_rect = self.ui.state.hub.transition.origin_rect;
        let active_session_id = self
            .active_sealskin_session_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| self.ui.state.hub.transition.session_id_or_app_id.clone());
        if !active_session_id.is_empty()
            && let Some(frame) = self.newest_picture()
            && let Some((w, h, rgba)) =
                downscale_frame_for_hub_preview(&frame, MAX_HUB_PREVIEW_WIDTH)
        {
            self.ui
                .state
                .set_hub_session_preview(&active_session_id, w, h, rgba);
        }
        self.ui
            .state
            .hub
            .transition
            .start_zoom_out(origin_rect, active_session_id);
        self.ui.state.hub_transition.set_target(1.0);
        self.mode = FrontMode::Hub;
        self.ui.state.snapshot.input_ownership = InputOwnership::Hub;
        self.ui.state.dashboard_open = false;
        self.tend_capture();
        self.ui.mark_dirty();

        let release_verb = self
            .grab
            .on_focus_lost()
            .unwrap_or_else(encoder::key_release_all);
        self.send_control(release_verb);
        self.pending_actions.push(WindowAction::SetGrab(false));
        self.pending_actions
            .push(WindowAction::SetRemoteCursor(RemoteCursorUpdate::Default));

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
        self.topology
            .update_stream_size(PRIMARY_DISPLAY_ID, width, height);
    }

    /// Where the workspace's launches keep their files.
    fn home_pick(&self) -> String {
        let workspace = self.ui.state.hub.sealskin.as_ref();
        let picked = workspace.and_then(|ws| self.vault.prefs.sealskin_homes.get(&ws.server_url));
        picked.map_or(homes::AUTO, String::as_str).to_owned()
    }

    /// Shows the home folders there are now, with the pick where it is one of them.
    fn show_homes(&mut self, homes: Option<&[String]>) {
        let picked = self.home_pick();
        let Some(ws) = self.ui.state.hub.sealskin.as_mut() else {
            return;
        };
        ws.homes = homes.map(|homes| {
            let names = homes::pickable(homes);
            let is_there = picked == homes::TEMPORARY || names.contains(&picked);
            Homes {
                picked: if is_there {
                    picked
                } else {
                    homes::AUTO.to_owned()
                },
                names,
            }
        });
        self.ui.mark_dirty();
    }

    /// Has `change` make or delete a home folder, and shows what is there after it.
    fn change_homes<F>(&self, change: impl FnOnce(Arc<SealSkinClient>) -> F + Send + 'static)
    where
        F: Future<Output = selkies_sealskin::Result<()>> + Send,
    {
        let Some(client) = self.sealskin_client.clone() else {
            return;
        };
        let tx = self.sealskin_tx.clone();
        self.runtime.spawn(async move {
            let homes = match change(Arc::clone(&client)).await {
                Ok(()) => client.list_homedirs().await,
                Err(err) => Err(err),
            };
            let homes = homes.map_err(|err| err.to_string());
            let _ = tx.send(SealSkinUpdate::Homes(homes)).await;
        });
    }

    /// Takes the user's word about a home folder.
    fn answer_home(&mut self, word: &str) {
        self.ui.state.home_ask = None;
        self.ui.mark_dirty();
        match (self.home_question.take(), word) {
            (Some(HomeQuestion::Delete(name)), "delete") => {
                self.change_homes(async move |client| client.delete_homedir(&name).await);
            }
            (Some(HomeQuestion::InUse { session_id, launch }), "open") => match launch.opens {
                Some(opens) => self.open_in(session_id, opens),
                None => self.execute_ui_command(UiCommand::HubAttachSession { session_id }),
            },
            (Some(HomeQuestion::InUse { mut launch, .. }), "launch") => {
                launch.shares_home = true;
                if let Some(client) = self.sealskin_client.clone() {
                    self.spawn_sealskin_launch(client, launch);
                }
            }
            _ => {}
        }
    }

    /// Takes what is to be opened in the workspace, for the user to pick where.
    pub fn take_in_hand(&mut self, opens: Opens) {
        if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
            ws.opening = Some(Opening {
                name: opens.name(),
                is_link: matches!(opens, Opens::Link(_)),
            });
            self.in_hand = Some(opens);
        }
        self.ui.mark_dirty();
    }

    /// What was in hand to open, which is somebody's from now on.
    fn leave_hand(&mut self) -> Option<Opens> {
        if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
            ws.opening = None;
        }
        self.ui.mark_dirty();
        self.in_hand.take()
    }

    /// Has the running session `session_id` open what the user picked it for.
    fn open_in(&mut self, session_id: String, opens: Opens) {
        let Some(client) = self.sealskin_client.clone() else {
            return;
        };
        let tx = self.sealskin_tx.clone();
        self.runtime.spawn(async move {
            let took = match &opens {
                Opens::Link(url) => client.open_url_in_session(&session_id, url).await,
                Opens::File(file) => match upload(&client, file, &tx).await {
                    Ok(file) => client.send_file_to_session(&session_id, &file).await,
                    Err(err) => Err(err),
                },
            };
            let told = match took {
                Ok(()) => SealSkinUpdate::OpenedIn(session_id),
                Err(err) => SealSkinUpdate::LaunchFailed {
                    app_id: opens.name(),
                    error: err.to_string(),
                },
            };
            let _ = tx.send(told).await;
        });
    }

    fn spawn_sealskin_launch(&mut self, client: Arc<SealSkinClient>, launch: Launch) {
        let Launch { app_id, opens, .. } = launch.clone();
        let extra = launch.extra();
        let pick = self.home_pick();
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
        let waits = Waiting::SealSkinLaunch(launch.clone());
        // Which of the launch's requests met the certificate makes no difference to its user.
        let failed = move |app_id: String, err: &SealSkinError| match err.untrusted().cloned() {
            Some(certificate) => {
                SealSkinUpdate::UntrustedCertificate(CertificateQuestion { certificate, waits })
            }
            None => SealSkinUpdate::LaunchFailed {
                app_id,
                error: err.to_string(),
            },
        };
        self.runtime.spawn(async move {
            // Without a word on it the server deletes what is saved along with the session.
            let homedir = match client.home_for(&app_id, &pick, launch.shares_home).await {
                Ok(Home::Named(home)) => Some(home),
                Ok(Home::Unkept) => None,
                Ok(Home::InUse(session)) => {
                    let _ = tx.send(SealSkinUpdate::HomeInUse { launch, session }).await;
                    return;
                }
                Err(err) => {
                    let _ = tx.send(failed(app_id, &err)).await;
                    return;
                }
            };
            let req = match opens {
                Some(Opens::File(file)) => match upload(&client, &file, &tx).await {
                    Ok(file) => LaunchRequest::File(LaunchFileRequest {
                        app_id: app_id.clone(),
                        file,
                        open_file_on_launch: true,
                        homedir,
                        extra,
                    }),
                    Err(err) => {
                        let _ = tx.send(failed(app_id, &err)).await;
                        return;
                    }
                },
                Some(Opens::Link(url)) => LaunchRequest::Url(LaunchUrlRequest {
                    app_id: app_id.clone(),
                    url,
                    homedir,
                    extra,
                }),
                None => LaunchRequest::Simple(LaunchSimpleRequest {
                    app_id: app_id.clone(),
                    homedir,
                    resolution: None,
                    extra,
                }),
            };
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
                                    config: Box::new(cfg),
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx.send(failed(app_id, &err)).await;
                        }
                    }
                }
                Err(err) => {
                    let _ = tx.send(failed(app_id, &err)).await;
                }
            }
        });
    }

    /// Opens what is at the address of `config`: a session, or the room around one.
    pub fn connect_direct(&mut self, config: ClientConfig) {
        if let Some(link) = room::link_of(&config) {
            self.go_to_room(config, link, None);
            return;
        }
        self.leave_room();
        self.stream_from(config);
    }

    /// Starts an asynchronous streaming session using `config` with the certificates
    /// its user has trusted ([`Self::pin_store`]).
    fn stream_from(&mut self, mut config: ClientConfig) {
        // What the room around it has open does not close for a moment in between.
        self.end_session(if self.mode == FrontMode::Hub {
            FrontMode::Hub
        } else {
            FrontMode::Connecting
        });
        config.read_address();
        config.device_id = self.vault.device_id(&config);
        config.only_watches = Arc::default();
        self.certificate_question = None;
        self.blocked = None;
        self.ui.state.say_lost(false);

        if matches!(config.tls_policy, TlsPolicy::SystemRoots) && config.tls_fingerprint.is_none() {
            config.tls_policy = TlsPolicy::Tofu {
                store: Arc::clone(&self.pin_store) as Arc<dyn selkies_client_core::TlsPinStore>,
            };
        }

        self.topology.attach(self.window.clone());
        let (aligned_w, aligned_h) = self.topology.primary().aligned_stream_size();
        config.initial_width = aligned_w;
        config.initial_height = aligned_h;
        config.display_scale = self.topology.primary().scale_factor;

        if config.transport_choice == TransportChoice::Automatic {
            config.transport_choice = self.vault.prefs.transport_choice;
        }
        self.begin_playing();
        self.transport_in_use = None;
        self.session_caret = None;
        self.soft_keyboard = crate::mobile::keyboard_asked_for();

        let endpoint_label = config.endpoint.clone();
        self.stream_title = format!("Selkies - {endpoint_label}");
        self.mode = FrontMode::Connecting;
        self.ui.state.snapshot.status = ConnectionStatus::Connecting;
        self.ui.state.snapshot.transport = config.transport;
        // The last session's role is not this one's. A server tells the role that goes with a token,
        // and nothing to who asked to watch.
        self.ui.state.snapshot.role = if config.watches() {
            SessionRole::Viewer
        } else {
            SessionRole::Controller
        };
        self.ui.state.snapshot.viewer_grants = ViewerGrants::default();
        self.ui.state.snapshot.input_ownership = InputOwnership::Streaming;
        self.ui.state.dashboard_open = false;
        self.ui.mark_dirty();
        self.pending_actions
            .push(WindowAction::UpdateWindowTitle(self.stream_title.clone()));

        let (cmd_tx, cmd_rx) = mpsc::channel::<SessionCommand>(256);
        let (mic_tx, mic_rx) = mpsc::channel::<Bytes>(64);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(512, &self.painter);
        let latest_video: LatestPicture = Arc::new(Mutex::new(None));

        let session_config = config.clone();
        let own_tx = update_tx.clone();
        self.ear.reset();
        let goes = Goes {
            latest_video: Arc::clone(&latest_video),
            painter: Arc::clone(&self.painter),
            ear: self.ear.clone(),
        };
        self.next_session_id = self.next_session_id.saturating_add(1);
        let clipboard = self.clipboard.session();
        // What the last server allowed is not this one's word.
        self.ui
            .state
            .settings
            .apply_server_settings(BTreeMap::new());
        self.heard = heard::Heard::default();
        *self.held_keys.lock() = paste::Held::default();
        self.copied_files.begin();
        let server = standing::address_of(&config.endpoint).unwrap_or_default();
        self.printing.begin(&server);
        self.runtime.spawn(async move {
            run_background_session(session_config, cmd_rx, mic_rx, update_tx, goes, clipboard)
                .await;
        });

        *self.backlog.lock() = Backlog::default();
        self.session = Some(ActiveSession {
            config,
            cmd_tx,
            mic_tx,
            update_rx,
            latest_video,
            update_tx: own_tx,
        });
    }

    /// Hands the interface what it is to ask or to say of this program, and returns whether that
    /// is something else than before.
    fn tell_interface(&mut self) -> bool {
        let certificate = self.certificate_question.as_ref().map(|asked| {
            let UntrustedCertificate {
                host,
                port,
                fingerprint,
                changed,
            } = &asked.certificate;
            let v6 = host.contains(':') && !host.starts_with('[');
            let before = self.ui.state.certificate.as_ref();
            CertificateAsk {
                address: if v6 {
                    format!("[{host}]:{port}")
                } else {
                    format!("{host}:{port}")
                },
                fingerprint: fingerprint.clone(),
                changed: *changed,
                sure: before.is_some_and(|asked| asked.sure && asked.fingerprint == *fingerprint),
            }
        });
        let link = self.link_question.as_ref().and_then(|link| {
            let (signs_in, starts, opens) = match link {
                Linked::Session(config) => (config.auth != AuthConfig::None, None, None),
                Linked::SealSkin(config) => (
                    config.app_key.is_some(),
                    config.launch_app_id.clone(),
                    config.open_url.clone(),
                ),
            };
            Some(LinkAsk {
                address: link.address()?.to_string(),
                signs_in,
                starts,
                opens,
                room: matches!(link, Linked::Session(config) if room::link_of(config).is_some()),
                typed: false,
            })
        });
        let link = link.or_else(|| {
            Some(LinkAsk {
                address: self.rooms.address()?,
                room: true,
                typed: true,
                ..LinkAsk::default()
            })
        });
        // What the session runs can have changed since the server refused: it is asked anew by who
        // opens the interface again.
        let open = self.ui.state.dashboard_open;
        if open && !std::mem::replace(&mut self.interface_open, open) {
            self.seamless.server_refusal = None;
        }
        self.interface_open = open;
        let refusal = self.seamless_refusal().map(str::to_owned);
        let screens = self.session.is_some().then(|| {
            let most = self.displays_max;
            let next = self.topology.next_display(&self.server_displays, most);
            // Displays another client has open count as well, which only the search knows of.
            (if next.is_some() { 1 } else { most }, most)
        });
        let in_use = self.transport_in_use.as_ref().map(|now| TransportUse {
            picked: match now.choice {
                TransportChoice::Automatic => now.mode.clone(),
                TransportChoice::WebSockets => "websockets".to_owned(),
                TransportChoice::WebTransport => "webtransport".to_owned(),
                TransportChoice::WebRtc => "webrtc".to_owned(),
            },
            carries: match now.wire {
                Wire::WebSocket => "websockets",
                Wire::WebTransport => "webtransport",
                Wire::WebRtc => "webrtc",
            }
            .to_owned(),
            fell_back: now.reason.is_some(),
            mode: now.mode.clone(),
        });
        let tools = self.tools();
        let prints = self.may_print_always().then(|| self.prints_always());
        let state = &mut self.ui.state;
        let same = state.certificate == certificate
            && state.page_tools == tools
            && state.link == link
            && state.prints_always == prints
            && state.seamless_refusal == refusal
            && state.screens == screens
            && state.transport_in_use == in_use;
        if !same {
            if certificate.is_some() || link.is_some() {
                // Nothing may lie over the question.
                state.open_list.clear();
            }
            state.page_tools = tools;
            state.certificate = certificate;
            state.link = link;
            state.seamless_refusal = refusal;
            state.screens = screens;
            state.transport_in_use = in_use;
            state.prints_always = prints;
            self.ui.rebuild();
            // What was drawn since the answer still has the question on it.
            self.ui.mark_dirty();
        }
        !same
    }

    /// Asks the user about a certificate ([`UiState::certificate`]), and says the same to who
    /// started the program from a terminal. A session that goes on behind the hub stays as it is,
    /// whatever is answered: it may hear the microphone, and the hub says so.
    fn ask_about(&mut self, question: CertificateQuestion) {
        let why = question.certificate.to_string();
        log::warn!(target: "front", "{why}");
        let known = &question.certificate.fingerprint;
        let says = format!("{why}\nTo trust it, pass --fingerprint {known}\n");
        let _ = std::io::Write::write_all(&mut std::io::stderr(), says.as_bytes());
        if self.session.is_none() {
            self.mode = FrontMode::Error(why);
        }
        self.certificate_question = Some(question);
        self.ui.mark_dirty();
    }

    /// Trusts the certificate asked about for its address, and goes on with what waited for it.
    pub fn trust_certificate(&mut self) {
        let Some(CertificateQuestion { certificate, waits }) = self.certificate_question.take()
        else {
            return;
        };
        self.pin_store
            .set_pin(&certificate.host_key(), certificate.fingerprint);
        if self.session.is_none() {
            self.mode = FrontMode::Hub;
        }
        self.ui.mark_dirty();
        match (waits, self.sealskin_client.clone()) {
            (Waiting::Session(config), _) => self.connect_direct(*config),
            (Waiting::SealSkinWorkspace, Some(client)) => self.spawn_sealskin_refresh(client),
            (Waiting::SealSkinLaunch(launch), Some(client)) => {
                self.spawn_sealskin_launch(client, launch);
            }
            (_, None) => {}
        }
    }

    /// Leaves the certificate asked about untrusted, and what waited for it undone.
    pub fn refuse_certificate(&mut self) {
        if self.certificate_question.take().is_some() {
            if self.session.is_none() {
                self.mode = FrontMode::Hub;
                self.ui.state.snapshot.status = ConnectionStatus::Disconnected;
            }
            self.ui.mark_dirty();
        }
    }

    /// Lets go of a session its server ended, with all that was open for it, the microphone above
    /// all; what it was opened with is returned.
    fn lose_session(&mut self) -> Option<ClientConfig> {
        let config = self.session.as_ref().map(|session| session.config.clone());
        self.disconnect();
        config
    }

    /// Gracefully disconnects any active session, leaves the room around it, and returns to
    /// [`FrontMode::Hub`].
    pub fn disconnect(&mut self) {
        self.leave_room();
        self.end_session(FrontMode::Hub);
    }

    /// Ends the session, whatever is around it, which leaves the window `to` another mode.
    fn end_session(&mut self, to: FrontMode) {
        *self.backlog.lock() = Backlog::default();
        if let Some(session) = self.session.take() {
            let _ = session.cmd_tx.try_send(SessionCommand::Disconnect);
        }
        *self.held_keys.lock() = paste::Held::default();
        self.copied_files.begin();
        self.drop_copied_notice();
        self.end_prints();
        self.end_seamless();
        self.active_sealskin_session_id = None;
        self.latest_video = None;
        self.still_overlay = Arc::default();
        self.server_displays.clear();
        self.host = HostDisplays::default();
        self.displays_max = DISPLAYS;
        self.mode = to;
        "Selkies Hub".clone_into(&mut self.stream_title);
        self.ui.state.snapshot.status = ConnectionStatus::Disconnected;
        self.ui.state.say_lost(false);
        self.drop_offers();
        self.end_downloads();
        self.end_agents();
        self.ui.state.snapshot.input_ownership = InputOwnership::Hub;
        self.ui.state.dashboard_open = false;
        self.ui.state.recording.active = false;
        self.ui.mark_dirty();
        self.pending_actions.push(WindowAction::SetGrab(false));
        self.pending_actions
            .push(WindowAction::SetRemoteCursor(RemoteCursorUpdate::Default));
        self.pending_actions.push(WindowAction::SetMicCapture {
            enabled: false,
            mic_tx: None,
        });
        // Its user turns it on anew in each session, so the switch goes with it.
        let settings = &mut self.ui.state.settings;
        settings.clear_client_override("microphone_enabled");
        self.end_capture();
        self.end_midi();
        self.end_cover();
        self.ui.state.forget_session();
        self.picking.clear();
        self.saves.clear();
        self.pending_actions
            .push(WindowAction::UpdateWindowTitle(self.stream_title.clone()));
    }

    /// Sends one raw Selkies control-plane verb to the active session (non-blocking).
    pub fn send_control(&self, verb: String) {
        if let Some(verb) = self.pass_key(None, verb) {
            self.say(verb);
        }
    }

    /// Whether something is held for a moment that is soon over: a chord, keys behind a paste, or
    /// what the user did while the connection took nothing.
    pub fn is_hurried(&self) -> bool {
        self.chord_end.is_some() || self.held_keys.lock().waits() || self.backlog.lock().waits()
    }

    /// Takes a verb for `display`, the primary where it is none, and returns it where it goes at once:
    /// a paste waits for the copy it is to paste, and the keys after it for the paste.
    pub fn pass_key(&self, display: Option<&str>, verb: String) -> Option<String> {
        // A window that has just gained the focus may have a copy to send that nobody looked for yet.
        let busy = || {
            self.clipboard.pastes();
            !self.focused || self.clipboard.way() == Way::Busy
        };
        let mut held = self.held_keys.lock();
        let passed = held.pass(display.map(str::to_owned), verb, busy);
        passed.map(|(_, verb)| verb)
    }

    /// Sends a verb on the connection of another display, once it goes ([`pass_key`](Self::pass_key)).
    pub fn tell(&self, id: &str, display: &RemoteDisplay, verb: String) {
        if let Some(verb) = self.pass_key(Some(id), verb) {
            display.say(verb);
        }
    }

    /// Sends what a paste held up, once its copy is there, or without the paste where the copy does not
    /// come; what is for the other displays is returned, each with its display.
    pub fn release_keys(&mut self) -> Vec<(String, String)> {
        let mut held = self.held_keys.lock();
        let beat = held.beat(Instant::now());
        let gone = held.due(|| self.clipboard.way());
        drop(held);
        if !gone.verbs.is_empty() {
            // What was copied may have been found to be files while the paste waited for it.
            self.clipboard.pastes();
        }
        let mut others = Vec::new();
        for (display, verb) in beat.into_iter().chain(gone.verbs) {
            match display {
                Some(display) => others.push((display, verb)),
                None => self.say(verb),
            }
        }
        if gone.dropped {
            self.notice(ToastLevel::Warn, "client.pasteDropped", "");
        }
        others
    }

    /// Forgets the keys held for a display whose window closed, and lets go of what is down for them.
    pub fn forget_keys(&self, display: &str) {
        if self.held_keys.lock().leave(&Some(display.to_owned())) {
            self.say(encoder::key_release_all());
        }
    }

    fn say(&self, verb: String) {
        self.order(SessionCommand::SendControl(verb));
    }

    /// Has the session do what is asked once it can, in its order.
    fn order(&self, command: SessionCommand) {
        if let Some(session) = &self.session {
            self.backlog.lock().say(&session.cmd_tx, command);
        }
    }

    /// Sends a structured `SETTINGS,{json}` map to the active session (non-blocking).
    pub fn send_settings(&self, settings: Map<String, Value>) {
        self.order(SessionCommand::SendSettings(settings));
    }

    /// Routes a normalized [`UiInput`] through [`SelkiesUi`] and executes every emitted
    /// [`UiCommand`].
    pub fn handle_ui_input(&mut self, input: &UiInput) {
        if self
            .offers
            .is_too_soon(input, self.ui.scene(), Instant::now())
        {
            return;
        }
        let commands = self.ui.handle_input(input);
        for cmd in commands {
            self.execute_ui_command(cmd);
        }
        self.tend_host_form();
    }

    /// Has the form of a saved host say that its login does not go along to another server, for as
    /// long as another's address is typed there and no login is.
    fn tend_host_form(&mut self) {
        let state = &self.ui.state;
        let typed = typed_host(state);
        let is_empty = |key: &str| typed[key].as_str().is_none_or(str::is_empty);
        let leaves = !is_empty("id") && is_empty("username") && is_empty("password") && {
            let hosts = &self.vault.prefs.saved_hosts;
            let host = hosts.iter().find(|host| typed["id"] == host.id.as_str());
            host.is_some_and(|host| {
                let url = typed["url"].as_str().unwrap_or_default();
                !same_server(&host.url, url) && self.vault.host_auth(&host.id) != AuthConfig::None
            })
        };
        if self.ui.state.hub.leaves_login != leaves {
            self.ui.state.hub.leaves_login = leaves;
            self.ui.mark_dirty();
        }
    }

    /// Takes the size of the primary window in physical pixels, and asks the session for one like it.
    /// One that still connects is asked too: an address given at the start is dialed before there is a
    /// window whose size it could open at.
    pub fn on_window_resized(&mut self, size: (u32, u32), scale_factor: f32) {
        self.on_window_resized_with_bar(size, 0, scale_factor);
    }

    /// Like [`Self::on_window_resized`], with the `bar` of physical pixels the remote desktop has
    /// below or above the window where a split host bar strut is a window of its own.
    pub fn on_window_resized_with_bar(&mut self, size: (u32, u32), bar: u32, scale_factor: f32) {
        let mut metrics = self.ui.metrics;
        metrics.scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor.max(0.1)
        } else {
            1.0
        };
        let logical = |side: u32| {
            (f64::from(side) / f64::from(metrics.scale))
                .round()
                .max(1.0)
        };
        (metrics.width, metrics.height) = (logical(size.0) as u32, logical(size.1) as u32);
        self.ui.state.device.density = f64::from(metrics.scale);
        self.handle_ui_input(&UiInput::Resize(metrics));

        let prev_dpi = self.topology.primary().scaling_dpi;
        self.window = DisplayGeometry::from_physical(
            PRIMARY_DISPLAY_ID,
            size.0,
            size.1.saturating_add(bar),
            metrics.scale,
        );
        self.topology.attach(self.window.clone());
        if self.is_fitted_to_another() {
            return;
        }
        let new_dpi = self.topology.primary().scaling_dpi;
        if new_dpi != prev_dpi
            && self
                .ui
                .state
                .settings
                .client_override("scaling_dpi")
                .is_none()
        {
            self.send_control(encoder::scaling_dpi(new_dpi));
        }

        let own_size = self.ui.state.on("manual_resolution");
        if !own_size {
            let (ew, eh) = self.topology.primary().aligned_stream_size();
            self.send_control(encoder::resize(ew, eh));
        }
    }

    /// Asks for the size and the scale this window gives the stream, or its user picked.
    fn ask_own_size(&self) {
        let state = &self.ui.state;
        let (width, height) = if state.on("manual_resolution") {
            let side = |key: &str| state.number(key) as u32;
            (side("manual_width"), side("manual_height"))
        } else {
            self.window.aligned_stream_size()
        };
        if width > 0 && height > 0 {
            self.send_control(encoder::resize(width, height));
        }
        let picked = state.settings.client_override("scaling_dpi");
        let picked = picked
            .and_then(Value::as_u64)
            .and_then(|dpi| u32::try_from(dpi).ok());
        let dpi = picked.unwrap_or(self.window.scaling_dpi);
        self.send_control(encoder::scaling_dpi(dpi));
    }

    /// Executes a single [`UiCommand`] emitted by [`SelkiesUi`].
    pub fn execute_ui_command(&mut self, cmd: UiCommand) {
        match cmd {
            UiCommand::SwitchShell(shell) => {
                self.vault.prefs.active_shell = shell;
                let _ = self.vault.save_prefs();
            }
            UiCommand::SetDisplayMode(DisplayMode::Seamless) => self.start_seamless(),
            UiCommand::SetDisplayMode(mode) => {
                self.end_seamless();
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
                    self.microphone_is_the_users();
                    let mic_tx = self.session.as_ref().map(|s| s.mic_tx.clone());
                    self.pending_actions.push(WindowAction::SetMicCapture {
                        enabled,
                        mic_tx: if enabled { mic_tx } else { None },
                    });
                }
                StreamKind::Gamepad => {
                    self.keep_pick(PADS, json!(enabled));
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
                        // The keys of the chord that opened it are down in the session as well.
                        let grabbed = self.grab.is_grabbed();
                        if let Some(release) = self.grab.on_focus_lost() {
                            self.send_control(release);
                        }
                        if grabbed {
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
            UiCommand::Disconnect => {
                self.disconnect();
            }
            UiCommand::MediaControl { action, value } => {
                let verb = match value {
                    Some(Value::String(word)) => format!("media,{action},{word}"),
                    Some(Value::Bool(on)) => format!("media,{action},{}", u8::from(on)),
                    Some(v) => format!("media,{action},{v}"),
                    None => format!("media,{action}"),
                };
                self.send_control(verb);
            }
            UiCommand::LaunchSecondDisplay { direction } => {
                let pos = parse_display_position(&direction);
                let next = self
                    .topology
                    .next_display(&self.server_displays, self.displays_max);
                match (&self.session, next) {
                    (Some(session), Some(display_id)) => {
                        let mut config = session.config.clone();
                        config.display_id = display_id;
                        config.display_position = Some(pos);
                        self.pending_actions
                            .push(WindowAction::LaunchDisplay(Box::new(config)));
                    }
                    (Some(_), None) => {
                        // The button is off by then; this is a second press on its way.
                        let most = self.displays_max.to_string();
                        self.notice(ToastLevel::Warn, "screens.allOpen", &most);
                    }
                    (None, _) => {
                        self.notice(ToastLevel::Warn, "seamless.not_connected", "");
                    }
                }
            }
            UiCommand::SetTouchGamepad(open) => {
                self.ui.state.touch_gamepad_open = open;
            }
            UiCommand::SetGamepadRumble(enabled) => {
                self.ui.state.gamepad_rumble = enabled;
                self.keep_pick(RUMBLE, json!(enabled));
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
                if self.pick_print(&path) {
                    return;
                }
                let size = coming::size_of(&self.ui.state.files.entries, &path);
                if let Some(session) = &self.session {
                    let command = SessionCommand::DownloadFile(path, size);
                    let _ = session.cmd_tx.try_send(command);
                }
            }
            UiCommand::DownloadFolder { path } => {
                if let Some(session) = &self.session {
                    let _ = session
                        .cmd_tx
                        .try_send(SessionCommand::DownloadFolder(path));
                }
            }
            UiCommand::PageTool(id) => self.use_tool(&id),
            UiCommand::UsePageNotice(id) if id == AGENTS_NOTICE => self.control_agents(false),
            UiCommand::OtherPageNotice(id) if id == AGENTS_NOTICE => self.control_agents(true),
            UiCommand::UsePageNotice(id) if id == AGENT_QUESTION => self.answer_agent(true),
            UiCommand::OtherPageNotice(id) if id == AGENT_QUESTION => self.answer_agent(false),
            UiCommand::OtherPageNotice(_) => {}
            UiCommand::UsePageNotice(id) => self.answer_print_notice(&id, "open"),
            UiCommand::AlwaysUsePageNotice(id) => self.answer_print_notice(&id, "always"),
            UiCommand::ClosePageNotice(id) => self.answer_print_notice(&id, "later"),
            UiCommand::Machine(what) => self.send_control(format!("vm,{what}")),
            UiCommand::RefreshVideo => self.send_control("REQUEST_KEYFRAME".to_owned()),
            UiCommand::CopyText(text) => self.pending_actions.push(WindowAction::CopyText(text)),
            UiCommand::Diagnostics(what) => self.hand_diagnostics(&what),
            UiCommand::AnswerFilePrompt { id, answer } => {
                let prompts = &mut self.ui.state.file_prompts;
                let asked = prompts.iter().position(|asked| asked.id == id);
                let asked = asked.map(|at| prompts.remove(at));
                if answer == "never" {
                    self.ui.state.files_refused = true;
                    for waiting in std::mem::take(&mut self.ui.state.file_prompts) {
                        self.refuse_files(waiting.id);
                    }
                }
                self.ui.rebuild();
                self.ui.mark_dirty();
                match asked {
                    Some(asked) if answer == "device" => {
                        self.picking.insert(id);
                        self.pending_actions.push(WindowAction::PickFor(asked));
                    }
                    _ => {
                        self.count_answer(false);
                        self.hand_over(id, Vec::new());
                    }
                }
            }
            UiCommand::AllowFilePrompts => {
                let state = &mut self.ui.state;
                (state.file_refusals, state.files_refused) = (0, false);
                self.ui.mark_dirty();
            }
            UiCommand::AnswerFromSession { id, at, name } => {
                self.ui.state.file_prompts.retain(|asked| asked.id != id);
                self.count_answer(true);
                self.ui.rebuild();
                self.ui.mark_dirty();
                self.with_http(|http| async move {
                    Some(SessionUpdate::DialogAnswered(
                        sent::answer_from_session(&http, &id, &at, name.as_deref()).await,
                    ))
                });
            }
            UiCommand::HubSaveHost {
                host,
                save,
                connect,
            } => self.keep_host(&host, save, connect),
            UiCommand::HubRemoveHost { id } => {
                if let Err(err) = self.vault.remove_host(&id) {
                    self.ui
                        .state
                        .push_toast(ToastLevel::Error, err.to_string(), 5_000);
                }
                self.list_hosts();
            }
            UiCommand::CreateFolder { path } => {
                if let Some(session) = &self.session {
                    let _ = session.cmd_tx.try_send(SessionCommand::CreateFolder(path));
                }
            }
            UiCommand::UploadFile => self.pending_actions.push(WindowAction::PickFiles {
                folder: self.ui.state.files.cwd.clone(),
            }),
            UiCommand::UploadFileTo { directory } => {
                self.pending_actions
                    .push(WindowAction::PickFiles { folder: directory });
            }
            UiCommand::AppsAction { op, app, job_id } => {
                self.handle_apps_action(&op, app.as_deref(), job_id.as_deref());
            }
            UiCommand::RequestAppIcons { names } => {
                self.request_app_icons(&names);
            }
            UiCommand::CopyShareLink { slot } => {
                let config = self.session.as_ref().map(|session| &session.config);
                if let Some(link) = config.and_then(|config| config.shared_address(&slot)) {
                    self.clipboard.put_text(link);
                    self.notice(ToastLevel::Success, "notifications.copiedTitle", &slot);
                }
            }
            UiCommand::SelectAudioDevice { kind, device_id } => {
                // The host opens the ones that are picked there.
                let key = if kind == "input" {
                    SOUND_INPUT
                } else {
                    SOUND_OUTPUT
                };
                let picked = json!(device_id);
                restore_pick(&mut self.ui.state, key, &picked);
                self.keep_pick(key, picked);
            }
            UiCommand::CopyClipboardSecret => {
                if self.clipboard.copy_secret_to_local() {
                    let what = self
                        .ui
                        .state
                        .translator()
                        .t("sections.clipboard.title")
                        .to_owned();
                    self.notice(ToastLevel::Success, "notifications.copiedTitle", &what);
                }
            }
            UiCommand::SetClipboardText(text) => {
                self.clipboard.send_text(&text);
            }
            UiCommand::SetStatsOverlay {
                mode,
                x_frac,
                y_frac,
            } => {
                self.keep_pick("stats_overlay", json!([mode, x_frac, y_frac]));
            }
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
            UiCommand::HandleTold => {
                self.vault.prefs.handle_told = true;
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
                    let opens = self.leave_hand();
                    // Each room is asked for anew: others get into it.
                    let workspace = self.ui.state.hub.sealskin.as_mut();
                    let in_room = workspace.is_some_and(|ws| std::mem::take(&mut ws.in_room));
                    let launch = Launch {
                        in_room,
                        ..Launch::of(app_id, opens)
                    };
                    self.spawn_sealskin_launch(client, launch);
                } else {
                    self.notice(ToastLevel::Warn, "client.noWorkspace", "");
                }
            }
            UiCommand::HubOpenLink { url } => self.take_in_hand(Opens::Link(url)),
            UiCommand::HubChooseFile => self.pending_actions.push(WindowAction::PickToOpen),
            UiCommand::HubOpenNothing => {
                self.leave_hand();
            }
            UiCommand::HubOpenIn { session_id } => {
                if let Some(opens) = self.leave_hand() {
                    self.open_in(session_id, opens);
                }
            }
            UiCommand::HubPickHome { home } => {
                let server = self.ui.state.hub.sealskin.as_ref();
                if let Some(server) = server.map(|ws| ws.server_url.clone()) {
                    self.vault.prefs.sealskin_homes.insert(server, home.clone());
                    let _ = self.vault.save_prefs();
                }
                let held = self.ui.state.hub.sealskin.as_mut();
                if let Some(homes) = held.and_then(|ws| ws.homes.as_mut()) {
                    homes.picked = home;
                }
                self.ui.mark_dirty();
            }
            UiCommand::HubCreateHome { name } => {
                self.change_homes(async move |client| client.create_homedir(&name).await);
            }
            UiCommand::HubDeleteHome { name } => {
                self.ui.state.home_ask = Some(HomeAsk::Delete { home: name.clone() });
                self.home_question = Some(HomeQuestion::Delete(name));
                self.ui.mark_dirty();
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
                                            config: Box::new(cfg),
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
                        self.notice(ToastLevel::Warn, "client.nothingFound", "");
                    }
                } else {
                    self.notice(ToastLevel::Warn, "client.noWorkspace", "");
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
            UiCommand::Room(ask) => self.ask_room(ask),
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
                            let Ok(id) = ClientVault::free_id() else {
                                return;
                            };
                            let record = SealSkinProfileRecord {
                                id,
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
                        Err(_) => {
                            self.notice(ToastLevel::Error, "client.badAddress", "");
                        }
                    }
                }
                Err(_) => {
                    self.notice(ToastLevel::Error, "client.badAddress", "");
                }
            },
        }
    }

    /// Runs `task` with the session's HTTP client, and takes in what it reports.
    fn with_http<T>(&self, task: impl FnOnce(SelkiesHttpClient) -> T) -> Option<AbortHandle>
    where
        T: Future<Output = Option<SessionUpdate>> + Send + 'static,
    {
        self.with_http_of(None, task)
    }

    /// The same, with `server` alone where one is given and not with whatever answers in its place.
    fn with_http_of<T>(
        &self,
        server: Option<&Server>,
        task: impl FnOnce(SelkiesHttpClient) -> T,
    ) -> Option<AbortHandle>
    where
        T: Future<Output = Option<SessionUpdate>> + Send + 'static,
    {
        let session = self.session.as_ref()?;
        let alone = server.map(|server| server.alone(&session.config));
        let http = SelkiesHttpClient::new(alone.as_ref().unwrap_or(&session.config)).ok()?;
        let (tx, task) = (session.update_tx.clone(), task(http));
        let task = self.runtime.spawn(async move {
            if let Some(update) = task.await {
                let _ = tx.send(update).await;
            }
        });
        Some(task.abort_handle())
    }

    /// Says why the microphone is not heard. One the program may not have is turned off, for its
    /// user to be asked again as it is turned on.
    pub(crate) fn say_unheard(&mut self, why: &Unheard) {
        match why {
            Unheard::NotAllowed => {
                self.close_microphone();
                self.notice(ToastLevel::Error, "client.micNotAllowed", "");
            }
            Unheard::NotOpened(reason) => {
                self.notice(ToastLevel::Error, "client.noMicrophone", reason);
            }
        }
    }

    /// Shows a notice: the string `key` with `about` where it has a place for it, else after it.
    pub(crate) fn notice(&mut self, level: ToastLevel, key: &str, about: &str) {
        let words = self.ui.state.translator().t(key);
        let place = words.find('{').zip(words.rfind('}'));
        let words = match place {
            Some((from, to)) => format!("{}{about}{}", &words[..from], &words[to + 1..]),
            None if about.is_empty() => words.to_owned(),
            None => format!("{words}: {about}"),
        };
        let ttl = if level == ToastLevel::Error {
            5_000
        } else {
            3_000
        };
        self.ui.state.push_toast(level, words, ttl);
        self.ui.mark_dirty();
    }

    /// Sends files and folders of this device into a folder of the session.
    pub fn send_files(&self, folder: String, picked: Vec<PickedFile>) {
        if picked.is_empty() || !self.ui.state.renderable().file_upload {
            return;
        }
        let Some(tx) = self.session.as_ref().map(|one| one.update_tx.clone()) else {
            return;
        };
        self.with_http(|http| async move {
            let way = sent::Way::default();
            let work = sent::send(&http, &folder, &picked, &way);
            let result = coming::upload(&picked, &way, tx, work).await;
            let name = coming::called(&picked);
            Some(SessionUpdate::FilesSent {
                folder,
                name,
                result,
            })
        });
    }

    /// Hands an application's open dialog the files picked for it, or cancels it with none. Files
    /// picked for a session that is over by now go to no other.
    pub fn answer_dialog(&mut self, id: String, picked: Vec<PickedFile>) {
        if self.picking.remove(&id) {
            self.count_answer(!picked.is_empty());
            self.hand_over(id, picked);
        }
    }

    /// Leaves a question for files to another of the session's controllers, as this one takes no more.
    /// A session that asks faster than it takes the answers gets no more of them.
    fn refuse_files(&self, id: String) {
        let underway = Arc::clone(&self.refusing);
        if Arc::strong_count(&underway) > MOST_PROMPTS {
            return;
        }
        self.with_http(|http| async move {
            let told = sent::answer(&http, &id, "decline").await;
            drop(underway);
            Some(SessionUpdate::DialogAnswered(told))
        });
    }

    /// Counts how many of the session's questions for files in a row were answered with none.
    const fn count_answer(&mut self, given: bool) {
        let held = &mut self.ui.state.file_refusals;
        *held = if given { 0 } else { held.saturating_add(1) };
    }

    fn hand_over(&self, id: String, picked: Vec<PickedFile>) {
        let Some(tx) = self.session.as_ref().map(|one| one.update_tx.clone()) else {
            return;
        };
        self.with_http(|http| async move {
            let way = sent::Way::default();
            let work = sent::answer_open(&http, &id, &picked, &way);
            let result = coming::upload(&picked, &way, tx, work).await;
            Some(SessionUpdate::DialogAnswered(result))
        });
    }

    /// Lets an application save, for its file to be put at `to` once it is written.
    pub fn accept_save(&mut self, id: String, to: PickedFile) {
        if !self.picking.remove(&id) {
            return;
        }
        self.count_answer(true);
        self.with_http(|http| async move {
            Some(match sent::answer(&http, &id, "save").await {
                Ok(()) => SessionUpdate::SaveChosen { id, to },
                Err(err) => SessionUpdate::DialogAnswered(Err(err)),
            })
        });
    }

    /// Takes in what the server says of the session in a message of its own.
    fn hear(&mut self, message: &Value) -> bool {
        let word = |key: &str| {
            message
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        match word("type").as_str() {
            "file_dialog" => {
                if let Some(asked) = sent::asked(message) {
                    if self.ui.state.files_refused {
                        self.refuse_files(asked.id);
                        return false;
                    }
                    let prompts = &mut self.ui.state.file_prompts;
                    let new = prompts.iter().all(|prompt| prompt.id != asked.id);
                    if !new || prompts.len() >= MOST_PROMPTS {
                        return false;
                    }
                    prompts.push(asked);
                    return true;
                }
                let id = word("id");
                self.ui.state.file_prompts.retain(|asked| asked.id != id);
                // An answered dialog is closed before its file is written.
                if word("event") == "saved"
                    && let Some(to) = self.saves.remove(&id)
                {
                    self.with_http(|http| async move {
                        let name = to.name();
                        let result = sent::take_saved(&http, &id, &to).await;
                        Some(SessionUpdate::FileDownloaded { name, result })
                    });
                }
                true
            }
            "print_document" => {
                if let Err(why) = self.printing.hear(message) {
                    self.say_once(Said::PrintRefused, &why);
                }
                self.print_next()
            }
            "stream_stats" => {
                self.hear_figures(message);
                false
            }
            "stream_info" => self.hear_stream_info(message),
            "display_settings" => self.hear_display_settings(message),
            "agents" => self.hear_agents(message),
            "clipboard_files" => self.offer_copied_files(copied::copied(message)),
            "media_player" => {
                self.ui.state.media_player = player_of(message);
                self.hear_cover(message);
                let choices = message
                    .get("players")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten();
                self.ui.state.media_players = choices
                    .filter_map(|choice| {
                        let word = |key: &str| choice.get(key).and_then(Value::as_str);
                        Some(AudioDeviceEntry {
                            id: word("id")?.to_owned(),
                            label: word("name")?.to_owned(),
                        })
                    })
                    .take(MOST_PLAYERS)
                    .collect();
                true
            }
            _ => false,
        }
    }

    /// Offers the files that were copied in the session.
    fn offer_copied_files(&mut self, files: Vec<CopiedFile>) -> bool {
        if files.is_empty() || !self.receives_copies() {
            return false;
        }
        match self.copied_files.offer(files) {
            Ok(Some((id, about))) => self.ask_copied(&about, "files.download", id, "open"),
            Ok(None) => {}
            Err(why) => self.say_once(Said::CopyRefused, &why),
        }
        true
    }

    /// Shows the one notice of the files copied in the session, with a button that answers it.
    fn ask_copied(&mut self, about: &str, button: &str, id: u64, answer: &str) {
        let words = self.ui.state.translator().t("files.copiedInSession");
        let (words, value) = (
            format!("{words}: {about}"),
            json!({"id": id, "answer": answer}),
        );
        let command = UiCommand::SetSetting {
            key: "copied_files".to_owned(),
            value,
        };
        let toasts = &mut self.ui.state.toasts;
        let there = |offer: &Option<(String, UiCommand)>| matches!(offer, Some((_, UiCommand::SetSetting { key, .. })) if key == "copied_files");
        let same = Some((button.to_owned(), command.clone()));
        // Where only the words are others it stays the same notice, for a click that is under way.
        if let Some(toast) = toasts.iter_mut().find(|toast| toast.offer == same) {
            (toast.message, toast.ttl_ms) = (words, 20_000);
        } else {
            toasts.retain(|toast| !there(&toast.offer));
            self.ui.state.push_offer(words, button, command);
        }
        self.ui.mark_dirty();
    }

    /// Takes in the user's answer to the notice of copied files: `open` takes them for this device's
    /// clipboard, or puts those there that are here; anything else lets them go.
    fn answer_copied_files(&mut self, value: &Value) {
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            return;
        };
        let yes = value.get("answer").and_then(Value::as_str) == Some("open");
        match self.copied_files.answer(id, yes) {
            Asks::Nothing => {}
            Asks::Put(files) => self.clipboard.put_files(files, None),
            Asks::Take(order) => {
                let since = self.clipboard.changes();
                let task = self.with_http(|http| async move {
                    let taken = copied::take_copied(&http, order).await;
                    Some(SessionUpdate::CopiedFilesTaken { id, taken, since })
                });
                if task.is_none() {
                    self.copied_files.begin();
                }
                self.copied_files.begun(task);
            }
        }
        self.tend_copied_files();
    }

    /// Says how far the copied files are, whether they are on the clipboard, and what else was copied
    /// meanwhile.
    fn tend_copied_files(&mut self) {
        if let Some((id, about)) = self.copied_files.under_way() {
            self.ask_copied(&about, "files.cancel", id, "stop");
            return;
        }
        if let Some((files, there)) = self.clipboard.files_put() {
            if there {
                self.notice(ToastLevel::Success, "client.filesReady", "");
            } else if let Some((id, about)) = self.copied_files.offer_here(files) {
                self.ask_copied(&about, "client.filesPut", id, "open");
            }
        }
        if let Some(files) = self.copied_files.next() {
            self.offer_copied_files(files);
        }
    }

    /// Takes in what came of the files the user asked for.
    fn take_in_copied_files(&mut self, id: u64, taken: Taken, since: u64) {
        let (ended, again) = self.copied_files.done(id, taken);
        self.drop_copied_notice();
        if let Some(folder) = ended.put.first().and_then(|file| file.parent()) {
            if self.clipboard.has_os_clipboard() {
                self.clipboard.put_files(ended.put, Some(since));
            } else {
                self.tell_kept(folder);
            }
        }
        if let Some((id, about)) = again {
            self.ask_copied(&about, "files.download", id, "open");
        }
        if let Some(why) = ended.missing {
            self.notice(ToastLevel::Error, "client.failed", &why);
        }
    }

    /// Takes the notice of copied files off the screen.
    fn drop_copied_notice(&mut self) {
        self.ui.state.toasts.retain(|toast| {
            !matches!(&toast.offer, Some((_, UiCommand::SetSetting { key, .. })) if key == "copied_files")
        });
        self.ui.mark_dirty();
    }

    /// Keeps a setting the user picked for the next session as well.
    fn keep_pick(&mut self, key: &str, value: Value) {
        self.vault.prefs.picks.insert(key.to_owned(), value);
        let _ = self.vault.save_prefs();
    }

    /// Shows the hosts the vault has.
    fn list_hosts(&mut self) {
        self.ui
            .state
            .hub
            .saved_hosts
            .clone_from(&self.vault.prefs.saved_hosts);
        self.ui.mark_dirty();
    }

    /// Keeps the host that was typed, opens a session on it, or both.
    fn keep_host(&mut self, typed: &Value, save: bool, connect: bool) {
        let word = |key: &str| {
            typed
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let url = word("url");
        if !url::Url::parse(&url)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        {
            let message = self.ui.state.translator().t("client.badAddress").to_owned();
            self.ui.state.push_toast(ToastLevel::Error, message, 5_000);
            return;
        }
        let (id, user) = (word("id"), word("username"));
        let password = typed
            .get("password")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let known = self
            .vault
            .prefs
            .saved_hosts
            .iter()
            .find(|host| host.id == id)
            .cloned();
        // A host that is changed without its password typed again keeps the one it has, which is for
        // the server it was given to and no other.
        let auth = if user.is_empty() && password.is_empty() {
            known
                .as_ref()
                .filter(|host| same_server(&host.url, &url))
                .map(|host| self.vault.host_auth(&host.id))
                .unwrap_or_default()
        } else {
            AuthConfig::Basic {
                username: user,
                password,
            }
        };
        let transport = known
            .as_ref()
            .map_or(self.ui.state.snapshot.transport, |host| host.transport);
        // The certificate that was trusted was the old address's.
        let pinned = known
            .as_ref()
            .filter(|host| host.url == url)
            .and_then(|host| host.tls_fingerprint.clone());
        if save {
            let id = known
                .as_ref()
                .map_or_else(ClientVault::free_id, |host| Ok(host.id.clone()));
            let kept = id.and_then(|id| {
                let host = SavedHost {
                    id,
                    name: word("name"),
                    url: url.clone(),
                    transport,
                    tls_fingerprint: pinned.clone(),
                    last_connected_ms: known.and_then(|host| host.last_connected_ms),
                };
                self.vault.upsert_host(host, Some(auth.clone()))
            });
            if let Err(err) = kept {
                self.ui
                    .state
                    .push_toast(ToastLevel::Error, err.to_string(), 5_000);
            }
            self.list_hosts();
        }
        if connect {
            let mut config = ClientConfig::new(url);
            config.auth = auth;
            config.transport = transport;
            config.tls_fingerprint = pinned;
            self.connect_direct(config);
        }
    }

    /// Opens the form of a host with the address `tried` had, for its user name and password.
    /// What is typed there is kept only when the user says so ([`Self::offer_to_keep_login`]).
    fn ask_login(&mut self, tried: &ClientConfig) {
        let user = match &tried.auth {
            AuthConfig::Basic { username, .. } => username.as_str(),
            _ => "",
        };
        let is_its_form = self.typed_is(&tried.endpoint);
        let state = &mut self.ui.state;
        if !is_its_form {
            state.set_text("host:id", "");
            state.set_text("host:name", "");
        }
        for (field, text) in [
            ("host:url", tried.endpoint.as_str()),
            ("host:user", user),
            ("host:password", ""),
        ] {
            state.set_text(field, text);
        }
        state.hub.active_tab = HubTab::PairConnect;
        self.ui.write_in(if user.is_empty() {
            "host:user"
        } else {
            "host:password"
        });
    }

    /// Whether the form of a host has the one at `endpoint`.
    fn typed_is(&self, endpoint: &str) -> bool {
        let typed = typed_host(&self.ui.state);
        typed["url"].as_str().map(shown) == Some(shown(endpoint))
    }

    /// The name the form of a host gives the one at `endpoint`, which is its address where the form has
    /// none or is another's.
    fn typed_name(&self, endpoint: &str) -> String {
        let name = self.ui.state.text("host:name").trim();
        let name = if self.typed_is(endpoint) && !name.is_empty() {
            name
        } else {
            endpoint
        };
        name.to_owned()
    }

    /// Writes the `http://` that `failure` asks for before an address that was typed without either
    /// scheme, for the user to try. Where they wrote `https://` themselves it stays.
    ///
    /// Anybody on the way can make a server look like one that speaks no TLS, so this is for the
    /// user's own network alone. For any other server the typed password is taken away instead: it
    /// goes out unencrypted only where they type it anew after the address.
    fn write_scheme(&mut self, failure: &Unopened) {
        if failure.says != Unopened::NO_TLS || !self.typed_is(&failure.address) {
            return;
        }
        let state = &mut self.ui.state;
        let typed = state.text("host:url").trim().to_owned();
        if !standing::is_near(&failure.address) {
            state.set_text("host:password", "");
        } else if !typed.contains("://") {
            state.set_text("host:url", &format!("http://{typed}"));
        }
    }

    /// Takes back why no session was opened: another try has said more.
    fn drop_failure(&mut self) {
        if let Some(id) = self.failure.take() {
            self.ui.state.toasts.retain(|toast| toast.id != id);
        }
    }

    /// Asks whether to keep the login the session was opened with, where the host is kept without it.
    fn offer_to_keep_login(&mut self, endpoint: &str) {
        let auth = self.session.as_ref().map(|session| &session.config.auth);
        let Some(auth @ AuthConfig::Basic { .. }) = auth else {
            return;
        };
        let hosts = &self.vault.prefs.saved_hosts;
        let Some(host) = hosts.iter().find(|host| host.url == endpoint) else {
            return;
        };
        if self.vault.host_auth(&host.id) == *auth {
            return;
        }
        let command = UiCommand::SetSetting {
            key: "keep_login".to_owned(),
            value: Value::from(host.id.as_str()),
        };
        let vars = [("address", shown(endpoint))];
        let vars = vars.each_ref().map(|(name, text)| (*name, text.as_str()));
        let words = self.ui.state.translator().t_fmt("client.keepLogin", &vars);
        self.ui.state.push_offer(words, "client.keep", command);
    }

    /// Takes back what a session offered, which is gone: to keep its login, or the microphone.
    fn drop_offers(&mut self) {
        self.ui.state.say_while("machine", None, None);
        self.ui.state.toasts.retain(|toast| {
            !matches!(&toast.offer, Some((_, UiCommand::SetSetting { key, .. }))
                if key == "keep_login" || key == heard::DEMAND)
        });
    }

    /// Keeps the login of the session for the host `id`, as the user agreed to.
    fn keep_login(&mut self, id: &str) {
        let Some(opened) = self.session.as_ref().map(|session| &session.config) else {
            return;
        };
        let hosts = &self.vault.prefs.saved_hosts;
        // The offer may be old, and the id another host's by now
        let same = |host: &&SavedHost| host.id == id && host.url == opened.endpoint;
        let host = hosts.iter().find(same).cloned();
        if let Some((host, auth)) = host.map(|host| (host, opened.auth.clone()))
            && let Err(err) = self.vault.upsert_host(host, Some(auth))
        {
            self.notice(ToastLevel::Error, "client.failed", &err.to_string());
        }
    }

    /// Copies the stream's figures and settings, or puts them in a file.
    fn hand_diagnostics(&mut self, what: &str) {
        let text = format!("{:#}", self.ui.state.diagnostics());
        if what == "copy" {
            self.pending_actions.push(WindowAction::CopyText(text));
            return;
        }
        match keep(&downloads(), "selkies-diagnostics.json", text.as_bytes()) {
            Ok(path) => self.tell_kept(&path),
            Err(err) => {
                let _ = self
                    .ui
                    .state
                    .push_toast(ToastLevel::Error, err.to_string(), 5_000);
            }
        }
    }

    /// Hands a session the settings the user picked in earlier ones, where the server takes them.
    fn send_picks(&self) {
        let settings = &self.ui.state.settings;
        let mut picks: Map<String, Value> = self
            .picks_on_the_wire()
            .into_iter()
            .filter(|(key, value)| {
                let unnamed = key == STILL && *value == Value::Bool(true);
                !FORMAT_SETTINGS.contains(&key.as_str())
                    && settings.server_setting(key).map_or(unnamed, |held| {
                        !held.locked && held.accepts(value) && held.value != *value
                    })
            })
            .collect();
        // Those that decide the format are what the decoders here left of the picks.
        for key in FORMAT_SETTINGS {
            let now = self.ui.state.value(key);
            let differs = |held: &ServerSettingState| held.accepts(&now) && held.value != now;
            if settings.server_setting(key).is_some_and(differs) {
                picks.insert(key.to_owned(), now);
            }
        }
        // The size of the buffer is told as the packets it asks for.
        picks.remove(sound::BUFFER);
        let held = settings.server_setting(sound::PACKET);
        if let Some(packet) = self.packet_of_buffer()
            && held.is_some_and(|held| held.value != packet)
        {
            picks.insert(sound::PACKET.to_owned(), packet);
        }
        if !picks.is_empty() {
            self.send_settings(picks);
        }
    }

    fn handle_setting_command(&mut self, key: &str, value: Value) {
        if !PASSING.contains(&key) {
            self.keep_pick(key, value.clone());
        }
        match key {
            "color_scheme" => {
                self.vault.prefs.theme_dark = self.ui.state.theme_dark;
                let _ = self.vault.save_prefs();
            }
            // The server draws the size it is asked for, the window's or the one that was picked.
            "manual_width" | "manual_height" | "media_keys" => {}
            "trackpad_mode" => self.point_here(self.ui.state.trackpad()),
            "trackpad_speed" | "touch_scroll" => {}
            "show_virtual_keyboard" => self.soft_keyboard = !self.soft_keyboard,
            "manual_resolution" => {
                let (w, h) = if value == Value::Bool(true) {
                    let side = |key: &str| self.ui.state.number(key) as u32;
                    (side("manual_width"), side("manual_height"))
                } else {
                    // The stream has the size that was picked until now, and the window its own.
                    self.window.aligned_stream_size()
                };
                if w > 0 && h > 0 {
                    self.send_control(encoder::resize(w, h));
                }
            }
            "audio_volume" => {
                let percent = value.as_f64().unwrap_or(100.0) as f32;
                self.pending_actions
                    .push(WindowAction::SetVolume(percent / 100.0));
            }
            "audio_muted" => self
                .pending_actions
                .push(WindowAction::SetMuted(value == Value::Bool(true))),
            "gaming_mode" => {
                let on = value.as_bool().unwrap_or(false);
                self.pending_actions.push(WindowAction::SetGaming(on));
            }
            capture::SETTING => self.turn_camera(value == Value::Bool(true)),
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
            "sealskin_launch_app" => {
                if let Some(app_id) = value.as_str() {
                    if let Some(cfg) = self.sealskin_launch.as_mut() {
                        cfg.launch_app_id = Some(app_id.to_owned());
                    }
                    self.notice(ToastLevel::Info, "client.connecting", app_id);
                }
            }
            newer::OPEN => self.open_newer(),
            heard::DEMAND => self.grant_demand(),
            heard::MACHINE_AGAIN => self.send_control("vnc".to_owned()),
            "keep_login" => self.keep_login(value.as_str().unwrap_or_default()),
            "copied_files" => self.answer_copied_files(&value),
            "print_document" => self.answer_prints(&value),
            "print_always" => self.set_prints_always(value == Value::Bool(true)),
            "print_forget" => {
                if let Some(address) = value.as_str() {
                    self.ask_about_prints_of(address);
                }
            }
            capture::ANSWER => self.allow_camera(),
            "certificate" => match value.as_str() {
                Some("trust") => self.trust_certificate(),
                Some("cancel") => self.refuse_certificate(),
                _ => {}
            },
            "link" => self.answer_link(value == "open"),
            "home_ask" => self.answer_home(value.as_str().unwrap_or_default()),
            "transport" => {
                if let Some(choice) = value.as_str().and_then(TransportChoice::parse) {
                    self.vault.prefs.transport_choice = choice;
                    let _ = self.vault.save_prefs();
                    if let Some(session) = &self.session {
                        let command = SessionCommand::ChooseTransport(choice);
                        let _ = session.cmd_tx.try_send(command);
                    }
                }
            }
            "leave_webrtc" => {
                // For this session and not as the choice for every server.
                if let Some(session) = &self.session {
                    let command = SessionCommand::ChooseTransport(TransportChoice::WebSockets);
                    let _ = session.cmd_tx.try_send(command);
                } else if let Some(mut config) = self.blocked.take() {
                    config.leave_webrtc = true;
                    self.connect_direct(*config);
                }
            }
            "framerate" => {
                if let Some(fps) = value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    self.send_control(encoder::target_fps(fps));
                }
                self.send_rate();
            }
            "video_bitrate" => {
                if let Some(kbps) = value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    self.send_control(encoder::video_bitrate(kbps));
                }
                self.forward_single_setting(key, value);
            }
            "audio_bitrate" => {
                if let Some(bps) = value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    self.send_control(encoder::audio_bitrate(bps));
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
            sound::BUFFER => {
                self.hold_buffer();
                if let Some(packet) = self.packet_of_buffer() {
                    self.forward_single_setting(sound::PACKET, packet);
                }
            }
            _ => {
                self.forward_single_setting(key, value);
            }
        }
    }

    /// Hands the server a setting of its own, as the user's pick, by which one from beside the
    /// display's owner counts; one that is this program's alone stays here.
    fn forward_single_setting(&self, key: &str, value: Value) {
        if key != STILL && self.ui.state.settings.server_setting(key).is_none() {
            return;
        }
        let mut map = Map::new();
        map.insert(key.to_owned(), value);
        map.insert(carrier::PICKED.to_owned(), Value::from(vec![key]));
        self.send_settings(map);
    }

    /// Where the session's newest picture is.
    pub fn pictures(&self) -> Option<LatestPicture> {
        let session = self.session.as_ref()?;
        Some(Arc::clone(&session.latest_video))
    }

    /// The session's newest picture, whichever thread has it.
    pub fn newest_picture(&self) -> Option<Arc<DecodedFrame>> {
        let kept = self.latest_video.clone();
        kept.or_else(|| self.pictures()?.lock().clone())
    }

    /// Drains inbound decoded video frames and transport/HTTP updates from the background session,
    /// returning `true` if visuals changed and the host should redraw.
    ///
    /// A server may say more than can be taken in between two pictures, so it is heard for a moment
    /// at a time: the window answers its user however much comes.
    pub fn poll_session_events(&mut self) -> bool {
        let mut needs_redraw = false;
        let mut newest = None;
        self.give_up_on_masks(Instant::now());
        self.end_chord(Instant::now());

        if let Some(session) = self.session.as_mut() {
            self.backlog.lock().go(&session.cmd_tx);
            newest.clone_from(&session.latest_video.lock());
        }

        let takes = self.painter.takes_pictures();
        if let Some(frame) = &newest
            && self.counted != frame.serial()
        {
            self.counted = frame.serial();
            self.sync_primary_stream_size(frame.width, frame.height);
            self.stream_shows();
            self.note_decoder(frame.backend);
            self.pictures = self.pictures.wrapping_add(1);
            needs_redraw |= takes;
        }

        let begun = Instant::now();
        while let Some(update) = self.next_update() {
            needs_redraw |= self.apply_session_update(update);
            // The rest waits for the next turn, which this asks for.
            if begun.elapsed() >= HEARS {
                self.painter.wake();
                break;
            }
        }

        // Seamless mode has the window's thread know the mask that came with the picture.
        if !takes && !self.seamless.chop_active {
            self.latest_video = None;
        } else if newest.is_some() {
            self.latest_video = newest;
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

        needs_redraw |= self.tend_room();
        self.ask_figures();
        self.tend_pointer(Instant::now());
        needs_redraw |= self.tend_capture();
        needs_redraw |= self.tend_microphone();
        self.tend_midi();
        self.tend_text_size();
        self.tend_cover();
        let awaits = self.settling.is_some() || self.seen.has_stopped();
        self.painter.await_picture(awaits);
        // After all that was heard, as the loop may sleep from here on.
        needs_redraw |= self.tell_interface();
        self.offers.look(self.ui.scene(), Instant::now());
        needs_redraw
    }

    fn next_update(&mut self) -> Option<SessionUpdate> {
        self.session.as_mut()?.update_rx.try_recv().ok()
    }

    fn apply_sealskin_update(&mut self, update: SealSkinUpdate) -> bool {
        match update {
            SealSkinUpdate::Homes(homes) => {
                match homes {
                    Ok(homes) => self.show_homes(Some(&homes)),
                    Err(err) => self.notice(ToastLevel::Error, "client.failed", &err),
                }
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::Uploading { name, pct } => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.active_launch = Some(UiLaunchProgress {
                        launch_id: "upload".to_owned(),
                        app_name: name,
                        stage: String::new(),
                        pct,
                        error: None,
                    });
                }
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::OpenedIn(session_id) => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.active_launch = None;
                }
                self.execute_ui_command(UiCommand::HubAttachSession { session_id });
                true
            }
            SealSkinUpdate::HomeInUse { launch, session } => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.active_launch = None;
                }
                let app = session.app_name.clone().or_else(|| session.app_id.clone());
                self.ui.state.home_ask = Some(HomeAsk::InUse {
                    home: session.homedir.clone().unwrap_or_default(),
                    app: app.unwrap_or_default(),
                });
                let session_id = session.session_id.clone();
                if !self
                    .sealskin_sessions
                    .iter()
                    .any(|held| held.session_id == session_id)
                {
                    self.sealskin_sessions.push(*session);
                }
                self.home_question = Some(HomeQuestion::InUse { launch, session_id });
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::WorkspaceRefreshed {
                apps,
                sessions,
                homes,
            } => {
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
                            keeps_home: app.home_directories || app.is_meta_app,
                            extensions: app.extensions,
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
                self.show_homes(homes.as_deref());
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::AppLogoDecoded {
                app_id,
                width,
                height,
                rgba,
            } => {
                // One of a room may come when the room is left, or has the application no more.
                let room = self.ui.state.room.as_deref();
                let has = |room: &Room| room.apps.iter().any(|app| logo_of(&app.id) == app_id);
                if !is_logo(&app_id) || room.is_some_and(has) {
                    self.ui.state.set_hub_app_logo(&app_id, width, height, rgba);
                    self.ui.mark_dirty();
                }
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
                self.notice(ToastLevel::Error, "client.failed", &err);
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::UntrustedCertificate(question) => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.connected = false;
                    ws.active_launch = None;
                }
                // Not over the session's picture, whose user has left the hub: that asks its server
                // again when it is opened.
                if self.mode == FrontMode::Streaming {
                    log::warn!(target: "front", "{}", question.certificate);
                } else {
                    self.ask_about(question);
                }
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
                self.connect_direct(*config);
                // A room has its door to pass first.
                if self.session.is_some() {
                    self.notice(ToastLevel::Success, "client.connected", &app_id);
                    self.active_sealskin_session_id = session_id;
                }
                true
            }
            SealSkinUpdate::LaunchFailed { app_id, error } => {
                if let Some(ws) = self.ui.state.hub.sealskin.as_mut() {
                    ws.active_launch = Some(UiLaunchProgress {
                        launch_id: String::new(),
                        app_name: app_id,
                        stage: "Failed".to_owned(),
                        pct: 0,
                        error: Some(error.clone()),
                    });
                }
                self.notice(ToastLevel::Error, "client.failed", &error);
                self.ui.mark_dirty();
                true
            }
            SealSkinUpdate::SessionStopped { session_id, result } => {
                match result {
                    Ok(()) => {
                        self.notice(ToastLevel::Info, "client.disconnected", &session_id);
                        if let Some(client) = self.sealskin_client.clone() {
                            self.spawn_sealskin_refresh(client);
                        }
                    }
                    Err(err) => {
                        self.notice(ToastLevel::Error, "client.failed", &err);
                    }
                }
                self.ui.mark_dirty();
                true
            }
        }
    }

    /// Shows the interface in the size the system shows text in.
    fn tend_text_size(&mut self) {
        // A test has the size it says, whatever the desktop it runs on.
        if cfg!(test) {
            return;
        }
        let ask = || TextSize::new(self.runtime.handle(), Arc::clone(&self.painter));
        if let Some(size) = self.text_size.get_or_insert_with(ask).take() {
            self.ui.state.text_scale = size;
            self.ui.rebuild();
            self.ui.mark_dirty();
        }
    }

    /// Notes whether a window of the session has the focus.
    pub fn set_focused(&mut self, focused: bool) {
        if self.focused != focused {
            self.focused = focused;
            log::debug!(target: "front", "{} of the session's has the focus", if focused { "a window" } else { "no window" });
            if let Some(size) = &self.text_size {
                size.look();
            }
            self.poll_local_clipboard();
        }
    }

    /// Tells the clipboard what may cross, and the user what did not.
    pub fn poll_local_clipboard(&mut self) {
        self.tend_copied_files();
        self.print_next();
        // The server says what it allows with its settings.
        if self.ui.state.settings.server_setting("encoder").is_none() {
            return;
        }
        self.clipboard.allow(self.clipboard_policy());
        self.clipboard.shut(!self.receives_copies());
        let (key, why) = match self.clipboard.take_failure() {
            None => return,
            Some(Failure::PictureNotPut(why)) => ("notifications.clipboardImageWriteFailed", why),
            Some(Failure::NotPut(why)) => ("client.copyNotHere", why),
            Some(Failure::NotSent(why)) => ("client.copyLost", why),
            Some(Failure::Files) if self.ui.state.renderable().file_upload => {
                ("client.filesNotPasted", String::new())
            }
            Some(Failure::Files) => ("client.copyLost", String::new()),
        };
        self.notice(ToastLevel::Warn, key, &why);
    }

    /// What may cross: what the server allows and the user wants, by itself only while the user is at the
    /// session.
    fn clipboard_policy(&self) -> ClipboardPolicy {
        let settings = &self.ui.state.settings;
        let streaming = self.mode == FrontMode::Streaming;
        ClipboardPolicy {
            send: streaming
                && consent::COPIES_OUT.granted(settings)
                && self.ui.state.snapshot.role != SessionRole::Viewer,
            receive: streaming && self.receives_copies(),
            seamless: consent::COPIES_BY_THEMSELVES.granted(settings),
            pictures: consent::COPIED_PICTURES.granted(settings),
            crlf: settings.policy_flag("clipboard_crlf", false),
            focused: self.focused,
        }
    }

    /// Whether what is copied in the session may come here.
    fn receives_copies(&self) -> bool {
        consent::COPIES_IN.granted(&self.ui.state.settings)
    }

    fn apply_session_update(&mut self, update: SessionUpdate) -> bool {
        self.capture_hears(&update);
        self.midi_hears(&update);
        match update {
            SessionUpdate::Carried(_) => false,
            SessionUpdate::Assistant(page) => {
                self.assistant = Some(page);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::Connected { endpoint } => {
                self.assistant = None;
                self.drop_failure();
                self.ui.state.snapshot.status = ConnectionStatus::Connected;
                if self.is_in_room() {
                    self.fit_room(true);
                    if self.mode == FrontMode::Hub {
                        // The stream was opened again behind it.
                        self.ui.mark_dirty();
                        return true;
                    }
                }
                self.mode = FrontMode::Streaming;
                // Who has the room open and writes there as its stream comes again goes on writing there.
                if !(self.is_in_room() && self.ui.state.dashboard_open) {
                    self.ui.state.snapshot.input_ownership = InputOwnership::Streaming;
                }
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
                self.ui.mark_dirty();
                if self.is_in_room() {
                    // Its address leads nobody anywhere without the room's door.
                    return true;
                }
                self.notice(ToastLevel::Success, "client.connected", &shown(&endpoint));
                // Record bookmark in vault if not already present.
                let already_saved = self
                    .vault
                    .prefs
                    .saved_hosts
                    .iter()
                    .any(|h| h.url == endpoint);
                if let Some(id) = ClientVault::free_id().ok().filter(|_| !already_saved) {
                    let host = SavedHost {
                        id,
                        name: self.typed_name(&endpoint),
                        url: endpoint.clone(),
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
                act::forget_host(&mut self.ui.state);
                if self.ui.state.hub.active_tab == HubTab::PairConnect {
                    // The hub comes back with the host that was added, and no empty form.
                    self.ui.state.hub.active_tab = HubTab::DirectHosts;
                }
                self.offer_to_keep_login(&endpoint);
                true
            }
            SessionUpdate::ConnectionFailed(_) if self.room_lost_stream() => true,
            SessionUpdate::ConnectionChanged(
                ConnectionStatus::Disconnected | ConnectionStatus::Failed,
            ) if self.room_lost_stream() => true,
            SessionUpdate::ConnectionFailed(failure) => {
                let tried = self.lose_session();
                let words = failure.words(self.ui.state.translator());
                self.mode = FrontMode::Error(words.clone());
                self.ui.state.snapshot.status = ConnectionStatus::Failed;
                self.drop_failure();
                let state = &mut self.ui.state;
                self.failure = Some(state.push_toast(ToastLevel::Error, words, FAILURE_STAYS_MS));
                if let Some(tried) = tried.filter(|_| failure.wants_login) {
                    self.ask_login(&tried);
                }
                self.write_scheme(&failure);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::Blocked { leave, ended } => {
                if ended {
                    self.blocked = self.lose_session().map(Box::new);
                    self.mode = FrontMode::Error(ClientCoreError::Blocked { leave }.to_string());
                    self.ui.state.snapshot.status = ConnectionStatus::Failed;
                }
                self.ui.state.say_blocked(leave);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::UntrustedCertificate(certificate) => {
                if let Some(config) = self.lose_session() {
                    self.ask_about(CertificateQuestion {
                        certificate,
                        waits: Waiting::Session(Box::new(config)),
                    });
                }
                self.ui.state.snapshot.status = ConnectionStatus::Failed;
                true
            }
            SessionUpdate::ConnectionChanged(status) => {
                self.ui.state.snapshot.status = status;
                self.ui
                    .state
                    .say_lost(status == ConnectionStatus::Reconnecting);
                if status != ConnectionStatus::Connected {
                    // Whoever answers next says it anew.
                    self.ui.state.say_while("machine", None, None);
                }
                match status {
                    ConnectionStatus::Connected => {
                        self.met_anew();
                        self.seamless.lost = None;
                        // One behind the hub stays there, its camera closed.
                        if self.mode != FrontMode::Hub {
                            self.mode = FrontMode::Streaming;
                        }
                    }
                    ConnectionStatus::Disconnected => self.disconnect(),
                    // Where the session is gone already, it was said why.
                    ConnectionStatus::Failed => {
                        if self.session.is_some() {
                            self.disconnect();
                            self.mode = FrontMode::Error("session closed unexpectedly".to_owned());
                        }
                        self.ui.state.snapshot.status = status;
                    }
                    ConnectionStatus::Reconnecting => {
                        self.seamless.lost.get_or_insert_with(Instant::now);
                    }
                    ConnectionStatus::Connecting => {}
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::InUse(in_use) => {
                log::info!(
                    target: "front",
                    "the session runs over {:?}; asked for: {}, the server's mode: {}{}",
                    in_use.wire,
                    in_use.choice.as_str(),
                    in_use.mode,
                    in_use.reason.as_deref().map_or_else(String::new, |why| format!(", why not: {why}")),
                );
                self.ui.state.snapshot.transport = carrier::kind(in_use.wire);
                self.transport_in_use = Some(in_use);
                self.hold_buffer();
                // Re-request seamless chop mode and panel edge when the transport reconnects.
                if self.seamless.wanted {
                    self.ask_for_masks();
                    if let Some(edge) = self.seamless.panel_edge {
                        self.send_control(format!(
                            r#"wm,{{"action":"panel_edge","data":"{edge}"}}"#
                        ));
                    }
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::RoleChanged(role) => {
                self.ui.state.snapshot.role = role;
                self.say_machine();
                if role != SessionRole::Controller && self.seamless.wanted {
                    self.refuse_seamless("viewer");
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::OnlyWatches => {
                self.notice(ToastLevel::Warn, "notifications.onlyWatches", "");
                true
            }
            SessionUpdate::ViewerGrantsChanged(grants) => {
                self.ui.state.snapshot.viewer_grants = grants;
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::ServerSettings(map) => {
                let first = self.ui.state.settings.server_setting("encoder").is_none();
                let parsed = parse_server_settings_map(&map);
                if let Some(most) = parsed.get("max_displays") {
                    let most = most.value.as_u64().and_then(|n| usize::try_from(n).ok());
                    self.displays_max = most.unwrap_or(DISPLAYS);
                }
                self.ui.state.settings.apply_server_settings(parsed);
                self.say_machine();
                self.server_said_settings();
                self.hold_buffer();
                if first {
                    self.send_picks();
                }
                self.ui.state.apps.command_enabled =
                    self.ui.state.settings.policy_flag("command_enabled", false);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::Undecodable(format) => {
                self.stream_refused(format);
                true
            }
            SessionUpdate::Stills(changes) => {
                let still = Arc::make_mut(&mut self.still_overlay);
                for change in &*changes {
                    if let Err(err) = still.change(change) {
                        log::debug!(target: "front", "a still picture is not shown: {err}");
                    }
                }
                self.pictures = self.pictures.wrapping_add(1);
                true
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
                    wire_ms: snap.rtt_ms * 0.5,
                    ..self.heard.figures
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
            SessionUpdate::Clipboard(shown) => {
                self.ui.state.clipboard.text = shown.text;
                self.ui.state.clipboard.truncated = shown.truncated;
                self.ui.state.clipboard.secret = shown.secret;
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::CursorUpdate(cursor) => {
                match parse_remote_cursor_update(&cursor) {
                    Ok(mut update) => {
                        // Its picture is kept by the number its server gives it, and shown again for
                        // that number: in another session it is another's.
                        if let RemoteCursorUpdate::Custom { handle, .. } = &mut update
                            && *handle != 0
                        {
                            *handle = (self.next_session_id << 32) | (*handle & 0xffff_ffff);
                        }
                        self.keep_cursor(&update);
                        self.pending_actions
                            .push(WindowAction::SetRemoteCursor(update));
                    }
                    Err(err) => {
                        log::debug!(
                            target: "front",
                            "ignoring invalid remote cursor update ({} bytes): {err}",
                            cursor.len()
                        );
                    }
                }
                false
            }
            SessionUpdate::ControlText(text) => self.handle_control_text(&text),
            SessionUpdate::GamepadRumble(cmd) => {
                self.pending_actions.push(WindowAction::TriggerRumble(cmd));
                false
            }
            SessionUpdate::Notice(msg) => {
                // The words may be the server's, which are not to pass for this program's.
                let from = self.session.as_ref();
                let from = from.map(|session| shown(&session.config.endpoint));
                let words = from.map_or(msg.clone(), |from| format!("{from}: {msg}"));
                self.ui.state.push_toast(ToastLevel::Info, words, 3000);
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
                        self.list_prints();
                    }
                    Err(err) => {
                        self.ui.state.files.error = Some(err);
                    }
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::FolderCreated(result) => {
                if let Err(err) = result {
                    self.notice(ToastLevel::Error, "client.failed", &err);
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::FilesGoing { name, coming } => {
                self.hear_going(name, coming);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::FilesSent {
                folder,
                name,
                result,
            } => {
                match result {
                    Ok(names) => {
                        self.notice(ToastLevel::Success, "uploads.uploadSuccessFile", &names);
                    }
                    Err(err) => self.say_unsent(&name, &err),
                }
                if self.ui.state.modal == ModalKind::Files && self.ui.state.files.cwd == folder {
                    self.execute_ui_command(UiCommand::BrowseFiles { path: folder });
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::DialogAnswered(result) => {
                if let Err(err) = result {
                    self.ui.state.push_toast(ToastLevel::Error, err, 5_000);
                    self.ui.mark_dirty();
                }
                true
            }
            SessionUpdate::SaveChosen { id, to } => {
                self.saves.insert(id, to);
                false
            }
            SessionUpdate::FileComing { name, coming } => {
                self.hear_coming(name, coming);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::FileDownloaded { name, result } => {
                self.hear_downloaded(&name, result);
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::CopiedFilesTaken { id, taken, since } => {
                self.take_in_copied_files(id, taken, since);
                true
            }
            SessionUpdate::LetPrint(result) => {
                self.let_print(result);
                true
            }
            SessionUpdate::Cover(id, fetched) => self.take_cover(&id, fetched),
            SessionUpdate::PrintTaken(result) => {
                self.take_in_print(result);
                true
            }
            SessionUpdate::NotOpened(path) => {
                self.say_not_opened(&path);
                true
            }
            SessionUpdate::AppsCatalogLoaded(result) => {
                self.ui.state.apps.loading = false;
                match result {
                    Ok(records) => {
                        self.merge_apps_catalog(records);
                        self.ui.state.apps.error = None;
                    }
                    Err(err) => {
                        log::warn!(target: "front", "failed to fetch apps catalog: {err}");
                        if self.ui.state.apps.entries.is_empty() {
                            self.ui.state.apps.error = Some(err);
                        }
                    }
                }
                self.ui.mark_dirty();
                true
            }
            SessionUpdate::AppIconDecoded {
                name,
                width,
                height,
                rgba,
            } => {
                self.ui.state.register_app_icon(&name, width, height, rgba);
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
                        self.notice(ToastLevel::Error, "client.failed", &err);
                    }
                }
                self.ui.mark_dirty();
                true
            }
        }
    }

    /// Returns the server-published `apps_catalog` URL, when configured as an HTTP(S) URL.
    fn apps_catalog_url(&self) -> Option<String> {
        self.ui
            .state
            .settings
            .server_setting("apps_catalog")
            .and_then(|entry| entry.value.as_str())
            .map(str::trim)
            .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
            .map(str::to_owned)
    }

    /// The host `url` leads to, where that is not the session's server.
    fn foreign_host(&self, url: Option<&str>) -> String {
        let read = |url: &str| url::Url::parse(url).ok();
        let Some(url) = url.and_then(read) else {
            return String::new();
        };
        let ours = self
            .session
            .as_ref()
            .map(|session| &session.config.endpoint);
        let ours = ours.and_then(|ours| parse_base_endpoint(ours).ok());
        if ours.is_some_and(|(ours, ..)| ours.origin() == url.origin()) {
            return String::new();
        }
        url.host_str().unwrap_or_default().to_owned()
    }

    /// Sends one JSON-encoded `apps,<json>` operation to the Selkies server and refreshes the
    /// remote apps catalog YAML on `refresh` / `list`.
    fn handle_apps_action(&mut self, op: &str, app: Option<&str>, job_id: Option<&str>) {
        if op == "refresh" || op == "list" {
            self.send_control(r#"apps,{"op":"list"}"#.to_owned());
            let catalog_url = self.apps_catalog_url();
            self.ui.state.apps.catalog_host = self.foreign_host(catalog_url.as_deref());
            if let Some(session) = &self.session {
                let _ = session
                    .cmd_tx
                    .try_send(SessionCommand::FetchAppsCatalog { catalog_url });
            }
            return;
        }
        let mut payload = Map::new();
        payload.insert("op".to_owned(), Value::String(op.to_owned()));
        if matches!(op, "launch" | "install" | "remove" | "update") {
            let Some(app_name) = app.map(str::trim).filter(|s| !s.is_empty()) else {
                return;
            };
            payload.insert("app".to_owned(), Value::String(app_name.to_owned()));
        } else if matches!(op, "cancel" | "clear") {
            if let Some(id_num) = job_id.and_then(|s| s.trim().parse::<u64>().ok()) {
                payload.insert("id".to_owned(), Value::from(id_num));
            }
        } else {
            return;
        }
        if let Ok(json_body) = serde_json::to_string(&Value::Object(payload)) {
            self.send_control(format!("apps,{json_body}"));
        }
    }

    /// Queues asynchronous icon downloads for catalog apps that advertise an icon filename and
    /// have not yet been uploaded into the UI texture atlas.
    fn request_app_icons(&self, names: &[String]) {
        let Some(session) = &self.session else {
            return;
        };
        let catalog_url = self.apps_catalog_url();
        for name in names {
            let Some(entry) = self.ui.state.apps.entries.iter().find(|e| e.name == *name) else {
                continue;
            };
            if entry.icon.trim().is_empty() || entry.icon_tex_id.is_some() {
                continue;
            }
            let _ = session.cmd_tx.try_send(SessionCommand::FetchAppIcon {
                name: entry.name.clone(),
                icon: entry.icon.clone(),
                catalog_url: catalog_url.clone(),
            });
        }
    }

    /// Handles inbound control-plane text frames including `system,{"action":...}` events for the
    /// in-session Apps panel (`apps_state`, `apps_job`, and `command_error`).
    /// Say why the window of a display is gone; one the server ended without a word was closed with
    /// the session.
    pub fn say_display_ended(&mut self, display_id: &str, why: &str) {
        if !why.is_empty() {
            let message = format!("{display_id} closed: {why}");
            self.ui.state.push_toast(ToastLevel::Warn, message, 4500);
            self.ui.mark_dirty();
        }
    }

    fn handle_control_text(&mut self, text: &str) -> bool {
        if text == "PAGE_VISIBILITY" {
            self.seen.ask();
            return false;
        }
        if self.hear_word(text) {
            return true;
        }
        if text.starts_with('{') {
            let heard = serde_json::from_str(text).is_ok_and(|message| self.hear(&message));
            if heard {
                self.ui.mark_dirty();
            }
            return heard;
        }
        if let Some(config) = text.strip_prefix("DISPLAY_CONFIG_UPDATE,") {
            if let Some(displays) = displays_of(config) {
                self.server_displays = displays;
            }
            self.host = host_displays(config).unwrap_or_default();
            return false;
        }
        let action_owned: String;
        let action = if let Some(json_str) = text.strip_prefix("system,") {
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(json_str) else {
                log::debug!(target: "front", "received non-JSON system message ({} bytes)", text.len());
                return false;
            };
            let Some(act) = obj.get("action").and_then(Value::as_str) else {
                return false;
            };
            action_owned = act.to_owned();
            action_owned.as_str()
        } else {
            text
        };

        if let Some(echo) = action.strip_prefix("pointer,") {
            return self.hear_pointer(echo);
        }
        if let Some(caret) = action.strip_prefix("caret,") {
            self.session_caret = caret_of(caret);
            return false;
        }
        if let Some(mime) = action.strip_prefix("video_declined,") {
            self.video_declined(mime);
            return true;
        }
        if action == "midi_unavailable" {
            self.midi_unavailable();
            return true;
        }
        if action == "machine_no_agent" {
            self.say_no_agent();
            return true;
        }
        if let Some(payload) = action.strip_prefix("windows,") {
            return self.apply_windows_json(payload);
        }
        if let Some(payload) = action.strip_prefix("apps_state,") {
            return self.apply_apps_state_json(payload);
        }
        if let Some(payload) = action.strip_prefix("apps_job,") {
            return self.apply_apps_job_json(payload);
        }
        if let Some(err_msg) = action.strip_prefix("command_error,") {
            self.notice(
                ToastLevel::Error,
                "notifications.commandFailed",
                err_msg.trim(),
            );
            self.ui.mark_dirty();
            return true;
        }
        log::debug!(target: "front", "received control text ({} bytes)", text.len());
        false
    }

    /// Why the session's windows cannot be shown as windows of their own right now, as a key that
    /// [`seamless_key`] finds the words for; `None` where the user can switch it on.
    #[must_use]
    pub fn seamless_refusal(&self) -> Option<&str> {
        if !self.ui.state.snapshot.capabilities.supports_seamless {
            return Some("unsupported");
        }
        if let Some(reason) = self.seamless.host_refusal {
            return Some(reason);
        }
        if self.session.is_none() {
            return Some("not_connected");
        }
        if self.ui.state.snapshot.role != SessionRole::Controller {
            return Some("viewer");
        }
        self.seamless.server_refusal.as_deref()
    }

    /// The width and height of the session's picture, which pointer positions count in.
    #[must_use]
    pub fn stream_size(&self) -> (i32, i32) {
        let primary = self.topology.primary();
        let side = |pixels: u32| i32::try_from(pixels.max(1)).unwrap_or(i32::MAX);
        (side(primary.physical_width), side(primary.physical_height))
    }

    /// Asks the server for frame-attached seamless chop mode.
    /// A server that refused before is asked again, since what its session runs can have changed.
    pub fn start_seamless(&mut self) {
        self.seamless.server_refusal = None;
        if let Some(reason) = self.seamless_refusal() {
            let reason = reason.to_owned();
            self.refuse_seamless(&reason);
            return;
        }
        self.seamless.wanted = true;
        self.ui.state.snapshot.display_mode = DisplayMode::Seamless;
        // A connection that is only being opened asks by itself once it stands.
        if self.transport_in_use.is_some() {
            self.ask_for_masks();
        }
    }

    fn ask_for_masks(&mut self) {
        self.seamless.asked = Some(Instant::now());
        self.send_control(r#"wm,{"action":"set_mode","data":"chop"}"#.to_owned());
    }

    /// Takes the switch back where the server has said nothing to it by `now`. A connection that is
    /// away is asked again as it returns.
    fn give_up_on_masks(&mut self, now: Instant) {
        let unanswered = self.seamless.lost.is_none()
            && self
                .seamless
                .asked
                .is_some_and(|asked| now.saturating_duration_since(asked) >= SEAMLESS_ANSWER);
        if unanswered {
            log::info!(target: "front", "the server does not answer to seamless mode");
            self.refuse_seamless("no_answer");
        }
    }

    /// Says why the host has no window that is seen through, or that it has. The mode would lay an
    /// opaque picture over the whole desktop without, and ends.
    pub fn set_seamless_host(&mut self, refusal: Option<&'static str>) {
        self.seamless.host_refusal = refusal;
        if let Some(reason) = refusal.filter(|_| self.seamless.wanted) {
            self.refuse_seamless(reason);
        }
    }

    /// Goes back to one opaque window for the whole session.
    pub fn end_seamless(&mut self) {
        if !std::mem::take(&mut self.seamless.wanted) {
            return;
        }
        self.seamless.chop_active = false;
        self.seamless.asked = None;
        self.seamless.panel_edge = None;
        if self.ui.state.snapshot.display_mode == DisplayMode::Seamless {
            self.ui.state.snapshot.display_mode = DisplayMode::Windowed;
        }
        self.send_control(r#"wm,{"action":"set_mode","data":"windowed"}"#.to_owned());
        self.ui.mark_dirty();
    }

    /// Tells the remote desktop shell which edge (`"top"` or `"bottom"`) to place its panel on
    /// so it does not overlap the host OS taskbar in seamless mode.
    pub fn send_panel_edge(&mut self, edge: &'static str) {
        if matches!(edge, "top" | "bottom") {
            self.seamless.panel_edge = Some(edge);
            self.send_control(format!(r#"wm,{{"action":"panel_edge","data":"{edge}"}}"#));
        }
    }

    fn refuse_seamless(&mut self, reason: &str) {
        self.end_seamless();
        if self.ui.state.snapshot.display_mode == DisplayMode::Seamless {
            self.ui.state.snapshot.display_mode = DisplayMode::Windowed;
        }
        self.notice(ToastLevel::Warn, &seamless_key(reason), "");
        self.ui.mark_dirty();
    }

    /// Takes the server's answer to seamless mode; one that arrives after the mode has ended is
    /// dropped.
    fn apply_windows_json(&mut self, json: &str) -> bool {
        if !self.seamless.wanted {
            return false;
        }
        let refusal = match answer(json) {
            Ok(None) => return false,
            Ok(Some(Answer::Masks(true))) => {
                self.seamless.asked = None;
                self.seamless.chop_active = true;
                return true;
            }
            Ok(Some(Answer::Masks(false))) => "no_window_manager".to_owned(),
            Ok(Some(Answer::Unavailable(reason))) => reason,
            Err(error) => {
                log::warn!(target: "front", "the answer to seamless mode is not understood: {error}");
                return false;
            }
        };
        self.refuse_seamless(&refusal);
        self.seamless.server_refusal = Some(refusal);
        true
    }

    /// Merges server-reported `apps_state,{installed, jobs}` into [`UiState::apps`].
    fn apply_apps_state_json(&mut self, json_payload: &str) -> bool {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(json_payload) else {
            return false;
        };
        if let Some(installed_arr) = obj.get("installed").and_then(Value::as_array) {
            let mut installed: BTreeSet<&str> = installed_arr
                .iter()
                .take(MOST_APPS)
                .filter_map(Value::as_str)
                .collect();
            let entries = &mut self.ui.state.apps.entries;
            // One that is known by its name alone goes as it is removed.
            entries.retain_mut(|entry| {
                entry.installed = installed.contains(entry.name.as_str());
                entry.installed || entry.category != "Installed"
            });
            for entry in entries.iter() {
                installed.remove(entry.name.as_str());
            }
            entries.extend(installed.into_iter().map(|name| AppEntry {
                name: name.to_owned(),
                full_name: name.to_owned(),
                description: String::new(),
                category: "Installed".to_owned(),
                installed: true,
                running_job: None,
                icon: String::new(),
                icon_tex_id: None,
            }));
        }
        if let Some(jobs_arr) = obj.get("jobs").and_then(Value::as_array) {
            let newest = &jobs_arr[jobs_arr.len().saturating_sub(MOST_JOBS)..];
            self.ui.state.apps.jobs = newest.iter().filter_map(parse_app_job_value).collect();
        }
        self.ui.state.apps.loading = false;
        self.sync_running_job_badges();
        self.ui.state.relink_app_icons();
        self.ui.mark_dirty();
        true
    }

    /// Applies one incremental `apps_job,{...}` status/console update into [`UiState::apps`].
    fn apply_apps_job_json(&mut self, json_payload: &str) -> bool {
        const MAX_CONSOLE_LINES: usize = 200;

        let Ok(val) = serde_json::from_str::<Value>(json_payload) else {
            return false;
        };
        let Some(obj) = val.as_object() else {
            return false;
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return false;
        };
        let reset = obj.get("reset").and_then(Value::as_bool).unwrap_or(false);
        let existing_idx = self.ui.state.apps.jobs.iter().position(|j| j.id == id);

        if existing_idx.is_none() || reset {
            let Some(job) = parse_app_job_value(&val) else {
                return false;
            };
            if let Some(idx) = existing_idx {
                self.ui.state.apps.jobs[idx] = job;
            } else {
                let jobs = &mut self.ui.state.apps.jobs;
                if jobs.len() >= MOST_JOBS {
                    jobs.remove(0);
                }
                jobs.push(job);
            }
        } else if let Some(idx) = existing_idx {
            let job = &mut self.ui.state.apps.jobs[idx];
            if let Some(state) = obj.get("state").and_then(Value::as_str) {
                cut(state, LONGEST_LINE).clone_into(&mut job.state);
            }
            if obj.contains_key("phase") {
                let phase = obj.get("phase").and_then(Value::as_str);
                job.phase = phase.map(|phase| cut(phase, LONGEST_LINE).to_owned());
            }
            if obj.contains_key("progress") {
                job.progress = obj.get("progress").and_then(Value::as_f64).map(|p| {
                    let f = p as f32;
                    if f > 1.0 {
                        (f / 100.0).clamp(0.0, 1.0)
                    } else {
                        f.clamp(0.0, 1.0)
                    }
                });
            }
            if obj.contains_key("code") {
                job.code = obj
                    .get("code")
                    .and_then(Value::as_i64)
                    .and_then(|c| i32::try_from(c).ok());
            }
            if let Some(append) = obj.get("append").and_then(Value::as_array) {
                for line in append.iter().filter_map(Value::as_str) {
                    job.lines.push(cut(line, LONGEST_LINE).to_owned());
                }
                if job.lines.len() > MAX_CONSOLE_LINES {
                    let drop_n = job.lines.len() - MAX_CONSOLE_LINES;
                    job.lines.drain(0..drop_n);
                }
            }
            if let Some(current) = obj.get("current").and_then(Value::as_str) {
                cut(current, LONGEST_LINE).clone_into(&mut job.current);
            }
        }
        self.sync_running_job_badges();
        self.ui.mark_dirty();
        true
    }

    /// Merges parsed YAML catalog entries into [`UiState::apps`] while preserving known installed
    /// flags and active jobs.
    fn merge_apps_catalog(&mut self, records: Vec<CatalogAppRecord>) {
        let installed_names: Vec<String> = self
            .ui
            .state
            .apps
            .entries
            .iter()
            .filter(|e| e.installed)
            .map(|e| e.name.clone())
            .collect();

        let mut merged: Vec<AppEntry> = Vec::with_capacity(records.len() + installed_names.len());
        for rec in records.into_iter().take(MOST_APPS) {
            let is_installed = installed_names.iter().any(|n| n == &rec.name);
            merged.push(AppEntry {
                name: rec.name,
                full_name: rec.full_name,
                description: rec.description,
                category: rec.category,
                installed: is_installed,
                running_job: None,
                icon: rec.icon,
                icon_tex_id: None,
            });
        }
        for name in installed_names {
            if !merged.iter().any(|e| e.name == name) {
                merged.push(AppEntry {
                    name: name.clone(),
                    full_name: name,
                    description: String::new(),
                    category: "Installed".to_owned(),
                    installed: true,
                    running_job: None,
                    icon: String::new(),
                    icon_tex_id: None,
                });
            }
        }
        self.ui.state.apps.entries = merged;
        self.sync_running_job_badges();
        self.ui.state.relink_app_icons();

        let first_batch: Vec<String> = self
            .ui
            .state
            .apps
            .entries
            .iter()
            .take(24)
            .map(|e| e.name.clone())
            .collect();
        self.request_app_icons(&first_batch);
    }

    /// Updates [`AppEntry::running_job`] badges from active entries in [`UiState::apps`].
    fn sync_running_job_badges(&mut self) {
        for entry in &mut self.ui.state.apps.entries {
            entry.running_job = self
                .ui
                .state
                .apps
                .jobs
                .iter()
                .rev()
                .find(|job| job.app == entry.name && job.is_active())
                .map(|job| format!("{} ({})", job.op, job.state));
        }
    }
}

/// Parses one JSON job object from `apps_state` or `apps_job` into [`AppJobInfo`].
fn parse_app_job_value(val: &Value) -> Option<AppJobInfo> {
    let obj = val.as_object()?;
    let id = u32::try_from(obj.get("id")?.as_u64()?).ok()?;
    let kept = |word: &str| cut(word, LONGEST_LINE).to_owned();
    let app = kept(obj.get("app")?.as_str()?);
    let op = obj.get("op").and_then(Value::as_str).unwrap_or("install");
    let state = obj.get("state").and_then(Value::as_str).unwrap_or("queued");
    let phase = obj.get("phase").and_then(Value::as_str).map(kept);
    let progress = obj.get("progress").and_then(Value::as_f64).map(|p| {
        let f = p as f32;
        if f > 1.0 {
            (f / 100.0).clamp(0.0, 1.0)
        } else {
            f.clamp(0.0, 1.0)
        }
    });
    let code = obj
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|c| i32::try_from(c).ok());
    let mut lines: Vec<String> = obj
        .get("lines")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(kept).collect())
        .unwrap_or_default();
    if lines.len() > 200 {
        let drop_n = lines.len() - 200;
        lines.drain(0..drop_n);
    }
    let current = obj
        .get("current")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(AppJobInfo {
        id,
        app,
        op: kept(op),
        state: kept(state),
        phase,
        progress,
        code,
        lines,
        current: kept(current),
    })
}

/// Parses a Selkies proot-apps YAML catalog (`include:` sequence of application mappings) without
/// external YAML dependencies, skipping disabled or malformed entries.
fn parse_apps_catalog_yaml(yaml: &str) -> Vec<CatalogAppRecord> {
    #[derive(Default)]
    struct RawEntry {
        name: String,
        full_name: String,
        description: String,
        category: String,
        icon: String,
        disabled: bool,
    }

    fn unquote(raw: &str) -> String {
        let s = raw.trim();
        if s.len() >= 2
            && ((s.starts_with('"') && s.ends_with('"'))
                || (s.starts_with('\'') && s.ends_with('\'')))
        {
            return s[1..s.len() - 1].to_owned();
        }
        s.to_owned()
    }

    fn flush(cur: &mut Option<RawEntry>, out: &mut Vec<CatalogAppRecord>) {
        if let Some(entry) = cur.take()
            && !entry.disabled
            && !entry.name.is_empty()
        {
            out.push(CatalogAppRecord {
                full_name: if entry.full_name.is_empty() {
                    entry.name.clone()
                } else {
                    entry.full_name
                },
                name: entry.name,
                description: entry.description,
                category: if entry.category.is_empty() {
                    "Apps".to_owned()
                } else {
                    entry.category
                },
                icon: entry.icon,
            });
        }
    }

    let mut out = Vec::new();
    let mut in_include = false;
    let mut current: Option<RawEntry> = None;

    for raw_line in yaml.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            flush(&mut current, &mut out);
            in_include = trimmed == "include:";
            continue;
        }
        if !in_include {
            continue;
        }
        let kv = if let Some(rest) = trimmed.strip_prefix("- ") {
            flush(&mut current, &mut out);
            current = Some(RawEntry::default());
            rest.trim()
        } else {
            trimmed
        };
        let Some(entry) = current.as_mut() else {
            continue;
        };
        let Some((key, val_raw)) = kv.split_once(':') else {
            continue;
        };
        let val = unquote(val_raw);
        match key.trim() {
            "name" => entry.name = val,
            "full_name" => entry.full_name = val,
            "description" => entry.description = val,
            "category" => entry.category = val,
            "icon" => entry.icon = val,
            "disabled" => entry.disabled = val.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    flush(&mut current, &mut out);
    out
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

/// Decodes a base64 payload string after stripping any optional `data:...;base64,` URI prefix.
fn decode_base64_image_str(raw: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty base64 image payload".to_owned());
    }
    let b64 = if let Some(rest) = trimmed.strip_prefix("data:") {
        let (_, encoded) = rest
            .split_once(";base64,")
            .ok_or_else(|| "data URI missing ';base64,' separator".to_owned())?;
        encoded.trim()
    } else {
        trimmed
    };
    BASE64_STANDARD
        .decode(b64)
        .or_else(|_| BASE64_STANDARD_NO_PAD.decode(b64))
        .map_err(|err| format!("base64 image decode error: {err}"))
}

/// Extracts a signed integer from a JSON object field that may be encoded as a number or string.
fn json_field_i64(obj: &Map<String, Value>, key: &str) -> i64 {
    match obj.get(key) {
        Some(Value::Number(num)) => num.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// Extracts an unsigned 64-bit integer from a JSON object field encoded as a number or string.
fn json_field_u64(obj: &Map<String, Value>, key: &str) -> u64 {
    match obj.get(key) {
        Some(Value::Number(num)) => num.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

/// Parses a Selkies server cursor control payload into a [`RemoteCursorUpdate`].
///
/// Accepts both the stripped JSON object delivered by `selkies-client-core`'s
/// `TransportEvent::CursorUpdate` and a raw `"cursor,{...}"` message defensively. An empty
/// `curdata` field maps to [`RemoteCursorUpdate::Hidden`]; non-empty payloads are base64-decoded,
/// decoded via [`decode_image_to_rgba8`], validated to `1..=512` pixels in each dimension, and
/// returned with `hot_x` and `hot_y` clamped inside the decoded bitmap bounds.
pub fn parse_remote_cursor_update(payload: &str) -> Result<RemoteCursorUpdate, String> {
    let trimmed = payload.trim();
    let json_str = trimmed.strip_prefix("cursor,").unwrap_or(trimmed).trim();
    let parsed: Value = serde_json::from_str(json_str)
        .map_err(|err| format!("invalid cursor JSON payload: {err}"))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| "cursor payload must be a JSON object".to_owned())?;

    let curdata = obj
        .get("curdata")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if curdata.is_empty() {
        return Ok(RemoteCursorUpdate::Hidden);
    }

    let png_bytes = decode_base64_image_str(curdata)?;
    let (dec_w, dec_h, rgba) = decode_image_within(&png_bytes, MAX_REMOTE_CURSOR_DIMENSION)?;
    let width = u16::try_from(dec_w).map_err(|_| "cursor width exceeds u16".to_owned())?;
    let height = u16::try_from(dec_h).map_err(|_| "cursor height exceeds u16".to_owned())?;

    let raw_hot_x = json_field_i64(obj, "hotx");
    let raw_hot_y = json_field_i64(obj, "hoty");
    let max_x = i64::from(width.saturating_sub(1));
    let max_y = i64::from(height.saturating_sub(1));
    let hot_x = u16::try_from(raw_hot_x.clamp(0, max_x)).unwrap_or(0);
    let hot_y = u16::try_from(raw_hot_y.clamp(0, max_y)).unwrap_or(0);
    let handle = json_field_u64(obj, "handle");

    Ok(RemoteCursorUpdate::Custom {
        handle,
        width,
        height,
        hot_x,
        hot_y,
        rgba,
    })
}

/// A saved workspace with its kept key, which is what its user gave: a key, a key file, or the code
/// they paired with.
fn profile_of(
    saved: &SealSkinProfileRecord,
    secret: Option<&SealSkinSecret>,
) -> Result<ServerProfile, String> {
    let paired = |text: &str| parse_pairing_payload(text)?.into_server_profile(&saved.name);
    let given = secret.and_then(|s| s.key_file_payload.as_deref().or(s.app_key.as_deref()));
    let profile = match given {
        None => Ok(ServerProfile::new(&saved.name, &saved.url)),
        Some(text) => match (ApplicationKey::parse(text), ParsedKeyFile::parse(text)) {
            (Ok(key), _) => ServerProfile::from_application_key(&saved.name, key, Some(&saved.url)),
            (_, Ok(file)) => file.into_server_profile(&saved.name),
            _ => paired(text),
        },
    };
    let mut profile = profile.map_err(|e| e.to_string())?;
    profile.tls_fingerprint.clone_from(&saved.tls_fingerprint);
    Ok(profile)
}

/// Downscales a [`DecodedFrame`] into an opaque RGBA8 Hub session thumbnail
/// capped at `max_width` pixels ([`downscale_rgba`]).
fn downscale_frame_for_hub_preview(
    frame: &DecodedFrame,
    max_width: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let small = downscale_rgba(frame.width, frame.height, frame.pixels(), max_width);
    small.map(|(width, height, mut rgba)| {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        (width, height, rgba)
    })
}

/// Makes an RGBA8 picture at most `max_width` pixels wide while preserving its aspect ratio, via box
/// filtering; `None` where it has no size, or fewer pixels than its size says.
fn downscale_rgba(
    width: u32,
    height: u32,
    pixels: &[u8],
    max_width: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if width == 0 || height == 0 || max_width == 0 {
        return None;
    }
    let src_w = usize::try_from(width).ok()?;
    let src_h = usize::try_from(height).ok()?;
    let stride = src_w.checked_mul(4)?;
    if pixels.len() < stride.checked_mul(src_h)? {
        return None;
    }

    let (dst_w_u32, dst_h_u32) = if width <= max_width {
        (width, height)
    } else {
        let scaled_h =
            (u64::from(height) * u64::from(max_width) + u64::from(width) / 2) / u64::from(width);
        (max_width, u32::try_from(scaled_h).ok()?.max(1))
    };
    let dst_w = usize::try_from(dst_w_u32).ok()?;
    let dst_h = usize::try_from(dst_h_u32).ok()?;
    let out_len = dst_w.checked_mul(dst_h)?.checked_mul(4)?;
    let mut out = Vec::with_capacity(out_len);

    for dy in 0..dst_h {
        let sy0 = (dy * src_h) / dst_h;
        let sy1 = (((dy + 1) * src_h) / dst_h).max(sy0 + 1).min(src_h);
        for dx in 0..dst_w {
            let sx0 = (dx * src_w) / dst_w;
            let sx1 = (((dx + 1) * src_w) / dst_w).max(sx0 + 1).min(src_w);
            let mut sums = [0_u64; 4];
            let mut count: u64 = 0;
            for row in pixels.chunks_exact(stride).take(sy1).skip(sy0) {
                for pixel in row[sx0 * 4..sx1 * 4].as_chunks::<4>().0 {
                    for (sum, value) in sums.iter_mut().zip(pixel) {
                        *sum += u64::from(*value);
                    }
                    count += 1;
                }
            }
            out.extend(sums.map(|sum| u8::try_from((sum + count / 2) / count).unwrap_or(255)));
        }
    }

    Some((dst_w_u32, dst_h_u32, out))
}

/// Unwraps JSON-wrapped image payloads such as `{"image":"data:image/jpeg;base64,..."}` (or
/// `"screenshot"` / `"data"` fields) or raw `data:image/...;base64,...` strings into raw bytes.
fn extract_wrapped_image_bytes(bytes: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let trimmed = bytes.trim_ascii();
    if trimmed.starts_with(b"{") {
        let parsed: Value = serde_json::from_slice(trimmed)
            .map_err(|err| format!("invalid JSON image wrapper: {err}"))?;
        let obj = parsed
            .as_object()
            .ok_or_else(|| "JSON image wrapper must be an object".to_owned())?;
        let field = ["image", "screenshot", "data"]
            .into_iter()
            .find_map(|key| obj.get(key).and_then(Value::as_str));
        let Some(encoded) = field else {
            return Err(
                "JSON image wrapper missing string field ('image', 'screenshot', or 'data')"
                    .to_owned(),
            );
        };
        return decode_base64_image_str(encoded).map(Some);
    }
    if trimmed.starts_with(b"data:") {
        let text = std::str::from_utf8(trimmed)
            .map_err(|err| format!("invalid UTF-8 data URI image payload: {err}"))?;
        return decode_base64_image_str(text).map(Some);
    }
    Ok(None)
}

/// Decodes a PNG or JPEG image payload into tightly packed straight-alpha RGBA8 pixels.
///
/// Detects PNG via its 8-byte signature (`\x89PNG\r\n\x1a\n`, expanding indexed palettes,
/// grayscale, grayscale+alpha, and RGB into RGBA8 via `png::Decoder`) and JPEG via its SOI marker
/// (`0xFF 0xD8`, decoding directly into RGBA8 via `zune_jpeg::JpegDecoder`). Also unwraps
/// JSON-encoded base64 or data-URI envelopes (`{"image": ...}`, `{"screenshot": ...}`,
/// `{"data": ...}`) before decoding. Rejects empty, unrecognized, zero-dimension, and oversized
/// (`> 2048px`) images before allocating buffers.
pub fn decode_image_to_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    decode_image_within(bytes, MAX_PREVIEW_IMAGE_DIMENSION)
}

/// The same for a picture of at most `most` pixels a side, which is looked at before it is decoded.
fn decode_image_within(bytes: &[u8], most: u32) -> Result<(u32, u32, Vec<u8>), String> {
    if bytes.is_empty() {
        return Err("empty image payload".to_owned());
    }

    if bytes.starts_with(PNG_MAGIC) {
        return decode_png_preview_rgba8(bytes, most);
    }

    if bytes.starts_with(JPEG_MAGIC) {
        return decode_jpeg_preview_rgba8(bytes, most);
    }

    if let Some(unwrapped) = extract_wrapped_image_bytes(bytes)? {
        if unwrapped.starts_with(PNG_MAGIC) {
            return decode_png_preview_rgba8(&unwrapped, most);
        }
        if unwrapped.starts_with(JPEG_MAGIC) {
            return decode_jpeg_preview_rgba8(&unwrapped, most);
        }
        return Err("unsupported wrapped image format (expected PNG or JPEG)".to_owned());
    }

    Err("unsupported image format (expected PNG or JPEG)".to_owned())
}

fn validate_preview_dimensions(width: u32, height: u32, most: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err(format!("invalid zero image dimensions {width}x{height}"));
    }
    if width > most || height > most {
        return Err(format!(
            "image dimensions {width}x{height} exceed maximum {most}px"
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

fn decode_png_preview_rgba8(bytes: &[u8], most: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let limits = PngLimits {
        bytes: MAX_PREVIEW_DECODE_MEMORY_BYTES,
    };
    let mut decoder = PngDecoder::new_with_limits(Cursor::new(bytes), limits);
    decoder.set_transformations(PngTransformations::EXPAND | PngTransformations::STRIP_16);

    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("PNG header decode error: {err}"))?;
    let info = reader.info();
    let _ = validate_preview_dimensions(info.width, info.height, most)?;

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
    let pixel_count = validate_preview_dimensions(frame.width, frame.height, most)?;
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

fn decode_jpeg_preview_rgba8(bytes: &[u8], most: u32) -> Result<(u32, u32, Vec<u8>), String> {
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
        let _ = validate_preview_dimensions(width, height, most)?;
    }

    let rgba = decoder
        .decode()
        .map_err(|err| format!("JPEG pixel decode error: {err}"))?;
    let (w, h) = decoder
        .dimensions()
        .ok_or_else(|| "JPEG decoder returned no dimensions".to_owned())?;
    let width = u32::try_from(w).map_err(|_| "JPEG width exceeds u32".to_owned())?;
    let height = u32::try_from(h).map_err(|_| "JPEG height exceeds u32".to_owned())?;
    let pixel_count = validate_preview_dimensions(width, height, most)?;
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

/// How long what the window said last to a session it leaves may take to go.
const LAST_WORDS: Duration = Duration::from_millis(500);

/// Where a session's picture and its sound go.
struct Goes {
    latest_video: LatestPicture,
    painter: Arc<Painter>,
    ear: Ear,
}

/// Background Tokio task owning the [`Carrier`], `SelkiesHttpClient`, and the picture's decoder.
async fn run_background_session(
    config: ClientConfig,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    mut mic_rx: mpsc::Receiver<Bytes>,
    update_tx: Tells<SessionUpdate>,
    goes: Goes,
    clipboard: ClipboardSession,
) {
    let Goes {
        latest_video,
        painter,
        ear,
    } = goes;
    let endpoint = config.endpoint.clone();
    let auth = config.auth.clone();
    let http_client = SelkiesHttpClient::new(&config).ok();
    // Asked since the program began; the first settings are held to the answers.
    let _ = tokio::task::spawn_blocking(|| {
        Abilities::ours();
        // The trial had every decoder there is open.
        crate::spare::give_back();
    })
    .await;
    let transport = match Carrier::connect(config).await {
        Ok(carrier) => Arc::new(carrier),
        Err(err) => {
            let failed = match err {
                ClientCoreError::Untrusted(cert) => SessionUpdate::UntrustedCertificate(cert),
                ClientCoreError::Blocked { leave } => SessionUpdate::Blocked { leave, ended: true },
                err => {
                    let failure = Unopened::new(&err, &endpoint, &auth);
                    log::warn!(target: "front", "no session at {}: {}", failure.address, failure.reason);
                    SessionUpdate::ConnectionFailed(failure)
                }
            };
            let _ = update_tx.send(failed).await;
            return;
        }
    };

    // A browser asks for a password itself, and is not handed a token or a cookie of this client's.
    let opens = matches!(auth, AuthConfig::None | AuthConfig::Basic { .. });
    let asks = http_client
        .clone()
        .filter(|_| opens && !endpoint.contains("token="));
    let (rx_endpoint, rx_auth) = (endpoint.clone(), auth);
    let carried = SessionUpdate::Carried(Carried(Arc::clone(&transport)));
    let _ = update_tx.send(carried).await;
    let _ = update_tx.send(SessionUpdate::Connected { endpoint }).await;
    if let Some(http) = asks {
        let tx = update_tx.clone();
        tokio::spawn(async move {
            if http.status().await.is_ok_and(|status| status.pelorus)
                && let Ok(page) = http.assistant_page()
            {
                let _ = tx.send(SessionUpdate::Assistant(page)).await;
            }
        });
    }

    let mut first = true;
    let (pictures, mut told) = Pictures::begin(move |picture| {
        if std::mem::take(&mut first) {
            log::info!(
                target: "decode",
                "decoded first video frame {}x{} via {}",
                picture.width, picture.height, picture.backend
            );
        }
        painter.take(&latest_video, picture);
    });

    let still_tx = update_tx.clone();
    let stills = Stills::begin(move |changes| {
        let _ = still_tx.blocking_send(SessionUpdate::Stills(changes));
    });

    let copies = tokio::spawn(send_copies(
        Arc::clone(&transport) as _,
        clipboard.copies(),
        clipboard.told(),
    ));

    // Inbound transport event loop: never blocks Tokio workers on video decode.
    let rx_transport = Arc::clone(&transport);
    let rx_updates = update_tx.clone();
    let reader_task = tokio::spawn(async move {
        while let Some(ev) = rx_transport.recv_event().await {
            match ev {
                TransportEvent::VideoFrame(frame) => pictures.frame(frame),
                TransportEvent::JpegStripe(stripe) => pictures.stripe(stripe),
                TransportEvent::StillUpdate(still) => {
                    if let Some(change) = stills.take(still) {
                        let _ = rx_updates.send(SessionUpdate::Stills(change)).await;
                    }
                }
                // The player is the next session's as soon as this one is left.
                TransportEvent::AudioPacket(_) | TransportEvent::PacingHint(_)
                    if rx_updates.is_closed() => {}
                TransportEvent::AudioPacket(pkt) => {
                    ear.hear(&pkt);
                }
                TransportEvent::PacingHint(hint) => ear.hint(hint),
                TransportEvent::Telemetry(snap) => {
                    let _ = rx_updates.try_send(SessionUpdate::Telemetry(snap));
                }
                TransportEvent::ConnectionChanged(status) => {
                    if status == ConnectionStatus::Connected {
                        pictures.tell_again();
                    }
                    let _ = rx_updates
                        .send(SessionUpdate::ConnectionChanged(status))
                        .await;
                }
                TransportEvent::UntrustedCertificate(certificate) => {
                    let untrusted = SessionUpdate::UntrustedCertificate(certificate);
                    let _ = rx_updates.send(untrusted).await;
                }
                TransportEvent::Blocked { leave } => {
                    let blocked = SessionUpdate::Blocked {
                        leave,
                        ended: false,
                    };
                    let _ = rx_updates.send(blocked).await;
                }
                TransportEvent::InUse(in_use) => {
                    let _ = rx_updates.send(SessionUpdate::InUse(in_use)).await;
                }
                TransportEvent::RoleChanged(role) => {
                    let _ = rx_updates.send(SessionUpdate::RoleChanged(role)).await;
                }
                TransportEvent::OnlyWatches => {
                    let _ = rx_updates.send(SessionUpdate::OnlyWatches).await;
                }
                TransportEvent::ViewerGrantsChanged(grants) => {
                    let _ = rx_updates
                        .send(SessionUpdate::ViewerGrantsChanged(grants))
                        .await;
                }
                TransportEvent::ServerSettings(map) => {
                    if !rx_updates.is_closed() {
                        ear.told(&map);
                    }
                    let _ = rx_updates.send(SessionUpdate::ServerSettings(map)).await;
                }
                TransportEvent::Clipboard(copy) => {
                    let shown = clipboard.take(copy);
                    let _ = rx_updates.try_send(SessionUpdate::Clipboard(shown));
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
                    if let Some((after, mask)) = late_mask(&text) {
                        pictures.mask(after, mask);
                        continue;
                    }
                    let _ = rx_updates.try_send(SessionUpdate::ControlText(text));
                }
                TransportEvent::Refused(err) => {
                    let refused = Unopened::new(&err, &rx_endpoint, &rx_auth);
                    log::warn!(
                        target: "front",
                        "no session at {} any more: {}",
                        refused.address,
                        refused.reason
                    );
                    let _ = rx_updates
                        .send(SessionUpdate::ConnectionFailed(refused))
                        .await;
                }
                TransportEvent::Notice(msg) => {
                    let _ = rx_updates.try_send(SessionUpdate::Notice(msg));
                }
            }
        }
    });

    // Outbound command, decode feedback, and microphone Opus uplink loop.
    let work = async {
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
                        Some(SessionCommand::ChooseTransport(choice)) => {
                            let (chooser, tx) = (Arc::clone(&transport), update_tx.clone());
                            tokio::spawn(async move {
                                if let Err(err) = chooser.choose(choice).await {
                                    let _ = tx.send(SessionUpdate::Notice(err.to_string())).await;
                                }
                            });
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
                                    let _ = tx.send(SessionUpdate::FolderCreated(res)).await;
                                });
                            }
                        }
                        Some(SessionCommand::DownloadFile(path, size)) => {
                            if let Some(http) = http_client.clone() {
                                let tx = update_tx.clone();
                                tokio::spawn(async move {
                                    coming::download(http, Source::File(&path), size, tx).await;
                                });
                            }
                        }
                        Some(SessionCommand::DownloadFolder(path)) => {
                            if let Some(http) = http_client.clone() {
                                let tx = update_tx.clone();
                                tokio::spawn(async move {
                                    coming::download(http, Source::Folder(&path), None, tx).await;
                                });
                            }
                        }
                        Some(SessionCommand::FetchAppsCatalog { catalog_url }) => {
                            if let Some(http) = http_client.clone() {
                                let tx = update_tx.clone();
                                tokio::spawn(async move {
                                    let res = http
                                        .fetch_apps_catalog_yaml(catalog_url.as_deref())
                                        .await
                                        .map(|yaml| parse_apps_catalog_yaml(&yaml))
                                        .map_err(|e| e.to_string());
                                    let _ = tx.send(SessionUpdate::AppsCatalogLoaded(res)).await;
                                });
                            }
                        }
                        Some(SessionCommand::FetchAppIcon {
                            name,
                            icon,
                            catalog_url,
                        }) => {
                            if let Some(http) = http_client.clone() {
                                let tx = update_tx.clone();
                                tokio::spawn(async move {
                                    let Ok(bytes) = http
                                        .fetch_apps_icon(catalog_url.as_deref(), &icon)
                                        .await
                                    else {
                                        return;
                                    };
                                    if let Ok((width, height, rgba)) = decode_image_to_rgba8(&bytes) {
                                        let _ = tx
                                            .send(SessionUpdate::AppIconDecoded {
                                                name,
                                                width,
                                                height,
                                                rgba,
                                            })
                                            .await;
                                    }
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
                            break;
                        }
                    }
                }
                Some(told) = told.recv() => {
                    match told {
                        Told::Decoded { frame_id, decode_ms } => {
                            let _ = transport.send_frame_ack(frame_id, decode_ms).await;
                        }
                        Told::Undecodable(format) => {
                            let _ = update_tx.send(SessionUpdate::Undecodable(format)).await;
                        }
                        told => {
                            if let Some(verb) = told.verb() {
                                let _ = transport.send_control(verb).await;
                            }
                        }
                    }
                }
                Some(opus) = mic_rx.recv() => {
                    let _ = transport.send_mic_opus(opus).await;
                }
            }
        }
    };
    // The window lets go of a session it leaves. What it said last still goes, but a server that reads
    // none of it does not keep the session.
    let left = async {
        update_tx.closed().await;
        tokio::time::sleep(LAST_WORDS).await;
    };
    tokio::select! {
        () = work => {}
        () = left => {}
    }
    let _ = transport.close().await;

    reader_task.abort();
    copies.abort();
}

#[cfg(test)]
mod hostile;
#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use selkies_client_core::input::{GrabPreset, GrabShortcut};
    use selkies_client_core::types::Unreached;
    use selkies_ui::input::ViewportPreset;
    use serde_json::json;

    use super::*;

    static NEXT_FRONT_DIR: AtomicU64 = AtomicU64::new(1);

    pub(super) struct TempDirGuard(pub(super) PathBuf);

    impl TempDirGuard {
        pub(super) fn new(label: &str) -> Self {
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
    fn a_launch_keeps_its_files_where_the_user_picked_and_no_home_goes_unasked() {
        let dir = TempDirGuard::new("homes");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        front.ui.state.hub.sealskin = Some(SealSkinWorkspace {
            server_url: "https://seal.example".to_owned(),
            ..Default::default()
        });
        let refreshed = |homes: Option<&[&str]>| SealSkinUpdate::WorkspaceRefreshed {
            apps: Vec::new(),
            sessions: Vec::new(),
            homes: homes.map(|homes| homes.iter().map(|&home| home.to_owned()).collect()),
        };
        let shown = |front: &FrontController| {
            let held = front.ui.state.hub.sealskin.as_ref().expect("a workspace");
            held.homes.clone()
        };
        let homes = |names: &[&str], picked: &str| {
            Some(Homes {
                names: names.iter().map(|&name| name.to_owned()).collect(),
                picked: picked.to_owned(),
            })
        };
        front.apply_sealskin_update(refreshed(None));
        assert_eq!(shown(&front), None, "the account keeps none");
        let there = ["_sealskin_shared_files", "auto-firefox", "work"];
        front.apply_sealskin_update(refreshed(Some(&there)));
        assert_eq!(shown(&front), homes(&["work"], "auto"));
        let use_it = |front: &mut FrontController, id: &str| {
            front.ui.rebuild();
            front.handle_ui_input(&UiInput::Use { id: id.to_owned() });
        };
        front.execute_ui_command(UiCommand::HubPickHome {
            home: "work".to_owned(),
        });
        assert_eq!(shown(&front), homes(&["work"], "work"));
        assert_eq!(front.home_pick(), "work");
        let kept = ClientVault::open(&dir.0).expect("open vault").prefs;
        assert_eq!(kept.sealskin_homes["https://seal.example"], "work");
        front.apply_sealskin_update(refreshed(Some(&["auto-firefox"])));
        assert_eq!(shown(&front), homes(&[], "auto"), "it is gone");

        front.apply_sealskin_update(refreshed(Some(&there)));
        front.execute_ui_command(UiCommand::HubDeleteHome {
            name: "work".to_owned(),
        });
        let asked = HomeAsk::Delete {
            home: "work".to_owned(),
        };
        assert_eq!(front.ui.state.home_ask, Some(asked));
        assert!(front.home_question.is_some());
        use_it(&mut front, "home_ask:cancel");
        assert!(front.ui.state.home_ask.is_none() && front.home_question.is_none());

        front.apply_sealskin_update(SealSkinUpdate::HomeInUse {
            launch: Launch::of("firefox".to_owned(), None),
            session: Box::new(SessionInfo {
                session_id: "s1".to_owned(),
                app_name: Some("Firefox".to_owned()),
                homedir: Some("auto-firefox".to_owned()),
                ..Default::default()
            }),
        });
        let asked = HomeAsk::InUse {
            home: "auto-firefox".to_owned(),
            app: "Firefox".to_owned(),
        };
        assert_eq!(front.ui.state.home_ask, Some(asked));
        use_it(&mut front, "home_ask:cancel");
        assert!(front.home_question.is_none());
        assert!(!front.vault.prefs.picks.contains_key("home_ask"));
    }

    #[test]
    fn what_is_in_hand_goes_to_the_one_that_is_picked_and_to_nobody_after() {
        let dir = TempDirGuard::new("in-hand");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        front.take_in_hand(Opens::Link("https://selkies.io".to_owned()));
        assert!(front.in_hand.is_none(), "there is no workspace");
        front.ui.state.hub.sealskin = Some(SealSkinWorkspace::default());
        let shown = |front: &FrontController| {
            let held = front.ui.state.hub.sealskin.as_ref().expect("a workspace");
            held.opening.clone()
        };
        front.take_in_hand(Opens::File(dir.0.join("보고서 #1.odt").into()));
        let opening = |name: &str, is_link| {
            Some(Opening {
                name: name.to_owned(),
                is_link,
            })
        };
        assert_eq!(shown(&front), opening("보고서 #1.odt", false));
        front.execute_ui_command(UiCommand::HubOpenLink {
            url: "https://selkies.io".to_owned(),
        });
        assert_eq!(shown(&front), opening("https://selkies.io", true));
        assert!(matches!(front.leave_hand(), Some(Opens::Link(_))));
        assert_eq!(shown(&front), None);
        assert!(front.leave_hand().is_none());
        front.take_in_hand(Opens::Link("https://selkies.io".to_owned()));
        front.execute_ui_command(UiCommand::HubOpenNothing);
        assert!(shown(&front).is_none() && front.in_hand.is_none());
        front.execute_ui_command(UiCommand::HubChooseFile);
        let asks = front.drain_window_actions();
        assert!(
            asks.iter()
                .any(|asked| matches!(asked, WindowAction::PickToOpen))
        );
    }

    #[test]
    fn a_link_leads_nowhere_until_its_user_says_so() {
        let dir = TempDirGuard::new("link");
        let mut vault = ClientVault::open(&dir.0).expect("open vault");
        let password = AuthConfig::Basic {
            username: "u".to_owned(),
            password: "p".to_owned(),
        };
        let saved = SavedHost {
            id: "host-1".to_owned(),
            name: "desk".to_owned(),
            url: "https://127.0.0.1:9/seat".to_owned(),
            transport: TransportKind::WebSockets,
            tls_fingerprint: None,
            last_connected_ms: None,
        };
        let kept = vault.upsert_host(saved, Some(password.clone()));
        kept.expect("kept");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let to = |address: &str, auth: AuthConfig| {
            let mut config = ClientConfig::new(address);
            config.auth = auth;
            Linked::Session(Box::new(config))
        };
        let answer = |front: &mut FrontController, id: &str| {
            front.handle_ui_input(&UiInput::Use { id: id.to_owned() });
            let _ = front.poll_session_events();
            assert!(front.ui.state.link.is_none());
        };

        // Another server, another place of a saved one, and one that brings its own sign-in.
        let token = AuthConfig::Token {
            token: "t".to_owned(),
        };
        for (address, auth, shown) in [
            (
                "https://u:p@other.example/?token=x#y",
                AuthConfig::None,
                "https://other.example/",
            ),
            (
                "https://127.0.0.1:9/",
                AuthConfig::None,
                "https://127.0.0.1:9/",
            ),
            (
                "http://127.0.0.1:9/seat",
                AuthConfig::None,
                "http://127.0.0.1:9/seat",
            ),
            (
                "https://127.0.0.1:9/seat",
                token,
                "https://127.0.0.1:9/seat",
            ),
        ] {
            front.open_link(to(address, auth));
            let _ = front.poll_session_events();
            assert!(front.session.is_none(), "{address}");
            let asked = front.ui.state.link.clone().expect("a question");
            assert_eq!(asked.address, shown);
            assert_eq!(front.vault.prefs.saved_hosts.len(), 1);
            // Another link takes nothing of it away.
            front.open_link(to("https://third.example", AuthConfig::None));
            let _ = front.poll_session_events();
            assert_eq!(front.ui.state.link.as_ref(), Some(&asked));
            answer(&mut front, "link:cancel");
            assert!(front.session.is_none());
        }
        let app = SealSkinLaunchConfig {
            server_url: "https://127.0.0.1:9".to_owned(),
            launch_app_id: Some("firefox".to_owned()),
            ..SealSkinLaunchConfig::default()
        };
        front.open_link(Linked::SealSkin(app));
        let _ = front.poll_session_events();
        let asked = front.ui.state.link.clone().expect("a question");
        assert_eq!(asked.starts.as_deref(), Some("firefox"));
        answer(&mut front, "link:cancel");
        assert!(front.sealskin_client.is_none());
        assert!(front.vault.prefs.sealskin_profiles.is_empty());
        assert!(!front.vault.prefs.picks.contains_key("link"));

        front.open_link(to("https://127.0.0.1:9/", AuthConfig::None));
        let _ = front.poll_session_events();
        answer(&mut front, "link:open");
        assert_eq!(front.mode, FrontMode::Connecting);
        front.disconnect();

        // The saved one itself is opened as from the list.
        front.open_link(to("https://127.0.0.1:9/seat", AuthConfig::None));
        let session = front.session.as_ref().expect("a session");
        assert_eq!(session.config.auth, password);
        front.disconnect();
        for (part, role) in [
            ("#shared", "?role=viewer"),
            ("?view=1", "?role=viewer"),
            ("#player3", "?role=viewer&slot=3"),
            ("#display2-left", ""),
        ] {
            let address = format!("https://127.0.0.1:9/seat{part}");
            front.open_link(to(&address, AuthConfig::None));
            let session = front.session.as_ref().expect("a session");
            assert_eq!(session.config.auth, password);
            let asked = format!("https://127.0.0.1:9/seat{role}");
            assert_eq!(session.config.endpoint, asked);
            front.disconnect();
        }
        // What signs in or asks for anything else is asked about there too.
        for part in ["#token=t", "#shared&token=t", "?token=t", "?view=1&a=b"] {
            let address = format!("https://127.0.0.1:9/seat{part}");
            front.open_link(to(&address, AuthConfig::None));
            let _ = front.poll_session_events();
            assert!(front.session.is_none(), "{part}");
            answer(&mut front, "link:cancel");
        }

        front.open_link(to("file:///etc/passwd", AuthConfig::None));
        assert!(front.link_question.is_none() && front.session.is_none());
    }

    /// The address of a server that answers every request with next to nothing, and what it was asked.
    fn asked_server() -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let address = format!("http://{}", listener.local_addr().expect("its address"));
        let (tell, asked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("a request");
                let mut request = [0; 4096];
                let length = stream.read(&mut request).unwrap_or(0);
                let _ = tell.send(String::from_utf8_lossy(&request[..length]).into_owned());
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                      content-length: 2\r\nconnection: close\r\n\r\n{}",
                );
            }
        });
        (address, asked)
    }

    /// The next request for `route`.
    fn asked_for(asked: &std::sync::mpsc::Receiver<String>, route: &str) -> String {
        loop {
            let request = asked.recv_timeout(Duration::from_secs(10));
            let request = request.expect("a request");
            if request.contains(route) {
                return request;
            }
        }
    }

    #[test]
    fn a_cursor_a_server_numbers_is_no_other_servers() {
        let mut desk = heard::tests::Desk::new("cursors");
        let front = &mut desk.front;
        let png = encode_test_png(1, 1, PngColorType::Rgba, &[0; 4]);
        let cursor = json!({"curdata": BASE64_STANDARD.encode(&png), "handle": 7}).to_string();
        let mut numbers = Vec::new();
        for address in ["https://127.0.0.1:9", "https://127.0.0.1:10"] {
            front.connect_direct(ClientConfig::new(address));
            for _ in 0..2 {
                front.drain_window_actions();
                front.apply_session_update(SessionUpdate::CursorUpdate(cursor.clone().into()));
                let shown = front.drain_window_actions().pop();
                let Some(WindowAction::SetRemoteCursor(RemoteCursorUpdate::Custom {
                    handle, ..
                })) = shown
                else {
                    panic!("no cursor");
                };
                numbers.push(handle);
            }
        }
        assert!(numbers[0] == numbers[1] && numbers[2] == numbers[3]);
        assert_ne!(numbers[0], numbers[2], "the first one's picture would show");
    }

    #[test]
    fn what_a_server_said_and_asked_ends_with_its_session() {
        let mut desk = heard::tests::Desk::new("left-over");
        let front = &mut desk.front;
        let id = |n: usize| format!("{n:032x}");
        let ask =
            |n: usize| json!({"type": "file_dialog", "event": "ask", "mode": "open", "id": id(n)});
        for n in 0..3 {
            front.hear(&ask(n));
        }
        front.execute_ui_command(UiCommand::AnswerFilePrompt {
            id: id(0),
            answer: "device".to_owned(),
        });
        front.saves.insert(id(9), PathBuf::from("a.txt").into());
        front.hear(
            &json!({"type": "media_player", "title": "A", "state": "playing",
            "players": [{"id": "p", "name": "P"}]}),
        );
        front.hear(&json!({"type": "stream_info", "info": {"encoder": "A"}}));
        front.apply_apps_state_json(r#"{"installed": ["a"], "jobs": [{"id": 1, "app": "a"}]}"#);
        front
            .ui
            .state
            .register_app_icon("firefox", 1, 1, vec![0; 4]);
        "a secret of A".clone_into(&mut front.ui.state.clipboard.text);
        "folder/of/A".clone_into(&mut front.ui.state.files.cwd);
        front.ui.state.poor_connection = true;

        assert!(front.ui.state.media_player.is_some() && front.ui.state.file_prompts.len() == 2);

        let (address, asked) = asked_server();
        front.connect_direct(ClientConfig::new(address));
        let state = &front.ui.state;
        assert!(state.file_prompts.is_empty() && front.saves.is_empty());
        assert!(state.media_player.is_none() && state.media_players.is_empty());
        assert_eq!(state.stream_info.encoder_name, "");
        assert!(state.apps.entries.is_empty() && state.apps.jobs.is_empty());
        assert!(state.icon_textures.by_app.is_empty());
        assert_eq!(state.clipboard.text, "");
        assert_eq!(state.files.cwd, "");
        assert!(!state.poor_connection);

        // The files that were being picked for the last server's dialog go to no other.
        let own = std::env::temp_dir().join(format!("selkies-picked-{}", std::process::id()));
        std::fs::write(&own, "mine").expect("a file");
        front.answer_dialog(id(0), vec![own.clone().into()]);
        front.hear(&ask(1));
        front.execute_ui_command(UiCommand::AnswerFilePrompt {
            id: id(1),
            answer: "device".to_owned(),
        });
        front.answer_dialog(id(1), vec![own.clone().into()]);
        let request = asked_for(&asked, "/api/file-dialog/");
        assert!(request.contains(&id(1)), "{request}");
        let _ = std::fs::remove_file(own);
    }

    #[test]
    fn a_links_page_is_told_and_opens_in_one_application() {
        let dir = TempDirGuard::new("link-page");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let (address, asked) = asked_server();
        let page = "https://page.example/".to_owned();
        front.open_link(Linked::SealSkin(SealSkinLaunchConfig {
            server_url: address,
            open_url: Some(page.clone()),
            ..SealSkinLaunchConfig::default()
        }));
        let _ = front.poll_session_events();
        let link = front.ui.state.link.clone().expect("a question");
        assert_eq!((link.starts, link.opens), (None, Some(page.clone())));
        front.handle_ui_input(&UiInput::Use {
            id: "link:open".to_owned(),
        });
        // It waits for the application its user picks, and the one after is started for itself.
        let held = front.ui.state.hub.sealskin.as_ref().expect("a workspace");
        assert_eq!(held.opening.as_ref().map(|o| &o.name), Some(&page));
        for route in ["/api/launch/url", "/api/launch/simple"] {
            front.execute_ui_command(UiCommand::HubLaunchApp {
                app_id: "firefox".to_owned(),
            });
            let request = asked_for(&asked, "/api/launch/");
            assert!(request.contains(route), "{request}");
        }
    }

    #[test]
    fn a_link_to_a_kept_workspace_opens_it_with_its_key() {
        let dir = TempDirGuard::new("link-kept");
        let mut vault = ClientVault::open(&dir.0).expect("open vault");
        let (address, asked) = asked_server();
        let saved = SealSkinProfileRecord {
            id: "mine".to_owned(),
            name: "Mine".to_owned(),
            url: address.clone(),
            auth_kind: SealSkinAuthKind::ApplicationKey,
            tls_fingerprint: None,
        };
        let key = SealSkinSecret {
            app_key: Some("ssk_mine_secret123".to_owned()),
            key_file_path: None,
            key_file_payload: None,
        };
        let kept = vault.upsert_sealskin_profile(saved.clone(), Some(key));
        kept.expect("kept");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let mut follow = |server_url: String| {
            front.open_link(Linked::SealSkin(SealSkinLaunchConfig {
                server_url,
                ..SealSkinLaunchConfig::default()
            }));
            let _ = front.poll_session_events();
            assert!(front.ui.state.link.is_some(), "it is asked about");
            front.handle_ui_input(&UiInput::Use {
                id: "link:open".to_owned(),
            });
            front.vault.prefs.sealskin_profiles.clone()
        };
        let kept = follow(address);
        assert!(asked_for(&asked, "/api/").contains("ssk_mine_secret123"));
        // It is still the one the next start opens.
        assert_eq!(kept, std::slice::from_ref(&saved));

        // Another server is told nothing of the key.
        let (other, asked) = asked_server();
        assert_eq!(follow(other).len(), 2);
        assert!(!asked_for(&asked, "/api/").contains("ssk_"));
    }

    #[test]
    fn a_token_reaches_neither_the_title_nor_the_saved_places_nor_a_shared_link() {
        let dir = TempDirGuard::new("token");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        for address in [
            "https://127.0.0.1:9/#token=hidden",
            "https://127.0.0.1:9/?token=hidden",
            "https://user:hidden@127.0.0.1:9/",
        ] {
            front.connect_direct(ClientConfig::new(address));
            let session = front.session.as_ref().expect("a session");
            let config = session.config.clone();
            assert_ne!(config.auth, AuthConfig::None);
            front.apply_session_update(SessionUpdate::Connected {
                endpoint: config.endpoint.clone(),
            });
            assert!(!front.stream_title.contains("hidden"));
            assert!(!format!("{:?}", front.ui.state.toasts).contains("hidden"));
            let link = config.shared_address("shared");
            assert_eq!(link.as_deref(), Some("https://127.0.0.1:9/#shared"));
        }
        assert_eq!(front.vault.prefs.saved_hosts.len(), 1, "one place");
        for file in fs::read_dir(&dir.0).expect("the vault's folder").flatten() {
            let Ok(text) = fs::read(file.path()) else {
                continue;
            };
            let text = String::from_utf8_lossy(&text);
            assert!(!text.contains("hidden"), "{:?}", file.path());
        }
    }

    #[test]
    fn who_opens_a_viewers_address_is_a_viewer_and_no_longer_at_the_next_one() {
        let dir = TempDirGuard::new("role-of-an-address");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        for (address, role) in [
            ("http://127.0.0.1:9/#shared", SessionRole::Viewer),
            ("http://127.0.0.1:9/", SessionRole::Controller),
            ("http://127.0.0.1:9/#player2", SessionRole::Viewer),
            ("http://127.0.0.1:9/#display2", SessionRole::Controller),
        ] {
            front.connect_direct(ClientConfig::new(address));
            assert_eq!(front.ui.state.snapshot.role, role, "{address}");
        }
    }

    #[test]
    fn a_session_webrtc_finds_no_path_for_goes_over_websockets_at_a_word() {
        let dir = TempDirGuard::new("blocked");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        front.connect_direct(ClientConfig::new("https://127.0.0.1:9"));
        front.apply_session_update(SessionUpdate::Blocked {
            leave: true,
            ended: true,
        });
        assert!(front.session.is_none());
        let toast = front.ui.state.toasts.last().expect("a notice");
        let (_, command) = toast.offer.clone().expect("a way out");
        front.execute_ui_command(command);
        let session = front.session.as_ref().expect("a session");
        assert!(session.config.leave_webrtc);
        assert_eq!(session.config.endpoint, "https://127.0.0.1:9");
        // The word was for this server alone.
        let kept = front.vault.prefs.transport_choice;
        assert_eq!(kept, TransportChoice::Automatic);
        assert!(front.ui.state.toasts.is_empty());

        // Lost later, the session itself is told to go another way.
        front.apply_session_update(SessionUpdate::Blocked {
            leave: false,
            ended: false,
        });
        assert!(front.session.is_some());
        let toast = front.ui.state.toasts.last().expect("a notice");
        assert!(
            toast.offer.is_none(),
            "one that may not switch is not asked"
        );
    }

    #[test]
    fn a_server_that_says_much_leaves_the_window_its_turns() {
        let dir = TempDirGuard::new("much");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let native = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, native).expect("a front");
        front.connect_direct(ClientConfig::new("https://127.0.0.1:9"));
        let side = MAX_REMOTE_CURSOR_DIMENSION;
        let blank = vec![0; (side * side * 4) as usize];
        let png = encode_test_png(side, side, PngColorType::Rgba, &blank);
        let cursor = json!({"curdata": BASE64_STANDARD.encode(png)}).to_string();
        let (tx, update_rx) = mpsc::channel(200);
        for _ in 0..200 {
            let update = SessionUpdate::CursorUpdate(cursor.clone().into());
            tx.try_send(update).expect("there is room");
        }
        front.session.as_mut().expect("a session").update_rx = update_rx;
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        front.painter.wake_by(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });

        front.poll_session_events();
        assert!(tx.capacity() < 200, "not all at once");
        let asked = woken.load(std::sync::atomic::Ordering::Relaxed);
        assert!(asked > 0, "another turn is asked for");
        let mut turns = 1;
        while tx.capacity() < 200 {
            front.painter.looks();
            front.poll_session_events();
            turns += 1;
        }
        let cursors = front.drain_window_actions().into_iter();
        let cursors = cursors.filter(|a| matches!(a, WindowAction::SetRemoteCursor(_)));
        assert!(cursors.count() >= 200, "and all is heard, in {turns} turns");
    }

    #[test]
    fn the_sound_devices_that_were_picked_are_picked_after_a_restart() {
        let dir = TempDirGuard::new("devices");
        let start = || {
            let vault = ClientVault::open(&dir.0).expect("open vault");
            let metrics = ViewportPreset::Desktop720p.metrics();
            let native = ClientCapabilities::desktop_native();
            FrontController::new(vault, metrics, native).expect("a front")
        };
        let mut front = start();
        for (kind, id) in [("input", "usb:mic"), ("output", "hdmi:0")] {
            front.execute_ui_command(UiCommand::SelectAudioDevice {
                kind: kind.to_owned(),
                device_id: id.to_owned(),
            });
        }
        drop(front);
        let held = start().ui.state.audio_devices;
        assert_eq!(held.selected_input, "usb:mic");
        assert_eq!(held.selected_output, "hdmi:0");
    }

    #[test]
    fn a_controller_that_was_not_to_shake_does_not_after_a_restart() {
        let dir = TempDirGuard::new("rumble");
        let start = || {
            let vault = ClientVault::open(&dir.0).expect("open vault");
            let metrics = ViewportPreset::Desktop720p.metrics();
            let native = ClientCapabilities::desktop_native();
            FrontController::new(vault, metrics, native).expect("a front")
        };
        let is_still = |front: &mut FrontController| {
            let told = front.drain_window_actions();
            let off = |action: &_| matches!(action, WindowAction::SetGamepadRumble(false));
            !front.ui.state.gamepad_rumble && told.iter().any(off)
        };
        let mut front = start();
        assert!(!is_still(&mut front));
        front.execute_ui_command(UiCommand::SetGamepadRumble(false));
        drop(front);
        assert!(is_still(&mut start()));
    }

    #[test]
    fn a_workspace_is_there_again_after_a_restart() {
        let dir = TempDirGuard::new("workspace");
        let start = || {
            let vault = ClientVault::open(&dir.0).expect("open vault");
            let metrics = ViewportPreset::Desktop720p.metrics();
            let native = ClientCapabilities::desktop_native();
            FrontController::new(vault, metrics, native).expect("a front")
        };
        let exported = json!({"signIn": "app_key", "applicationKey": "ssk_b_two@127.0.0.1:9"});
        for (given, server, key) in [
            ("ssk_a_one@127.0.0.1:7", "https://127.0.0.1:7", "ssk_a_one"),
            (&exported.to_string(), "https://127.0.0.1:9", "ssk_b_two"),
        ] {
            let mut front = start();
            let target = given.to_owned();
            front.execute_ui_command(UiCommand::HubPairSealSkin { target });
            assert!(front.sealskin_client.is_some(), "{given}");
            drop(front);

            let mut front = start();
            let shown = front.ui.state.hub.sealskin.as_ref().expect("it is shown");
            assert_eq!(shown.server_url, server, "the one used last");
            front.open_saved_workspace();
            let client = front.sealskin_client.as_ref().expect("and open");
            assert_eq!(client.profile().url, server);
            let selkies_sealskin::SealSkinAuth::ApplicationKey(held) = &client.profile().auth
            else {
                panic!("without its key");
            };
            assert_eq!(held.token(), key);
        }
    }

    #[test]
    fn a_session_its_server_ends_leaves_nothing_open() {
        let dir = TempDirGuard::new("ended");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let native = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, native).expect("a front");
        let endings = [
            SessionUpdate::ConnectionChanged(ConnectionStatus::Failed),
            SessionUpdate::ConnectionChanged(ConnectionStatus::Disconnected),
            SessionUpdate::Blocked {
                leave: false,
                ended: true,
            },
            SessionUpdate::UntrustedCertificate(UntrustedCertificate {
                host: "127.0.0.1".to_owned(),
                port: 9,
                fingerprint: format!("sha256:{}", "a".repeat(64)),
                changed: true,
            }),
        ];
        for ending in endings {
            let said = format!("{ending:?}");
            front.connect_direct(ClientConfig::new("https://127.0.0.1:9"));
            front.apply_session_update(SessionUpdate::ConnectionChanged(
                ConnectionStatus::Connected,
            ));
            front.turn_microphone(true);
            let microphone = |front: &mut FrontController| {
                let actions = front.drain_window_actions().into_iter();
                let turned = actions.filter_map(|action| match action {
                    WindowAction::SetMicCapture { enabled, .. } => Some(enabled),
                    _ => None,
                });
                turned.last()
            };
            assert_eq!(microphone(&mut front), Some(true));
            front.apply_session_update(ending);
            assert_eq!(microphone(&mut front), Some(false), "{said}");
            let on = front.ui.state.on("microphone_enabled");
            assert!(!on, "and its switch is off in the next session");
            assert!(!front.has_active_session(), "{said}");
            // The connection's own end is told after why it ended.
            let mode = front.mode.clone();
            front.apply_session_update(SessionUpdate::ConnectionChanged(ConnectionStatus::Failed));
            assert_eq!(front.mode, mode, "{said}");
        }
    }

    #[test]
    fn a_servers_lists_and_questions_have_an_end() {
        let dir = TempDirGuard::new("lists");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        for n in 0..100 {
            let ask = json!({"type": "file_dialog", "event": "ask", "mode": "open",
                "id": format!("{:032x}", n / 2)});
            front.hear(&ask);
        }
        let prompts = &front.ui.state.file_prompts;
        assert_eq!(prompts.len(), MOST_PROMPTS);
        assert_ne!(prompts[0].id, prompts[1].id, "each asks once");

        let players: Vec<Value> = (0..50_000)
            .map(|n| json!({"id": format!("p{n}"), "name": "Player"}))
            .collect();
        front.hear(&json!({"type": "media_player", "players": players}));
        assert_eq!(front.ui.state.media_players.len(), MOST_PLAYERS);

        let long = "é".repeat(100_000);
        for appends in [false, true] {
            let mut job =
                json!({"id": 7, "app": "a", "state": long, "phase": long, "current": long});
            job[if appends { "append" } else { "lines" }] = json!([long, long]);
            assert!(front.apply_apps_job_json(&job.to_string()));
            let job = &front.ui.state.apps.jobs[0];
            assert_eq!(job.lines.len(), if appends { 4 } else { 2 });
            let words = [&job.state, &job.current].into_iter().chain(&job.phase);
            let longest = words.chain(&job.lines).map(String::len).max();
            assert_eq!(longest, Some(LONGEST_LINE));
        }

        for round in 0..3 {
            let names: Vec<String> = (0..50_000).map(|n| format!("app{round}-{n}")).collect();
            let job = |id: usize| json!({"id": id, "app": "a"});
            let jobs: Vec<Value> = (0..1_000).map(job).collect();
            let state = json!({"installed": names, "jobs": jobs}).to_string();
            assert!(front.apply_apps_state_json(&state));
        }
        let apps = &front.ui.state.apps;
        assert_eq!(apps.entries.len(), MOST_APPS);
        assert!(
            apps.entries
                .iter()
                .all(|entry| entry.name.starts_with("app2-"))
        );
        assert_eq!(apps.jobs.len(), MOST_JOBS);
        assert_eq!(
            apps.jobs.last().map(|job| job.id),
            Some(999),
            "the newest stay"
        );
    }

    #[test]
    fn the_log_names_no_session_whose_picture_did_not_come() {
        let session_id = "secret".to_owned();
        assert_eq!(HubPicture::Preview { session_id }.whose(), "a session");
    }

    #[test]
    fn a_picture_is_made_as_small_as_it_is_shown_and_keeps_what_is_clear() {
        let half: Vec<u8> = [[10, 20, 30, 255], [30, 40, 50, 0]]
            .concat()
            .repeat(4 * 256);
        let small = downscale_rgba(512, 4, &half, MAX_LOGO_WIDTH).expect("a picture");
        assert_eq!((small.0, small.1), (256, 2));
        assert_eq!(small.2[..4], [20, 30, 40, 128]);
        assert_eq!(downscale_rgba(2, 1, &[1; 8], 256), Some((2, 1, vec![1; 8])));
        assert_eq!(downscale_rgba(2, 2, &[1; 8], 256), None, "it is cut off");
        assert_eq!(downscale_rgba(0, 2, &[], 256), None);
    }

    #[test]
    fn a_display_is_added_as_long_as_the_server_has_room() {
        let dir = TempDirGuard::new("displays");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let add = |front: &mut FrontController, direction: &str| {
            front.drain_window_actions();
            front.execute_ui_command(UiCommand::LaunchSecondDisplay {
                direction: direction.to_owned(),
            });
            let mut actions = front.drain_window_actions().into_iter();
            let config = actions.find_map(|action| match action {
                WindowAction::LaunchDisplay(config) => Some(*config),
                _ => None,
            })?;
            let size = DisplayGeometry::from_logical(&config.display_id, 800, 600, 1.0);
            front.topology.attach(size);
            Some((config.display_id, config.display_position?))
        };
        assert_eq!(add(&mut front, "left"), None, "no session yet");

        front.connect_direct(ClientConfig::new("https://127.0.0.1:9"));
        let second = Some(("display2".to_owned(), DisplayPosition::Left));
        assert_eq!(add(&mut front, "left"), second);
        assert_eq!(
            add(&mut front, "right"),
            None,
            "a server that says no number has two"
        );

        let most = Map::from_iter([("max_displays".to_owned(), json!({ "value": 4 }))]);
        front.apply_session_update(SessionUpdate::ServerSettings(most.into()));
        let listed = r#"DISPLAY_CONFIG_UPDATE,{"displays":["primary","display2","display3"]}"#;
        front.apply_session_update(SessionUpdate::ControlText(listed.to_owned().into()));
        let fourth = Some(("display4".to_owned(), DisplayPosition::Up));
        assert_eq!(add(&mut front, "up"), fourth, "display3 is somebody else's");
        assert_eq!(add(&mut front, "up"), None);

        front.disconnect();
        assert!(front.server_displays.is_empty());
        assert_eq!(front.displays_max, DISPLAYS);
    }

    #[test]
    fn a_picked_encoder_is_a_setting_and_no_frame_rate() {
        let dir = TempDirGuard::new("encoder");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(16);
        let (mic_tx, _mic_rx) = mpsc::channel::<Bytes>(4);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(16, &front.painter);
        front.session = Some(ActiveSession {
            config: ClientConfig::new("https://host.example"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::default(),
        });
        let server = json!({
            "encoder": { "value": "h264enc", "allowed": ["h264enc", "vp8enc"] },
            "audio_bitrate": { "value": 128_000 },
        });
        let server = parse_server_settings_map(server.as_object().expect("an object"));
        front.ui.state.settings.apply_server_settings(server);

        let mut sent = |key: &str, value: Value| {
            front.execute_ui_command(UiCommand::SetSetting {
                key: key.to_owned(),
                value,
            });
            std::iter::from_fn(|| cmd_rx.try_recv().ok())
                .map(|command| match command {
                    SessionCommand::SendControl(verb) => verb,
                    SessionCommand::SendSettings(map) => Value::Object(map).to_string(),
                    _ => "something else".to_owned(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            sent("encoder", json!("vp8enc")),
            [r#"{"encoder":"vp8enc","picked":["encoder"]}"#]
        );
        // The server takes the audio's rate in bits per second, by verb and by setting.
        assert_eq!(
            sent("audio_bitrate", json!(96_000)),
            [
                "ab,96000",
                r#"{"audio_bitrate":96000,"picked":["audio_bitrate"]}"#
            ]
        );
    }

    /// The session's task waits for a connection that takes nothing, and its queue is full.
    #[test]
    fn what_ends_while_the_session_stands_has_ended_once_it_goes_on() {
        let dir = TempDirGuard::new("stands");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(3);
        let (mic_tx, _mic_rx) = mpsc::channel::<Bytes>(4);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(16, &front.painter);
        front.session = Some(ActiveSession {
            config: ClientConfig::new("https://host.example"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::default(),
        });
        front.focused = true;
        for x in 0..1000 {
            front.send_control(encoder::mouse_absolute(x, 0, 1, 0));
        }
        front.send_control(encoder::mouse_absolute(1000, 0, 0, 0));
        for verb in ["kd,65507", "kd,99", "ku,99", "ku,65507"] {
            front.send_control(verb.to_owned());
        }
        let picked = json!({ "encoder": "vp8enc" });
        front.send_settings(picked.as_object().cloned().unwrap_or_default());

        assert!(front.is_hurried(), "the window does not sleep on it");

        let mut heard = Vec::new();
        while let Ok(command) = cmd_rx.try_recv() {
            heard.push(match command {
                SessionCommand::SendControl(verb) => verb,
                SessionCommand::SendSettings(map) => Value::Object(map).to_string(),
                _ => "something else".to_owned(),
            });
            front.poll_session_events();
        }
        // The queue takes three, and of what waits behind it the first place and the last matter.
        let due = [
            "m,0,0,1,0",
            "m,1,0,1,0",
            "m,2,0,1,0",
            "m,3,0,1,0",
            "m,999,0,1,0",
            "m,1000,0,0,0",
            "kd,65507",
            "kd,99",
            "ku,99",
            "ku,65507",
            r#"{"encoder":"vp8enc"}"#,
        ];
        assert_eq!(heard, due);
        assert!(!front.is_hurried());
    }

    #[test]
    fn a_certificate_is_trusted_on_the_users_word_alone() {
        let dir = TempDirGuard::new("certificate");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        // Somebody is there and says nothing, so that a session stays as it begins.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let port = silent.local_addr().expect("its address").port();
        let (host, address) = (
            format!("127.0.0.1:{port}"),
            format!("https://127.0.0.1:{port}"),
        );
        let certificate = UntrustedCertificate {
            host: "127.0.0.1".to_owned(),
            port,
            fingerprint: format!("sha256:{}", "a".repeat(64)),
            changed: false,
        };
        let refused = |front: &mut FrontController| {
            front.connect_direct(ClientConfig::new(&address));
            let told = SessionUpdate::UntrustedCertificate(certificate.clone());
            let (tx, update_rx) = mpsc::channel(4);
            tx.try_send(told).expect("there is room");
            front.session.as_mut().expect("a session").update_rx = update_rx;
            assert!(front.poll_session_events());
            let asked = front.certificate_question.as_ref().expect("a question");
            assert_eq!(asked.certificate, certificate);
            assert!(front.session.is_none());
            assert_eq!(front.pin_store.get_pin(&host), None, "not yet");
            // At once: nothing more may come to wake the loop.
            assert!(front.ui.scene().find("certificate:cancel").is_some());
        };
        let press = |front: &mut FrontController, id: &str| {
            front.handle_ui_input(&UiInput::Use { id: id.to_owned() });
            // The window may be drawn before the loop comes round.
            let _ = front.ui.draw_cpu();
            let _ = front.poll_session_events();
            assert!(front.ui.changed(), "and drawn without the question");
            assert!(front.ui.scene().find(id).is_none(), "{id} is answered");
        };

        refused(&mut front);
        press(&mut front, "certificate:cancel");
        assert!(front.certificate_question.is_none() && front.session.is_none());
        assert_eq!(front.mode, FrontMode::Hub);
        assert_eq!(front.pin_store.get_pin(&host), None);

        refused(&mut front);
        press(&mut front, "certificate:trust");
        assert!(front.certificate_question.is_none());
        let kept = front.vault.prefs.picks.contains_key("certificate");
        assert!(!kept, "an answer is no setting");
        assert_eq!(
            front.pin_store.get_pin(&host),
            Some(certificate.fingerprint)
        );
        assert_eq!(
            front.mode,
            FrontMode::Connecting,
            "and the session is opened again"
        );

        // An answer to no question does nothing.
        front.disconnect();
        front.trust_certificate();
        assert!(front.session.is_none());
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
        assert!(front.apply_session_update(SessionUpdate::ServerSettings(map.into())));
        assert!(
            front
                .ui
                .state
                .settings
                .policy_flag("enable_recording", false)
        );

        assert!(front.apply_session_update(SessionUpdate::Clipboard(Shown {
            text: "hello remote".to_owned(),
            ..Shown::default()
        })));
        assert_eq!(front.ui.state.clipboard.text, "hello remote");

        // Files copied in the session are offered, each copy by its own number.
        let copied = |name: &str| {
            let files = json!([{"path": format!("trip/{name}"), "size_bytes": 1}]);
            let told = json!({"type": "clipboard_files", "files": files});
            SessionUpdate::ControlText(told.to_string().into())
        };
        let offered = |front: &FrontController| {
            let offer = front.ui.state.toasts.last().expect("a notice");
            let (_, command) = offer.offer.clone().expect("a button");
            (offer.message.clone(), command)
        };
        assert!(front.apply_session_update(copied("a.txt")));
        let (words, first) = offered(&front);
        assert!(words.ends_with(": a.txt (1 B)"), "{words}");
        assert!(front.apply_session_update(copied("b.txt")));
        let (_, second) = offered(&front);
        assert_ne!(first, second);
        let id = |command: &UiCommand| match command {
            UiCommand::SetSetting { key, value } if key == "copied_files" => value["id"].as_u64(),
            _ => None,
        };
        let (first_id, second_id) = (id(&first).expect("an id"), id(&second).expect("an id"));
        front.execute_ui_command(first);
        front.execute_ui_command(second);
        // There is no session to take them from here.
        for id in [first_id, second_id] {
            assert!(matches!(front.copied_files.answer(id, true), Asks::Nothing));
        }
        let settings = &mut front.ui.state.settings;
        settings.set_client_override("clipboard_receive", json!(false), true);
        assert!(!front.apply_session_update(copied("c.txt")));

        // While they come the notice says how much has, in its place, and ends them.
        let settings = &mut front.ui.state.settings;
        settings.set_client_override("clipboard_receive", json!(true), true);
        assert!(front.apply_session_update(copied("d.txt")));
        let (_, open) = offered(&front);
        let id = id(&open).expect("an id");
        let Asks::Take(_order) = front.copied_files.answer(id, true) else {
            panic!("it stands");
        };
        front.poll_local_clipboard();
        let (words, stop) = offered(&front);
        assert!(words.ends_with(": d.txt (1 B): 0 B / 1 B"), "{words}");
        let notices = front.ui.state.toasts.len();
        let notice = front.ui.state.toasts.last().expect("a notice").id;
        front.poll_local_clipboard();
        assert_eq!(front.ui.state.toasts.len(), notices);
        assert_eq!(front.ui.state.toasts.last().expect("one").id, notice);
        front.execute_ui_command(stop);
        assert_eq!(front.copied_files.under_way(), None);
    }

    #[test]
    fn a_printed_document_waits_for_the_users_word_on_its_server() {
        let dir = TempDirGuard::new("prints");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let (cmd_tx, _cmd_rx) = mpsc::channel::<SessionCommand>(4);
        let (mic_tx, _mic_rx) = mpsc::channel::<Bytes>(4);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(4, &front.painter);
        // Nobody listens there, and what is told of a server comes from the test alone.
        let mut config = ClientConfig::new("https://127.0.0.1:1/desk");
        config.tls_fingerprint = Some(format!("sha256:{}", "a".repeat(64)));
        let server = Server::of(&config).expect("known by its certificate");
        front.session = Some(ActiveSession {
            config,
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::default(),
        });
        let print = |front: &mut FrontController, name: &str| {
            let told = json!({"type": "print_document", "name": name, "size_bytes": 1_500});
            front.apply_session_update(SessionUpdate::ControlText(told.to_string().into()))
        };
        // What the question's notice says, and its number.
        let asked = |front: &FrontController| {
            let notices = &front.ui.state.page_notices;
            assert!(notices.len() <= 1, "one notice of all");
            let notice = notices.first()?;
            assert_eq!((notice.action.as_str(), notice.closable), ("Open", true));
            Some((notice.message.clone(), front.print_question()?.id))
        };
        let press = |front: &mut FrontController, button: &str| {
            std::thread::sleep(Duration::from_millis(550));
            let notice = front.ui.state.page_notices.first().expect("a notice");
            let id = format!("notice:{}:{button}", notice.id);
            front.ui.rebuild();
            front.handle_ui_input(&UiInput::Use { id });
        };
        assert!(print(&mut front, "a.pdf"));
        assert!(print(&mut front, "b.pdf"));
        let (words, _) = asked(&front).expect("a question");
        assert_eq!(words, "Printing: a.pdf, b.pdf (2, 3.0 KB)");
        // They are among the files of the top folder as well, and not of another.
        let listed = |front: &FrontController| {
            let entries = front.ui.state.files.entries.iter();
            entries.map(|file| file.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(listed(&front), ["a.pdf", "b.pdf"]);
        let browsed = |path: &str| SessionUpdate::FilesBrowsed {
            path: path.to_owned(),
            result: Ok(BrowseResponse::default()),
        };
        front.apply_session_update(browsed("trip"));
        assert!(listed(&front).is_empty());
        front.apply_session_update(browsed(""));
        assert_eq!(listed(&front).len(), 2);

        press(&mut front, "close");
        assert_eq!(asked(&front), None);
        assert!(!print(&mut front, "c.pdf") || asked(&front).is_none());
        assert_eq!(listed(&front).len(), 3, "they wait");
        let one = front.ui.state.files.entries[1].path.clone();
        front.execute_ui_command(UiCommand::DownloadFile { path: one });
        assert_eq!(listed(&front), ["a.pdf", "c.pdf"], "it is on its way");
        front.apply_session_update(SessionUpdate::PrintTaken(Ok(None)));

        // Another session, with a server of which nothing is held.
        front.printing.begin("https://another");
        let set = |front: &mut FrontController, key: &str, value: Value| {
            let key = key.to_owned();
            front.execute_ui_command(UiCommand::SetSetting { key, value });
        };
        assert!(print(&mut front, "d.pdf"));
        let (_, id) = asked(&front).expect("a question");
        let always = |id: u64| json!({"id": id, "answer": "always"});
        set(&mut front, "print_document", always(id));
        assert!(
            asked(&front).is_some(),
            "it was there for no time to be read"
        );
        assert!(front.may_print_always());
        press(&mut front, "always");
        assert_eq!(asked(&front), None);
        assert!(!front.prints_always(), "it has not shown who it is yet");
        front.apply_session_update(SessionUpdate::LetPrint(Err(NotTaken::AnotherServer)));
        assert!(!front.prints_always());
        front.apply_session_update(SessionUpdate::LetPrint(Ok(server.clone())));
        assert!(front.prints_always());
        let kept = ClientVault::open(&dir.0).expect("open vault");
        assert!(kept.takes_prints_of(&server));
        assert!(kept.prefs.picks.is_empty());

        // What did not come is asked about again, and said in one notice however often, the word
        // that failed above included.
        let toasts = |front: &FrontController, words: &str| {
            let toasts = front.ui.state.toasts.iter();
            let said = toasts.filter(|toast| toast.message.contains(words));
            said.map(|toast| toast.message.clone()).collect::<Vec<_>>()
        };
        for _ in 0..3 {
            let failed = NotTaken::Failed("no room".to_owned());
            front.apply_session_update(SessionUpdate::PrintTaken(Err(failed)));
        }
        assert_eq!(toasts(&front, "no room"), ["Failed: no room (4)"]);
        let (words, _) = asked(&front).expect("asked again");
        assert_eq!(words, "Printing: d.pdf (1.5 KB)");
        for size in [10_u64 << 30, 11 << 30] {
            let told = json!({"type": "print_document", "name": "all.pdf", "size_bytes": size});
            front.apply_session_update(SessionUpdate::ControlText(told.to_string().into()));
        }
        assert_eq!(toasts(&front, "all.pdf").len(), 1);
        let file = PathBuf::from("/home/me/a.pdf");
        front.apply_session_update(SessionUpdate::NotOpened(file));
        let said = "No program opened the printed document: a.pdf (/home/me)";
        assert_eq!(toasts(&front, said).len(), 1);

        // Another server answers at the same port by now, or the user takes the word back.
        let trusted = |front: &mut FrontController, digit: &str| {
            let config = &mut front.session.as_mut().expect("a session").config;
            config.tls_fingerprint = Some(format!("sha256:{}", digit.repeat(64)));
        };
        trusted(&mut front, "b");
        assert!(!front.prints_always());
        trusted(&mut front, "a");
        front.tell_interface();
        assert_eq!(front.ui.state.prints_always, Some(true));
        set(&mut front, "print_always", json!(false));
        assert!(!front.prints_always());
        front.apply_session_update(SessionUpdate::LetPrint(Ok(server.clone())));
        set(&mut front, "print_forget", json!(server.address));
        assert!(!front.prints_always());
        front.tell_interface();
        assert_eq!(front.ui.state.prints_always, Some(false));
        front.apply_session_update(SessionUpdate::LetPrint(Ok(server)));
        // Over plain HTTP the answer opens what it named, and is no word that stands.
        let config = ClientConfig::new("http://127.0.0.1:1");
        front.session.as_mut().expect("a session").config = config;
        assert!(!front.prints_always() && !front.may_print_always());
        front.tell_interface();
        assert_eq!(front.ui.state.prints_always, None);
        std::thread::sleep(Duration::from_millis(550));
        let (_, id) = asked(&front).expect("it stands");
        set(&mut front, "print_document", always(id));
        assert_eq!(asked(&front), None);
        assert_eq!(front.vault.prefs.takes_prints_of.len(), 1);
        front.apply_session_update(SessionUpdate::PrintTaken(Ok(None)));

        // Who wants none by themselves is told once, and finds them among the files.
        set(&mut front, "print_auto", json!(false));
        let settings = &mut front.ui.state.settings;
        settings.set_client_override("print_auto", json!(false), true);
        for name in ["e.pdf", "f.pdf"] {
            print(&mut front, name);
            assert_eq!(asked(&front), None);
        }
        assert_eq!(toasts(&front, "wait among the files").len(), 1);
        assert_eq!(listed(&front), ["e.pdf", "f.pdf"]);
        let off = json!({"printing_enabled": {"value": false}});
        let off = parse_server_settings_map(off.as_object().expect("an object"));
        front.ui.state.settings.apply_server_settings(off);
        print(&mut front, "g.pdf");
        assert!(listed(&front).is_empty());
        front.disconnect();
        assert_eq!(asked(&front), None);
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
    fn what_was_typed_of_a_host_stays_until_its_session_opens() {
        let dir = TempDirGuard::new("typed-host");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let fails = |front: &mut FrontController, address: &str, why| {
            let err = ClientCoreError::Unreached {
                why,
                detail: String::new(),
            };
            let failure = Unopened::new(&err, address, &AuthConfig::None);
            front.apply_session_update(SessionUpdate::ConnectionFailed(failure));
        };
        front.ui.state.hub.active_tab = HubTab::PairConnect;
        for (field, text) in [
            ("host:url", "10.0.0.7:8080"),
            ("host:name", "Workshop"),
            ("host:user", "ann"),
            ("host:password", "pw"),
        ] {
            front.ui.state.set_text(field, text);
        }
        let press = |front: &mut FrontController| {
            let button = "hub:host:connect";
            let mut commands = act::named(button, [0.0; 4], &mut front.ui.state);
            match commands.pop() {
                Some(UiCommand::HubSaveHost { host, .. }) => host,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(press(&mut front)["url"], "https://10.0.0.7:8080");
        fails(&mut front, "https://10.0.0.7:8080", Unreached::Refused);
        assert_eq!(front.ui.state.text("host:url"), "10.0.0.7:8080");
        assert_eq!(front.ui.state.text("host:password"), "pw");

        // A server without a certificate is a press away, unless its user wrote that it has one.
        fails(&mut front, "https://10.0.0.7:8080", Unreached::SpeaksNoTls);
        let again = press(&mut front);
        assert_eq!(again["url"], "http://10.0.0.7:8080");
        assert_eq!(again["password"], "pw");
        front.ui.state.set_text("host:url", "https://10.0.0.7:8080");
        fails(&mut front, "https://10.0.0.7:8080", Unreached::SpeaksNoTls);
        assert_eq!(front.ui.state.text("host:url"), "https://10.0.0.7:8080");

        // Across the internet somebody on the way may only have made it look so.
        for typed in ["desk.example:8080", "https://desk.example:8080"] {
            front.ui.state.set_text("host:url", typed);
            front.ui.state.set_text("host:password", "pw");
            fails(&mut front, "https://desk.example:8080", Unreached::Refused);
            assert_eq!(front.ui.state.text("host:password"), "pw");
            let why = Unreached::SpeaksNoTls;
            fails(&mut front, "https://other.example:8080", why);
            assert_eq!(front.ui.state.text("host:password"), "pw", "another's");
            fails(&mut front, "https://desk.example:8080", why);
            assert_eq!(front.ui.state.text("host:url"), typed);
            assert_eq!(front.ui.state.text("host:password"), "", "typed anew");
            assert_eq!(front.ui.state.text("host:user"), "ann");
        }

        front.ui.state.set_text("host:url", "http://10.0.0.7:8080");
        let endpoint = "http://10.0.0.7:8080".to_owned();
        front.apply_session_update(SessionUpdate::Connected { endpoint });
        assert_eq!(front.vault.prefs.saved_hosts[0].name, "Workshop");
        assert_eq!(front.ui.state.hub.active_tab, HubTab::DirectHosts);
        for field in ["host:url", "host:name", "host:user", "host:password"] {
            assert_eq!(front.ui.state.text(field), "", "{field}");
        }
    }

    #[test]
    fn a_kept_login_stays_with_the_server_it_was_given_to() {
        const PLACE: &str = "https://desk.example:3001";
        let dir = TempDirGuard::new("kept-login");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let login = |name: &str| AuthConfig::Basic {
            username: name.to_owned(),
            password: "pw".to_owned(),
        };
        let words = front
            .ui
            .state
            .translator()
            .t("client.loginStays")
            .to_owned();
        for (typed, user, goes) in [
            ("https://desk.example:3001/seat", "", true),
            ("http://desk.example:3001", "", false),
            ("https://other.example:3001", "", false),
            ("https://desk.example:3002", "", false),
            ("https://other.example:3001", "ben", false),
        ] {
            let host = SavedHost {
                id: "desk".to_owned(),
                name: "Desk".to_owned(),
                url: PLACE.to_owned(),
                transport: TransportKind::WebSockets,
                tls_fingerprint: Some(format!("sha256:{}", "a".repeat(64))),
                last_connected_ms: None,
            };
            let kept = front.vault.upsert_host(host, Some(login("ann")));
            kept.expect("kept");
            front.list_hosts();
            front.ui.state.hub.active_tab = selkies_ui::state::HubTab::DirectHosts;
            let use_it = |front: &mut FrontController, id: &str| {
                let id = id.to_owned();
                front.ui.rebuild();
                front.handle_ui_input(&UiInput::Use { id });
            };
            use_it(&mut front, "host:edit:desk");
            assert_eq!(front.ui.state.text("host:url"), PLACE, "the form is open");
            for (field, text) in [("host:url", typed), ("host:user", user)] {
                front.ui.state.set_text(field, text);
            }
            if !user.is_empty() {
                front.ui.state.set_text("host:password", "pw");
            }
            let id = "host:name".to_owned();
            front.handle_ui_input(&UiInput::FocusOn { id });
            front.ui.rebuild();
            let parts = &front.ui.scene().parts;
            let mut items = parts.iter().flat_map(|part| &part.items);
            let is_said = items.any(|item| item.node.name == words);
            assert_eq!(is_said, !goes && user.is_empty(), "{typed}");
            use_it(&mut front, "hub:host:save");
            let expected = match (goes, user) {
                (true, _) => login("ann"),
                (false, "") => AuthConfig::None,
                (false, user) => login(user),
            };
            assert_eq!(front.vault.host_auth("desk"), expected, "{typed}");
            let host = &front.vault.prefs.saved_hosts[0];
            assert_eq!(host.url, typed);
            assert_eq!(host.tls_fingerprint, None, "another address's");
            assert!(!front.ui.state.hub.leaves_login);
        }
    }

    /// Seamless mode is asked for once it can be had, over again on another connection or where a
    /// change is missing, and says why where it cannot be.
    #[test]
    fn a_refused_login_is_asked_for_and_kept_only_if_the_user_agrees() {
        const PLACE: &str = "https://host.example:3001";
        let dir = TempDirGuard::new("login");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        let session = |auth: &AuthConfig| {
            let (cmd_tx, _) = mpsc::channel::<SessionCommand>(16);
            let (mic_tx, _) = mpsc::channel::<Bytes>(4);
            let (update_tx, update_rx) = tells::channel::<SessionUpdate>(16, &Arc::default());
            let mut config = ClientConfig::new(PLACE);
            config.auth = auth.clone();
            ActiveSession {
                config,
                cmd_tx,
                mic_tx,
                update_rx,
                update_tx,
                latest_video: Arc::new(Mutex::new(None)),
            }
        };
        let login = |password: &str| AuthConfig::Basic {
            username: "ann".to_owned(),
            password: password.to_owned(),
        };

        front.session = Some(session(&login("wrong")));
        front.ui.state.set_text("host:url", "host.example:3001");
        front.ui.state.set_text("host:name", "Workshop");
        let err = ClientCoreError::Auth("401".to_owned());
        let failure = Unopened::new(&err, PLACE, &login("wrong"));
        front.apply_session_update(SessionUpdate::ConnectionFailed(failure));
        let _ = front.ui.draw_cpu();
        let state = &front.ui.state;
        assert!(state.toasts[0].message.contains(PLACE));
        assert_eq!(state.text("host:url"), PLACE);
        assert_eq!(state.text("host:name"), "Workshop");
        assert_eq!(state.text("host:user"), "ann");
        assert_eq!(state.text("host:password"), "");
        let field = state.editing.as_ref().map(|field| field.id.as_str());
        assert_eq!(field, Some("host:password"), "and what is missing is typed");

        front.session = Some(session(&login("right")));
        let endpoint = PLACE.to_owned();
        front.apply_session_update(SessionUpdate::Connected { endpoint });
        let id = front.vault.prefs.saved_hosts[0].id.clone();
        assert_eq!(front.vault.host_auth(&id), AuthConfig::None, "not yet");
        let mut offers = front.ui.state.toasts.iter().filter_map(|t| t.offer.clone());
        let (_, command) = offers.next().expect("it is offered");
        front.execute_ui_command(command);
        assert_eq!(front.vault.host_auth(&id), login("right"));
        assert!(!front.vault.prefs.picks.contains_key("keep_login"));

        front.ui.state.toasts.clear();
        let endpoint = PLACE.to_owned();
        front.apply_session_update(SessionUpdate::Connected { endpoint });
        let again = front.ui.state.toasts.iter().any(|t| t.offer.is_some());
        assert!(!again, "one that is kept is not asked about");

        // The server comes back with another password while the offer stands
        front.session = Some(session(&login("new")));
        let endpoint = PLACE.to_owned();
        front.apply_session_update(SessionUpdate::Connected { endpoint });
        let offered = |front: &FrontController| {
            let mut toasts = front.ui.state.toasts.iter();
            toasts.any(|toast| toast.offer.is_some())
        };
        assert!(offered(&front));
        let failure = Unopened::new(&err, PLACE, &login("new"));
        front.apply_session_update(SessionUpdate::ConnectionFailed(failure));
        assert!(!offered(&front), "a refused login is not one to keep");

        // Why the last try failed is said once, and no more when one gets through
        let reasons = |front: &FrontController| {
            let toasts = front.ui.state.toasts.iter();
            toasts.filter(|t| t.level == ToastLevel::Error).count()
        };
        assert_eq!(reasons(&front), 1);
        let failure = Unopened::new(&err, PLACE, &login("other"));
        front.apply_session_update(SessionUpdate::ConnectionFailed(failure));
        assert_eq!(
            reasons(&front),
            1,
            "the new reason takes the old one's place"
        );
        let endpoint = PLACE.to_owned();
        front.apply_session_update(SessionUpdate::Connected { endpoint });
        assert_eq!(reasons(&front), 0);
    }

    #[test]
    fn a_window_that_opens_while_the_session_connects_gives_it_its_size() {
        let dir = TempDirGuard::new("size-while-connecting");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::mobile_native(),
        )
        .expect("create front controller");
        front.on_window_resized((300, 500), 1.0);

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(16);
        let (mic_tx, _mic_rx) = mpsc::channel::<Bytes>(4);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(16, &front.painter);
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::new(Mutex::new(None)),
        });
        front.mode = FrontMode::Connecting;
        front.on_window_resized((824, 1830), 2.0);
        let mut sizes = Vec::new();
        while let Ok(command) = cmd_rx.try_recv() {
            if let SessionCommand::SendControl(verb) = command
                && verb.starts_with("r,")
            {
                sizes.push(verb);
            }
        }
        assert_eq!(sizes, ["r,824x1830"]);
    }

    /// The stream still has the size that was picked by hand when the window's is asked for again.
    #[test]
    fn a_desktop_goes_back_to_the_size_of_its_window() {
        let dir = TempDirGuard::new("size-of-the-window");
        let mut front = FrontController::new(
            ClientVault::open(&dir.0).expect("open vault"),
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        // At this scale the size in points is no whole one, and the desktop has every pixel.
        front.on_window_resized((1401, 901), 1.75);
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(16);
        let (mic_tx, _mic_rx) = mpsc::channel::<Bytes>(4);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(16, &front.painter);
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::new(Mutex::new(None)),
        });
        front.mode = FrontMode::Streaming;
        let mut asked = |front: &mut FrontController, size| {
            for command in front.ui.state.set_resolution(size) {
                front.execute_ui_command(command);
            }
            let mut sizes = Vec::new();
            while let Ok(command) = cmd_rx.try_recv() {
                if let SessionCommand::SendControl(verb) = command
                    && verb.starts_with("r,")
                {
                    sizes.push(verb);
                }
            }
            sizes
        };
        assert_eq!(asked(&mut front, Some((1024, 768))), ["r,1024x768"]);
        front.sync_primary_stream_size(1024, 768);
        assert_eq!(asked(&mut front, None), ["r,1400x900"]);
    }

    #[test]
    fn a_launch_opens_in_a_room_where_that_is_asked_for() {
        let launch = Launch::of("firefox".to_owned(), None);
        assert!(!launch.extra().contains_key("launch_in_room_mode"));
        let launch = Launch {
            in_room: true,
            ..launch
        };
        assert_eq!(launch.extra()["launch_in_room_mode"], json!(true));
        let here = crate::timezone::here().map(Value::from);
        assert_eq!(launch.extra().get("timezone"), here.as_ref());
    }

    #[test]
    fn seamless_mode_follows_the_server_and_says_why_it_cannot() {
        let dir = TempDirGuard::new("seamless");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");
        assert_eq!(front.seamless_refusal(), Some("not_connected"));
        front.execute_ui_command(UiCommand::SetDisplayMode(DisplayMode::Seamless));
        assert!(!front.seamless.wanted);

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(16);
        let (mic_tx, _mic_rx) = mpsc::channel::<Bytes>(4);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(16, &front.painter);
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::new(Mutex::new(None)),
        });
        front.mode = FrontMode::Streaming;
        let mut asked = move || {
            let mut verbs = Vec::new();
            while let Ok(command) = cmd_rx.try_recv() {
                if let SessionCommand::SendControl(verb) = command
                    && verb.starts_with("wm,")
                {
                    verbs.push(verb);
                }
            }
            verbs
        };
        let on = r#"wm,{"action":"set_mode","data":"chop"}"#;
        let off = r#"wm,{"action":"set_mode","data":"windowed"}"#;
        let told = |front: &mut FrontController, json: &str| {
            let text = serde_json::json!({ "action": format!("windows,{json}") });
            front.handle_control_text(&format!("system,{text}"));
        };

        front.execute_ui_command(UiCommand::SetDisplayMode(DisplayMode::Seamless));
        assert!(asked().is_empty(), "the connection is only being opened");
        let stands = |front: &mut FrontController| {
            front.apply_session_update(SessionUpdate::InUse(InUse {
                wire: selkies_client_core::types::Wire::WebSocket,
                mode: "websockets".to_owned(),
                choice: TransportChoice::default(),
                reason: None,
            }));
        };
        stands(&mut front);
        assert_eq!(asked(), [on]);
        assert!(!front.seamless.chop_active, "not active before server ack");
        told(&mut front, r#"{"kind":"chop","available":true}"#);
        assert!(front.seamless.chop_active);
        front.give_up_on_masks(Instant::now() + SEAMLESS_ANSWER * 2);
        assert!(front.seamless.chop_active, "it answered");
        stands(&mut front);
        assert_eq!(asked(), [on]);
        front.execute_ui_command(UiCommand::SetDisplayMode(DisplayMode::Windowed));
        assert_eq!(asked(), [off]);
        assert!(!front.seamless.chop_active);
        told(&mut front, r#"{"kind":"chop","available":true}"#);
        assert!(!front.seamless.chop_active, "a late answer starts nothing");

        front.start_seamless();
        told(
            &mut front,
            r#"{"kind":"unavailable","reason":"no_window_manager"}"#,
        );
        assert_eq!(front.seamless_refusal(), Some("no_window_manager"));
        assert_eq!(front.ui.state.snapshot.display_mode, DisplayMode::Windowed);
        front.start_seamless();
        assert!(front.seamless.wanted, "it may be asked for again");
        assert_eq!(asked(), [on, off, on]);

        // A server from before the mode says nothing
        let now = Instant::now();
        front.give_up_on_masks(now);
        assert!(front.seamless.wanted, "it has its time");
        front.seamless.lost = Some(now);
        front.give_up_on_masks(now + SEAMLESS_ANSWER);
        assert!(front.seamless.wanted, "a lost connection cannot answer");
        front.seamless.lost = None;
        front.give_up_on_masks(now + SEAMLESS_ANSWER);
        assert!(!front.seamless.wanted);
        assert_eq!(front.ui.state.snapshot.display_mode, DisplayMode::Windowed);
        assert_eq!(asked(), [off]);
        assert_eq!(front.seamless_refusal(), None, "it may be asked for again");
        front.start_seamless();
        front.apply_session_update(SessionUpdate::RoleChanged(SessionRole::Viewer));
        assert!(!front.seamless.wanted);
        assert_eq!(front.seamless_refusal(), Some("viewer"));

        // The compositor goes while the mode is on, and comes back
        front.apply_session_update(SessionUpdate::RoleChanged(SessionRole::Controller));
        front.start_seamless();
        front.set_seamless_host(None);
        assert!(front.seamless.wanted);
        front.set_seamless_host(Some("no_compositor"));
        assert!(!front.seamless.wanted);
        front.start_seamless();
        assert!(!front.seamless.wanted, "it is refused");
        front.set_seamless_host(None);
        assert_eq!(front.seamless_refusal(), None);
    }

    /// The sound was left muted, and a program that starts anew plays none of it.
    #[test]
    fn the_sound_starts_as_it_was_left() {
        let sound = |front: &mut FrontController| {
            let mut left = (None, None);
            for action in front.drain_window_actions() {
                match action {
                    WindowAction::SetVolume(volume) => left.0 = Some(volume),
                    WindowAction::SetMuted(muted) => left.1 = Some(muted),
                    _ => {}
                }
            }
            left
        };
        let open = |dir: &TempDirGuard| {
            FrontController::new(
                ClientVault::open(&dir.0).expect("open vault"),
                ViewportPreset::Desktop720p.metrics(),
                ClientCapabilities::desktop_native(),
            )
            .expect("create front controller")
        };
        let dir = TempDirGuard::new("sound");
        let mut front = open(&dir);
        assert_eq!(sound(&mut front), (Some(1.0), Some(false)));
        front
            .vault
            .prefs
            .picks
            .insert("audio_muted".into(), json!(true));
        front
            .vault
            .prefs
            .picks
            .insert("audio_volume".into(), json!(40));
        front.vault.save_prefs().expect("save");
        drop(front);
        assert_eq!(sound(&mut open(&dir)), (Some(0.4), Some(true)));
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
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(16, &front.painter);
        let latest_video: LatestPicture = Arc::new(Mutex::new(None));
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video,
        });
        front.active_sealskin_session_id = Some("sess-42".to_owned());
        front.mode = FrontMode::Streaming;
        front.ui.state.snapshot.status = ConnectionStatus::Connected;
        front.ui.state.snapshot.input_ownership = InputOwnership::Streaming;
        front.ui.state.hub.transition.origin_rect =
            selkies_ui::contract::Rect::new(40, 80, 320, 180);
        let mut frame_pixels = vec![0u8; 1920 * 1080 * 4];
        for px in frame_pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[32, 160, 224, 255]);
        }
        front.latest_video = Some(
            DecodedFrame::new(
                (1920, 1080),
                7,
                selkies_client_core::decode::DecoderBackend::SoftwareOpenH264,
                selkies_client_core::decode::Picture::Rgba(frame_pixels),
            )
            .expect("a picture")
            .into(),
        );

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

        // Verify `return_to_hub` immediately seeds a downscaled preview from `latest_video`.
        let (_, seeded) = front
            .ui
            .state
            .hub_session_preview("sess-42")
            .expect("return_to_hub should immediately seed hub session preview");
        assert_eq!((seeded.width, seeded.height), (640, 360));
        assert_eq!(seeded.rgba.len(), 640 * 360 * 4);
        assert_eq!(&seeded.rgba[..4], &[32, 160, 224, 255]);

        // Verify `kr` release was queued, cursor grab was released, and default cursor restored.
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
        assert!(actions.iter().any(|a| matches!(
            a,
            WindowAction::SetRemoteCursor(RemoteCursorUpdate::Default)
        )));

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
    fn a_windows_hosts_monitors_are_shown_and_opened_by_their_numbers() {
        let dir = TempDirGuard::new("monitors");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let native = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, native).expect("a front");
        let (cmd_tx, _commands) = mpsc::channel::<SessionCommand>(4);
        let (mic_tx, _mic) = mpsc::channel::<Bytes>(4);
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(4, &Arc::default());
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::new(Mutex::new(None)),
        });
        let say = |front: &mut FrontController, key: &str, value: Value| {
            let said = selkies_ui::settings::ServerSettingState {
                value,
                ..Default::default()
            };
            front.ui.state.settings.set_server_setting(key, said);
        };
        let shown = |front: &FrontController| {
            let tools = front.tools().into_iter();
            let monitors = tools.filter(|tool| tool.card == "displays");
            monitors
                .map(|tool| (tool.name, tool.on == Some(true)))
                .collect::<Vec<_>>()
        };
        say(&mut front, "second_screen", json!(true));
        say(&mut front, "display_count", json!(3));
        // Elsewhere a display is made as it is asked for.
        say(&mut front, "server_os", json!("linux"));
        assert_eq!(shown(&front), []);
        say(&mut front, "server_os", json!("windows"));
        let one = |number: u8, on| (format!("Display {number}"), on);
        assert_eq!(shown(&front), [one(1, true), one(2, false), one(3, false)]);

        front.pending_actions.clear();
        front.use_tool("display:display3");
        front.use_tool("display:primary");
        front.use_tool("display:display4");
        let actions = std::mem::take(&mut front.pending_actions);
        let [
            WindowAction::LaunchDisplay(config),
            WindowAction::ShowDisplay(first),
        ] = &actions[..]
        else {
            panic!("one is opened, one is shown, and one there is not");
        };
        assert_eq!(
            (config.display_id.as_str(), first.as_str()),
            ("display3", "primary")
        );
        front.ui.state.snapshot.role = SessionRole::Viewer;
        assert_eq!(shown(&front), []);

        // The assistant's page is offered once the server has said that it has one.
        let offered = |front: &FrontController| {
            let mut tools = front.tools().into_iter();
            tools.any(|tool| tool.card == "pelorus")
        };
        let page = "https://host.example/pelorus/";
        front.ui.state.snapshot.role = SessionRole::Controller;
        assert!(!offered(&front));
        front.apply_session_update(SessionUpdate::Assistant(page.to_owned()));
        assert!(offered(&front));
        front.use_tool("pelorus:open");
        let action = front.pending_actions.pop();
        assert!(matches!(action, Some(WindowAction::OpenPage(opened)) if opened == page));
        front.ui.state.snapshot.role = SessionRole::Viewer;
        assert!(!offered(&front));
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
        let (update_tx, update_rx) = tells::channel::<SessionUpdate>(4, &front.painter);
        let latest_video: LatestPicture = Arc::new(Mutex::new(None));
        front.session = Some(ActiveSession {
            config: ClientConfig::new("wss://host.example/websockets"),
            cmd_tx,
            mic_tx,
            update_rx,
            update_tx,
            latest_video: Arc::clone(&latest_video),
        });

        // Write an older frame then overwrite with the newest frame to verify latest-slot behavior.
        *latest_video.lock() = Some(
            DecodedFrame::new(
                (640, 360),
                1,
                selkies_client_core::decode::DecoderBackend::SoftwareOpenH264,
                selkies_client_core::decode::Picture::Rgba(vec![0u8; 640 * 360 * 4]),
            )
            .expect("a picture")
            .into(),
        );
        *latest_video.lock() = Some(
            DecodedFrame::new(
                (1920, 1080),
                2,
                selkies_client_core::decode::DecoderBackend::SoftwareOpenH264,
                selkies_client_core::decode::Picture::Rgba(vec![0u8; 1920 * 1080 * 4]),
            )
            .expect("a picture")
            .into(),
        );

        assert!(front.poll_session_events());
        assert_eq!(front.latest_video.as_ref().map(|f| f.frame_id), Some(2));
        assert!(!front.poll_session_events(), "it was shown");

        // Another thread draws, and the pictures are this one's only in seamless mode.
        front.painter.drawn_by(Some(Box::new(|| {})));
        front.poll_session_events();
        assert!(front.latest_video.is_none());
        assert_eq!(front.newest_picture().map(|f| f.frame_id), Some(2));
        front.seamless.chop_active = true;
        front.poll_session_events();
        assert_eq!(front.latest_video.as_ref().map(|f| f.frame_id), Some(2));
        front.seamless.chop_active = false;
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

    #[test]
    fn parse_remote_cursor_update_decodes_png_clamps_hotspots_and_handles_hidden() {
        let cursor_png =
            encode_test_png(4, 3, PngColorType::Rgba, &[255, 0, 128, 255].repeat(4 * 3));
        let b64 = BASE64_STANDARD.encode(&cursor_png);

        // One that is larger than a cursor is refused by what its header says, and not decoded.
        let mut large = encode_test_png(600, 600, PngColorType::Rgba, &[0; 600 * 600 * 4]);
        large.truncate(60);
        let large = json!({"curdata": BASE64_STANDARD.encode(&large)}).to_string();
        let refused = parse_remote_cursor_update(&large).expect_err("too large");
        assert!(refused.contains("600x600"), "{refused}");

        // Valid JSON with out-of-bounds positive hotspot gets clamped to (width - 1, height - 1).
        let payload = json!({
            "curdata": b64,
            "width": 4,
            "height": 3,
            "hotx": 99,
            "hoty": 42,
            "handle": 12345u64
        })
        .to_string();
        let parsed = parse_remote_cursor_update(&payload).expect("parse valid cursor JSON");
        assert_eq!(
            parsed,
            RemoteCursorUpdate::Custom {
                handle: 12345,
                width: 4,
                height: 3,
                hot_x: 3,
                hot_y: 2,
                rgba: [255, 0, 128, 255].repeat(4 * 3),
            }
        );

        // Defensively accepts optional "cursor," prefix and clamps negative hotspots to 0.
        let prefixed = format!(
            "cursor,{}",
            json!({
                "curdata": b64,
                "width": 4,
                "height": 3,
                "hotx": -5,
                "hoty": -1,
                "handle": 77u64
            })
        );
        let parsed_prefixed =
            parse_remote_cursor_update(&prefixed).expect("parse prefixed cursor payload");
        assert!(matches!(
            parsed_prefixed,
            RemoteCursorUpdate::Custom {
                handle: 77,
                width: 4,
                height: 3,
                hot_x: 0,
                hot_y: 0,
                ..
            }
        ));

        // Empty curdata maps to Hidden.
        let hidden = parse_remote_cursor_update(
            r#"{"curdata":"","width":0,"height":0,"hotx":0,"hoty":0,"handle":0}"#,
        )
        .expect("parse hidden cursor");
        assert_eq!(hidden, RemoteCursorUpdate::Hidden);

        // Oversized (> 512px) cursor bitmap is rejected cleanly.
        let oversized_png = encode_test_png(513, 1, PngColorType::Rgba, &vec![0u8; 513 * 4]);
        let oversized_json = json!({
            "curdata": BASE64_STANDARD.encode(&oversized_png),
            "width": 513,
            "height": 1,
            "hotx": 0,
            "hoty": 0,
            "handle": 9u64
        })
        .to_string();
        assert!(parse_remote_cursor_update(&oversized_json).is_err());
    }

    #[test]
    fn decode_image_to_rgba8_unwraps_json_data_uri_payloads() {
        let jpeg = encode_test_solid_jpeg_8x8();
        let jpeg_uri = format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(&jpeg));
        let wrapped_jpeg = json!({ "image": jpeg_uri }).to_string();
        let (jw, jh, jrgba) =
            decode_image_to_rgba8(wrapped_jpeg.as_bytes()).expect("decode JSON-wrapped JPEG");
        assert_eq!((jw, jh), (8, 8));
        assert_eq!(jrgba.len(), 8 * 8 * 4);
        assert!(jrgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        let png = encode_test_png(2, 1, PngColorType::Rgb, &[11, 22, 33, 44, 55, 66]);
        let png_uri = format!("data:image/png;base64,{}", BASE64_STANDARD.encode(&png));
        let wrapped_screenshot = json!({ "screenshot": png_uri }).to_string();
        let (pw, ph, prgba) = decode_image_to_rgba8(wrapped_screenshot.as_bytes())
            .expect("decode JSON-wrapped screenshot PNG");
        assert_eq!((pw, ph), (2, 1));
        assert_eq!(prgba, vec![11, 22, 33, 255, 44, 55, 66, 255]);

        let wrapped_data = json!({ "data": BASE64_STANDARD.encode(&png) }).to_string();
        let (dw, dh, drgba) = decode_image_to_rgba8(wrapped_data.as_bytes())
            .expect("decode JSON-wrapped raw base64 PNG");
        assert_eq!((dw, dh), (2, 1));
        assert_eq!(drgba, vec![11, 22, 33, 255, 44, 55, 66, 255]);

        // Invalid JSON image wrapper fails cleanly.
        assert!(decode_image_to_rgba8(br#"{"other":"value"}"#).is_err());
    }

    #[test]
    fn the_host_of_a_catalog_elsewhere_is_known() {
        let dir = TempDirGuard::new("catalog");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut front = FrontController::new(vault, metrics, ClientCapabilities::desktop_native())
            .expect("create front controller");
        front.connect_direct(ClientConfig::new("https://127.0.0.1:9/seat"));
        let mut host_of = |address: &str| {
            let said = json!({"apps_catalog": {"value": address}});
            let said = said.as_object().expect("settings").clone();
            front.apply_session_update(SessionUpdate::ServerSettings(said.into()));
            front.handle_apps_action("refresh", None, None);
            front.ui.state.apps.catalog_host.clone()
        };
        assert_eq!(host_of("https://apps.example/m.yml"), "apps.example");
        assert_eq!(host_of("https://127.0.0.1:9/m.yml"), "");
        assert_eq!(host_of("https://127.0.0.1:8/m.yml"), "127.0.0.1");
        assert_eq!(host_of(""), "", "the server serves it");
    }

    #[test]
    fn what_is_not_kept_is_said() {
        let front = |vault: ClientVault| {
            let metrics = ViewportPreset::Desktop720p.metrics();
            FrontController::new(vault, metrics, ClientCapabilities::desktop_native())
                .expect("create front controller")
        };
        let dir = TempDirGuard::new("kept");
        let kept = front(ClientVault::open(&dir.0).expect("open vault"));
        assert!(kept.ui.state.toasts.is_empty());
        let passing = front(ClientVault::of_this_run().expect("a vault"));
        assert_eq!(passing.ui.state.toasts.len(), 1);
    }

    #[test]
    fn apps_channel_parses_yaml_catalog_system_actions_and_incremental_jobs() {
        let yaml = "\
include:
  - name: firefox
    full_name: \"Firefox\"
    icon: firefox.png
    description: Fast web browser
    category: Network
  - name: hidden
    full_name: Hidden
    icon: hidden.png
    disabled: true
";
        let records = parse_apps_catalog_yaml(yaml);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "firefox");
        assert_eq!(records[0].full_name, "Firefox");
        assert_eq!(records[0].category, "Network");
        assert_eq!(records[0].icon, "firefox.png");

        let dir = TempDirGuard::new("apps-channel");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let mut front = FrontController::new(
            vault,
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        )
        .expect("create front controller");

        assert!(front.apply_session_update(SessionUpdate::AppsCatalogLoaded(Ok(records))));
        assert_eq!(front.ui.state.apps.entries.len(), 1);
        assert!(!front.ui.state.apps.entries[0].installed);

        let state_msg = format!(
            "system,{}",
            json!({
                "action": format!(
                    "apps_state,{}",
                    json!({
                        "installed": ["firefox", "vlc"],
                        "jobs": [{
                            "id": 7,
                            "app": "vlc",
                            "op": "install",
                            "state": "running",
                            "phase": "download",
                            "progress": 50,
                            "lines": ["fetching vlc"],
                            "current": "50%"
                        }]
                    })
                )
            })
        );
        assert!(front.apply_session_update(SessionUpdate::ControlText(state_msg.into())));
        assert_eq!(front.ui.state.apps.entries.len(), 2);
        assert!(front.ui.state.apps.entries[0].installed);
        assert_eq!(
            front.ui.state.apps.entries[1].running_job.as_deref(),
            Some("install (running)")
        );
        assert_eq!(front.ui.state.apps.jobs.len(), 1);
        assert_eq!(front.ui.state.apps.jobs[0].progress, Some(0.5));

        let job_update = format!(
            "system,{}",
            json!({
                "action": format!(
                    "apps_job,{}",
                    json!({
                        "id": 7,
                        "app": "vlc",
                        "state": "done",
                        "code": 0,
                        "append": ["installed ok"],
                        "current": ""
                    })
                )
            })
        );
        assert!(front.apply_session_update(SessionUpdate::ControlText(job_update.into())));
        assert_eq!(front.ui.state.apps.jobs[0].state, "done");
        assert_eq!(front.ui.state.apps.jobs[0].code, Some(0));
        assert_eq!(
            front.ui.state.apps.jobs[0].lines,
            vec!["fetching vlc".to_owned(), "installed ok".to_owned()]
        );
        assert_eq!(front.ui.state.apps.entries[1].running_job, None);
    }

    #[test]
    fn an_applications_question_is_answered_with_the_files_picked_for_it() {
        let dir = TempDirGuard::new("asked");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut front = FrontController::new(vault, metrics, ClientCapabilities::desktop_native())
            .expect("create front controller");
        front.mode = FrontMode::Streaming;
        let id = "0123456789abcdef0123456789abcdef";
        let ask = json!({"type": "file_dialog", "event": "ask", "mode": "open", "id": id});
        assert!(front.handle_control_text(&ask.to_string()));
        front.ui.rebuild();

        front.handle_ui_input(&UiInput::Use {
            id: "prompt:choose".to_owned(),
        });
        let picks = front.drain_window_actions();
        let picks = picks.iter().filter_map(|action| match action {
            WindowAction::PickFor(asked) => Some(asked.id.as_str()),
            _ => None,
        });
        assert_eq!(picks.collect::<Vec<_>>(), [id]);
        assert!(front.ui.scene().find("prompt:choose").is_none(), "it goes");

        // The server closes a dialog once it is answered, and tells of the file after that.
        front
            .saves
            .insert(id.to_owned(), PathBuf::from("report.txt").into());
        for (event, waits) in [("closed", true), ("saved", false)] {
            let told = json!({"type": "file_dialog", "event": event, "id": id});
            assert!(front.handle_control_text(&told.to_string()));
            assert_eq!(front.saves.contains_key(id), waits, "{event}");
        }
    }

    #[test]
    fn a_session_that_asks_for_files_again_and_again_is_told_no_for_good() {
        let dir = TempDirGuard::new("again");
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::MobilePortrait.metrics();
        let mut front = FrontController::new(vault, metrics, ClientCapabilities::desktop_native())
            .expect("create front controller");
        front.mode = FrontMode::Streaming;
        front.ui.state.snapshot.status = ConnectionStatus::Connected;
        let ask = |front: &mut FrontController, at: usize| {
            let ask = json!({"type": "file_dialog", "event": "ask", "mode": "open", "id": format!("{at:032x}")});
            let _ = front.handle_control_text(&ask.to_string());
            front.ui.rebuild();
        };
        let shows = |front: &FrontController, id: &str| front.ui.scene().find(id).is_some();
        let press = |front: &mut FrontController, id: &str| {
            front.handle_ui_input(&UiInput::Use { id: id.to_owned() });
            front.ui.rebuild();
        };
        // A file given in between starts the count anew.
        for (at, offered) in [false, false, true, false, false, true]
            .into_iter()
            .enumerate()
        {
            ask(&mut front, at);
            assert_eq!(shows(&front, "prompt:never"), offered, "question {at}");
            if at == 2 {
                press(&mut front, "prompt:choose");
                let own = dir.0.join("own.txt");
                front.answer_dialog(format!("{at:032x}"), vec![own.into()]);
            } else if !offered {
                press(&mut front, "prompt:cancel");
            }
        }
        ask(&mut front, 7);
        press(&mut front, "prompt:never");
        assert!(
            front.ui.state.file_prompts.is_empty(),
            "the one that waited goes too"
        );
        ask(&mut front, 8);
        assert!(!shows(&front, "prompt:cancel"), "it is not asked again");

        front.ui.state.modal = ModalKind::Files;
        front.ui.rebuild();
        assert!(shows(&front, "files:refused"));
        press(&mut front, "files:ask_again");
        assert!(!shows(&front, "files:refused"));
        press(&mut front, "modal:close");
        ask(&mut front, 9);
        assert!(shows(&front, "prompt:cancel") && !shows(&front, "prompt:never"));

        press(&mut front, "prompt:cancel");
        front.ui.state.files_refused = true;
        front.ui.state.forget_session();
        assert!(!front.ui.state.files_refused, "it ends with the session");
    }
}
