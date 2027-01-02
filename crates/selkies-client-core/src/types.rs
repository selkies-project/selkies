/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shared session configuration, authentication, TLS pinning, media frame, and event types for
//! `selkies-client-core`.
//!
//! All transports (WebSockets today, and future WebRTC or WebTransport backends) emit and consume
//! these types so decoders, audio engines, input routers, and `selkies-ui` stay completely
//! decoupled from wire transport details.

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use bytes::Bytes;
use parking_lot::RwLock;
use selkies_ui::contract::{
    ConnectionStatus, SessionRole, TelemetrySnapshot, TransportKind, ViewerGrants,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::input::clipboard::ClipboardPayload;
use crate::reach::Reach;

/// Unified error type returned by transport, TLS, codec, audio, and HTTP API operations.
#[derive(Debug, Error)]
pub enum ClientCoreError {
    /// Target endpoint URL is syntactically invalid or uses an unsupported scheme.
    #[error("invalid endpoint URL: {0}")]
    InvalidUrl(String),
    /// TLS handshake failed or a TOFU pinned certificate fingerprint changed unexpectedly.
    #[error("TLS verification error: {0}")]
    Tls(String),
    /// The server's certificate is neither one the system trusts nor the one its user does: nothing
    /// was sent, and whether to go on is the user's to say.
    #[error(transparent)]
    Untrusted(#[from] UntrustedCertificate),
    /// Server rejected credentials or session token (`401`/`403`).
    #[error("authentication failed: {0}")]
    Auth(String),
    /// Underlying network socket or WebSocket connection failed.
    #[error("transport error: {0}")]
    Transport(String),
    /// No Selkies server was reached at the address.
    #[error("{detail}")]
    Unreached {
        why: Unreached,
        /// What the system or the library said.
        detail: String,
    },
    /// The server answers, and its peer connection does not open: no path of the network carries it.
    #[error("WebRTC cannot reach the server from this network")]
    Blocked {
        /// Whether this client may have the server stream over WebSockets instead.
        leave: bool,
    },
    /// Wire framing or control-plane message violated protocol bounds.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// Video, JPEG, PNG still-tile, or Opus decoder/encoder error.
    #[error("codec error: {0}")]
    Codec(String),
    /// No decoder of this device shows the stream's format.
    #[error("no decoder for {0}")]
    Undecodable(crate::decode::StreamFormat),
    /// HTTP REST API request failed.
    #[error("HTTP API error: {0}")]
    Http(String),
    /// The server did not do what it was asked, and says why in words of its own.
    #[error("the server says: {said}")]
    Refused {
        /// The status it answered with.
        status: u16,
        said: String,
    },
    /// The connection ended in the middle of a request or of its answer.
    #[error("the connection to the server broke")]
    Broken,
    /// The server has nothing under the name asked for (`404`).
    #[error("nothing there: {0}")]
    NotFound(String),
    /// Requested transport or operation is not yet implemented or disabled.
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    /// Underlying I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Why no Selkies server was reached, where that can be told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreached {
    /// The host's name leads to no address.
    NameNotFound,
    /// Nothing listens on the port.
    Refused,
    /// Nothing came back in time, or no way leads there.
    NoAnswer,
    /// An `https` address of something that does not speak TLS.
    SpeaksNoTls,
    /// An `http` address of something that does not speak HTTP, as a port for HTTPS does not.
    SpeaksNoHttp,
    /// A web server without the route of the session.
    NotSelkies,
}

/// A certificate nobody has vouched for, by which a connection ended before anything was sent on it.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("the certificate of {host}:{port} is {}, its fingerprint {fingerprint}",
    if *changed { "not the one trusted before" } else { "not trusted yet" })]
pub struct UntrustedCertificate {
    /// Host name or address as it was connected to.
    pub host: String,
    pub port: u16,
    /// Canonical `sha256:<hex>` fingerprint of the certificate.
    pub fingerprint: String,
    /// Whether another certificate was trusted for this address, rather than none.
    pub changed: bool,
}

impl UntrustedCertificate {
    /// The key a [`TlsPinStore`] holds the address under.
    #[must_use]
    pub fn host_key(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// The certificate a connection failed over, wherever in its error that stands.
    #[must_use]
    pub fn behind(error: &(dyn std::error::Error + 'static)) -> Option<Self> {
        let mut next = Some(error);
        while let Some(error) = next {
            if let Some(found) = error.downcast_ref::<Self>() {
                return Some(found.clone());
            }
            let tls = error.downcast_ref::<rustls::Error>();
            if let Some(rustls::Error::InvalidCertificate(rustls::CertificateError::Other(other))) =
                tls
            {
                return Self::behind(other.0.as_ref());
            }
            // An I/O error names what it wraps by its source only from one level further down.
            let wrapped = error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref);
            next = match wrapped {
                Some(wrapped) => Some(wrapped as &(dyn std::error::Error + 'static)),
                None => error.source(),
            };
        }
        None
    }
}

/// Convenience result alias for `selkies-client-core`.
pub type Result<T> = std::result::Result<T, ClientCoreError>;

/// Authentication credentials presented to a direct Selkies server over HTTP and WebSockets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthConfig {
    /// No credentials (open local/LAN session or trusted reverse proxy).
    #[default]
    None,
    /// HTTP Basic authentication (`Authorization: Basic ...`).
    Basic {
        /// Account username.
        username: String,
        /// Account password.
        password: String,
    },
    /// Selkies session token (`X-Selkies-Token` header and WebSocket handshake token).
    Token {
        /// Opaque bearer/session token issued by Selkies or SealSkin.
        token: String,
    },
    /// HTTP `Cookie` header authentication (for example SealSkin session proxy cookies).
    Cookie {
        /// Pre-formatted cookie header value (`"name=value"` or semicolon-separated pairs).
        cookie: String,
    },
}

/// The certificates a user has trusted by hand, as `host:port -> sha256:...` fingerprints.
///
/// The verifier only reads it. A pin is written by the host application once its user has said so
/// ([`UntrustedCertificate`]).
pub trait TlsPinStore: Send + Sync + std::fmt::Debug {
    /// Looks up the pinned `sha256:<hex>` fingerprint for `host_key` (for example `"10.0.0.5:3001"`).
    fn get_pin(&self, host_key: &str) -> Option<String>;
    /// Records or updates the pinned `sha256:<hex>` fingerprint for `host_key`.
    fn set_pin(&self, host_key: &str, fingerprint: String);
}

/// In-memory [`TlsPinStore`] suitable for ephemeral connections and integration tests.
#[derive(Debug, Default)]
pub struct MemoryPinStore {
    pins: RwLock<HashMap<String, String>>,
}

impl MemoryPinStore {
    /// Creates an empty in-memory pin store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-seeds a pinned SHA-256 fingerprint (`"sha256:..."`) for `host_key`.
    pub fn with_pin(self, host_key: impl Into<String>, fingerprint: impl Into<String>) -> Self {
        self.set_pin(&host_key.into(), fingerprint.into());
        self
    }
}

impl TlsPinStore for MemoryPinStore {
    fn get_pin(&self, host_key: &str) -> Option<String> {
        self.pins.read().get(host_key).cloned()
    }

    fn set_pin(&self, host_key: &str, fingerprint: String) {
        self.pins.write().insert(host_key.to_owned(), fingerprint);
    }
}

/// TLS verification policy for HTTPS and WSS connections.
#[derive(Clone, Debug, Default)]
pub enum TlsPolicy {
    /// Verify strictly against the OS native CA certificate store.
    #[default]
    SystemRoots,
    /// Verify against OS roots, name included; else take the certificate its user trusted for the
    /// address, and end the connection on any other with [`ClientCoreError::Untrusted`].
    Tofu {
        /// Pin store holding the user's `host:port -> sha256:...` fingerprints.
        store: Arc<dyn TlsPinStore>,
    },
    /// Require the server's leaf certificate to match this exact `sha256:<hex>` fingerprint
    /// (for example from a QR pairing code or SealSkin session descriptor).
    PinnedSha256(String),
}

/// Secondary display placement relative to the primary monitor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayPosition {
    /// Secondary monitor positioned to the right of primary.
    #[default]
    Right,
    /// Secondary monitor positioned to the left of primary.
    Left,
    /// Secondary monitor positioned above primary.
    Up,
    /// Secondary monitor positioned below primary.
    Down,
}

impl DisplayPosition {
    /// Wire string expected by Selkies `SETTINGS.display_position`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Right => "right",
            Self::Left => "left",
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

/// Which transport the user wants the session carried by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportChoice {
    /// The one the server is in, as a page takes it.
    #[default]
    Automatic,
    /// The WebSockets session over QUIC, on the WebSocket where the network carries no UDP.
    WebTransport,
    WebRtc,
    /// The WebSocket, whether or not the server offers WebTransport.
    WebSockets,
}

impl TransportChoice {
    /// The choice of a setting's or an option's value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let is = |name: &str| value.trim().eq_ignore_ascii_case(name);
        [
            Self::Automatic,
            Self::WebTransport,
            Self::WebRtc,
            Self::WebSockets,
        ]
        .into_iter()
        .find(|choice| is(choice.as_str()))
    }

    /// The value by which [`Self::parse`] and a saved preference know the choice.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::WebTransport => "webtransport",
            Self::WebRtc => "webrtc",
            Self::WebSockets => "websockets",
        }
    }
}

/// What carries a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Wire {
    WebSocket,
    WebTransport,
    WebRtc,
}

/// What carries the session now, for the interface to show beside the choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InUse {
    pub wire: Wire,
    /// The streaming mode the server is in: `websockets`, `webtransport` or `webrtc`.
    pub mode: String,
    pub choice: TransportChoice,
    /// Why a session that was to go over WebTransport does not: `network` where none opened or held,
    /// `address` where this one is neither TLS nor this machine's, `none` where the server had none.
    pub reason: Option<String>,
}

/// Session configuration for connecting a native client to a Selkies server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientConfig {
    /// Target server endpoint URL (`http://`, `https://`, `ws://`, or `wss://`).
    pub endpoint: String,
    /// Transport protocol used for the session (WebSockets by default).
    pub transport: TransportKind,
    /// The transport the user wants; [`Self::transport`] is the last one a session was seen on.
    #[serde(default)]
    pub transport_choice: TransportChoice,
    /// By which the server knows this client when it comes back; one is made where it is empty.
    #[serde(skip)]
    pub client_id: String,
    /// What all the sessions of this device on the server share, by which it knows that several
    /// displays are one person's; empty for none.
    #[serde(skip)]
    pub device_id: String,
    /// Whether the server had no place for this client to control the session: it asks for no more
    /// than to watch from then on, until its user connects anew.
    #[serde(skip)]
    pub only_watches: Arc<AtomicBool>,
    /// Has a server that streams over WebRTC go over to WebSockets, for every client, before it is
    /// connected to.
    #[serde(skip)]
    pub leave_webrtc: bool,
    /// Authentication mode and credentials.
    #[serde(default)]
    pub auth: AuthConfig,
    /// Cookies a proxy in front of the server lets the requests through by, which go beside the
    /// credentials: one that serves a SealSkin room asks for the same token as the server behind it.
    #[serde(skip)]
    pub cookie: String,
    /// Logical display identifier (`"primary"` or `"display2"`).
    #[serde(default = "default_display_id")]
    pub display_id: String,
    /// Optional placement direction when connecting as `"display2"`.
    #[serde(default)]
    pub display_position: Option<DisplayPosition>,
    /// Initial physical client viewport width in pixels.
    #[serde(default = "default_width")]
    pub initial_width: u32,
    /// Initial physical client viewport height in pixels.
    #[serde(default = "default_height")]
    pub initial_height: u32,
    /// Client display scale factor (`>= 1.0`).
    #[serde(default = "default_scale")]
    pub display_scale: f32,
    /// Preferred video encoder name (for example `"h264enc"`, `"jpeg"`, `"vp9enc"`, `"av1enc"`).
    #[serde(default)]
    pub preferred_encoder: Option<String>,
    /// Preferred target framerate in Hz.
    #[serde(default)]
    pub framerate: Option<u32>,
    /// Preferred target video bitrate in kbps (for CBR mode).
    #[serde(default)]
    pub video_bitrate_kbps: Option<u32>,
    /// Optional fixed TLS SHA-256 fingerprint pin (`"sha256:..."`) serialized in saved profiles.
    #[serde(default)]
    pub tls_fingerprint: Option<String>,
    /// Runtime TLS verification policy (skipped during JSON serialization).
    #[serde(skip)]
    pub tls_policy: TlsPolicy,
    /// Where the endpoint may lead: one that a server named is not its user's word.
    #[serde(skip)]
    pub reach: Reach,
}

fn default_display_id() -> String {
    "primary".to_owned()
}

const fn default_width() -> u32 {
    1280
}

const fn default_height() -> u32 {
    720
}

const fn default_scale() -> f32 {
    1.0
}

impl PartialEq for ClientConfig {
    fn eq(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
            && self.transport == other.transport
            && self.transport_choice == other.transport_choice
            && self.auth == other.auth
            && self.cookie == other.cookie
            && self.display_id == other.display_id
            && self.display_position == other.display_position
            && self.initial_width == other.initial_width
            && self.initial_height == other.initial_height
            && self.display_scale == other.display_scale
            && self.preferred_encoder == other.preferred_encoder
            && self.framerate == other.framerate
            && self.video_bitrate_kbps == other.video_bitrate_kbps
            && self.tls_fingerprint == other.tls_fingerprint
    }
}

impl Eq for ClientConfig {}

impl ClientConfig {
    /// Creates a client configuration for `endpoint` using the default WebSockets transport.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            transport: TransportKind::WebSockets,
            transport_choice: TransportChoice::Automatic,
            client_id: String::new(),
            device_id: String::new(),
            only_watches: Arc::default(),
            leave_webrtc: false,
            auth: AuthConfig::None,
            cookie: String::new(),
            display_id: default_display_id(),
            display_position: None,
            initial_width: default_width(),
            initial_height: default_height(),
            display_scale: default_scale(),
            preferred_encoder: None,
            framerate: None,
            video_bitrate_kbps: None,
            tls_fingerprint: None,
            tls_policy: TlsPolicy::SystemRoots,
            reach: Reach::Anywhere,
        }
    }

    /// The value of the `Cookie` header the requests of this session carry, empty where they have none.
    #[must_use]
    pub fn cookies(&self) -> String {
        match &self.auth {
            AuthConfig::Cookie { cookie } if self.cookie.is_empty() => cookie.clone(),
            AuthConfig::Cookie { cookie } if !cookie.is_empty() => {
                format!("{cookie}; {}", self.cookie)
            }
            _ => self.cookie.clone(),
        }
    }

    /// Resolves the effective [`TlsPolicy`], honoring an explicit [`Self::tls_fingerprint`] pin
    /// when `tls_policy` is still [`TlsPolicy::SystemRoots`].
    #[must_use]
    pub fn effective_tls_policy(&self) -> TlsPolicy {
        if matches!(self.tls_policy, TlsPolicy::SystemRoots)
            && let Some(pin) = &self.tls_fingerprint
            && !pin.trim().is_empty()
        {
            return TlsPolicy::PinnedSha256(pin.clone());
        }
        self.tls_policy.clone()
    }
}

/// Wire video codec identifier carried in Selkies `0x04` and `0x03` frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    /// H.264 / AVC Annex-B bitstream (wire nibble `1`).
    H264,
    /// H.265 / HEVC Annex-B bitstream (wire nibble `2`).
    H265,
    /// VP8 elementary bitstream (wire nibble `3`).
    Vp8,
    /// VP9 elementary bitstream (wire nibble `4`).
    Vp9,
    /// AV1 OBU temporal unit (wire nibble `5`).
    Av1,
    /// Striped JPEG (`0x03` opcode).
    Jpeg,
}

impl VideoCodec {
    /// The codecs of whole frames.
    pub const VIDEO: [Self; 5] = [Self::H264, Self::H265, Self::Vp8, Self::Vp9, Self::Av1];

    /// Decodes the 4-bit codec nibble from a `0x04` video wire header (`data[1] >> 4`), matching
    /// `pixelflux` and `web/selkies-web-core/lib/wire-codecs.ts` (`1=H264, 2=VP8, 3=VP9, 4=AV1,
    /// 5=H265`).
    #[must_use]
    pub const fn from_wire_nibble(nibble: u8) -> Option<Self> {
        match nibble {
            1 => Some(Self::H264),
            2 => Some(Self::Vp8),
            3 => Some(Self::Vp9),
            4 => Some(Self::Av1),
            5 => Some(Self::H265),
            _ => None,
        }
    }

    /// Returns the 4-bit codec nibble for a `0x04` wire header, or `0` for `Jpeg`.
    #[must_use]
    pub const fn to_wire_nibble(self) -> u8 {
        match self {
            Self::H264 => 1,
            Self::Vp8 => 2,
            Self::Vp9 => 3,
            Self::Av1 => 4,
            Self::H265 => 5,
            Self::Jpeg => 0,
        }
    }

    /// The codec's name as people write it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::Vp8 => "VP8",
            Self::Vp9 => "VP9",
            Self::Av1 => "AV1",
            Self::Jpeg => "JPEG",
        }
    }

    /// The codec's name in the server's tables and a hello.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Vp8 => "vp8",
            Self::Vp9 => "vp9",
            Self::Av1 => "av1",
            Self::Jpeg => "jpeg",
        }
    }

    /// Returns the Selkies server encoder identifier for this codec.
    #[must_use]
    pub const fn selkies_encoder_name(self) -> &'static str {
        match self {
            Self::H264 => "h264enc",
            Self::H265 => "h265enc",
            Self::Vp8 => "vp8enc",
            Self::Vp9 => "vp9enc",
            Self::Av1 => "av1enc",
            Self::Jpeg => "jpeg",
        }
    }
}

/// Encoded video stripe or full frame delivered by `0x04` wire messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedVideoFrame {
    /// Codec of `payload`.
    pub codec: VideoCodec,
    /// `true` when this unit is a random-access keyframe (IDR / intra).
    pub is_keyframe: bool,
    /// `true` when the server marked this frame as a reference anchor.
    pub is_anchor: bool,
    /// Wrapping 16-bit frame identifier used for `CLIENT_FRAME_ACK` and `LOST_FRAME`.
    pub frame_id: u16,
    /// Vertical starting Y coordinate (in pixels) of this stripe (`0` for full-frame video).
    pub stripe_y: u16,
    /// Encoded stripe width in pixels.
    pub width: u16,
    /// Encoded stripe height in pixels.
    pub height: u16,
    /// Reference frame identifier carried in the 12-byte wire header.
    pub reference_frame_id: u16,
    /// Raw encoded bitstream bytes (without the 12-byte Selkies header).
    pub payload: Bytes,
    /// Optional Y-X banded chop mask attached directly to this frame (`FRAME_CHOP`).
    pub chop: Option<Arc<crate::chop::ChopMask>>,
}

/// Encoded JPEG stripe delivered by `0x03` wire messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedJpegStripe {
    /// Wrapping 16-bit frame identifier.
    pub frame_id: u16,
    /// Vertical starting Y coordinate (in pixels) of this stripe.
    pub stripe_y: u16,
    /// Raw JPEG payload bytes (without the 6-byte Selkies header).
    pub payload: Bytes,
    /// Optional Y-X banded chop mask attached directly to this frame (`FRAME_CHOP`).
    pub chop: Option<Arc<crate::chop::ChopMask>>,
}

/// Lossless PNG still-screen overlay update delivered by `0x08` wire messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StillTileUpdate {
    /// Paint a PNG tile onto `[x, y, w, h]` of the still-screen overlay.
    Tile {
        /// Frame stamp associated with this refresh.
        stamp: u32,
        /// Full stream width in pixels.
        frame_width: u16,
        /// Full stream height in pixels.
        frame_height: u16,
        /// Tile `[x, y, width, height]` in stream pixels.
        rect: [u16; 4],
        /// `true` when more tiles belong to the same refresh (`kind == 3`).
        more: bool,
        /// Raw PNG image bytes for this tile.
        png: Bytes,
    },
    /// Clear specific dirty rectangles `[x, y, width, height]` from the still overlay (`kind == 1`).
    Clear {
        /// Frame stamp associated with this clear.
        stamp: u32,
        /// Full stream width in pixels.
        frame_width: u16,
        /// Full stream height in pixels.
        frame_height: u16,
        /// Rectangles to clear back to live video.
        rects: Vec<[u16; 4]>,
    },
    /// Ends the refresh of `stamp`, whose last tile was not sent (`kind == 5`).
    End {
        /// Frame stamp of the refresh.
        stamp: u32,
    },
    /// Reset and discard the entire still-screen overlay (`kind == 2`).
    Reset {
        /// Frame stamp associated with this reset.
        stamp: u32,
        /// Full stream width in pixels.
        frame_width: u16,
        /// Full stream height in pixels.
        frame_height: u16,
    },
}

/// Audio packet delivered by `0x01` wire messages (after optional RED extraction).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioPacket {
    /// `true` when the server flagged the audio stream as quiet/silent (`0x80`).
    pub quiet: bool,
    /// Optional 32-bit RTP/stream timestamp when carried in a RED header.
    pub timestamp: Option<u32>,
    /// Whether `data` is not coded, but interleaved samples as little-endian `f32`.
    pub pcm: bool,
    /// An Opus packet, or samples (empty when `quiet` signals silence-only).
    pub data: Bytes,
}

/// Path congestion hint carried in `0x09` piece reassembly flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathPacingHint {
    /// `true` when a video frame took long enough to risk starving audio (`PIECE_STARVES`).
    pub audio_starves: bool,
    /// `true` when the paced path narrowed (`PIECE_NARROWED`).
    pub path_narrowed: bool,
}

/// What a server said, which takes its room among all that waits to be heard for as long as somebody
/// has it.
#[derive(Clone)]
pub struct Counted<T> {
    said: T,
    _room: Option<Arc<dyn Any + Send + Sync>>,
}

impl<T> Counted<T> {
    /// `said`, with the `room` it takes.
    pub fn new(said: T, room: impl Any + Send + Sync) -> Self {
        Self {
            said,
            _room: Some(Arc::new(room)),
        }
    }
}

/// Of this program's own making, and so not counted.
impl<T> From<T> for Counted<T> {
    fn from(said: T) -> Self {
        Self { said, _room: None }
    }
}

impl<T> Deref for Counted<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.said
    }
}

impl<T: fmt::Debug> fmt::Debug for Counted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.said.fmt(f)
    }
}

/// Inbound event emitted by any [`crate::transport::NativeTransport`] implementation.
#[derive(Clone, Debug)]
pub enum TransportEvent {
    /// The session could not be opened again, and why: another try would end the same.
    Refused(std::sync::Arc<ClientCoreError>),
    /// Connection lifecycle state changed.
    ConnectionChanged(ConnectionStatus),
    /// What carries the session, or what is wanted, changed.
    InUse(InUse),
    /// WebRTC opens no more while the server answers ([`ClientCoreError::Blocked`]); said once until
    /// a session opens again.
    Blocked {
        /// Whether this client may have the server stream over WebSockets instead.
        leave: bool,
    },
    /// Server reported the client's effective session role.
    RoleChanged(SessionRole),
    /// Every place to control the session is taken, so this client watches.
    OnlyWatches,
    /// Server updated this viewer's interactive input/gamepad grants.
    ViewerGrantsChanged(ViewerGrants),
    /// Server sent its `SETTINGS` policy and initial values JSON object.
    ServerSettings(Counted<serde_json::Map<String, serde_json::Value>>),
    /// Live video frame (`0x04`) ready for decoding.
    VideoFrame(EncodedVideoFrame),
    /// Live JPEG stripe (`0x03`) ready for decoding.
    JpegStripe(EncodedJpegStripe),
    /// Lossless still-screen PNG overlay update (`0x08`).
    StillUpdate(StillTileUpdate),
    /// Audio packet (`0x01`), an Opus one or samples.
    AudioPacket(AudioPacket),
    /// Path congestion / audio-starvation hint from `0x09` fragmentation flags.
    PacingHint(PathPacingHint),
    /// Updated telemetry snapshot ready for `selkies-ui`.
    Telemetry(TelemetrySnapshot),
    /// Server-side cursor image or visibility update (raw control text payload).
    CursorUpdate(Counted<String>),
    /// What was copied in the session, whole.
    Clipboard(ClipboardPayload),
    /// Server requested gamepad rumble haptics (`0.0..=1.0`).
    GamepadRumble {
        /// Zero-based gamepad slot index.
        slot: u8,
        /// Strong (low-frequency) motor magnitude (`0.0..=1.0`).
        strong: f32,
        /// Weak (high-frequency) motor magnitude (`0.0..=1.0`).
        weak: f32,
        /// Duration in milliseconds.
        duration_ms: u32,
    },
    /// Raw server control-plane text message not consumed directly by the transport layer
    /// (for example `apps`, `media`, `stream_info`, or future extensions).
    ControlText(Counted<String>),
    /// The session cannot be opened again: its server presents a certificate its user has not trusted.
    UntrustedCertificate(UntrustedCertificate),
    /// Non-fatal diagnostic notice or server warning.
    Notice(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_is_known_by_the_name_it_is_saved_under() {
        for choice in [
            TransportChoice::Automatic,
            TransportChoice::WebTransport,
            TransportChoice::WebRtc,
            TransportChoice::WebSockets,
        ] {
            assert_eq!(TransportChoice::parse(choice.as_str()), Some(choice));
            let saved = serde_json::to_value(choice).expect("a value");
            assert_eq!(saved, choice.as_str());
        }
        assert_eq!(
            TransportChoice::parse(" WebRTC"),
            Some(TransportChoice::WebRtc)
        );
        assert_eq!(TransportChoice::parse("udp"), None);
    }
}
