/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Live Selkies WebSockets session implementing [`crate::transport::NativeTransport`].
//!
//! [`WsTransport::connect`] normalizes the configured endpoint URL (`http://` -> `ws://`,
//! `https://` -> `wss://`, appending `/websockets` when the path does not already end with
//! `/websockets` or `/ws`), attaches Basic or Token authentication credentials, configures
//! `rustls` through [`crate::tls::build_rustls_client_config`] for `wss://` endpoints,
//! negotiates Selkies wire capabilities (`_gz,1`, `_ping,1`, `_frag,1`, `_stillparts,1`,
//! `_still,1`, `_pad,1`, `_audio,red,pcm`), sends the initial `SETTINGS,{...}` handshake payload followed by
//! `START_VIDEO` and `START_AUDIO`, and spawns bounded background reader and writer tasks.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{
    STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD as BASE64_URL_SAFE_NO_PAD,
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::header::{AUTHORIZATION, COOKIE, HeaderValue, SEC_WEBSOCKET_PROTOCOL};
use log::{debug, warn};
use parking_lot::{Mutex, RwLock};
use selkies_ui::contract::{
    ConnectionStatus, SessionRole, TelemetrySnapshot, TransportKind, ViewerGrants,
};
use serde_json::{Map, Value};
use tokio::net::TcpStream;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_websockets::{ClientBuilder, CloseCode, Connector, Limits, Message};
use url::Url;

use crate::input::clipboard::ClipboardReceiver;
use crate::link::{CameraWay, Incoming, LastByte, Link, LinkError, LinkIn, LinkOut, Noted, Socket};
use crate::stills::Joiner;
use crate::tls::build_rustls_client_config;
use crate::transport::{BoxFuture, NativeTransport, TransportCapabilities};
use crate::types::{
    AuthConfig, ClientConfig, ClientCoreError, Counted, Result, TransportEvent, Unreached,
    UntrustedCertificate,
};
use crate::ws::protocol::{
    AudioRedExtractor, MAX_INFLATED_BYTES, OPCODE_JPEG, OPCODE_PADDING, OPCODE_PIECE, OPCODE_STILL,
    OPCODE_VIDEO, ParsedBinaryFrame, PieceReassembler, ServerControlAction,
    encode_gzip_control_frame, encode_mic_opus_frame, encode_webcam_frame, is_readable,
    parse_binary_frame, parse_server_control, should_gzip_control,
};
use crate::ws::telemetry::TelemetryTracker;
use crate::ws::unread::Unread;

/// Bounded capacity of the inbound [`TransportEvent`] queue.
const EVENT_CHANNEL_CAPACITY: usize = 1024;
/// The bytes of pictures and sound that may be here at a time, in that queue or behind it: seconds of
/// the fastest stream, where one message may be a quarter of it.
const MOST_HELD: usize = 64 * 1024 * 1024;
/// The bytes of what the server says that may wait to be heard, a clipboard's aside, which has a
/// room of its own. The server waits while they are taken.
const MOST_SAID: usize = 32 * 1024 * 1024;
/// How much more a JSON text takes once it is read, at most.
const READ_JSON: usize = 16;

/// Bounded capacity of the outbound WebSocket frame queue.
const OUTBOUND_CHANNEL_CAPACITY: usize = 512;
/// And the frames of the camera, whose owner bounds them too.
const CAMERA_CHANNEL_CAPACITY: usize = 32;

/// Maximum number of recently receipt-acknowledged video frame IDs remembered so a subsequent
/// [`WsTransport::send_frame_ack`] updates decode telemetry without emitting a duplicate ACK.
const MAX_RECEIPT_ACKED_IDS: usize = 64;

/// The longest answer to a server's ping, which carries a number back.
const LONGEST_PONG: usize = 64;

/// How many of the WebSocket's own pings are taken in a second. Each has its answer queued below this
/// module, without a limit where the server does not read.
pub(crate) const MOST_PINGS: u32 = 1_000;

/// Interval at which background telemetry snapshots are published when the session is live.
const TELEMETRY_PUBLISH_INTERVAL: Duration = Duration::from_secs(1);

/// Interval at which the reader task checks for un-acked received frames or idle heartbeats.
const AUTO_ACK_TICK_INTERVAL: Duration = Duration::from_millis(25);

/// Grace period given to callers to ack a received frame with exact `decode_ms` before
/// `WsTransport` automatically acknowledges the latest received frame ID.
const AUTO_ACK_GRACE_PERIOD: Duration = Duration::from_millis(25);

/// Liveness heartbeat interval for repeating the latest acknowledged frame ID on an idle,
/// damage-gated stream.
const ACK_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// How long nothing may come over a WebSocket before the server is pinged, and before the path
/// counts as silent. A still desktop says nothing for longer than either. A segment lost on a bad
/// path holds up all that is behind it for some seconds, and that is no lost connection.
const QUIET: Duration = Duration::from_secs(3);
const SILENT: Duration = Duration::from_secs(8);

/// Selkies WebSocket subprotocol advertised during upgrade.
const SELKIES_SUBPROTOCOL: &str = "selkies";

/// The subprotocols that carry a session token on the handshake, the server's own and the token
/// behind it, which the server reads and never repeats.
fn token_protocol(token: &str) -> String {
    let token = BASE64_URL_SAFE_NO_PAD.encode(token);
    format!("{SELKIES_SUBPROTOCOL}, {SELKIES_SUBPROTOCOL}.token.{token}")
}

/// Normalized WebSocket target URL and TLS host pin key derived from [`ClientConfig`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedWsEndpoint {
    /// Final `ws://` or `wss://` URI string passed to `tokio-websockets`.
    pub uri: String,
    /// `true` when the endpoint uses TLS (`wss://`).
    pub is_tls: bool,
    /// Canonical `"host:port"` key used for TOFU and pinned SHA-256 TLS verification.
    pub host_key: String,
}

/// Normalizes a user-configured endpoint URL and [`AuthConfig`] into a Selkies WebSocket URI.
///
/// - Maps `http://` -> `ws://` and `https://` -> `wss://`, keeping `ws://` and `wss://`.
/// - Appends `/api/websockets` when the path does not already end in `/websockets` or `/ws`.
/// - Leaves out what comes after a `#`, which is no server's to know.
///
/// The session token is not put into it: a URL is written to the logs of whatever stands between
/// ([`token_protocol`]). Nor does a failure quote the endpoint, which may hold one.
pub fn normalize_ws_endpoint(endpoint: &str) -> Result<NormalizedWsEndpoint> {
    let mut url = Url::parse(endpoint.trim())
        .map_err(|e| ClientCoreError::InvalidUrl(format!("not an address: {e}")))?;
    url.set_fragment(None);

    let is_tls = match url.scheme() {
        "http" | "ws" => {
            url.set_scheme("ws")
                .map_err(|()| ClientCoreError::InvalidUrl("no address for ws://".to_owned()))?;
            false
        }
        "https" | "wss" => {
            url.set_scheme("wss")
                .map_err(|()| ClientCoreError::InvalidUrl("no address for wss://".to_owned()))?;
            true
        }
        other => {
            return Err(ClientCoreError::InvalidUrl(format!(
                "unsupported scheme '{other}': expected http, https, ws, or wss"
            )));
        }
    };

    let host = url
        .host_str()
        .ok_or_else(|| ClientCoreError::InvalidUrl("the address names no host".to_owned()))?
        .to_owned();
    let default_port = if is_tls { 443 } else { 80 };
    let port = url.port_or_known_default().unwrap_or(default_port);
    let host_key = format!("{host}:{port}");

    let trimmed_path = url.path().trim_end_matches('/');
    if !trimmed_path.ends_with("/websockets") && !trimmed_path.ends_with("/ws") {
        let new_path = if trimmed_path.is_empty() {
            "/api/websockets".to_owned()
        } else {
            format!("{trimmed_path}/api/websockets")
        };
        url.set_path(&new_path);
    }

    Ok(NormalizedWsEndpoint {
        uri: url.into(),
        is_tls,
        host_key,
    })
}

/// Builds the initial Selkies `SETTINGS,{json}` JSON object from [`ClientConfig`].
///
/// Uses the exact camelCase and snake_case wire keys expected by Selkies' server
/// (`crates/selkies/src/ws/protocol.rs::ClientSettings::parse`).
#[must_use]
pub fn build_initial_settings(config: &ClientConfig) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        "displayId".to_owned(),
        Value::String(config.display_id.clone()),
    );
    if let Some(pos) = config.display_position {
        map.insert(
            "displayPosition".to_owned(),
            Value::String(pos.as_str().to_owned()),
        );
    }
    map.insert(
        "initialClientWidth".to_owned(),
        Value::from(config.initial_width),
    );
    map.insert(
        "initialClientHeight".to_owned(),
        Value::from(config.initial_height),
    );
    map.insert(
        "displayScale".to_owned(),
        Value::from(f64::from(config.display_scale)),
    );
    map.insert(
        "scaling_dpi".to_owned(),
        Value::from(crate::monitors::dpi_for_scale(config.display_scale)),
    );
    if let Some(encoder) = &config.preferred_encoder {
        map.insert("encoder".to_owned(), Value::String(encoder.clone()));
    }
    if let Some(framerate) = config.framerate {
        map.insert("framerate".to_owned(), Value::from(framerate));
    }
    if let Some(bitrate) = config.video_bitrate_kbps {
        map.insert("video_bitrate".to_owned(), Value::from(bitrate));
    }
    map.insert("audioRedundancy".to_owned(), Value::Bool(true));
    if !config.client_id.is_empty() {
        map.insert("tabId".to_owned(), Value::String(config.client_id.clone()));
    }
    map
}

/// The sound the client takes beside plain Opus, all of which [`crate::audio::Ear`] plays. Every
/// connection says so, a second display's too: one that does not keeps everybody in the session
/// from raw samples.
const SOUND_TAKEN: &str = "_audio,red,pcm";

/// Outbound command sent from callers and the reader task to the dedicated WebSocket writer task.
#[derive(Debug)]
enum OutboundCommand {
    /// Control-plane UTF-8 text (automatically gzip-wrapped in `0x05` when negotiated and > 512 B).
    ControlText(String),
    /// Uncompressed control-plane UTF-8 text (capability verbs, pongs, timing probes).
    RawText(String),
    /// Pre-framed binary uplink payload (`0x02` mic, `0x06` webcam).
    Binary(Bytes),
    /// A WebSocket ping, which the server's end answers by itself.
    Ping,
    /// Graceful WebSocket close frame.
    Close,
}

/// Notices the silence of a link that does not notice it itself.
struct SignOfLife {
    last: Arc<LastByte>,
    /// The least that `last` counts as.
    given: Instant,
    looked: Instant,
    silence: watch::Sender<bool>,
}

impl SignOfLife {
    fn new(last: Arc<LastByte>, silence: watch::Sender<bool>) -> Self {
        let now = Instant::now();
        Self {
            last,
            given: now,
            looked: now,
            silence,
        }
    }

    /// Says whether the path is silent, and returns whether the server is to be pinged.
    fn look(&mut self, now: Instant) -> bool {
        // Not looked at for a while, the machine having slept: the server gets its time anew.
        if now - self.looked > QUIET {
            self.given = now;
        }
        self.looked = now;
        let quiet = now.saturating_duration_since(self.last.when().max(self.given));
        let silent = quiet >= SILENT;
        self.silence
            .send_if_modified(|said| std::mem::replace(said, silent) != silent);
        quiet >= QUIET
    }
}

/// A webcam frame with its header, which keeps the payload it was made from until it is out
/// ([`NativeTransport::send_webcam_frame`]).
struct Framed {
    framed: Bytes,
    _payload: Bytes,
}

impl AsRef<[u8]> for Framed {
    fn as_ref(&self) -> &[u8] {
        &self.framed
    }
}

/// Tracks the latest received and acknowledged video/JPEG frame IDs for immediate receipt ACKs
/// and fallback ack pacing.
#[derive(Debug, Default)]
struct FrameAckState {
    last_received_frame_id: Option<u16>,
    last_received_at: Option<Instant>,
    last_acked_frame_id: Option<u16>,
    last_ack_sent_at: Option<Instant>,
    receipt_acked: VecDeque<u16>,
}

impl FrameAckState {
    /// Records arrival of a video frame or JPEG stripe.
    ///
    /// Keeps the original arrival timestamp when multiple JPEG stripes share the same `frame_id`
    /// so the fallback ack timer is not postponed by trailing stripes.
    fn note_received(&mut self, frame_id: u16, now: Instant) {
        if self.last_received_frame_id != Some(frame_id) {
            self.last_received_frame_id = Some(frame_id);
            self.last_received_at = Some(now);
        }
    }

    /// Records an explicit caller acknowledgment from [`WsTransport::send_frame_ack`].
    fn note_acked(&mut self, frame_id: u16, now: Instant) {
        self.last_acked_frame_id = Some(frame_id);
        self.last_ack_sent_at = Some(now);
    }

    /// Records an immediate receipt acknowledgment sent directly by the reader task for a video
    /// frame so a later [`WsTransport::send_frame_ack`] call updates telemetry without duplicating
    /// the wire ACK.
    fn note_receipt_acked(&mut self, frame_id: u16, now: Instant) {
        self.note_acked(frame_id, now);
        if let Some(pos) = self.receipt_acked.iter().position(|&id| id == frame_id) {
            self.receipt_acked.remove(pos);
        }
        if self.receipt_acked.len() >= MAX_RECEIPT_ACKED_IDS {
            self.receipt_acked.pop_front();
        }
        self.receipt_acked.push_back(frame_id);
    }

    /// Consumes a prior immediate receipt ACK record for `frame_id`, returning `true` when that
    /// frame was already acknowledged on arrival.
    fn take_receipt_acked(&mut self, frame_id: u16) -> bool {
        if let Some(pos) = self.receipt_acked.iter().position(|&id| id == frame_id) {
            self.receipt_acked.remove(pos);
            true
        } else {
            false
        }
    }

    /// Checks whether an automatic `CLIENT_FRAME_ACK` should be emitted at `now`.
    ///
    /// Returns `Some((frame_id, held_ms))` when either:
    /// - the newest received frame has gone un-acked for at least [`AUTO_ACK_GRACE_PERIOD`], or
    /// - the stream has been idle for [`ACK_HEARTBEAT_INTERVAL`] and needs a liveness repeat.
    fn poll_auto_ack(&mut self, now: Instant) -> Option<(u16, f32)> {
        let frame_id = self.last_received_frame_id?;
        let received_at = self.last_received_at?;
        let held_ms = now.saturating_duration_since(received_at).as_secs_f32() * 1000.0;

        if self.last_acked_frame_id != Some(frame_id) {
            if now.saturating_duration_since(received_at) >= AUTO_ACK_GRACE_PERIOD {
                self.last_acked_frame_id = Some(frame_id);
                self.last_ack_sent_at = Some(now);
                return Some((frame_id, held_ms));
            }
            return None;
        }

        if self
            .last_ack_sent_at
            .is_none_or(|sent_at| now.saturating_duration_since(sent_at) >= ACK_HEARTBEAT_INTERVAL)
        {
            self.last_ack_sent_at = Some(now);
            return Some((frame_id, held_ms));
        }

        None
    }

    /// Clears a pending auto-ack mark when the outbound channel was full and could not queue it.
    fn clear_auto_ack_if(&mut self, frame_id: u16) {
        if self.last_acked_frame_id == Some(frame_id) {
            self.last_acked_frame_id = None;
        }
    }
}

/// Returns the current UNIX wall-clock timestamp in milliseconds, matching
/// `performance.timeOrigin + performance.now()` in the web client.
fn wall_clock_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

/// Formats a Selkies `CLIENT_FRAME_ACK <id> <held_ms> <sent_ms> <received>` control verb.
fn format_frame_ack(frame_id: u16, held_ms: f32, sent_ms: f64, received_bytes: u64) -> String {
    let clamped_held = if held_ms.is_finite() && held_ms > 0.0 {
        held_ms
    } else {
        0.0
    };
    format!("CLIENT_FRAME_ACK {frame_id} {clamped_held:.1} {sent_ms:.1} {received_bytes}")
}

/// How a session ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Ending {
    /// Without a word: the network, or a server that died.
    #[default]
    Broken,
    /// With the server's close.
    Closed { code: u16, reason: String },
    /// With the server's `KILL`, which says why.
    Killed(String),
}

impl Ending {
    /// Why there is no coming back, where there is none: the session was taken elsewhere or refused.
    #[must_use]
    pub fn for_good(&self) -> Option<String> {
        match self {
            Self::Killed(reason) => Some(reason.clone()),
            Self::Closed { code, reason } => {
                let taken = reason.to_ascii_lowercase().contains("superseded");
                (*code == 4001 || taken).then(|| reason.clone())
            }
            Self::Broken => None,
        }
    }
}

/// The number of the ping by whose echo a session knows that all before it was read; no other ping
/// has it.
const DRAIN_PING: u64 = 9_007_199_254_740_991;

/// Shared synchronization and telemetry state accessed by the handle and background tasks.
struct SessionShared {
    status: RwLock<ConnectionStatus>,
    gz_tx_enabled: AtomicBool,
    received_binary_bytes: AtomicU64,
    telemetry: Mutex<TelemetryTracker>,
    viewer_grants: Mutex<ViewerGrants>,
    /// Whether this is a viewer's, whose acknowledgements the server refuses one by one: a display is
    /// paced by its controller alone.
    watches: AtomicBool,
    /// [`ClientConfig::only_watches`].
    only_watches: Arc<AtomicBool>,
    frame_ack: Mutex<FrameAckState>,
    /// The still tile whose parts come.
    still_parts: Mutex<Joiner>,
    /// The room for the bytes of messages somebody here still has.
    room: Arc<Semaphore>,
    /// The room for the bytes of what the server said and nobody has heard.
    said: Arc<Semaphore>,
    /// Whether the link says when a frame arrived whole, which is then what is acknowledged.
    tells_arrivals: bool,
    ending: Mutex<Ending>,
    drained: Notify,
    /// What the server has not read of the camera, on a link that does not find that out itself.
    unread: Option<Mutex<Unread>>,
    shutdown_tx: watch::Sender<bool>,
}

impl SessionShared {
    fn set_status(&self, next: ConnectionStatus) -> bool {
        let mut guard = self.status.write();
        if *guard == next {
            return false;
        }
        *guard = next;
        true
    }
}

/// Background reader/writer task handles joined or aborted on session close.
struct TaskHandles {
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

/// Production Selkies WebSockets client implementing [`NativeTransport`].
pub struct WsTransport {
    shared: Arc<SessionShared>,
    outbound_tx: mpsc::Sender<OutboundCommand>,
    /// The camera's frames, which go once nothing else waits.
    camera_tx: mpsc::Sender<Bytes>,
    event_rx: AsyncMutex<mpsc::Receiver<TransportEvent>>,
    tasks: AsyncMutex<Option<TaskHandles>>,
    silent: Option<watch::Receiver<bool>>,
}

impl WsTransport {
    /// Connects to a Selkies WebSockets endpoint, performs capability negotiation, sends initial
    /// `SETTINGS` followed by `START_VIDEO` and `START_AUDIO`, and starts the background
    /// reader/writer I/O tasks.
    pub async fn connect(config: ClientConfig) -> Result<Self> {
        let link = Self::link(&config).await?;
        Self::over(link, &config).await
    }

    /// Opens the WebSocket alone, of which the server takes no display yet.
    pub(crate) async fn link(config: &ClientConfig) -> Result<Link> {
        if !crate::valid_display_id(&config.display_id) {
            return Err(ClientCoreError::Protocol(format!(
                "invalid display_id '{}'",
                config.display_id
            )));
        }

        let (socket, last) = open_socket(config, SOCKET_ROUTE).await?;
        Ok(Link::socket(socket, last))
    }

    /// Starts a session on an open `link`: capability negotiation, initial `SETTINGS`,
    /// `START_VIDEO` and `START_AUDIO`, and the background reader/writer tasks.
    pub async fn over(link: Link, config: &ClientConfig) -> Result<Self> {
        let Link {
            out: mut ws_sink,
            incoming: ws_reader,
            tells_arrivals,
            camera,
            silent,
            last,
        } = link;

        // Negotiate wire capabilities immediately after upgrade.
        for cap in [
            "_gz,1",
            "_ping,1",
            "_frag,1",
            "_stillparts,1",
            "_still,1",
            "_pad,1",
            SOUND_TAKEN,
        ] {
            ws_sink
                .send(Message::text(cap))
                .await
                .map_err(|e| ClientCoreError::Transport(format!("capability send failed: {e}")))?;
        }

        // Send initial SETTINGS,{...} payload.
        let initial_settings = build_initial_settings(config);
        let settings_json = serde_json::to_string(&Value::Object(initial_settings))
            .map_err(|e| ClientCoreError::Protocol(format!("serialize initial SETTINGS: {e}")))?;
        ws_sink
            .send(Message::text(format!("SETTINGS,{settings_json}")))
            .await
            .map_err(|e| {
                ClientCoreError::Transport(format!("initial SETTINGS send failed: {e}"))
            })?;

        // Immediately request video and audio pipelines just like the web client does on ready. The
        // sound is the primary's: the server has one switch for it over a WebSocket.
        let sound = config.hears().then_some("START_AUDIO");
        for verb in std::iter::once("START_VIDEO").chain(sound) {
            ws_sink.send(Message::text(verb)).await.map_err(|e| {
                ClientCoreError::Transport(format!("initial {verb} send failed: {e}"))
            })?;
        }

        let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_CHANNEL_CAPACITY);
        let (camera_tx, camera_rx) = mpsc::channel(CAMERA_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let shared = Arc::new(SessionShared {
            status: RwLock::new(ConnectionStatus::Connected),
            gz_tx_enabled: AtomicBool::new(false),
            received_binary_bytes: AtomicU64::new(0),
            telemetry: Mutex::new(TelemetryTracker::new()),
            viewer_grants: Mutex::new(ViewerGrants::default()),
            watches: AtomicBool::new(false),
            only_watches: Arc::clone(&config.only_watches),
            frame_ack: Mutex::new(FrameAckState::default()),
            still_parts: Mutex::default(),
            room: Arc::new(Semaphore::new(MOST_HELD)),
            said: Arc::new(Semaphore::new(MOST_SAID)),
            tells_arrivals,
            ending: Mutex::default(),
            drained: Notify::new(),
            unread: (camera != CameraWay::Told)
                .then(|| Mutex::new(Unread::new(camera == CameraWay::Among, Instant::now()))),
            shutdown_tx,
        });

        let _ = event_tx.try_send(TransportEvent::ConnectionChanged(
            ConnectionStatus::Connected,
        ));

        let (life, silent) = match last {
            Some(last) => {
                let (silence, silent) = watch::channel(false);
                (Some(SignOfLife::new(last, silence)), Some(silent))
            }
            None => (None, silent),
        };
        let writer = tokio::spawn(run_writer_task(
            ws_sink,
            (outbound_rx, camera_rx),
            event_tx.downgrade(),
            shutdown_rx.clone(),
            Arc::clone(&shared),
        ));
        let reader = tokio::spawn(run_reader_task(
            ws_reader,
            life,
            event_tx,
            outbound_tx.clone(),
            shutdown_rx,
            Arc::clone(&shared),
        ));

        Ok(Self {
            shared,
            outbound_tx,
            camera_tx,
            event_rx: AsyncMutex::new(event_rx),
            tasks: AsyncMutex::new(Some(TaskHandles { reader, writer })),
            silent,
        })
    }

    /// How the session ended, once it has.
    #[must_use]
    pub fn ending(&self) -> Ending {
        self.shared.ending.lock().clone()
    }

    /// Whether the path has gone silent, on a link that finds that out.
    #[must_use]
    pub fn silent(&self) -> Option<watch::Receiver<bool>> {
        self.silent.clone()
    }

    /// Returns whether the server acknowledged `_gz,1` for outbound control compression.
    #[must_use]
    pub fn gzip_tx_enabled(&self) -> bool {
        self.shared.gz_tx_enabled.load(Ordering::Acquire)
    }
}

impl Drop for WsTransport {
    fn drop(&mut self) {
        let _ = self.shared.shutdown_tx.send(true);
        if let Ok(mut guard) = self.tasks.try_lock()
            && let Some(handles) = guard.take()
        {
            handles.reader.abort();
            handles.writer.abort();
        }
    }
}

impl NativeTransport for WsTransport {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            kind: TransportKind::WebSockets,
            supports_still_overlay: true,
            supports_striped_jpeg: true,
            supports_microphone_uplink: true,
            supports_webcam_uplink: true,
            supports_control_gzip: true,
        }
    }

    fn status(&self) -> ConnectionStatus {
        *self.shared.status.read()
    }

    fn telemetry(&self) -> TelemetrySnapshot {
        self.shared.telemetry.lock().snapshot()
    }

    fn recv_event(&self) -> BoxFuture<'_, Option<TransportEvent>> {
        Box::pin(async move {
            let mut rx = self.event_rx.lock().await;
            rx.recv().await
        })
    }

    fn send_control(&self, text: String) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.outbound_tx
                .send(OutboundCommand::ControlText(text))
                .await
                .map_err(|_| ClientCoreError::Transport("WebSocket session is closed".to_owned()))
        })
    }

    fn send_settings(&self, settings: Map<String, Value>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let encoded = serde_json::to_string(&Value::Object(settings)).map_err(|e| {
                ClientCoreError::Protocol(format!("serialize SETTINGS failed: {e}"))
            })?;
            self.outbound_tx
                .send(OutboundCommand::ControlText(format!("SETTINGS,{encoded}")))
                .await
                .map_err(|_| ClientCoreError::Transport("WebSocket session is closed".to_owned()))
        })
    }

    fn send_frame_ack(&self, frame_id: u16, decode_ms: f32) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let held_ms = if decode_ms.is_finite() && decode_ms > 0.0 {
                decode_ms
            } else {
                0.0
            };
            self.shared.telemetry.lock().note_frame_acked(held_ms);
            let watches = self.shared.watches.load(Ordering::Relaxed);
            if watches || self.shared.frame_ack.lock().take_receipt_acked(frame_id) {
                if self.outbound_tx.is_closed() {
                    return Err(ClientCoreError::Transport(
                        "WebSocket session is closed".to_owned(),
                    ));
                }
                return Ok(());
            }
            let now = Instant::now();
            self.shared.frame_ack.lock().note_acked(frame_id, now);
            let sent_ms = wall_clock_ms();
            let received = self.shared.received_binary_bytes.load(Ordering::Relaxed);
            let ack = format_frame_ack(frame_id, held_ms, sent_ms, received);
            self.outbound_tx
                .send(OutboundCommand::RawText(ack))
                .await
                .map_err(|_| ClientCoreError::Transport("WebSocket session is closed".to_owned()))
        })
    }

    fn send_mic_opus(&self, opus_packet: Bytes) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if opus_packet.is_empty() {
                return Ok(());
            }
            let framed = encode_mic_opus_frame(&opus_packet);
            self.outbound_tx
                .send(OutboundCommand::Binary(framed))
                .await
                .map_err(|_| ClientCoreError::Transport("WebSocket session is closed".to_owned()))
        })
    }

    fn send_webcam_frame(
        &self,
        codec_byte: u8,
        flags: u8,
        payload: Bytes,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if payload.is_empty() {
                return Ok(());
            }
            let framed = encode_webcam_frame(codec_byte, flags, &payload);
            let framed = Bytes::from_owner(Framed {
                framed,
                _payload: payload,
            });
            self.camera_tx
                .send(framed)
                .await
                .map_err(|_| ClientCoreError::Transport("WebSocket session is closed".to_owned()))
        })
    }

    fn drained(&self, most: Duration) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let echoed = self.shared.drained.notified();
            let mut shutdown = self.shared.shutdown_tx.subscribe();
            let ping = OutboundCommand::RawText(format!("_sent,{DRAIN_PING}"));
            if *shutdown.borrow_and_update() || self.outbound_tx.send(ping).await.is_err() {
                return false;
            }
            tokio::select! {
                () = echoed => true,
                _ = shutdown.changed() => false,
                () = tokio::time::sleep(most) => false,
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.shared.set_status(ConnectionStatus::Disconnected);
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                self.outbound_tx.send(OutboundCommand::Close),
            )
            .await;
            let _ = self.shared.shutdown_tx.send(true);
            let handles = self.tasks.lock().await.take();
            if let Some(TaskHandles {
                mut reader,
                mut writer,
            }) = handles
            {
                let both = async {
                    let _ = (&mut writer).await;
                    let _ = (&mut reader).await;
                };
                // A server that neither reads nor closes would keep them, and its connection.
                if tokio::time::timeout(Duration::from_secs(1), both)
                    .await
                    .is_err()
                {
                    writer.abort();
                    reader.abort();
                }
            }
            Ok(())
        })
    }
}

/// Where a WebSockets session's socket is.
const SOCKET_ROUTE: &str = "/api/websockets";

/// Opens a WebSocket to `route` of the server `config` names, with its credentials and its TLS trust.
pub(crate) async fn open_socket(
    config: &ClientConfig,
    route: &str,
) -> Result<(Socket, Arc<LastByte>)> {
    match &config.auth {
        AuthConfig::Token { token } if !token.is_empty() => {
            open_socket_as(config, route, &token_protocol(token)).await
        }
        _ => open_socket_as(config, route, SELKIES_SUBPROTOCOL).await,
    }
}

/// `uri` with who this client is in its query ([`ClientConfig::introduction`]).
fn introduced(uri: &str, config: &ClientConfig) -> String {
    let Ok(mut url) = Url::parse(uri) else {
        return uri.to_owned();
    };
    url.query_pairs_mut().extend_pairs(config.introduction());
    url.into()
}

/// [`open_socket`] with `protocols` for the subprotocols, a session token none of its own accord.
pub(crate) async fn open_socket_as(
    config: &ClientConfig,
    route: &str,
    protocols: &str,
) -> Result<(Socket, Arc<LastByte>)> {
    let mut normalized = normalize_ws_endpoint(&config.endpoint)?;
    if route == SOCKET_ROUTE {
        normalized.uri = introduced(&normalized.uri, config);
    } else {
        normalized.uri = normalized.uri.replacen(SOCKET_ROUTE, route, 1);
    }
    let limits = Limits::default().max_payload_len(Some(MAX_INFLATED_BYTES));

    let protocol = HeaderValue::from_str(protocols)
        .map_err(|e| ClientCoreError::Auth(format!("invalid session token: {e}")))?;
    let mut builder = ClientBuilder::new()
        .uri(&normalized.uri)
        .map_err(|e| ClientCoreError::InvalidUrl(format!("invalid WebSocket URI: {e}")))?
        .limits(limits)
        .add_header(SEC_WEBSOCKET_PROTOCOL, protocol)
        .map_err(|e| ClientCoreError::Transport(format!("failed to set subprotocol: {e}")))?;

    if let AuthConfig::Basic { username, password } = &config.auth {
        let encoded = BASE64_STANDARD.encode(format!("{username}:{password}"));
        let header_val = HeaderValue::from_str(&format!("Basic {encoded}"))
            .map_err(|e| ClientCoreError::Auth(format!("invalid Basic auth header value: {e}")))?;
        builder = builder
            .add_header(AUTHORIZATION, header_val)
            .map_err(|e| ClientCoreError::Transport(format!("failed to set Authorization: {e}")))?;
    }
    let cookies = config.cookies();
    if !cookies.is_empty() {
        let header_val = HeaderValue::from_str(&cookies).map_err(|e| {
            ClientCoreError::Auth(format!("invalid session Cookie header value: {e}"))
        })?;
        builder = builder
            .add_header(COOKIE, header_val)
            .map_err(|e| ClientCoreError::Transport(format!("failed to set Cookie header: {e}")))?;
    }
    connect_as(config, &normalized, builder).await
}

/// Opens a WebSocket of messages up to `most` bytes at `path_and_query` of the origin `config`
/// names, which speaks no protocol of Selkies' own, as the one of a SealSkin room does. It carries
/// the cookies of `config` and none of its other credentials.
///
/// # Errors
///
/// As a session's own socket that does not open.
pub async fn open_beside(
    config: &ClientConfig,
    path_and_query: &str,
    most: usize,
) -> Result<Socket> {
    let mut normalized = normalize_ws_endpoint(&config.endpoint)?;
    let mut url = Url::parse(&normalized.uri)
        .map_err(|e| ClientCoreError::InvalidUrl(format!("not an address: {e}")))?;
    let (path, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    url.set_path(path);
    url.set_query((!query.is_empty()).then_some(query));
    normalized.uri = url.into();
    let mut builder = ClientBuilder::new()
        .uri(&normalized.uri)
        .map_err(|e| ClientCoreError::InvalidUrl(format!("invalid WebSocket URI: {e}")))?
        .limits(Limits::default().max_payload_len(Some(most)));
    let cookies = config.cookies();
    if !cookies.is_empty() {
        let cookies = HeaderValue::from_str(&cookies)
            .map_err(|e| ClientCoreError::Auth(format!("invalid Cookie header value: {e}")))?;
        builder = builder
            .add_header(COOKIE, cookies)
            .map_err(|e| ClientCoreError::Transport(format!("failed to set Cookie header: {e}")))?;
    }
    Ok(connect_as(config, &normalized, builder).await?.0)
}

/// Makes the connection that `builder` asks for a WebSocket on, as far as `config` reaches and with
/// the certificates it trusts.
async fn connect_as(
    config: &ClientConfig,
    normalized: &NormalizedWsEndpoint,
    builder: ClientBuilder<'_>,
) -> Result<(Socket, Arc<LastByte>)> {
    let connector = if normalized.is_tls {
        let policy = config.effective_tls_policy();
        let tls_cfg = build_rustls_client_config(&policy, &normalized.host_key)?;
        Connector::Rustls(tokio_rustls::TlsConnector::from(tls_cfg))
    } else {
        Connector::Plain
    };
    let failed = |err| map_ws_connect_error(err, &normalized.uri);
    let (host, port) = host_and_port(&normalized.uri)?;
    let places = config.reach.look_up(&host, port).await;
    let places = places.map_err(|err| match err.kind() {
        std::io::ErrorKind::PermissionDenied => ClientCoreError::Transport(err.to_string()),
        _ => failed(tokio_websockets::Error::CannotResolveHost),
    })?;
    let stream = TcpStream::connect(places.as_slice()).await;
    let stream = stream.map_err(|err| failed(err.into()))?;
    // A key or a motion of the pointer goes out at once, not once the server has answered the last
    let _ = stream.set_nodelay(true);
    let stream = Noted::new(stream);
    let last = stream.last();
    let stream = connector.wrap(&host, stream).await.map_err(failed)?;
    let (socket, _response) = builder.connect_on(stream).await.map_err(failed)?;
    Ok((socket, last))
}

/// Where a WebSocket's address leads, an IPv6 address without its brackets.
fn host_and_port(uri: &str) -> Result<(String, u16)> {
    let invalid = || ClientCoreError::InvalidUrl(format!("no host in {uri:?}"));
    let url = url::Url::parse(uri).map_err(|_| invalid())?;
    let host = url.host_str().ok_or_else(invalid)?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = url.port_or_known_default().ok_or_else(invalid)?;
    Ok((host.to_owned(), port))
}

/// What an error in opening a socket to `uri` says of the address, if anything.
fn why_unreached(err: &tokio_websockets::Error, uri: &str) -> Option<Unreached> {
    use std::io::ErrorKind;

    use tokio_websockets::Error;
    use tokio_websockets::upgrade::Error as Upgrade;

    let tls = |err: &rustls::Error| {
        matches!(err, rustls::Error::InvalidMessage(_)).then_some(Unreached::SpeaksNoTls)
    };
    match err {
        Error::CannotResolveHost => Some(Unreached::NameNotFound),
        Error::Upgrade(Upgrade::DidNotSwitchProtocols(401 | 403 | 500..)) => None,
        Error::Upgrade(Upgrade::Parsing(_)) => Some(Unreached::SpeaksNoHttp),
        Error::Upgrade(_) => Some(Unreached::NotSelkies),
        Error::Rustls(err) => tls(err),
        Error::Io(err) => match err.kind() {
            ErrorKind::ConnectionRefused => Some(Unreached::Refused),
            ErrorKind::TimedOut | ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
                Some(Unreached::NoAnswer)
            }
            // Many a port for HTTPS hangs up on a request in the clear, with no word
            ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset if uri.starts_with("ws://") => {
                Some(Unreached::SpeaksNoHttp)
            }
            _ => err.get_ref()?.downcast_ref().and_then(tls),
        },
        _ => None,
    }
}

/// Maps `tokio-websockets` connection errors into typed [`ClientCoreError`] variants.
fn map_ws_connect_error(err: tokio_websockets::Error, uri: &str) -> ClientCoreError {
    if let Some(untrusted) = UntrustedCertificate::behind(&err) {
        return untrusted.into();
    }
    if let Some(why) = why_unreached(&err, uri) {
        let detail = err.to_string();
        return ClientCoreError::Unreached { why, detail };
    }
    match err {
        tokio_websockets::Error::Rustls(e) => ClientCoreError::Tls(e.to_string()),
        tokio_websockets::Error::InvalidDNSName(e) => ClientCoreError::Tls(e.to_string()),
        tokio_websockets::Error::Upgrade(
            tokio_websockets::upgrade::Error::DidNotSwitchProtocols(code @ (401 | 403)),
        ) => ClientCoreError::Auth(format!(
            "server rejected WebSocket upgrade with HTTP {code}"
        )),
        tokio_websockets::Error::Io(io_err) => {
            let is_tls = io_err
                .get_ref()
                .is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some());
            if is_tls {
                ClientCoreError::Tls(io_err.to_string())
            } else {
                ClientCoreError::Transport(io_err.to_string())
            }
        }
        other => ClientCoreError::Transport(other.to_string()),
    }
}

/// Tells the server that the client goes, and closes the link where that still went out: one that
/// has failed takes nothing after.
async fn goodbye(ws_sink: &mut LinkOut) {
    let goes = Message::close(Some(CloseCode::NORMAL_CLOSURE), "client closing");
    if ws_sink.send(goes).await.is_ok() {
        let _ = ws_sink.close().await;
    }
}

/// Sends a frame of the camera, and ahead of it the ping that tells how long it will wait.
async fn send_camera(
    ws_sink: &mut LinkOut,
    frame: Bytes,
    shared: &SessionShared,
    event_tx: &mpsc::WeakSender<TransportEvent>,
) -> std::result::Result<(), LinkError> {
    if let Some(unread) = &shared.unread {
        let calls = unread.lock().writes(frame.len(), Instant::now());
        if let Some(event_tx) = event_tx.upgrade() {
            tell_bitrate(calls.bitrate, &event_tx);
        }
        if let Some(number) = calls.ping {
            let ping = Message::text(format!("_sent,{number}"));
            ws_sink.send(ping).await?;
        }
    }
    ws_sink.send(Message::binary(frame)).await
}

/// Tells the camera's owner what the way has room for.
fn tell_bitrate(bitrate: Option<u32>, event_tx: &mpsc::Sender<TransportEvent>) {
    if let Some(bitrate) = bitrate {
        debug!("room for {bitrate} bits a second of the camera");
        let told = TransportEvent::ControlText(format!("WEBCAM_BITRATE {bitrate}").into());
        // One that finds no place is followed by the next.
        let _ = event_tx.try_send(told);
    }
}

/// Writes until the link takes nothing more. The session's events end with what reads them off the
/// link, by which its end is known, so this keeps them open no longer.
async fn run_writer_task(
    mut ws_sink: LinkOut,
    (mut outbound_rx, mut camera_rx): (mpsc::Receiver<OutboundCommand>, mpsc::Receiver<Bytes>),
    event_tx: mpsc::WeakSender<TransportEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
    shared: Arc<SessionShared>,
) {
    loop {
        let cmd = tokio::select! {
            biased;
            cmd = outbound_rx.recv() => match cmd {
                Some(cmd) => cmd,
                None => break,
            },
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            Some(frame) = camera_rx.recv() => {
                let sent = send_camera(&mut ws_sink, frame, &shared, &event_tx).await;
                if let Err(e) = sent {
                    debug!("ws-client writer send failed: {e}");
                    let _ = shared.shutdown_tx.send(true);
                    break;
                }
                continue;
            }
        };

        let message = match cmd {
            OutboundCommand::ControlText(text) => {
                if should_gzip_control(&text, shared.gz_tx_enabled.load(Ordering::Acquire)) {
                    match encode_gzip_control_frame(&text) {
                        Ok(gz) => Message::binary(gz),
                        Err(e) => {
                            warn!("ws-client gzip control encode fallback: {e}");
                            Message::text(text)
                        }
                    }
                } else {
                    Message::text(text)
                }
            }
            OutboundCommand::RawText(text) => Message::text(text),
            OutboundCommand::Binary(bytes) => Message::binary(bytes),
            OutboundCommand::Ping => Message::ping(Bytes::new()),
            OutboundCommand::Close => {
                goodbye(&mut ws_sink).await;
                break;
            }
        };

        if let Err(e) = ws_sink.send(message).await {
            debug!("ws-client writer send failed: {e}");
            let _ = shared.shutdown_tx.send(true);
            break;
        }
    }
}

async fn run_reader_task(
    mut ws_reader: LinkIn,
    mut life: Option<SignOfLife>,
    event_tx: mpsc::Sender<TransportEvent>,
    outbound_tx: mpsc::Sender<OutboundCommand>,
    mut shutdown_rx: watch::Receiver<bool>,
    shared: Arc<SessionShared>,
) {
    let mut audio_red = AudioRedExtractor::new();
    let mut piece_reassembler = PieceReassembler::new();
    let mut clipboard = ClipboardReceiver::default();
    let mut telemetry_tick = tokio::time::interval(TELEMETRY_PUBLISH_INTERVAL);
    telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Consume the immediate first tick so snapshots publish on steady intervals.
    telemetry_tick.tick().await;

    let mut auto_ack_tick = tokio::time::interval(AUTO_ACK_TICK_INTERVAL);
    auto_ack_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    auto_ack_tick.tick().await;

    let mut terminal_status = ConnectionStatus::Disconnected;
    let mut pings = 0;

    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = telemetry_tick.tick() => {
                pings = 0;
                let snap = shared.telemetry.lock().snapshot();
                let _ = event_tx.try_send(TransportEvent::Telemetry(snap));
                if life.as_mut().is_some_and(|life| life.look(Instant::now())) {
                    let _ = outbound_tx.try_send(OutboundCommand::Ping);
                }
            }
            _ = auto_ack_tick.tick(), if !shared.watches.load(Ordering::Relaxed) => {
                // Not within the `if let`, which would hold the lock that its body takes again.
                let due = shared.frame_ack.lock().poll_auto_ack(Instant::now());
                if let Some((frame_id, held_ms)) = due {
                    let sent_ms = wall_clock_ms();
                    let received = shared.received_binary_bytes.load(Ordering::Relaxed);
                    let ack = format_frame_ack(frame_id, held_ms, sent_ms, received);
                    if outbound_tx.try_send(OutboundCommand::RawText(ack)).is_err() {
                        shared.frame_ack.lock().clear_auto_ack_if(frame_id);
                    }
                }
            }
            frame = ws_reader.next() => {
                match frame {
                    Some(Ok(Incoming::Arrived { data, newest })) => {
                        shared
                            .received_binary_bytes
                            .fetch_add(data.len() as u64, Ordering::Relaxed);
                        if newest {
                            ack_arrival(&data, &shared, &outbound_tx);
                        }
                    }
                    Some(Ok(Incoming::Message(msg))) => {
                        if msg.is_close() {
                            let said = msg.as_close().map(|(code, reason)| Ending::Closed {
                                code: code.into(),
                                reason: reason.to_owned(),
                            });
                            *shared.ending.lock() = said.unwrap_or_default();
                            terminal_status = ConnectionStatus::Disconnected;
                            break;
                        }
                        if msg.is_ping() {
                            pings += 1;
                            if pings > MOST_PINGS {
                                warn!("ws-client leaves a server that does nothing but ping");
                                terminal_status = ConnectionStatus::Failed;
                                let _ = shared.shutdown_tx.send(true);
                                break;
                            }
                            continue;
                        }
                        if msg.is_pong() {
                            let payload = msg.as_payload();
                            if payload.len() == 8 {
                                let seq = u64::from_be_bytes([
                                    payload[0], payload[1], payload[2], payload[3],
                                    payload[4], payload[5], payload[6], payload[7],
                                ]);
                                shared.telemetry.lock().note_pong_received(seq);
                            }
                            continue;
                        }
                        if let Some(text) = msg.as_text() {
                            let keep_open = handle_control_text(
                                text,
                                &shared,
                                &event_tx,
                                &outbound_tx,
                                &mut clipboard,
                            )
                            .await;
                            if !keep_open {
                                terminal_status = ConnectionStatus::Failed;
                                let _ = shared.shutdown_tx.send(true);
                                break;
                            }
                        } else if msg.is_binary() {
                            let bytes = Bytes::from(msg.into_payload());
                            if !shared.tells_arrivals {
                                shared
                                    .received_binary_bytes
                                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                            }
                            if bytes.first().copied() == Some(OPCODE_PADDING) {
                                continue;
                            }

                            let whole = if bytes.first().copied() == Some(OPCODE_PIECE) {
                                match piece_reassembler.push(&bytes) {
                                    Ok(res) => {
                                        if (res.pacing.audio_starves || res.pacing.path_narrowed)
                                            && matches!(
                                                event_tx.try_send(TransportEvent::PacingHint(
                                                    res.pacing
                                                )),
                                                Err(mpsc::error::TrySendError::Closed(_))
                                            )
                                        {
                                            terminal_status = ConnectionStatus::Failed;
                                            let _ = shared.shutdown_tx.send(true);
                                            break;
                                        }
                                        let Some(completed) = res.completed else {
                                            continue;
                                        };
                                        if completed.first().copied() == Some(OPCODE_PIECE) {
                                            warn!("ws-client dropping nested 0x09 piece frame");
                                            continue;
                                        }
                                        completed
                                    }
                                    Err(e) => {
                                        warn!("ws-client dropping malformed 0x09 piece: {e}");
                                        continue;
                                    }
                                }
                            } else {
                                bytes
                            };

                            let keep_open = dispatch_binary_frame(
                                whole,
                                &shared,
                                &event_tx,
                                &outbound_tx,
                                &mut audio_red,
                                &mut clipboard,
                            )
                            .await;
                            if !keep_open {
                                terminal_status = ConnectionStatus::Failed;
                                let _ = shared.shutdown_tx.send(true);
                                break;
                            }
                        }
                    }
                    Some(Err(e)) => {
                        debug!("ws-client reader error: {e}");
                        terminal_status = if *shutdown_rx.borrow() {
                            ConnectionStatus::Disconnected
                        } else {
                            ConnectionStatus::Failed
                        };
                        let _ = shared.shutdown_tx.send(true);
                        break;
                    }
                    None => {
                        terminal_status = ConnectionStatus::Disconnected;
                        let _ = shared.shutdown_tx.send(true);
                        break;
                    }
                }
            }
        }
    }

    if shared.set_status(terminal_status) {
        let _ = event_tx.try_send(TransportEvent::ConnectionChanged(terminal_status));
    }
}

/// Non-blocking enqueue for media events so a slow downstream consumer can never stall the
/// WebSocket reader loop or block `_ping`/`CLIENT_FRAME_ACK` responses.
fn try_send_media_event(
    event_tx: &mpsc::Sender<TransportEvent>,
    event: TransportEvent,
    kind: &'static str,
) -> bool {
    match event_tx.try_send(event) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            debug!("ws-client event queue full; dropping {kind}");
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Acknowledges a video frame as it is received, which the server times its path by.
fn ack_receipt(frame_id: u16, shared: &SessionShared, outbound_tx: &mpsc::Sender<OutboundCommand>) {
    if shared.watches.load(Ordering::Relaxed) {
        return;
    }
    let now = Instant::now();
    shared.frame_ack.lock().note_received(frame_id, now);
    let received = shared.received_binary_bytes.load(Ordering::Relaxed);
    let ack = format_frame_ack(frame_id, 0.0, wall_clock_ms(), received);
    if outbound_tx.try_send(OutboundCommand::RawText(ack)).is_ok() {
        shared.frame_ack.lock().note_receipt_acked(frame_id, now);
    }
}

/// Acknowledges the newest message to arrive, ahead of its turn, where it is a picture.
fn ack_arrival(data: &[u8], shared: &SessionShared, outbound_tx: &mpsc::Sender<OutboundCommand>) {
    match data {
        [OPCODE_VIDEO, _, high, low, ..] => {
            ack_receipt(u16::from_be_bytes([*high, *low]), shared, outbound_tx);
        }
        [OPCODE_JPEG, _, high, low, ..] => {
            let frame_id = u16::from_be_bytes([*high, *low]);
            let now = Instant::now();
            shared.frame_ack.lock().note_received(frame_id, now);
        }
        _ => {}
    }
}

/// A message that takes its room for as long as somebody has a part of it.
struct Held {
    message: Bytes,
    _room: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        &self.message
    }
}

/// How much room a message takes, which is never more than there is.
fn room_of(message: &Bytes) -> u32 {
    u32::try_from(message.len().min(MOST_HELD)).unwrap_or(u32::MAX)
}

async fn dispatch_binary_frame(
    frame: Bytes,
    shared: &Arc<SessionShared>,
    event_tx: &mpsc::Sender<TransportEvent>,
    outbound_tx: &mpsc::Sender<OutboundCommand>,
    audio_red: &mut AudioRedExtractor,
    clipboard: &mut ClipboardReceiver,
) -> bool {
    let raw_len = frame.len();
    let room = Arc::clone(&shared.room);
    let held = |message, room| {
        Bytes::from_owner(Held {
            message,
            _room: room,
        })
    };
    if frame.first() == Some(&OPCODE_STILL) {
        let Ok(room) = room.acquire_many_owned(room_of(&frame)).await else {
            return false;
        };
        let frame = held(frame, room);
        let taken = shared.still_parts.lock().take(&frame);
        return match taken {
            // One left out would leave a stale part of the picture standing.
            Ok(Some(update)) => {
                let event = TransportEvent::StillUpdate(update);
                event_tx.send(event).await.is_ok()
            }
            Ok(None) => true,
            Err(e) => {
                warn!("ws-client dropping a malformed still update: {e}");
                true
            }
        };
    }
    // Without room a picture or a sound is let go, as with a full queue: it is answered all the same.
    let (frame, has_room) = match room.try_acquire_many_owned(room_of(&frame)) {
        Ok(room) => (held(frame, room), true),
        Err(_) => (frame, false),
    };
    let tell = |event, kind| {
        if has_room {
            return try_send_media_event(event_tx, event, kind);
        }
        debug!("ws-client has no room; dropping {kind}");
        true
    };
    match parse_binary_frame(frame, audio_red) {
        Ok(ParsedBinaryFrame::Audio(packets)) => {
            if !packets.is_empty() {
                shared.telemetry.lock().note_audio_bytes(raw_len);
            }
            for pkt in packets {
                if !tell(TransportEvent::AudioPacket(pkt), "audio packet") {
                    return false;
                }
            }
            true
        }
        Ok(ParsedBinaryFrame::JpegStripe(stripe)) => {
            if !shared.tells_arrivals {
                let now = Instant::now();
                shared.frame_ack.lock().note_received(stripe.frame_id, now);
            }
            shared
                .telemetry
                .lock()
                .note_video_frame(stripe.frame_id, raw_len, None, None);
            tell(TransportEvent::JpegStripe(stripe), "jpeg stripe")
        }
        Ok(ParsedBinaryFrame::VideoFrame(video)) => {
            let frame_id = video.frame_id;
            shared.telemetry.lock().note_video_frame(
                frame_id,
                raw_len,
                Some(u32::from(video.width)),
                Some(u32::from(video.height)),
            );
            if !shared.tells_arrivals {
                ack_receipt(frame_id, shared, outbound_tx);
            }
            tell(TransportEvent::VideoFrame(video), "video frame")
        }
        Ok(ParsedBinaryFrame::GzipControl(text)) => {
            handle_control_text(&text, shared, event_tx, outbound_tx, clipboard).await
        }
        Ok(ParsedBinaryFrame::Still(_))
        | Ok(ParsedBinaryFrame::Padding(_))
        | Ok(ParsedBinaryFrame::MicOpus(_))
        | Ok(ParsedBinaryFrame::Webcam { .. })
        | Ok(ParsedBinaryFrame::Piece(_)) => true,
        Err(e) => {
            warn!("ws-client dropping malformed binary frame: {e}");
            true
        }
    }
}

async fn handle_control_text(
    text: &str,
    shared: &Arc<SessionShared>,
    event_tx: &mpsc::Sender<TransportEvent>,
    outbound_tx: &mpsc::Sender<OutboundCommand>,
    clipboard: &mut ClipboardReceiver,
) -> bool {
    if !is_readable(text) {
        warn!("ws-client drops a message of {} bytes", text.len());
        return true;
    }
    // Never refused, as nothing closes it
    let room = async |bytes: usize| {
        let bytes = u32::try_from(bytes.min(MOST_SAID)).unwrap_or(u32::MAX);
        let room = Arc::clone(&shared.said).acquire_many_owned(bytes);
        room.await.ok()
    };
    match parse_server_control(text) {
        ServerControlAction::EnableGzipTx => {
            shared.gz_tx_enabled.store(true, Ordering::Release);
            true
        }
        ServerControlAction::ReplyPong(reply) => {
            // Where the queue is full, the server does not read what it asks for.
            if reply.len() <= LONGEST_PONG {
                let _ = outbound_tx.try_send(OutboundCommand::RawText(reply));
            }
            true
        }
        ServerControlAction::SentEcho(DRAIN_PING) => {
            shared.drained.notify_waiters();
            true
        }
        ServerControlAction::SentEcho(seq) => {
            let unread = shared.unread.as_ref();
            let (taken, bitrate) = unread
                .map(|unread| unread.lock().echoed(seq, Instant::now()))
                .unwrap_or_default();
            tell_bitrate(bitrate, event_tx);
            if !taken {
                shared.telemetry.lock().note_pong_received(seq);
            }
            true
        }
        ServerControlAction::PongReceived(maybe_seq) => {
            if let Some(seq) = maybe_seq {
                shared.telemetry.lock().note_pong_received(seq);
            }
            true
        }
        ServerControlAction::ServerSettings(map) => {
            let map = Counted::new(map, room(READ_JSON * text.len()).await);
            event_tx
                .send(TransportEvent::ServerSettings(map))
                .await
                .is_ok()
        }
        ServerControlAction::RoleChanged {
            role,
            pad_grant,
            limited,
        } => {
            if limited && !shared.only_watches.swap(true, Ordering::Relaxed) {
                let _ = event_tx.send(TransportEvent::OnlyWatches).await;
            }
            let watches = role == SessionRole::Viewer;
            shared.watches.store(watches, Ordering::Relaxed);
            if event_tx
                .send(TransportEvent::RoleChanged(role))
                .await
                .is_err()
            {
                return false;
            }
            if let Some(pad) = pad_grant {
                let updated = {
                    let mut grants = shared.viewer_grants.lock();
                    grants.pad = pad;
                    *grants
                };
                if event_tx
                    .send(TransportEvent::ViewerGrantsChanged(updated))
                    .await
                    .is_err()
                {
                    return false;
                }
            }
            true
        }
        ServerControlAction::ViewerGrantsChanged { input, pad } => {
            let updated = {
                let mut grants = shared.viewer_grants.lock();
                if let Some(v) = input {
                    grants.input = v;
                }
                if let Some(v) = pad {
                    grants.pad = v;
                }
                *grants
            };
            event_tx
                .send(TransportEvent::ViewerGrantsChanged(updated))
                .await
                .is_ok()
        }
        ServerControlAction::CursorUpdate(payload) => {
            let payload = Counted::new(payload, room(text.len()).await);
            event_tx
                .send(TransportEvent::CursorUpdate(payload))
                .await
                .is_ok()
        }
        ServerControlAction::Clipboard => match clipboard.feed_verb(text) {
            Ok(Some(copy)) => event_tx.send(TransportEvent::Clipboard(copy)).await.is_ok(),
            Ok(None) => true,
            Err(e) => {
                warn!("ws-client drops what was copied: {e}");
                true
            }
        },
        ServerControlAction::GamepadRumble {
            slot,
            strong,
            weak,
            duration_ms,
        } => event_tx
            .send(TransportEvent::GamepadRumble {
                slot,
                strong,
                weak,
                duration_ms,
            })
            .await
            .is_ok(),
        ServerControlAction::StreamResolution {
            width, height, raw, ..
        } => {
            shared.telemetry.lock().set_resolution(width, height);
            let raw = Counted::new(raw, room(text.len()).await);
            event_tx
                .send(TransportEvent::ControlText(raw))
                .await
                .is_ok()
        }
        ServerControlAction::ServerKill(reason) => {
            *shared.ending.lock() = Ending::Killed(reason.clone());
            let _ = event_tx.send(TransportEvent::Notice(reason)).await;
            false
        }
        ServerControlAction::ControlText(raw) => {
            if raw.starts_with("PIPELINE_RESETTING ") {
                // The frames are numbered from the start again, and one that has the number of an
                // old one is no repetition of it.
                *shared.frame_ack.lock() = FrameAckState::default();
            }
            if raw.starts_with('{')
                && let Some(rtt) = round_trip_of(&raw)
            {
                shared.telemetry.lock().record_rtt_ms(rtt as f32);
            }
            let raw = Counted::new(raw, room(text.len()).await);
            event_tx
                .send(TransportEvent::ControlText(raw))
                .await
                .is_ok()
        }
    }
}

/// The round trip a message tells of, in milliseconds: the server's figures have it over WebSockets
/// and WebTransport, and over WebRTC its `latency_measurement` does, which is the time one way.
fn round_trip_of(message: &str) -> Option<f64> {
    if !message.contains("stream_stats") && !message.contains("latency_measurement") {
        return None;
    }
    let message = serde_json::from_str::<Value>(message).ok()?;
    match message.get("type")?.as_str()? {
        "stream_stats" => message.pointer("/stats/rtt_ms")?.as_f64(),
        "latency_measurement" => Some(message.get("latency_ms")?.as_f64()? * 2.0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use tokio_websockets::ServerBuilder;

    use super::*;
    use crate::link::LinkError;
    use crate::tls::{aws_lc_provider, sha256_fingerprint};
    use crate::types::{
        DisplayPosition, EncodedVideoFrame, MemoryPinStore, PathPacingHint, StillTileUpdate,
        TlsPinStore, TlsPolicy, VideoCodec,
    };
    use crate::ws::protocol::{
        LONGEST_CONTROL_TEXT, PIECE_NARROWED, PIECE_STARVES, encode_audio_red_frame,
        encode_jpeg_stripe, encode_padding_frame, encode_pieces, encode_still_update,
        encode_video_frame, parse_gzip_control_frame, parse_mic_opus_frame, parse_webcam_frame,
    };

    #[test]
    fn the_round_trip_is_read_from_what_each_transport_tells() {
        let told = [
            (
                r#"{"type":"stream_stats","stats":{"rtt_ms":24.5}}"#,
                Some(24.5),
            ),
            (
                r#"{"latency_ms":10.25,"type":"latency_measurement"}"#,
                Some(20.5),
            ),
            (r#"{"type":"stream_stats","stats":{"fps":60}}"#, None),
            (r#"{"type":"notice","text":"stream_stats"}"#, None),
            (r#"{"type":"latency_measurement"}"#, None),
            ("latency_measurement", None),
        ];
        for (message, trip) in told {
            assert_eq!(round_trip_of(message), trip, "{message}");
        }
    }

    /// A session whose server is `says`, once the client's first messages are read.
    async fn session_with<F>(
        says: impl FnOnce(tokio_websockets::WebSocketStream<TcpStream>) -> F,
    ) -> (WsTransport, F::Output)
    where
        F: Future,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let address = listener.local_addr().expect("its address");
        let config = ClientConfig::new(format!("http://{address}"));
        let server = async {
            let (tcp, _) = listener.accept().await.expect("a client");
            let (_, socket) = ServerBuilder::new().accept(tcp).await.expect("upgraded");
            says(socket).await
        };
        let (client, said) = tokio::join!(WsTransport::connect(config), server);
        (client.expect("a session"), said)
    }

    #[tokio::test]
    async fn a_session_a_server_on_the_internet_named_is_not_opened_at_home() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        listener.set_nonblocking(true).expect("nonblocking");
        let address = listener.local_addr().expect("its address");
        let mut config = ClientConfig::new(format!("http://{address}"));
        config.reach = crate::reach::Reach::Abroad;
        let opened = WsTransport::connect(config);
        let opened = tokio::time::timeout(Duration::from_secs(5), opened).await;
        let why = opened.expect("at once").err().expect("refused");
        assert!(why.to_string().contains("this device"), "{why}");
        let nobody = listener.accept().expect_err("nobody came");
        assert_eq!(nobody.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[tokio::test]
    async fn a_session_ends_with_its_server_where_nothing_is_said() {
        let (client, socket) = session_with(async |socket| socket).await;
        drop(socket);
        let events = async { while client.recv_event().await.is_some() {} };
        let ended = tokio::time::timeout(Duration::from_secs(5), events).await;
        ended.expect("whoever listens hears of the end");
    }

    #[tokio::test]
    async fn a_session_that_was_closed_is_not_kept_by_its_server() {
        let (client, mut socket) = session_with(async |socket| socket).await;
        let serving = tokio::spawn(async move {
            // It reads no close, and goes on.
            while socket.send(Message::text("still here")).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        client.close().await.expect("closed");
        let gone = tokio::time::timeout(Duration::from_secs(4), serving).await;
        gone.expect("the connection ends").expect("a server");
    }

    #[tokio::test]
    async fn a_ping_is_answered_with_its_number_and_never_at_length() {
        let (client, pongs) = session_with(async |mut socket| {
            let long = "A".repeat(LONGEST_PONG);
            for ping in [format!("_ping,{long}"), "_ping,77".to_owned()] {
                socket.send(Message::text(ping)).await.expect("sent");
            }
            let mut pongs = Vec::new();
            while pongs.last().is_none_or(|pong| pong != "_pong,77") {
                let said = socket.next().await.expect("open").expect("a message");
                pongs.extend(
                    said.as_text()
                        .filter(|s| s.starts_with("_pong"))
                        .map(str::to_owned),
                );
            }
            pongs
        })
        .await;
        assert_eq!(pongs, ["_pong,77"]);
        let _ = client.close().await;
    }

    #[tokio::test]
    async fn a_long_text_that_is_no_copy_is_dropped() {
        let (client, _socket) = session_with(async |mut socket| {
            let pad = " ".repeat(LONGEST_CONTROL_TEXT);
            let long = format!(r#"{{"type":"server_settings","settings":{{}}{pad}}}"#);
            let short = r#"{"type":"server_settings","settings":{"encoder":{"value":"x"}}}"#;
            for text in [long, short.to_owned()] {
                socket.send(Message::text(text)).await.expect("sent");
            }
            socket
        })
        .await;
        let settings = loop {
            let event = client.recv_event().await.expect("open");
            if let TransportEvent::ServerSettings(settings) = event {
                break settings;
            }
        };
        assert!(
            settings.contains_key("encoder"),
            "the short one is the first"
        );
        assert!(is_readable(&format!(
            "clipboard,{}",
            "A".repeat(LONGEST_CONTROL_TEXT)
        )));
        let _ = client.close().await;
    }

    #[tokio::test]
    async fn a_server_that_says_more_than_is_heard_waits_and_nothing_is_lost() {
        const LONG: usize = 100;
        let (began, mut begun) = tokio::sync::oneshot::channel();
        let (client, _socket) = session_with(async |mut socket| {
            // Not waited for: it goes on once this end hears
            Some(tokio::spawn(async move {
                let pad = " ".repeat(LONGEST_CONTROL_TEXT - 32);
                for n in 0..LONG {
                    let text = Message::text(format!("media,{{\"n\":{n}}}{pad}"));
                    socket.send(text).await.expect("sent");
                }
                let _ = began.send(());
                let _ = socket.next().await;
            }))
        })
        .await;
        let waits = tokio::time::timeout(Duration::from_secs(1), &mut begun).await;
        assert!(waits.is_err(), "all of it was taken in unheard");
        for n in 0..LONG {
            let text = loop {
                if let TransportEvent::ControlText(text) = client.recv_event().await.expect("open")
                    && text.starts_with("media,")
                {
                    break text;
                }
            };
            assert!(text.starts_with(&format!("media,{{\"n\":{n}}}")));
        }
        let _ = client.close().await;
    }

    #[tokio::test]
    async fn a_server_that_does_nothing_but_ping_is_left() {
        let (client, _socket) = session_with(async |mut socket| {
            for _ in 0..=MOST_PINGS {
                if socket.send(Message::ping("")).await.is_err() {
                    break;
                }
            }
            socket
        })
        .await;
        let left = async {
            while let Some(event) = client.recv_event().await {
                if matches!(
                    event,
                    TransportEvent::ConnectionChanged(ConnectionStatus::Failed)
                ) {
                    return;
                }
            }
        };
        let left = tokio::time::timeout(Duration::from_secs(10), left).await;
        left.expect("the session ends");
    }

    #[test]
    fn normalize_ws_endpoint_rewrites_schemes_and_paths() {
        let plain = normalize_ws_endpoint("http://127.0.0.1:8080").expect("http normalize");
        assert_eq!(plain.uri, "ws://127.0.0.1:8080/api/websockets");
        assert!(!plain.is_tls);
        assert_eq!(plain.host_key, "127.0.0.1:8080");

        let https = normalize_ws_endpoint("https://desktop.example.com/sub/?role=viewer#shared")
            .expect("https normalize");
        assert_eq!(
            https.uri,
            "wss://desktop.example.com/sub/api/websockets?role=viewer"
        );
        assert!(https.is_tls);
        assert_eq!(https.host_key, "desktop.example.com:443");

        let explicit_ws = normalize_ws_endpoint("ws://127.0.0.1:9000/ws").expect("ws suffix kept");
        assert_eq!(explicit_ws.uri, "ws://127.0.0.1:9000/ws");

        let api_ws = normalize_ws_endpoint("https://host:3001/api/websockets")
            .expect("api websockets suffix kept");
        assert_eq!(api_ws.uri, "wss://host:3001/api/websockets");
        assert_eq!(api_ws.host_key, "host:3001");

        assert!(normalize_ws_endpoint("ftp://example.com").is_err());
    }

    #[test]
    fn build_initial_settings_populates_all_config_fields() {
        let mut cfg = ClientConfig::new("https://localhost:3001");
        cfg.display_id = "display2".to_owned();
        cfg.display_position = Some(DisplayPosition::Left);
        cfg.initial_width = 2560;
        cfg.initial_height = 1440;
        cfg.display_scale = 1.5;
        cfg.preferred_encoder = Some("h264enc".to_owned());
        cfg.framerate = Some(60);
        cfg.video_bitrate_kbps = Some(12_000);

        let map = build_initial_settings(&cfg);
        assert_eq!(
            map.get("displayId").and_then(Value::as_str),
            Some("display2")
        );
        assert_eq!(
            map.get("displayPosition").and_then(Value::as_str),
            Some("left")
        );
        assert_eq!(
            map.get("initialClientWidth").and_then(Value::as_u64),
            Some(2560)
        );
        assert_eq!(
            map.get("initialClientHeight").and_then(Value::as_u64),
            Some(1440)
        );
        assert_eq!(map.get("displayScale").and_then(Value::as_f64), Some(1.5));
        assert_eq!(map.get("scaling_dpi").and_then(Value::as_u64), Some(144));
        assert_eq!(map.get("encoder").and_then(Value::as_str), Some("h264enc"));
        assert_eq!(map.get("framerate").and_then(Value::as_u64), Some(60));
        assert_eq!(
            map.get("video_bitrate").and_then(Value::as_u64),
            Some(12_000)
        );
        assert_eq!(
            map.get("audioRedundancy").and_then(Value::as_bool),
            Some(true)
        );
    }

    fn make_self_signed_tls_acceptor() -> (TlsAcceptor, String) {
        let cert = rcgen::generate_simple_self_signed(vec![
            "127.0.0.1".to_owned(),
            "localhost".to_owned(),
        ])
        .expect("generate self-signed cert");
        let cert_der = CertificateDer::from(cert.cert.der().to_vec());
        let fingerprint = sha256_fingerprint(cert_der.as_ref());
        let key_der =
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
        let server_cfg = rustls::ServerConfig::builder_with_provider(aws_lc_provider())
            .with_safe_default_protocol_versions()
            .expect("tls protocol versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .expect("single server cert");
        (TlsAcceptor::from(Arc::new(server_cfg)), fingerprint)
    }

    async fn spawn_plain_loopback_server(
        filmed: Arc<Notify>,
    ) -> (SocketAddr, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind plain loopback");
        let addr = listener.local_addr().expect("local addr");

        let handle = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept tcp");
            let (req, mut ws) = ServerBuilder::new()
                .accept(tcp)
                .await
                .expect("accept ws handshake");

            // Verify Basic auth header and normalized path arrived cleanly.
            let expected_basic = format!("Basic {}", BASE64_STANDARD.encode("alice:secret"));
            assert_eq!(
                req.headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok()),
                Some(expected_basic.as_str())
            );
            assert_eq!(req.uri().path(), "/api/websockets");

            let mut received_texts = Vec::new();
            // Read capability verbs + initial SETTINGS + START_VIDEO + START_AUDIO (10 text frames).
            for _ in 0..10 {
                let msg = ws
                    .next()
                    .await
                    .expect("expected handshake msg")
                    .expect("valid ws frame");
                received_texts.push(msg.as_text().expect("text frame").to_owned());
            }

            // Enable gzip tx, test ping->pong, send gzipped server_settings, role, grants,
            // fragmented 0x09 video frame, JPEG stripe, RED audio, padding, and still tile.
            ws.send(Message::text("_gz,1")).await.expect("send _gz,1");
            ws.send(Message::text("_ping,77"))
                .await
                .expect("send _ping");

            let pong = ws
                .next()
                .await
                .expect("expected pong")
                .expect("valid pong frame");
            assert_eq!(pong.as_text(), Some("_pong,77"));

            let settings_gz = encode_gzip_control_frame(
                r#"{"type":"server_settings","settings":{"encoder":{"value":"h264enc"}}}"#,
            )
            .expect("encode gzip settings");
            let settings_gz_len = settings_gz.len();
            ws.send(Message::binary(settings_gz))
                .await
                .expect("send gzipped server_settings");

            ws.send(Message::text(
                r#"AUTH_SUCCESS,{"role":"controller","slot":2}"#,
            ))
            .await
            .expect("send AUTH_SUCCESS");
            ws.send(Message::text("MK_ACCESS,1"))
                .await
                .expect("send MK_ACCESS");

            // Path-probe padding (ignored by media dispatch, counted in received_binary_bytes).
            let padding = encode_padding_frame(32);
            let mut expected_bytes_at_video_42 = (settings_gz_len + padding.len()) as u64;
            ws.send(Message::binary(padding))
                .await
                .expect("send padding");

            // Fragmented 0x09 video frame.
            let video = encode_video_frame(&EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: false,
                frame_id: 42,
                stripe_y: 0,
                width: 1920,
                height: 1080,
                reference_frame_id: 42,
                payload: Bytes::from(vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x99, 0xAA]),
                chop: None,
            })
            .expect("encode video");
            for piece in encode_pieces(&video, 6, PIECE_STARVES | PIECE_NARROWED).expect("pieces") {
                expected_bytes_at_video_42 += piece.len() as u64;
                ws.send(Message::binary(piece)).await.expect("send piece");
            }

            // JPEG stripe.
            let jpeg = encode_jpeg_stripe(43, 128, 0, &[0xFF, 0xD8, 0xFF, 0xD9]);
            ws.send(Message::binary(jpeg)).await.expect("send jpeg");

            // RED audio frame.
            let audio = encode_audio_red_frame(false, 960, &[(480, b"old")], b"opus-live")
                .expect("encode audio");
            ws.send(Message::binary(audio)).await.expect("send audio");

            // Still PNG tile update.
            let still = encode_still_update(&StillTileUpdate::Tile {
                stamp: 5,
                frame_width: 1920,
                frame_height: 1080,
                rect: [0, 0, 16, 16],
                more: false,
                png: Bytes::from_static(&[0x89, b'P', b'N', b'G']),
            });
            ws.send(Message::binary(still)).await.expect("send still");

            // VideoFrame 42 triggers an immediate receipt ACK with exact received byte count
            // (including gzip settings, 0x07 padding, and 0x09 piece framing).
            let ack = loop {
                let frame = ws.next().await.expect("ack").expect("valid ack");
                let txt = frame.as_text().expect("ack text").to_owned();
                if txt.starts_with("CLIENT_FRAME_ACK 42 ") {
                    let parts: Vec<&str> = txt.split(' ').collect();
                    assert_eq!(parts.len(), 5, "unexpected ack shape: {txt}");
                    assert_eq!(
                        parts[4].parse::<u64>().expect("parse received bytes"),
                        expected_bytes_at_video_42
                    );
                    break txt;
                }
                assert!(
                    txt.starts_with("CLIENT_FRAME_ACK 43 "),
                    "unexpected control text before ack 42: {txt}"
                );
            };
            received_texts.push(ack);

            let big_ctrl = loop {
                let frame = ws.next().await.expect("big ctrl").expect("valid big ctrl");
                if frame
                    .as_text()
                    .is_some_and(|t| t.starts_with("CLIENT_FRAME_ACK "))
                {
                    continue;
                }
                break frame;
            };
            assert!(big_ctrl.is_binary(), "large control must be 0x05 gzipped");
            let inflated = parse_gzip_control_frame(big_ctrl.as_payload())
                .expect("inflate client gzip control");
            received_texts.push(inflated);

            let mic = loop {
                let frame = ws.next().await.expect("mic").expect("valid mic");
                if frame
                    .as_text()
                    .is_some_and(|t| t.starts_with("CLIENT_FRAME_ACK "))
                {
                    continue;
                }
                break frame;
            };
            assert_eq!(
                parse_mic_opus_frame(&Bytes::from(mic.into_payload())).expect("parse mic"),
                Bytes::from_static(b"mic-pkt")
            );

            let cam = loop {
                let frame = ws.next().await.expect("cam").expect("valid cam");
                if frame
                    .as_text()
                    .is_some_and(|t| t.starts_with("CLIENT_FRAME_ACK "))
                {
                    continue;
                }
                break frame;
            };
            let (codec_b, flags_b, cam_data) =
                parse_webcam_frame(&Bytes::from(cam.into_payload())).expect("parse cam");
            assert_eq!((codec_b, flags_b), (1, 1));
            assert_eq!(&cam_data[..], b"cam-idr");
            filmed.notify_one();

            // Drain until client closes cleanly.
            while let Some(Ok(m)) = ws.next().await {
                if m.is_close() {
                    break;
                }
            }

            received_texts
        });

        (addr, handle)
    }

    #[tokio::test]
    async fn plain_ws_loopback_flows_capabilities_control_media_still_and_uplink_end_to_end() {
        let filmed = Arc::new(Notify::new());
        let (addr, server_task) = spawn_plain_loopback_server(Arc::clone(&filmed)).await;

        let mut cfg = ClientConfig::new(format!("http://{addr}"));
        cfg.auth = AuthConfig::Basic {
            username: "alice".to_owned(),
            password: "secret".to_owned(),
        };
        cfg.preferred_encoder = Some("h264enc".to_owned());
        cfg.framerate = Some(60);

        let transport = WsTransport::connect(cfg)
            .await
            .expect("plain ws connect succeeds");
        assert_eq!(transport.status(), ConnectionStatus::Connected);
        assert_eq!(transport.capabilities().kind, TransportKind::WebSockets);

        let mut saw_connected = false;
        let mut saw_settings = false;
        let mut saw_role = false;
        let mut saw_grants = false;
        let mut saw_pacing = false;
        let mut saw_video = false;
        let mut saw_jpeg = false;
        let mut saw_audio = false;
        let mut saw_still = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(saw_connected
            && saw_settings
            && saw_role
            && saw_grants
            && saw_pacing
            && saw_video
            && saw_jpeg
            && saw_audio
            && saw_still)
        {
            let event = tokio::time::timeout_at(deadline, transport.recv_event())
                .await
                .expect("timed out waiting for loopback events")
                .expect("event stream ended early");
            match event {
                TransportEvent::ConnectionChanged(ConnectionStatus::Connected) => {
                    saw_connected = true;
                }
                TransportEvent::ServerSettings(map) => {
                    assert!(map.contains_key("encoder"));
                    saw_settings = true;
                }
                TransportEvent::RoleChanged(SessionRole::Controller) => {
                    saw_role = true;
                }
                TransportEvent::ViewerGrantsChanged(grants) => {
                    if grants.input && grants.pad {
                        saw_grants = true;
                    }
                }
                TransportEvent::PacingHint(hint) => {
                    assert_eq!(
                        hint,
                        PathPacingHint {
                            audio_starves: true,
                            path_narrowed: true,
                        }
                    );
                    saw_pacing = true;
                }
                TransportEvent::VideoFrame(frame) => {
                    assert_eq!(frame.codec, VideoCodec::H264);
                    assert!(frame.is_keyframe);
                    assert_eq!(frame.frame_id, 42);
                    assert_eq!((frame.width, frame.height), (1920, 1080));
                    saw_video = true;
                }
                TransportEvent::JpegStripe(stripe) => {
                    assert_eq!(stripe.frame_id, 43);
                    assert_eq!(stripe.stripe_y, 128);
                    saw_jpeg = true;
                }
                TransportEvent::AudioPacket(pkt) => {
                    assert_eq!(&pkt.data[..], b"opus-live");
                    saw_audio = true;
                }
                TransportEvent::StillUpdate(StillTileUpdate::Tile { stamp, rect, .. }) => {
                    assert_eq!(stamp, 5);
                    assert_eq!(rect, [0, 0, 16, 16]);
                    saw_still = true;
                }
                _ => {}
            }
        }

        assert!(transport.gzip_tx_enabled());

        // Exercise outbound ack, large gzipped control, mic uplink, and webcam uplink.
        transport
            .send_frame_ack(42, 3.2)
            .await
            .expect("send frame ack");
        let large_ctrl = format!("c,{}", "Z".repeat(800));
        transport
            .send_control(large_ctrl.clone())
            .await
            .expect("send large control");
        transport
            .send_mic_opus(Bytes::from_static(b"mic-pkt"))
            .await
            .expect("send mic");
        transport
            .send_webcam_frame(1, 1, Bytes::from_static(b"cam-idr"))
            .await
            .expect("send webcam");
        // Whoever closes waits for no frame of the camera.
        filmed.notified().await;

        let snap = transport.telemetry();
        assert_eq!((snap.width, snap.height), (1920, 1080));
        assert!(snap.decode_ms > 0.0);

        transport.close().await.expect("close cleanly");
        assert_eq!(transport.status(), ConnectionStatus::Disconnected);

        let server_seen = server_task.await.expect("server task finished cleanly");
        assert_eq!(
            &server_seen[..7],
            [
                "_gz,1",
                "_ping,1",
                "_frag,1",
                "_stillparts,1",
                "_still,1",
                "_pad,1",
                "_audio,red,pcm"
            ]
        );
        assert!(server_seen[7].starts_with("SETTINGS,{"));
        assert_eq!(server_seen[8], "START_VIDEO");
        assert_eq!(server_seen[9], "START_AUDIO");
        assert!(server_seen[10].starts_with("CLIENT_FRAME_ACK 42 0.0 "));
        let ack_parts: Vec<&str> = server_seen[10].split(' ').collect();
        assert_eq!(
            ack_parts.len(),
            5,
            "unexpected ack shape: {}",
            server_seen[10]
        );
        let sent_ms: f64 = ack_parts[3].parse().expect("parse sent_ms");
        assert!(
            sent_ms > 1_700_000_000_000.0,
            "sent_ms must be UNIX wall-clock milliseconds, got {sent_ms}"
        );
        let received: u64 = ack_parts[4].parse().expect("parse received bytes");
        assert!(received > 0, "received binary byte count must be positive");
        assert_eq!(server_seen[11], large_ctrl);
    }

    #[test]
    fn frame_ack_state_paces_unacked_frames_and_avoids_duplicate_storms() {
        let t0 = Instant::now();
        let mut state = FrameAckState::default();
        assert_eq!(state.poll_auto_ack(t0), None);

        // New frame arrives: stays silent before the 25 ms grace period so decoder can ack first.
        state.note_received(10, t0);
        assert_eq!(state.poll_auto_ack(t0 + Duration::from_millis(10)), None);
        // Trailing JPEG stripe with same frame_id does not reset the arrival timestamp.
        state.note_received(10, t0 + Duration::from_millis(20));
        let auto = state
            .poll_auto_ack(t0 + Duration::from_millis(25))
            .expect("auto-ack after 25 ms grace");
        assert_eq!(auto.0, 10);
        assert!(auto.1 >= 25.0);

        // Already acked frame does not spam before the 1 s heartbeat interval.
        assert_eq!(state.poll_auto_ack(t0 + Duration::from_millis(100)), None);
        let heartbeat = state
            .poll_auto_ack(t0 + Duration::from_millis(1025))
            .expect("heartbeat after 1 s");
        assert_eq!(heartbeat.0, 10);

        // Explicit caller ack suppresses auto-ack for that frame ID.
        let t1 = t0 + Duration::from_millis(1100);
        state.note_received(11, t1);
        state.note_acked(11, t1 + Duration::from_millis(4));
        assert_eq!(state.poll_auto_ack(t1 + Duration::from_millis(50)), None);

        // Receipt-acked frames suppress a single duplicate caller ack without blocking others.
        let t2 = t1 + Duration::from_millis(100);
        state.note_received(12, t2);
        state.note_receipt_acked(12, t2);
        assert!(state.take_receipt_acked(12));
        assert!(!state.take_receipt_acked(12));
        assert!(!state.take_receipt_acked(13));
    }

    #[test]
    fn wall_clock_ms_and_format_frame_ack_match_server_wire_format() {
        let now_ms = wall_clock_ms();
        assert!(
            now_ms > 1_700_000_000_000.0,
            "expected UNIX epoch milliseconds, got {now_ms}"
        );
        let formatted = format_frame_ack(42, 3.25, now_ms, 8192);
        let parts: Vec<&str> = formatted.split(' ').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0], "CLIENT_FRAME_ACK");
        assert_eq!(parts[1], "42");
        assert_eq!(parts[2], "3.2");
        assert!(parts[3].parse::<f64>().expect("sent_ms") > 1_700_000_000_000.0);
        assert_eq!(parts[4], "8192");

        // Negative or non-finite hold values clamp cleanly to 0.0.
        assert!(format_frame_ack(7, f32::NAN, now_ms, 0).starts_with("CLIENT_FRAME_ACK 7 0.0 "));
    }

    #[test]
    fn a_socket_is_silent_when_no_byte_comes_and_speaks_again() {
        let (silence, silent) = watch::channel(false);
        let start = Instant::now();
        let last = Arc::new(LastByte::new(start));
        let mut life = SignOfLife::new(Arc::clone(&last), silence);
        (life.given, life.looked) = (start, start);
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        assert!(!life.look(at(1)) && !life.look(at(2)), "a still desktop");
        assert!(life.look(at(3)), "is asked whether it is there");
        last.note(at(4));
        assert!(!life.look(at(5)) && !*silent.borrow());
        for second in 6..12 {
            life.look(at(second));
            assert!(!*silent.borrow(), "{second} s");
        }
        assert!(life.look(at(12)) && *silent.borrow(), "8 s after the last");
        last.note(at(13));
        assert!(!life.look(at(13)) && !*silent.borrow());
        // The machine slept for an hour: nothing is wrong with the path yet
        assert!(!life.look(at(3_600)) && !*silent.borrow());
    }

    /// Opens a session on a server that greets it and then does `then` with its connection.
    async fn beside<F>(then: impl FnOnce(TcpStream) -> F) -> (WsTransport, F::Output)
    where
        F: Future,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let greet = async {
            let (tcp, _) = listener.accept().await.expect("accept");
            let (_, ws) = ServerBuilder::new().accept(tcp).await.expect("greet");
            ws.into_inner()
        };
        let config = ClientConfig::new(format!("http://{addr}"));
        let (transport, tcp) = tokio::join!(WsTransport::connect(config), greet);
        let done = then(tcp).await;
        (transport.expect("connect"), done)
    }

    #[tokio::test]
    async fn a_message_that_takes_long_is_no_silence_and_a_halted_server_is() {
        // 4,000 bytes in one message, 100 of them each 300 ms: 12 s
        let slow = beside(|mut tcp| async move {
            let mut message = vec![0x82, 126, 0x0F, 0xA0];
            message.resize(4 + 4_000, 0);
            for piece in message.chunks(100) {
                tcp.write_all(piece).await.expect("write");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            tcp
        });
        let halted = beside(|tcp| async move {
            tokio::time::sleep(SILENT + Duration::from_secs(2)).await;
            tcp
        });
        let ((slow, _slow), (halted, _halted)) = tokio::join!(slow, halted);
        let said = |session: &WsTransport| {
            let mut silent = session.silent().expect("a session that notices");
            let changed = silent.has_changed().expect("it lives");
            (changed, *silent.borrow_and_update())
        };
        assert_eq!(said(&slow), (false, false), "never a word of it");
        assert_eq!(said(&halted), (true, true));
    }

    /// What a client is told that opens `scheme` on a port where each connection gets `answer`, or
    /// on one nothing listens on.
    async fn unreached(scheme: &str, answer: Option<&'static [u8]>) -> ClientCoreError {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        if let Some(answer) = answer {
            tokio::spawn(async move {
                while let Ok((mut tcp, _)) = listener.accept().await {
                    let mut asked = [0; 4096];
                    let _ = tcp.read(&mut asked).await;
                    let _ = tcp.write_all(answer).await;
                }
            });
        } else {
            drop(listener);
        }
        let config = ClientConfig::new(format!("{scheme}://{addr}"));
        let opened = WsTransport::connect(config).await;
        opened.err().expect("no session there")
    }

    #[tokio::test]
    async fn what_is_wrong_with_an_address_is_told_apart() {
        const PAGE: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        const LOGIN: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
        // A TLS alert, as a port for HTTPS answers a request in the clear
        const ALERT: &[u8] = &[0x15, 3, 1, 0, 2, 2, 70];
        for (scheme, answer, expected) in [
            ("http", None, Unreached::Refused),
            ("http", Some(PAGE), Unreached::NotSelkies),
            ("http", Some(ALERT), Unreached::SpeaksNoHttp),
            ("http", Some(b""), Unreached::SpeaksNoHttp),
            ("https", Some(PAGE), Unreached::SpeaksNoTls),
        ] {
            match unreached(scheme, answer).await {
                ClientCoreError::Unreached { why, .. } => assert_eq!(why, expected),
                other => panic!("{expected:?} came as {other:?}"),
            }
        }
        let refused = unreached("http", Some(LOGIN)).await;
        assert!(matches!(refused, ClientCoreError::Auth(_)), "{refused:?}");
        let unknown = tokio_websockets::Error::CannotResolveHost;
        assert_eq!(
            why_unreached(&unknown, "ws://host"),
            Some(Unreached::NameNotFound)
        );
    }

    #[tokio::test]
    async fn a_viewer_acknowledges_no_picture_until_it_is_given_control() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let address = listener.local_addr().expect("its address");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("the client");
            let (_, mut ws) = ServerBuilder::new().accept(tcp).await.expect("a socket");
            let picture = |frame_id| {
                let frame = EncodedVideoFrame {
                    codec: VideoCodec::H264,
                    is_keyframe: true,
                    is_anchor: false,
                    frame_id,
                    stripe_y: 0,
                    width: 64,
                    height: 64,
                    reference_frame_id: frame_id,
                    payload: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0xAA]),
                    chop: None,
                };
                Message::binary(encode_video_frame(&frame).expect("a picture"))
            };
            let role = |role: &str| Message::text(format!("ROLE_UPDATE,{{\"role\":\"{role}\"}}"));
            ws.send(role("viewer")).await.expect("sent");
            ws.send(picture(1)).await.expect("sent");
            // Longer than any acknowledgement that goes by the clock takes.
            tokio::time::sleep(ACK_HEARTBEAT_INTERVAL * 2).await;
            ws.send(role("controller")).await.expect("sent");
            ws.send(picture(2)).await.expect("sent");
            loop {
                let message = ws.next().await.expect("it goes on").expect("a message");
                let text = message.as_text().unwrap_or_default();
                if let Some(acked) = text.strip_prefix("CLIENT_FRAME_ACK ") {
                    return acked.split(' ').next().map(str::to_owned);
                }
            }
        });
        let config = ClientConfig::new(format!("http://{address}"));
        let client = WsTransport::connect(config).await.expect("connected");
        let watches = async {
            while let Some(event) = client.recv_event().await {
                if let TransportEvent::VideoFrame(frame) = event {
                    client
                        .send_frame_ack(frame.frame_id, 1.0)
                        .await
                        .expect("it goes on");
                }
            }
        };
        let first = tokio::select! {
            first = server => first.expect("the server"),
            () = watches => None,
        };
        assert_eq!(first.as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn unacked_video_frame_triggers_automatic_frame_ack_with_wall_clock_ms() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind auto-ack loopback");
        let addr = listener.local_addr().expect("local addr");

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept tcp");
            let (_req, mut ws) = ServerBuilder::new()
                .accept(tcp)
                .await
                .expect("accept ws handshake");

            let mut handshake = Vec::new();
            for _ in 0..10 {
                let msg = ws.next().await.expect("handshake msg").expect("ok");
                handshake.push(msg.as_text().expect("text").to_owned());
            }
            assert_eq!(handshake[8], "START_VIDEO");
            assert_eq!(handshake[9], "START_AUDIO");

            let padding = encode_padding_frame(64);
            let padding_len = padding.len() as u64;
            ws.send(Message::binary(padding))
                .await
                .expect("send padding frame");

            let encoded = encode_video_frame(&EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: false,
                frame_id: 77,
                stripe_y: 0,
                width: 1280,
                height: 720,
                reference_frame_id: 77,
                payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA]),
                chop: None,
            })
            .expect("encode video");
            let expected_received_bytes = padding_len + encoded.len() as u64;
            let sent_at = Instant::now();
            ws.send(Message::binary(encoded))
                .await
                .expect("send video frame");

            // Client intentionally does NOT call send_frame_ack: WsTransport must immediately
            // ACK VideoFrame on receipt with held_ms=0.0, wall-clock sent_ms, and exact received
            // byte count (including the preceding 0x07 padding frame).
            let ack_msg = tokio::time::timeout(Duration::from_millis(250), ws.next())
                .await
                .expect("timed out waiting for immediate receipt CLIENT_FRAME_ACK")
                .expect("ws stream open")
                .expect("valid ws frame");
            let elapsed = sent_at.elapsed();
            let ack_text = ack_msg.as_text().expect("ack text").to_owned();

            while let Some(Ok(m)) = ws.next().await {
                if m.is_close() {
                    break;
                }
            }
            (ack_text, expected_received_bytes, elapsed)
        });

        let cfg = ClientConfig::new(format!("http://{addr}"));
        let transport = WsTransport::connect(cfg)
            .await
            .expect("connect auto-ack loopback");

        // Receive the video frame and intentionally skip calling `send_frame_ack`.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let ev = tokio::time::timeout_at(deadline, transport.recv_event())
                .await
                .expect("timeout waiting for VideoFrame")
                .expect("event stream open");
            if let TransportEvent::VideoFrame(vf) = ev {
                assert_eq!(vf.frame_id, 77);
                break;
            }
        }

        // Allow the immediate receipt ACK to flush before closing.
        tokio::time::sleep(Duration::from_millis(20)).await;
        transport.close().await.expect("close cleanly");

        let (ack_text, expected_received_bytes, elapsed) =
            server_task.await.expect("server task ok");
        let parts: Vec<&str> = ack_text.split(' ').collect();
        assert_eq!(parts.len(), 5, "unexpected receipt ack: {ack_text}");
        assert_eq!(parts[0], "CLIENT_FRAME_ACK");
        assert_eq!(parts[1], "77");
        assert_eq!(parts[2], "0.0", "receipt ack held_ms must be 0.0");
        let sent_ms: f64 = parts[3].parse().expect("parse sent_ms");
        let received: u64 = parts[4].parse().expect("parse received");
        assert!(
            sent_ms > 1_700_000_000_000.0,
            "receipt ack sent_ms must be UNIX epoch ms, got {sent_ms}"
        );
        assert_eq!(
            received, expected_received_bytes,
            "received byte count must include 0x07 padding and video bytes"
        );
        assert!(
            elapsed < Duration::from_millis(100),
            "immediate receipt ack took too long: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn pictures_nobody_takes_are_held_up_to_a_bound() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let addr = listener.local_addr().expect("its address");
        let large = |frame_id| {
            encode_video_frame(&EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: false,
                frame_id,
                stripe_y: 0,
                width: 1280,
                height: 720,
                reference_frame_id: frame_id,
                payload: vec![1; 8 * 1024 * 1024].into(),
                chop: None,
            })
            .expect("a frame")
        };
        let acknowledges = |message: &Message, frame_id: u16| {
            let text = message.as_text().unwrap_or_default();
            text.starts_with(&format!("CLIENT_FRAME_ACK {frame_id} 0.0 "))
        };
        let (says, mut again) = mpsc::channel::<()>(1);
        let (sends, mut sent) = mpsc::channel::<()>(1);
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("a client");
            let (_, mut ws) = ServerBuilder::new().accept(tcp).await.expect("a socket");
            for frame_id in 0..20 {
                if frame_id == 19 {
                    sends.send(()).await.expect("the client waits");
                    again.recv().await;
                }
                ws.send(Message::binary(large(frame_id)))
                    .await
                    .expect("sent");
                // Each is answered, whether or not there was room for it.
                let answered = async {
                    while !acknowledges(&ws.next().await.expect("open").expect("sound"), frame_id) {
                    }
                };
                let limit = Duration::from_secs(20);
                tokio::time::timeout(limit, answered)
                    .await
                    .expect("an answer");
            }
            ws
        });

        let config = ClientConfig::new(format!("ws://{addr}"));
        let transport = WsTransport::connect(config).await.expect("connected");
        // None is taken until the server has sent all but the last.
        sent.recv().await.expect("all but the last");
        let mut held = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(200), transport.recv_event()).await
        {
            if let TransportEvent::VideoFrame(frame) = event {
                held.push(frame);
            }
        }
        assert_eq!(held.len(), 7, "of 8 MB and a little each, in 64");
        drop(held);
        says.send(()).await.expect("the server waits");
        let last = async {
            loop {
                if let Some(TransportEvent::VideoFrame(frame)) = transport.recv_event().await {
                    return frame.frame_id;
                }
            }
        };
        let last = tokio::time::timeout(Duration::from_secs(20), last).await;
        assert_eq!(last.expect("there is room again"), 19);
        drop(server.await);
    }

    #[tokio::test]
    async fn full_event_queue_never_blocks_ping_pong_or_receipt_frame_ack() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind backpressure loopback");
        let addr = listener.local_addr().expect("local addr");

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept tcp");
            let (_req, mut ws) = ServerBuilder::new()
                .accept(tcp)
                .await
                .expect("accept ws handshake");

            for _ in 0..10 {
                let _ = ws.next().await.expect("handshake msg").expect("ok");
            }

            // Overflow the client's bounded event_rx queue without the client draining it.
            let audio_frame = encode_audio_red_frame(false, 960, &[(480, b"old")], b"opus-flood")
                .expect("encode flood audio");
            let mut total_binary_bytes = 0u64;
            let flood_count = EVENT_CHANNEL_CAPACITY + 256;
            for _ in 0..flood_count {
                total_binary_bytes += audio_frame.len() as u64;
                ws.send(Message::binary(audio_frame.clone()))
                    .await
                    .expect("send flood audio");
            }

            // Add a 0x07 padding frame to confirm padding accounting under saturation.
            let pad = encode_padding_frame(48);
            total_binary_bytes += pad.len() as u64;
            ws.send(Message::binary(pad)).await.expect("send pad");

            // Send _ping and a VideoFrame while event_rx is completely full.
            ws.send(Message::text("_ping,999"))
                .await
                .expect("send ping");
            let video = encode_video_frame(&EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: false,
                frame_id: 500,
                stripe_y: 0,
                width: 1280,
                height: 720,
                reference_frame_id: 500,
                payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65, 0xBB]),
                chop: None,
            })
            .expect("encode video");
            total_binary_bytes += video.len() as u64;
            ws.send(Message::binary(video)).await.expect("send video");

            let mut saw_pong = false;
            let mut ack_received_bytes = None;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while !(saw_pong && ack_received_bytes.is_some()) {
                let msg = tokio::time::timeout_at(deadline, ws.next())
                    .await
                    .expect("reader stalled while event_rx was full")
                    .expect("ws stream open")
                    .expect("valid ws frame");
                if let Some(txt) = msg.as_text() {
                    if txt == "_pong,999" {
                        saw_pong = true;
                    } else if txt.starts_with("CLIENT_FRAME_ACK 500 0.0 ") {
                        let parts: Vec<&str> = txt.split(' ').collect();
                        assert_eq!(parts.len(), 5, "unexpected ack: {txt}");
                        ack_received_bytes =
                            Some(parts[4].parse::<u64>().expect("parse ack received bytes"));
                    }
                }
            }

            while let Some(Ok(m)) = ws.next().await {
                if m.is_close() {
                    break;
                }
            }
            (saw_pong, ack_received_bytes, total_binary_bytes)
        });

        let cfg = ClientConfig::new(format!("http://{addr}"));
        let transport = WsTransport::connect(cfg)
            .await
            .expect("connect backpressure loopback");

        // Intentionally never call `transport.recv_event()` while the server floods the queue.
        let (saw_pong, ack_received_bytes, total_binary_bytes) =
            tokio::time::timeout(Duration::from_secs(3), async {
                // Keep transport alive until server confirms both _pong and CLIENT_FRAME_ACK.
                tokio::time::sleep(Duration::from_millis(150)).await;
                transport.close().await.expect("close cleanly");
                server_task.await.expect("server task ok")
            })
            .await
            .expect("backpressure test timed out");

        assert!(
            saw_pong,
            "_ping must be answered even when event_rx is full"
        );
        assert_eq!(
            ack_received_bytes,
            Some(total_binary_bytes),
            "CLIENT_FRAME_ACK must carry exact binary byte total under full event_rx"
        );
    }

    /// A server that shows a picture, reads nothing until nothing more can wait on its way, and
    /// then goes on. An acknowledgment falls due meanwhile, which finds no room.
    async fn a_server_that_stands_and_goes_on() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let (go_on, stands) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept tcp");
            let accepted = ServerBuilder::new().accept(tcp).await;
            let (_req, mut ws) = accepted.expect("accept ws handshake");
            for _ in 0..8 {
                let _ = ws.next().await.expect("handshake msg").expect("ok");
            }
            let picture = encode_video_frame(&EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: false,
                frame_id: 9,
                stripe_y: 0,
                width: 1280,
                height: 720,
                reference_frame_id: 9,
                payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA]),
                chop: None,
            });
            let picture = Message::binary(picture.expect("encode video"));
            ws.send(picture).await.expect("send video");
            stands.await.expect("the client says when");
            loop {
                let next = ws.next().await.expect("open").expect("a frame");
                if next.as_text() == Some("ku,97") {
                    break;
                }
            }
        });

        let config = ClientConfig::new(format!("http://{addr}"));
        let transport = WsTransport::connect(config).await.expect("connect");
        while !matches!(
            transport.recv_event().await.expect("open"),
            TransportEvent::VideoFrame(_)
        ) {}
        let verb = format!("m,{},9,1,0", "0".repeat(8192));
        let a_while = Duration::from_millis(200);
        while tokio::time::timeout(a_while, transport.send_control(verb.clone()))
            .await
            .is_ok()
        {}
        tokio::time::sleep(ACK_HEARTBEAT_INTERVAL + a_while).await;
        go_on.send(()).expect("the server waits");
        let up = transport.send_control("ku,97".to_owned());
        up.await.expect("sent");
        server.await.expect("everything came");
    }

    #[test]
    fn a_connection_that_stood_goes_on_with_what_waited() {
        // On a thread of its own: a task that waits for itself stops the clock of its runtime too.
        let (done, came) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut runtime = tokio::runtime::Builder::new_multi_thread();
            let runtime = runtime.worker_threads(2).enable_all().build();
            let runtime = runtime.expect("a runtime");
            runtime.block_on(a_server_that_stands_and_goes_on());
            let _ = done.send(());
        });
        let came = came.recv_timeout(Duration::from_secs(30));
        came.expect("the key comes up once the server reads again");
    }

    #[tokio::test]
    async fn wss_opens_to_a_trusted_certificate_alone() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind tls loopback");
        let addr = listener.local_addr().expect("tls local addr");

        let (acceptor_a, fp_a) = make_self_signed_tls_acceptor();
        let (acceptor_b, fp_b) = make_self_signed_tls_acceptor();
        assert_ne!(fp_a, fp_b);

        let server_task = tokio::spawn(async move {
            // Cert A before anybody trusts it, twice after, and then cert B.
            let trusted = acceptor_a.clone();
            for (idx, acceptor) in [acceptor_a.clone(), trusted, acceptor_a, acceptor_b]
                .into_iter()
                .enumerate()
            {
                let (tcp, _) = listener.accept().await.expect("accept tls tcp");
                let tls_res = acceptor.accept(tcp).await;
                if matches!(idx, 0 | 3) {
                    assert!(
                        tls_res.is_err(),
                        "the client ends the handshake, its token unsent"
                    );
                    continue;
                }
                let tls_stream = tls_res.expect("tls handshake succeeds for cert A");
                let (req, mut ws) = ServerBuilder::new()
                    .accept(tls_stream)
                    .await
                    .expect("ws upgrade over tls");
                // The token is offered as a subprotocol, and is in no URL.
                assert_eq!(
                    req.headers()
                        .get(SEC_WEBSOCKET_PROTOCOL)
                        .and_then(|v| v.to_str().ok()),
                    Some("selkies, selkies.token.c2Vzc2lvbi1zZWNyZXQtdG9rZW4")
                );
                assert_eq!(req.uri().query(), Some("display=primary"));
                let cookie = req.headers().get(COOKIE);
                assert_eq!(cookie.and_then(|v| v.to_str().ok()), Some("proxy=lets-in"));

                // Read capabilities + initial SETTINGS + START_VIDEO + START_AUDIO.
                let mut handshake = Vec::with_capacity(8);
                for _ in 0..10 {
                    let msg = ws.next().await.expect("handshake frame").expect("ok");
                    handshake.push(msg.as_text().expect("text frame").to_owned());
                }
                assert_eq!(handshake[8], "START_VIDEO");
                assert_eq!(handshake[9], "START_AUDIO");
                ws.send(Message::text("MODE websockets"))
                    .await
                    .expect("send MODE");
                ws.send(Message::binary(
                    encode_video_frame(&EncodedVideoFrame {
                        codec: VideoCodec::H264,
                        is_keyframe: true,
                        is_anchor: false,
                        frame_id: 1,
                        stripe_y: 0,
                        width: 1280,
                        height: 720,
                        reference_frame_id: 1,
                        payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65]),
                        chop: None,
                    })
                    .expect("encode video"),
                ))
                .await
                .expect("send video over wss");
                let ack = ws.next().await.expect("ack").expect("ok");
                assert!(
                    ack.as_text()
                        .is_some_and(|t| t.starts_with("CLIENT_FRAME_ACK 1 "))
                );

                while let Some(Ok(m)) = ws.next().await {
                    if m.is_close() {
                        break;
                    }
                }
            }
        });

        let pin_store = Arc::new(MemoryPinStore::new());
        let make_config = || {
            let mut cfg = ClientConfig::new(format!("https://{addr}"));
            cfg.auth = AuthConfig::Token {
                token: "session-secret-token".to_owned(),
            };
            cfg.cookie = "proxy=lets-in".to_owned();
            cfg.tls_policy = TlsPolicy::Tofu {
                store: pin_store.clone(),
            };
            cfg
        };

        // 1. Nobody has trusted cert A yet, and then somebody has.
        let refused = WsTransport::connect(make_config()).await.err();
        let Some(ClientCoreError::Untrusted(new)) = refused else {
            panic!("a new certificate is asked about, not {refused:?}");
        };
        assert_eq!((&new.fingerprint, new.changed), (&fp_a, false));
        assert_eq!(pin_store.get_pin(&addr.to_string()), None);
        pin_store.set_pin(&new.host_key(), new.fingerprint);
        let t1 = WsTransport::connect(make_config())
            .await
            .expect("a trusted certificate");
        assert_eq!(pin_store.get_pin(&addr.to_string()), Some(fp_a.clone()));
        let mut got_mode = false;
        let mut got_video = false;
        while !(got_mode && got_video) {
            match tokio::time::timeout(Duration::from_secs(3), t1.recv_event())
                .await
                .expect("timeout")
                .expect("event")
            {
                TransportEvent::ControlText(txt) if *txt == "MODE websockets" => got_mode = true,
                TransportEvent::VideoFrame(vf) if vf.frame_id == 1 => got_video = true,
                _ => {}
            }
        }
        t1.send_frame_ack(1, 2.0).await.expect("ack 1");
        t1.close().await.expect("close t1");

        // 2. Second connection with same cert A succeeds against stored TOFU pin.
        let t2 = WsTransport::connect(make_config())
            .await
            .expect("second TOFU connect with same cert A must succeed");
        t2.send_frame_ack(1, 1.5).await.expect("ack 2");
        t2.close().await.expect("close t2");

        // 3. Third connection presented with different self-signed cert B must fail closed.
        let err = match WsTransport::connect(make_config()).await {
            Ok(_) => panic!("mismatched self-signed cert B must fail closed"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, ClientCoreError::Untrusted(cert) if cert.changed),
            "expected a changed certificate, got {err:?}"
        );
        assert_eq!(pin_store.get_pin(&addr.to_string()), Some(fp_a));

        server_task.await.expect("tls server finished cleanly");
    }

    /// A link whose connection is gone.
    struct Gone;

    type Sent = std::result::Result<(), ()>;

    impl futures_util::Sink<Message> for Gone {
        type Error = ();

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Sent> {
            Poll::Ready(Err(()))
        }

        fn start_send(self: Pin<&mut Self>, _: Message) -> Sent {
            Err(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Sent> {
            Poll::Ready(Err(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Sent> {
            Poll::Ready(Err(()))
        }
    }

    #[tokio::test]
    async fn a_goodbye_on_a_link_that_is_gone_is_harmless() {
        // Made as a WebSocket's link is, which panics at a second error.
        let mut link: LinkOut = Box::pin(Gone.sink_map_err(|()| LinkError::Closed));
        goodbye(&mut link).await;
    }
}
