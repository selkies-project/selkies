/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Async SealSkin end-user HTTP/HTTPS API client built on `hyper` and `hyper-rustls`.
//!
//! Shares [`selkies_client_core::tls::build_rustls_client_config`] so self-signed SealSkin
//! servers verify cleanly under Trust-On-First-Use (TOFU) or exact SHA-256 certificate pinning.
//!
//! Supports both authentication modes transparently:
//! - [`SealSkinAuth::ApplicationKey`]: attaches `Authorization: Bearer <key>` (with any `@host`
//!   hint stripped) and `X-Sealskin-App: native` to plaintext JSON requests.
//! - [`SealSkinAuth::KeyFile`]: automatically establishes an E2EE v2 session
//!   (`POST /api/handshake/initiate` + `POST /api/handshake/exchange`), signs a fresh RS256 JWT
//!   per request, attaches `X-Session-ID`, seals JSON request payloads and opens JSON response
//!   [`Envelope`] payloads with AES-256-GCM, and performs a bounded one-shot re-handshake if the
//!   server signals session expiry.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpInfo;
use hyper_util::rt::TokioExecutor;
use selkies_client_core::TlsPolicy;
use selkies_client_core::http::patience;
use selkies_client_core::reach::{Reach, Ways};
use selkies_client_core::tls::build_rustls_client_config;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::Mutex;
use url::Url;

use crate::auth::{
    APP_HEADER_NAME, APP_HEADER_VALUE, KeyFile, SealSkinAuth, ServerProfile, hex_encode_lower,
};
use crate::e2ee::{
    E2eeSession, E2eeV2PinStore, Envelope, HandshakeExchangeResponse, HandshakeInitiateResponse,
    MemoryE2eePinStore, PendingHandshake,
};
use crate::error::{Result, SealSkinError};
use crate::session_origin::{SessionHandoff, session_host};

/// Header carrying the active E2EE v2 session identifier on Key-File API requests.
pub const SESSION_ID_HEADER: &str = "x-session-id";

/// Header carrying a client-generated idempotency key on launch requests.
pub const IDEMPOTENCY_KEY_HEADER: &str = "x-idempotency-key";

/// Maximum JSON API response size (8 MiB).
const MAX_JSON_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum binary media (icon / screenshot) response size (16 MiB).
const MAX_BINARY_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum transient gateway retries (`502`/`503`/`504`) for idempotent launch POSTs.
const MAX_LAUNCH_GATEWAY_RETRIES: usize = 3;
/// How much longer than others a request that begins something may take.
const LAUNCHES: Duration = Duration::from_secs(240);

/// Response payload from `POST /api/admin/status`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AdminStatus {
    /// Server status summary string (for example `"ok"`).
    #[serde(default)]
    pub status: String,
    /// Optional SealSkin server version string.
    #[serde(default)]
    pub version: Option<String>,
    /// Optional E2EE protocol version advertised by the server.
    #[serde(default)]
    pub e2ee: Option<u32>,
    /// Optional session origin port advertised by the server.
    #[serde(default)]
    pub session_port: Option<u16>,
    /// Optional primary session origin hostname advertised by the server.
    #[serde(default)]
    pub session_host: Option<String>,
    /// Optional list of session hostnames / wildcard patterns advertised by the server.
    #[serde(default)]
    pub session_hosts: Vec<String>,
    /// Optional authenticated username echoed by the server.
    #[serde(default)]
    pub username: Option<String>,
    /// Any additional status fields returned by the server.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Application catalog entry returned by `POST /api/applications`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Application {
    /// Unique application identifier used for icon lookup and launch requests.
    pub id: String,
    /// Display name of the application.
    #[serde(default)]
    pub name: String,
    /// Optional human-readable description.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional catalog category label (accepts `"category"` and `"type"`).
    #[serde(default, alias = "type")]
    pub category: Option<String>,
    /// Optional container image name.
    #[serde(default)]
    pub image: Option<String>,
    /// Optional icon or logo path or identifier (accepts `"icon"` and `"logo"`).
    #[serde(default, alias = "logo")]
    pub icon: Option<String>,
    /// Whether this application accepts URL launch handoffs (accepts `"supports_url"` and
    /// `"url_support"`).
    #[serde(default, alias = "url_support")]
    pub supports_url: bool,
    /// Whether this application accepts file launch handoffs.
    #[serde(default)]
    pub supports_file: bool,
    /// Whether a session of it can keep its files in a home directory.
    #[serde(default)]
    pub home_directories: bool,
    /// Whether it starts from a template of its own, and then has no home but its own.
    #[serde(default)]
    pub is_meta_app: bool,
    /// The endings of the files it opens.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Whether this application supports NVIDIA GPU acceleration.
    #[serde(default)]
    pub nvidia_support: bool,
    /// Whether this application supports DRI3 GPU acceleration.
    #[serde(default)]
    pub dri3_support: bool,
    /// Optional MIME types accepted by this application.
    #[serde(default)]
    pub mime_types: Vec<String>,
    /// Additional catalog metadata fields.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Deserializes an optional timestamp/identifier that a server may encode as either a JSON string
/// or a JSON number (for example Python `time.time()` floats like `1798257245.56`).
fn deserialize_opt_string_or_number<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        Some(other) => Some(other.to_string()),
    })
}

/// Active or recent SealSkin session returned by `GET /api/sessions`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Unique session identifier.
    #[serde(alias = "id")]
    pub session_id: String,
    /// Optional application identifier for this session.
    #[serde(default, alias = "application_id", alias = "provider_app_id")]
    pub app_id: Option<String>,
    /// Optional human-readable application name.
    #[serde(default, alias = "application_name")]
    pub app_name: Option<String>,
    /// Session lifecycle state (for example `"running"`, `"starting"`, `"stopped"`).
    #[serde(default)]
    pub status: String,
    /// Optional direct session URL or origin-relative path.
    #[serde(default, alias = "session_url")]
    pub url: Option<String>,
    /// Optional Selkies bearer/session token for connecting directly to the session stream.
    #[serde(default, alias = "access_token")]
    pub token: Option<String>,
    /// Optional session host override.
    #[serde(default)]
    pub host: Option<String>,
    /// Optional session port override.
    #[serde(default)]
    pub port: Option<u16>,
    /// Optional persistent home directory attached to this session.
    #[serde(default, alias = "home_name", alias = "home")]
    pub homedir: Option<String>,
    /// Optional creation timestamp string (accepts ISO strings or UNIX epoch numbers).
    #[serde(default, deserialize_with = "deserialize_opt_string_or_number")]
    pub created_at: Option<String>,
    /// Additional session fields returned by the server.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Request payload for `POST /api/launch/simple`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LaunchSimpleRequest {
    /// Application identifier to launch.
    #[serde(rename = "application_id", alias = "app_id")]
    pub app_id: String,
    /// Optional persistent home directory name.
    #[serde(
        rename = "home_name",
        alias = "homedir",
        skip_serializing_if = "Option::is_none"
    )]
    pub homedir: Option<String>,
    /// Optional requested initial resolution string (for example `"1920x1080"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// Optional extra launch parameters.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Request payload for `POST /api/launch/url`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LaunchUrlRequest {
    /// Application identifier to launch.
    #[serde(rename = "application_id", alias = "app_id")]
    pub app_id: String,
    /// Target URL to open inside the launched application session.
    pub url: String,
    /// Optional persistent home directory name.
    #[serde(
        rename = "home_name",
        alias = "homedir",
        skip_serializing_if = "Option::is_none"
    )]
    pub homedir: Option<String>,
    /// Optional extra launch parameters.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Request payload for `POST /api/launch/file`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LaunchFileRequest {
    /// Application identifier to launch.
    #[serde(rename = "application_id", alias = "app_id")]
    pub app_id: String,
    /// The file, as [`SealSkinClient::upload`] left it.
    #[serde(flatten)]
    pub file: Uploaded,
    /// Whether the application opens the file, or only finds it among the session's.
    pub open_file_on_launch: bool,
    /// Optional persistent home directory name.
    #[serde(
        rename = "home_name",
        alias = "homedir",
        skip_serializing_if = "Option::is_none"
    )]
    pub homedir: Option<String>,
    /// Optional extra launch parameters.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Tagged launch payload accepted by [`SealSkinClient::launch_and_poll`].
#[derive(Clone, Debug, PartialEq)]
pub enum LaunchRequest {
    /// Simple application launch (`POST /api/launch/simple`).
    Simple(LaunchSimpleRequest),
    /// URL handoff application launch (`POST /api/launch/url`).
    Url(LaunchUrlRequest),
    /// File handoff application launch (`POST /api/launch/file`).
    File(LaunchFileRequest),
}

/// Immediate response from `POST /api/launch/{simple,url,file}`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LaunchResponse {
    /// Asynchronous launch progress identifier polled via `GET /api/launch/progress/{launch_id}`.
    #[serde(default)]
    pub launch_id: Option<String>,
    /// Session identifier when already assigned.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Initial launch status string.
    #[serde(default)]
    pub status: Option<String>,
    /// Optional direct session URL or path when immediately ready.
    #[serde(default, alias = "session_url")]
    pub url: Option<String>,
    /// Optional Selkies session token when immediately ready.
    #[serde(default, alias = "access_token")]
    pub token: Option<String>,
    /// Optional session port override.
    #[serde(default)]
    pub port: Option<u16>,
    /// Optional informational message.
    #[serde(default)]
    pub message: Option<String>,
    /// Additional response fields.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Status response returned by `GET /api/launch/progress/{launch_id}`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LaunchProgress {
    /// Launch identifier echoed by the server.
    #[serde(default)]
    pub launch_id: Option<String>,
    /// Current launch state (for example `"pending"`, `"starting"`, `"ready"`, `"failed"`).
    #[serde(default)]
    pub status: String,
    /// Optional numeric progress indicator (`0.0..=100.0` or `0.0..=1.0`).
    #[serde(default)]
    pub progress: Option<f32>,
    /// Optional current launch phase label.
    #[serde(default)]
    pub stage: Option<String>,
    /// Optional status message.
    #[serde(default)]
    pub message: Option<String>,
    /// Optional error description when `status` indicates failure.
    #[serde(default)]
    pub error: Option<String>,
    /// Session identifier once the container/session is created.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Direct session URL or path once ready.
    #[serde(default, alias = "session_url")]
    pub url: Option<String>,
    /// Optional Selkies session token once ready.
    #[serde(default, alias = "access_token")]
    pub token: Option<String>,
    /// Optional session port override.
    #[serde(default)]
    pub port: Option<u16>,
    /// Additional progress fields.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Terminal result returned by [`SealSkinClient::launch_and_poll`] once a session is ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchResult {
    /// Ready SealSkin session identifier.
    pub session_id: String,
    /// Optional direct session URL or relative path returned by the server.
    pub url: Option<String>,
    /// Optional Selkies bearer/session token.
    pub token: Option<String>,
    /// Optional session port override.
    pub port: Option<u16>,
    /// Terminal launch status reported by the server.
    pub status: String,
}

/// A file whose chunks the server holds, as [`SealSkinClient::upload`] sent them, until a session
/// takes it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uploaded {
    /// The name the file is to have.
    pub filename: String,
    /// The server's name for the upload.
    pub upload_id: String,
    /// How many chunks it came in.
    pub total_chunks: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ApplicationsWire {
    List(Vec<Application>),
    Wrapped {
        #[serde(alias = "apps")]
        applications: Vec<Application>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SessionsWire {
    List(Vec<SessionInfo>),
    Wrapped { sessions: Vec<SessionInfo> },
}

#[derive(Deserialize)]
struct HomeDirsWire {
    home_dirs: Vec<String>,
}

#[derive(Serialize)]
struct UploadInitiateRequest<'a> {
    filename: &'a str,
    total_size: u64,
}

#[derive(Deserialize)]
struct UploadInitiateResponse {
    upload_id: String,
}

#[derive(Serialize)]
struct UploadChunkRequest<'a> {
    upload_id: &'a str,
    chunk_index: u64,
    #[serde(rename = "chunk_data_b64")]
    data: String,
}

/// The bytes of a file that go in one request. The server takes up to 8 MiB.
const CHUNK: u64 = 1024 * 1024;

/// Authenticated async HTTP/HTTPS client for the SealSkin end-user API.
#[derive(Clone)]
pub struct SealSkinClient {
    http: Client<HttpsConnector<Ways>, Full<Bytes>>,
    /// The address the last answer that named sessions came from. Whoever has the server's name lead
    /// elsewhere afterwards gets some other answer from there, and none that counts.
    answered_from: Arc<parking_lot::Mutex<Option<IpAddr>>>,
    base_url: Url,
    base_prefix: String,
    host_key: String,
    profile: ServerProfile,
    pin_store: Arc<dyn E2eeV2PinStore>,
    e2ee_session: Arc<Mutex<Option<E2eeSession>>>,
}

impl std::fmt::Debug for SealSkinClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealSkinClient")
            .field("base_url", &self.base_url.as_str())
            .field("host_key", &self.host_key)
            .field("profile", &self.profile)
            .finish()
    }
}

/// An HTTP client that takes the certificates `tls` trusts for `host_key`, and goes as far as
/// `reach`.
pub(crate) fn https_client(
    tls: &TlsPolicy,
    host_key: &str,
    reach: Reach,
) -> Result<Client<HttpsConnector<Ways>, Full<Bytes>>> {
    let tls_config = build_rustls_client_config(tls, host_key)?;
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config((*tls_config).clone())
        .https_or_http()
        .enable_http1()
        .wrap_connector(reach.connector());
    Ok(Client::builder(TokioExecutor::new()).build(connector))
}

impl SealSkinClient {
    /// Creates a new [`SealSkinClient`] from `profile` using an ephemeral in-memory E2EE v2
    /// downgrade pin store.
    pub fn new(profile: ServerProfile) -> Result<Self> {
        Self::with_pin_store(profile, Arc::new(MemoryE2eePinStore::new()))
    }

    /// Creates a new [`SealSkinClient`] from `profile` with a caller-supplied persistent
    /// [`E2eeV2PinStore`].
    pub fn with_pin_store(
        profile: ServerProfile,
        pin_store: Arc<dyn E2eeV2PinStore>,
    ) -> Result<Self> {
        let (base_url, base_prefix, host_key) = parse_base_url(&profile.url, profile.api_port)?;
        let http = https_client(&profile.effective_tls_policy(), &host_key, Reach::Anywhere)?;

        Ok(Self {
            http,
            answered_from: Arc::default(),
            base_url,
            base_prefix,
            host_key,
            profile,
            pin_store,
            e2ee_session: Arc::new(Mutex::new(None)),
        })
    }

    /// Returns the normalized HTTP(S) base URL of the SealSkin API server.
    #[must_use]
    pub const fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Returns the canonical `"host:port"` key used for TLS TOFU pinning.
    #[must_use]
    pub fn host_key(&self) -> &str {
        &self.host_key
    }

    /// Returns the underlying [`ServerProfile`].
    #[must_use]
    pub const fn profile(&self) -> &ServerProfile {
        &self.profile
    }

    /// Ensures an E2EE v2 session is active (for [`SealSkinAuth::KeyFile`]) and returns its
    /// `session_id`.
    ///
    /// Returns [`SealSkinError::Auth`] if the client is not configured with a [`KeyFile`].
    pub async fn handshake(&self) -> Result<String> {
        let key_file = match &self.profile.auth {
            SealSkinAuth::KeyFile(kf) => kf.as_ref(),
            _ => {
                return Err(SealSkinError::Auth(
                    "E2EE v2 handshake requires KeyFile authentication".to_owned(),
                ));
            }
        };
        let session = self.ensure_e2ee_session(key_file, false).await?;
        Ok(session.session_id().to_owned())
    }

    /// Builds a [`SessionHandoff`] for a [`SessionInfo`] using this client's resolved host,
    /// session port, and TLS verification policy.
    #[must_use]
    pub fn session_handoff(
        &self,
        session: &SessionInfo,
        resolved_origin_host: Option<&str>,
    ) -> SessionHandoff {
        let origin_host = session_host(
            self.base_url.as_str(),
            resolved_origin_host.or(session.host.as_deref()),
        );
        let port = session
            .port
            .unwrap_or_else(|| self.profile.effective_session_port());
        let mut handoff = SessionHandoff::new(&session.session_id, origin_host, port);
        handoff.session_url.clone_from(&session.url);
        handoff.token.clone_from(&session.token);
        handoff
            .tls_fingerprint
            .clone_from(&self.profile.tls_fingerprint);
        handoff.tls_policy = self.profile.effective_tls_policy();
        handoff
    }

    /// Builds a [`SessionHandoff`] from a terminal [`LaunchResult`] using this client's resolved
    /// host, session port, and TLS verification policy.
    #[must_use]
    pub fn launch_result_handoff(
        &self,
        launch: &LaunchResult,
        resolved_origin_host: Option<&str>,
    ) -> SessionHandoff {
        let origin_host = session_host(self.base_url.as_str(), resolved_origin_host);
        let port = launch
            .port
            .unwrap_or_else(|| self.profile.effective_session_port());
        let mut handoff = SessionHandoff::new(&launch.session_id, origin_host, port);
        handoff.session_url.clone_from(&launch.url);
        handoff.token.clone_from(&launch.token);
        handoff
            .tls_fingerprint
            .clone_from(&self.profile.tls_fingerprint);
        handoff.tls_policy = self.profile.effective_tls_policy();
        handoff
    }

    /// Converts `handoff` into a ready-to-stream [`selkies_client_core::ClientConfig`], exchanging
    /// SealSkin's one-time `?access_token=...` redirect URL for its authenticated session proxy
    /// `Cookie` header when present.
    ///
    /// SealSkin's reverse proxy routes requests carrying `?access_token=...` to the initial-auth
    /// redirect handler (which sets `sealskin_session_<id>=<token>` via `Set-Cookie`), whereas
    /// subsequent HTTP/WebSocket traffic under `/<session_id>/...` authenticates via that cookie.
    pub async fn prepare_session_config(
        &self,
        handoff: &SessionHandoff,
    ) -> Result<selkies_client_core::ClientConfig> {
        let mut cfg = handoff.to_client_config()?;
        cfg.reach = Reach::of(*self.answered_from.lock());
        let Ok(mut parsed) = Url::parse(&cfg.endpoint) else {
            return Ok(cfg);
        };
        if let Some((session, token)) = room_of(&parsed) {
            cfg.cookie = format!("collab_token_{session}={token}");
            parsed.set_path(&format!("/{session}/"));
            parsed.set_query(None);
            cfg.endpoint = parsed.into();
            cfg.auth = selkies_client_core::AuthConfig::Token { token };
            return Ok(cfg);
        }
        let has_access_token = parsed.query_pairs().any(|(k, _)| k == "access_token");
        if !has_access_token {
            return Ok(cfg);
        }

        let uri: http::Uri = parsed
            .as_str()
            .parse()
            .map_err(|e| SealSkinError::InvalidUrl(format!("invalid session URL: {e}")))?;
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .body(Full::new(Bytes::new()))
            .map_err(|e| {
                SealSkinError::Http(format!("failed building session auth request: {e}"))
            })?;

        // Its certificate is one of its own address, which is seldom the API's.
        let host = parsed.host_str().unwrap_or_default();
        let port = parsed.port_or_known_default().unwrap_or(443);
        let http = https_client(
            &self.profile.effective_tls_policy(),
            &format!("{host}:{port}"),
            cfg.reach,
        )?;
        let response = http.request(req).await.map_err(|e| {
            if let Some(untrusted) = SealSkinError::of_certificate(&e) {
                return untrusted;
            }
            SealSkinError::Http(format!(
                "failed exchanging SealSkin session access_token at {}: {e}",
                parsed.path()
            ))
        })?;
        let status = response.status();
        let cookies: Vec<String> = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|val| val.to_str().ok())
            .filter_map(|raw| raw.split(';').next())
            .map(str::trim)
            .filter(|pair| !pair.is_empty() && pair.contains('='))
            .map(str::to_owned)
            .collect();

        if !(status.is_success() || status.is_redirection()) {
            return Err(SealSkinError::HttpStatus {
                status: status.as_u16(),
                path: parsed.path().to_owned(),
                body: format!(
                    "session cookie exchange rejected with HTTP {}",
                    status.as_u16()
                ),
            });
        }

        // Remove `access_token` from the streaming URL so the proxy routes `/api/websockets`
        // directly to the container via `forward_auth /internal/resolve_session/{session_id}`.
        let kept_query: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| k != "access_token")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept_query.is_empty() {
            parsed.set_query(None);
        } else {
            let mut pairs = parsed.query_pairs_mut();
            pairs.clear();
            for (k, v) in kept_query {
                pairs.append_pair(&k, &v);
            }
        }
        cfg.endpoint = parsed.into();
        if !cookies.is_empty() {
            cfg.auth = selkies_client_core::AuthConfig::Cookie {
                cookie: cookies.join("; "),
            };
        }
        Ok(cfg)
    }

    /// Queries server status via `POST /api/admin/status`.
    pub async fn status(&self) -> Result<AdminStatus> {
        self.request_json(
            Method::POST,
            "/api/admin/status",
            Some(&serde_json::json!({})),
            &[],
        )
        .await
    }

    /// Lists available applications from the catalog via `POST /api/applications`.
    pub async fn list_applications(&self) -> Result<Vec<Application>> {
        let wire: ApplicationsWire = self
            .request_json(
                Method::POST,
                "/api/applications",
                Some(&serde_json::json!({})),
                &[],
            )
            .await?;
        Ok(match wire {
            ApplicationsWire::List(apps) => apps,
            ApplicationsWire::Wrapped { applications } => applications,
        })
    }

    /// Downloads an application's icon bytes via `GET /api/app_icon/{app_id}`.
    pub async fn app_icon(&self, app_id: &str) -> Result<Bytes> {
        let segment = validate_path_segment("app_id", app_id)?;
        let route = format!("/api/app_icon/{segment}");
        self.request_binary(Method::GET, &route).await
    }

    /// Fetches a relative binary SealSkin asset such as `/api/logos/{hash}`,
    /// `/api/app_icon/{app_id}`, or `/api/sessions/{session_id}/screenshot`.
    ///
    /// Rejects any path that does not start with `/api/` or contains path traversal (`..`),
    /// query strings (`?`), fragments (`#`), backslashes, control characters, or whitespace.
    pub async fn fetch_asset(&self, path: &str) -> Result<Bytes> {
        let validated = validate_api_asset_path(path)?;
        self.request_binary(Method::GET, validated).await
    }

    /// Lists active sessions via `GET /api/sessions`.
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let wire: SessionsWire = self
            .request_sessions::<(), _>(Method::GET, "/api/sessions", None, &[])
            .await?;
        Ok(match wire {
            SessionsWire::List(sessions) => sessions,
            SessionsWire::Wrapped { sessions } => sessions,
        })
    }

    /// Stops and removes a running session via `DELETE /api/sessions/{session_id}`.
    pub async fn stop_session(&self, session_id: &str) -> Result<()> {
        let segment = validate_path_segment("session_id", session_id)?;
        let route = format!("/api/sessions/{segment}");
        let _: serde_json::Value = self
            .request_json_or_empty(Method::DELETE, &route, None::<&()>, &[])
            .await?;
        Ok(())
    }

    /// Launches a simple application session via `POST /api/launch/simple`.
    pub async fn launch_simple(&self, req: &LaunchSimpleRequest) -> Result<LaunchResponse> {
        self.request_sessions(Method::POST, "/api/launch/simple", Some(req), &[])
            .await
    }

    /// Launches an application session to open a URL via `POST /api/launch/url`.
    pub async fn launch_url(&self, req: &LaunchUrlRequest) -> Result<LaunchResponse> {
        self.request_sessions(Method::POST, "/api/launch/url", Some(req), &[])
            .await
    }

    /// Launches an application session to open a file via `POST /api/launch/file`.
    pub async fn launch_file(&self, req: &LaunchFileRequest) -> Result<LaunchResponse> {
        self.request_sessions(Method::POST, "/api/launch/file", Some(req), &[])
            .await
    }

    /// Polls launch progress once via `GET /api/launch/progress/{launch_id}`.
    pub async fn launch_progress(&self, launch_id: &str) -> Result<LaunchProgress> {
        let segment = validate_path_segment("launch_id", launch_id)?;
        let route = format!("/api/launch/progress/{segment}");
        self.request_json::<(), _>(Method::GET, &route, None, &[])
            .await
    }

    /// Performs a gateway-resilient launch with an `X-Idempotency-Key` header and polls
    /// `GET /api/launch/progress/{launch_id}` until the session is ready or `timeout` elapses.
    ///
    /// Retries transient `502`/`503`/`504` gateway responses on the initial launch POST with the
    /// same `X-Idempotency-Key` so duplicate sessions are never spawned.
    pub async fn launch_and_poll(
        &self,
        request: &LaunchRequest,
        poll_interval: Duration,
        timeout: Duration,
    ) -> Result<LaunchResult> {
        let idempotency_key = generate_idempotency_key()?;
        let extra_headers = [(IDEMPOTENCY_KEY_HEADER, idempotency_key.as_str())];
        let deadline = Instant::now() + timeout;

        let mut attempt = 0usize;
        let launch_resp: LaunchResponse = loop {
            let res = match request {
                LaunchRequest::Simple(r) => {
                    self.request_sessions(
                        Method::POST,
                        "/api/launch/simple",
                        Some(r),
                        &extra_headers,
                    )
                    .await
                }
                LaunchRequest::Url(r) => {
                    self.request_sessions(Method::POST, "/api/launch/url", Some(r), &extra_headers)
                        .await
                }
                LaunchRequest::File(r) => {
                    self.request_sessions(Method::POST, "/api/launch/file", Some(r), &extra_headers)
                        .await
                }
            };
            match res {
                Ok(resp) => break resp,
                Err(err)
                    if is_transient_gateway_error(&err)
                        && attempt < MAX_LAUNCH_GATEWAY_RETRIES
                        && Instant::now() < deadline =>
                {
                    attempt += 1;
                    let backoff = Duration::from_millis(100 * u64::try_from(attempt).unwrap_or(1));
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    tokio::time::sleep(backoff.min(remaining)).await;
                }
                Err(err) => return Err(err),
            }
        };

        // If the server already returned a ready session with no launch_id to poll, finish immediately.
        if let Some(session_id) = launch_resp.session_id.clone()
            && (launch_resp.launch_id.is_none()
                || launch_resp
                    .status
                    .as_deref()
                    .is_some_and(is_launch_ready_status))
        {
            return Ok(LaunchResult {
                session_id,
                url: launch_resp.url,
                token: launch_resp.token,
                port: launch_resp.port,
                status: launch_resp.status.unwrap_or_else(|| "ready".to_owned()),
            });
        }

        let launch_id = launch_resp.launch_id.ok_or_else(|| {
            SealSkinError::LaunchFailed(
                "launch response contained neither `launch_id` nor ready `session_id`".to_owned(),
            )
        })?;

        loop {
            let progress = match self.launch_progress(&launch_id).await {
                Ok(p) => p,
                Err(err) if is_transient_gateway_error(&err) && Instant::now() < deadline => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    tokio::time::sleep(poll_interval.min(remaining)).await;
                    continue;
                }
                Err(err) => return Err(err),
            };

            if is_launch_failed_status(&progress.status) {
                let reason = progress
                    .error
                    .or(progress.message)
                    .unwrap_or_else(|| format!("launch status `{}`", progress.status));
                return Err(SealSkinError::LaunchFailed(reason));
            }

            if is_launch_ready_status(&progress.status) {
                let session_id = progress
                    .session_id
                    .or(launch_resp.session_id.clone())
                    .ok_or_else(|| {
                        SealSkinError::LaunchFailed(
                            "launch reached ready state without a `session_id`".to_owned(),
                        )
                    })?;
                return Ok(LaunchResult {
                    session_id,
                    url: progress.url.or(launch_resp.url),
                    token: progress.token.or(launch_resp.token),
                    port: progress.port.or(launch_resp.port),
                    status: progress.status,
                });
            }

            if Instant::now() >= deadline {
                return Err(SealSkinError::LaunchFailed(format!(
                    "launch `{launch_id}` timed out while in state `{}`",
                    progress.status
                )));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::time::sleep(poll_interval.min(remaining)).await;
        }
    }

    /// Sends a URL to an already running session via `POST /api/sessions/{session_id}/open_url`.
    pub async fn open_url_in_session(&self, session_id: &str, url: &str) -> Result<()> {
        let segment = validate_path_segment("session_id", session_id)?;
        let route = format!("/api/sessions/{segment}/open_url");
        let payload = serde_json::json!({ "url": url });
        let _: serde_json::Value = self
            .request_json_or_empty(Method::POST, &route, Some(&payload), &[])
            .await?;
        Ok(())
    }

    /// Puts an uploaded file among the files of a running session via
    /// `POST /api/sessions/{session_id}/send_file`.
    pub async fn send_file_to_session(&self, session_id: &str, file: &Uploaded) -> Result<()> {
        let segment = validate_path_segment("session_id", session_id)?;
        let route = format!("/api/sessions/{segment}/send_file");
        let _: serde_json::Value = self
            .request_json_or_empty(Method::POST, &route, Some(file), &[])
            .await?;
        Ok(())
    }

    /// Fetches a session thumbnail/screenshot image via `GET /api/sessions/{session_id}/screenshot`.
    ///
    /// Supports both raw binary image responses (JPEG/PNG) and SealSkin JSON responses wrapping a
    /// base64 or `data:<mime>;base64,...` image string under `"image"`, `"screenshot"`, or `"data"`.
    pub async fn session_screenshot(&self, session_id: &str) -> Result<Bytes> {
        let segment = validate_path_segment("session_id", session_id)?;
        let route = format!("/api/sessions/{segment}/screenshot");
        let raw = self.request_binary(Method::GET, &route).await?;
        decode_screenshot_payload(raw)
    }

    /// The names of the user's home directories, via `GET /api/homedirs`.
    pub async fn list_homedirs(&self) -> Result<Vec<String>> {
        let wire: HomeDirsWire = self
            .request_json::<(), _>(Method::GET, "/api/homedirs", None, &[])
            .await?;
        Ok(wire.home_dirs)
    }

    /// Creates a home directory via `POST /api/homedirs`. Its name takes letters and digits of
    /// ASCII, `_`, and `-`.
    pub async fn create_homedir(&self, name: &str) -> Result<()> {
        let payload = serde_json::json!({ "home_name": validate_path_segment("home", name)? });
        let _: serde_json::Value = self
            .request_json_or_empty(Method::POST, "/api/homedirs", Some(&payload), &[])
            .await?;
        Ok(())
    }

    /// Deletes a home directory, and what is in it, via `DELETE /api/homedirs/{name}`.
    pub async fn delete_homedir(&self, name: &str) -> Result<()> {
        let clean = validate_path_segment("homedir", name)?;
        let route = format!("/api/homedirs/{clean}");
        let _: serde_json::Value = self
            .request_json_or_empty(Method::DELETE, &route, None::<&()>, &[])
            .await?;
        Ok(())
    }

    /// Uploads the `size` bytes of `file` in chunks, for a session to take
    /// ([`Self::send_file_to_session`], [`LaunchFileRequest`]). `sent` hears how many are there after
    /// each chunk. What came of an upload that fails is given up.
    ///
    /// # Errors
    ///
    /// Where the server refuses it, and where `file` ends before its `size`.
    pub async fn upload(
        &self,
        filename: &str,
        size: u64,
        mut file: impl AsyncRead + Unpin,
        mut sent: impl FnMut(u64),
    ) -> Result<Uploaded> {
        let request = UploadInitiateRequest {
            filename,
            total_size: size,
        };
        let begun: UploadInitiateResponse = self
            .request_json(Method::POST, "/api/upload/initiate", Some(&request), &[])
            .await?;
        let uploaded = Uploaded {
            filename: filename.to_owned(),
            upload_id: begun.upload_id,
            total_chunks: size.div_ceil(CHUNK).max(1),
        };
        let chunks = async {
            let mut left = size;
            for chunk_index in 0..uploaded.total_chunks {
                let mut chunk = vec![0; left.min(CHUNK) as usize];
                file.read_exact(&mut chunk)
                    .await
                    .map_err(|err| SealSkinError::Protocol(format!("{filename}: {err}")))?;
                left -= chunk.len() as u64;
                let request = UploadChunkRequest {
                    upload_id: &uploaded.upload_id,
                    chunk_index,
                    data: BASE64.encode(chunk),
                };
                let _: serde_json::Value = self
                    .request_json_or_empty(Method::POST, "/api/upload/chunk", Some(&request), &[])
                    .await?;
                sent(size - left);
            }
            Ok(())
        };
        if let Err(err) = chunks.await {
            if let Ok(id) = validate_path_segment("upload_id", &uploaded.upload_id) {
                let route = format!("/api/upload/{id}");
                let _ = self
                    .request_json_or_empty::<(), serde_json::Value>(
                        Method::DELETE,
                        &route,
                        None,
                        &[],
                    )
                    .await;
            }
            return Err(err);
        }
        Ok(uploaded)
    }

    /// Performs an E2EE v2 handshake if no session is cached (or if `force_refresh` is `true`).
    async fn ensure_e2ee_session(
        &self,
        key_file: &KeyFile,
        force_refresh: bool,
    ) -> Result<E2eeSession> {
        let mut guard = self.e2ee_session.lock().await;
        if !force_refresh && let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        *guard = None;

        let (pending, init_req) = PendingHandshake::start(
            &key_file.server_public_key,
            key_file.requires_e2ee_v2(),
            Arc::clone(&self.pin_store),
        )?;

        let jwt1 = key_file.sign_jwt()?;
        let init_body = serde_json::to_vec(&init_req)?;
        let init_raw = self
            .send_raw_http(
                Method::POST,
                "/api/handshake/initiate",
                Some("application/json"),
                Bytes::from(init_body),
                &[(header::AUTHORIZATION.as_str(), &format!("Bearer {jwt1}"))],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?
            .body;
        let init_resp: HandshakeInitiateResponse = serde_json::from_slice(&init_raw)?;

        let (awaiting, exchange_req) = pending.process_initiate(&init_resp)?;

        let jwt2 = key_file.sign_jwt()?;
        let exchange_body = serde_json::to_vec(&exchange_req)?;
        let exchange_raw = self
            .send_raw_http(
                Method::POST,
                "/api/handshake/exchange",
                Some("application/json"),
                Bytes::from(exchange_body),
                &[(header::AUTHORIZATION.as_str(), &format!("Bearer {jwt2}"))],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?
            .body;
        let exchange_resp: HandshakeExchangeResponse = serde_json::from_slice(&exchange_raw)?;

        let session = awaiting.finish(&exchange_resp)?;
        *guard = Some(session.clone());
        Ok(session)
    }

    /// Executes an authenticated JSON API call, sealing/opening E2EE v2 envelopes in Key-File
    /// mode and performing a one-shot re-handshake if the E2EE session expired.
    async fn request_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
        body: Option<&Req>,
        extra_headers: &[(&str, &str)],
    ) -> Result<Resp> {
        let answer = self.request_told(method, route, body, extra_headers).await;
        answer.map(|(answer, _)| answer)
    }

    /// [`Self::request_json`] for an answer that names sessions, whose sender's address says what it
    /// may name ([`Reach::of`]).
    async fn request_sessions<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
        body: Option<&Req>,
        extra_headers: &[(&str, &str)],
    ) -> Result<Resp> {
        let (answer, from) = self
            .request_told(method, route, body, extra_headers)
            .await?;
        *self.answered_from.lock() = from;
        Ok(answer)
    }

    /// [`Self::request_json`], and the address the answer came from.
    async fn request_told<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
        body: Option<&Req>,
        extra_headers: &[(&str, &str)],
    ) -> Result<(Resp, Option<IpAddr>)> {
        let plaintext_body = match body {
            Some(payload) => Some(serde_json::to_vec(payload)?),
            None => None,
        };
        let (raw, from) = self
            .request_authenticated_bytes(
                method,
                route,
                plaintext_body.as_deref(),
                extra_headers,
                MAX_JSON_RESPONSE_BYTES,
                true,
            )
            .await?;
        Ok((serde_json::from_slice(&raw)?, from))
    }

    /// Variant of [`Self::request_json`] accepting an empty `200`/`204` response body as `{}`.
    async fn request_json_or_empty<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
        body: Option<&Req>,
        extra_headers: &[(&str, &str)],
    ) -> Result<Resp> {
        let plaintext_body = match body {
            Some(payload) => Some(serde_json::to_vec(payload)?),
            None => None,
        };
        let (raw, _) = self
            .request_authenticated_bytes(
                method,
                route,
                plaintext_body.as_deref(),
                extra_headers,
                MAX_JSON_RESPONSE_BYTES,
                true,
            )
            .await?;
        if raw.is_empty() {
            return Ok(serde_json::from_slice(b"{}")?);
        }
        Ok(serde_json::from_slice(&raw)?)
    }

    /// Executes an authenticated binary GET request (for icons and session screenshots).
    async fn request_binary(&self, method: Method, route: &str) -> Result<Bytes> {
        self.request_authenticated_bytes(method, route, None, &[], MAX_BINARY_RESPONSE_BYTES, false)
            .await
            .map(|(bytes, _)| bytes)
    }

    /// Dispatches one authenticated HTTP call according to [`ServerProfile::auth`], and gives back the
    /// address the answer came from with it.
    async fn request_authenticated_bytes(
        &self,
        method: Method,
        route: &str,
        plaintext_json_body: Option<&[u8]>,
        extra_headers: &[(&str, &str)],
        max_response_bytes: usize,
        expect_json: bool,
    ) -> Result<(Bytes, Option<IpAddr>)> {
        match &self.profile.auth {
            SealSkinAuth::None => {
                let (ct, body) = match plaintext_json_body {
                    Some(b) => (Some("application/json"), Bytes::copy_from_slice(b)),
                    None => (None, Bytes::new()),
                };
                let resp = self
                    .send_raw_http(method, route, ct, body, extra_headers, max_response_bytes)
                    .await?;
                Ok((resp.body, resp.from))
            }
            SealSkinAuth::ApplicationKey(app_key) => {
                let auth_header = app_key.authorization_header();
                let mut headers = Vec::with_capacity(extra_headers.len() + 2);
                headers.push((header::AUTHORIZATION.as_str(), auth_header.as_str()));
                headers.push((APP_HEADER_NAME, APP_HEADER_VALUE));
                headers.extend_from_slice(extra_headers);

                let (ct, body) = match plaintext_json_body {
                    Some(b) => (Some("application/json"), Bytes::copy_from_slice(b)),
                    None => (None, Bytes::new()),
                };
                let resp = self
                    .send_raw_http(method, route, ct, body, &headers, max_response_bytes)
                    .await?;
                Ok((resp.body, resp.from))
            }
            SealSkinAuth::KeyFile(key_file) => {
                let mut force_refresh = false;
                for attempt in 0..2 {
                    let session = self.ensure_e2ee_session(key_file, force_refresh).await?;
                    let jwt = key_file.sign_jwt()?;
                    let auth_header = format!("Bearer {jwt}");

                    let (ct, wire_body) = match plaintext_json_body {
                        Some(plain) => {
                            let env = session.seal(plain)?;
                            (
                                Some("application/json"),
                                Bytes::from(serde_json::to_vec(&env)?),
                            )
                        }
                        None => (None, Bytes::new()),
                    };

                    let mut headers = Vec::with_capacity(extra_headers.len() + 2);
                    headers.push((header::AUTHORIZATION.as_str(), auth_header.as_str()));
                    headers.push((SESSION_ID_HEADER, session.session_id()));
                    headers.extend_from_slice(extra_headers);

                    match self
                        .send_raw_http(
                            method.clone(),
                            route,
                            ct,
                            wire_body,
                            &headers,
                            max_response_bytes,
                        )
                        .await
                    {
                        Ok(resp) => {
                            let opened = unwrap_e2ee_response(
                                &session,
                                &resp.body,
                                resp.content_type.as_deref(),
                                expect_json,
                            );
                            return opened.map(|bytes| (bytes, resp.from));
                        }
                        Err(err) if attempt == 0 && is_session_expired_error(&err) => {
                            force_refresh = true;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(SealSkinError::SessionExpired(
                    "E2EE v2 session expired after automatic re-handshake".to_owned(),
                ))
            }
        }
    }

    /// Builds a full SealSkin API URL for `route`, preserving any reverse-proxy path prefix.
    fn api_url(&self, route: &str) -> Result<Url> {
        let mut url = self.base_url.clone();
        let full_path = if self.base_prefix.is_empty() {
            route.to_owned()
        } else {
            format!("{}{route}", self.base_prefix)
        };
        url.set_path(&full_path);
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    /// Sends one raw HTTP/HTTPS request and enforces status and response size bounds.
    async fn send_raw_http(
        &self,
        method: Method,
        route: &str,
        content_type: Option<&str>,
        body: Bytes,
        extra_headers: &[(&str, &str)],
        max_response_bytes: usize,
    ) -> Result<RawHttpResponse> {
        let url = self.api_url(route)?;
        let uri: http::Uri = url
            .as_str()
            .parse()
            .map_err(|e| SealSkinError::InvalidUrl(format!("invalid HTTP URI `{url}`: {e}")))?;

        // A launch may have to make room for its container before it is answered.
        let patience = if method == Method::POST {
            LAUNCHES + patience(body.len())
        } else {
            patience(body.len())
        };
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(ct) = content_type {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        for &(name, value) in extra_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                SealSkinError::Http(format!("invalid HTTP header name `{name}`: {e}"))
            })?;
            let header_val = HeaderValue::from_str(value).map_err(|e| {
                SealSkinError::Http(format!("invalid HTTP header value for `{name}`: {e}"))
            })?;
            builder = builder.header(header_name, header_val);
        }

        let request = builder
            .body(Full::new(body))
            .map_err(|e| SealSkinError::Http(format!("failed building HTTP request: {e}")))?;

        let until = tokio::time::Instant::now() + patience;
        let late = |_| {
            let after = patience.as_secs();
            SealSkinError::Http(format!("no answer from {url} in {after} s"))
        };
        let response = tokio::time::timeout_at(until, self.http.request(request));
        let response = response.await.map_err(late)?.map_err(|err| {
            if let Some(untrusted) = SealSkinError::of_certificate(&err) {
                return untrusted;
            }
            let diag = format!("{err:?}");
            if diag.contains("TLS")
                || diag.contains("TOFU")
                || diag.contains("certificate")
                || diag.contains("Handshake")
            {
                SealSkinError::Tls(format!("HTTPS request to {} failed: {err}", self.host_key))
            } else {
                SealSkinError::Http(format!("HTTP request to {url} failed: {err}"))
            }
        })?;

        let connection = response.extensions().get::<HttpInfo>();
        let from = connection.map(|connection| connection.remote_addr().ip());
        let status = response.status();
        let resp_ct = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        let body = Limited::new(response.into_body(), max_response_bytes).collect();
        let collected = tokio::time::timeout_at(until, body)
            .await
            .map_err(late)?
            .map_err(|e| {
                SealSkinError::Http(format!(
                    "failed reading response from `{url}` (limit {max_response_bytes} bytes): {e}"
                ))
            })?;
        let resp_bytes = collected.to_bytes();

        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let snippet = body_snippet(&resp_bytes);
            if looks_like_expired_session(&snippet) {
                return Err(SealSkinError::SessionExpired(format!(
                    "HTTP {} for {}: {snippet}",
                    status.as_u16(),
                    url.path()
                )));
            }
            return Err(SealSkinError::Auth(format!(
                "HTTP {} for {}: {snippet}",
                status.as_u16(),
                url.path()
            )));
        }
        if status.as_u16() == 440 {
            return Err(SealSkinError::SessionExpired(format!(
                "HTTP 440 for {}: {}",
                url.path(),
                body_snippet(&resp_bytes)
            )));
        }
        if !status.is_success() {
            return Err(SealSkinError::HttpStatus {
                status: status.as_u16(),
                path: url.path().to_owned(),
                body: body_snippet(&resp_bytes),
            });
        }

        Ok(RawHttpResponse {
            body: resp_bytes,
            content_type: resp_ct,
            from,
        })
    }
}

struct RawHttpResponse {
    body: Bytes,
    content_type: Option<String>,
    from: Option<IpAddr>,
}

/// Opens the AES-256-GCM [`Envelope`] a server's JSON comes in, or passes on what is no JSON: a
/// picture, which a server does not seal.
///
/// # Errors
///
/// JSON outside an envelope. The envelope is there for a connection somebody else can read and write,
/// who could otherwise answer in the server's place and name the session to go to.
fn unwrap_e2ee_response(
    session: &E2eeSession,
    body: &Bytes,
    content_type: Option<&str>,
    expect_json: bool,
) -> Result<Bytes> {
    let is_json_ct = content_type.is_some_and(|ct| ct.to_ascii_lowercase().contains("json"));
    if body.is_empty() || !(expect_json || is_json_ct) {
        return Ok(body.clone());
    }
    let envelope: Envelope = serde_json::from_slice(body).map_err(|_| {
        SealSkinError::Crypto("the server's answer is not encrypted; it is not used".to_owned())
    })?;
    Ok(Bytes::from(session.open(&envelope)?))
}

/// Normalizes a SealSkin base URL into `(origin_url, base_prefix, "host:port")`.
fn parse_base_url(raw: &str, api_port_override: Option<u16>) -> Result<(Url, String, String)> {
    let mut url =
        Url::parse(raw.trim()).map_err(|e| SealSkinError::InvalidUrl(format!("`{raw}`: {e}")))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(SealSkinError::InvalidUrl(format!(
                "unsupported SealSkin API scheme `{other}`"
            )));
        }
    }
    if let Some(port) = api_port_override
        && url.port().is_none()
    {
        url.set_port(Some(port))
            .map_err(|()| SealSkinError::InvalidUrl(format!("cannot apply api_port {port}")))?;
    }
    let host = url
        .host_str()
        .ok_or_else(|| SealSkinError::InvalidUrl(format!("URL missing host: `{raw}`")))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| SealSkinError::InvalidUrl(format!("URL missing port: `{raw}`")))?;
    let host_key = format!("{host}:{port}");

    let trimmed_path = url.path().trim_end_matches('/');
    let base_prefix = if trimmed_path.is_empty() {
        String::new()
    } else if trimmed_path.starts_with('/') {
        trimmed_path.to_owned()
    } else {
        format!("/{trimmed_path}")
    };

    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok((url, base_prefix, host_key))
}

/// Validates a single URL path segment against traversal, slashes, or control characters.
fn validate_path_segment<'a>(field: &str, value: &'a str) -> Result<&'a str> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return Err(SealSkinError::InvalidUrl(format!(
            "invalid `{field}` path segment: `{value}`"
        )));
    }
    Ok(trimmed)
}

/// Validates a relative SealSkin binary asset path under `/api/`.
///
/// Requires `path` to start with `/api/`, have at least one non-empty path segment after `/api/`,
/// and contain no `..`, `.` segment, `?`, `#`, `\`, `//`, control characters, or whitespace.
fn validate_api_asset_path(path: &str) -> Result<&str> {
    if !path.starts_with("/api/")
        || path.len() <= "/api/".len()
        || path.ends_with('/')
        || path.contains("..")
        || path.contains("//")
        || path.contains('?')
        || path.contains('#')
        || path.contains('\\')
        || path.chars().any(|c| c.is_whitespace() || c.is_control())
        || path["/api/".len()..].split('/').any(|seg| seg == ".")
    {
        return Err(SealSkinError::InvalidUrl(format!(
            "invalid SealSkin asset path: `{path}`"
        )));
    }
    Ok(path)
}

/// Generates a random 128-bit lowercase hex `X-Idempotency-Key`.
fn generate_idempotency_key() -> Result<String> {
    let mut bytes = [0u8; 16];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| {
        SealSkinError::Crypto("failed generating random idempotency key".to_owned())
    })?;
    Ok(hex_encode_lower(&bytes))
}

/// Returns `true` when an error indicates a transient reverse-proxy/gateway failure safe to retry
/// with the same `X-Idempotency-Key`.
const fn is_transient_gateway_error(err: &SealSkinError) -> bool {
    matches!(
        err,
        SealSkinError::HttpStatus {
            status: 502..=504,
            ..
        }
    )
}

/// Returns `true` when an error indicates the E2EE session expired and warrants one re-handshake.
fn is_session_expired_error(err: &SealSkinError) -> bool {
    match err {
        SealSkinError::SessionExpired(_) => true,
        SealSkinError::Auth(msg) => looks_like_expired_session(msg),
        SealSkinError::HttpStatus {
            status: 400 | 401 | 403 | 440,
            body,
            ..
        } => looks_like_expired_session(body),
        _ => false,
    }
}

/// Heuristic checking server error text for E2EE session expiration messages.
fn looks_like_expired_session(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("session expired")
        || lower.contains("invalid session")
        || lower.contains("unknown session")
        || lower.contains("handshake required")
        || lower.contains("x-session-id")
}

/// Returns `true` when a SealSkin launch status indicates the session is ready for connection.
fn is_launch_ready_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "ready" | "complete" | "completed" | "running" | "success"
    )
}

/// Returns `true` when a SealSkin launch status indicates terminal failure.
fn is_launch_failed_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "failed" | "error" | "canceled" | "cancelled" | "timeout"
    )
}

/// Unwraps a SealSkin session screenshot response into raw image bytes.
///
/// If the trimmed body begins with `{`, parses it as JSON, extracts the `"image"`, `"screenshot"`,
/// or `"data"` string field, strips any `data:<mime>;base64,` prefix, and base64-decodes it.
/// Non-JSON binary payloads (such as raw PNG or JPEG bytes) are returned unchanged.
fn decode_screenshot_payload(raw: Bytes) -> Result<Bytes> {
    if raw.iter().copied().find(|b| !b.is_ascii_whitespace()) != Some(b'{') {
        return Ok(raw);
    }

    let value: serde_json::Value = serde_json::from_slice(&raw)?;
    let encoded = ["image", "screenshot", "data"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(serde_json::Value::as_str))
        .ok_or_else(|| {
            SealSkinError::Protocol(
                "session screenshot JSON missing `image`, `screenshot`, or `data` string field"
                    .to_owned(),
            )
        })?;
    let trimmed = encoded.trim();
    let payload = trimmed
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .filter(|(meta, _)| {
            let lower = meta.to_ascii_lowercase();
            lower.ends_with(";base64") || lower.contains(";base64;")
        })
        .map_or(trimmed, |(_, data)| data)
        .trim();

    let decoded = BASE64.decode(payload).map_err(|err| {
        SealSkinError::Protocol(format!("invalid base64 session screenshot payload: {err}"))
    })?;
    Ok(Bytes::from(decoded))
}

/// The session and the token of an address that is a room's (`/room/<session>?token=...`), which is what
/// SealSkin names where others take part in a session. The page at that address is for a browser. The
/// stream is where any session has its own, and two ask for that token there: SealSkin's proxy, in a
/// cookie, and the session's server behind it.
fn room_of(url: &Url) -> Option<(String, String)> {
    let session = url.path().strip_prefix("/room/")?.trim_end_matches('/');
    let token = url.query_pairs().find(|(name, _)| name == "token")?.1;
    let fits = |text: &str, also: &[u8]| {
        let is = |b: u8| b.is_ascii_alphanumeric() || also.contains(&b);
        !text.is_empty() && text.bytes().all(is)
    };
    (fits(session, b"-") && fits(&token, b"-_"))
        .then(|| (session.to_ascii_lowercase(), token.into_owned()))
}

/// Extracts a bounded UTF-8 diagnostic snippet from an HTTP error response body.
fn body_snippet(body: &[u8]) -> String {
    let slice = &body[..body.len().min(256)];
    String::from_utf8_lossy(slice).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn a_session_at_home_is_handed_over_by_a_server_at_home_alone() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let address = listener.local_addr().expect("its address");
        let (tell, mut asked) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let length = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..length]).into_owned();
                let request = request.lines().next().unwrap_or_default().to_owned();
                // Whatever is at home knows none of the server's pictures.
                let status = if request.contains("logo") { 404 } else { 200 };
                let said = if request.contains("homedirs") {
                    r#"{"home_dirs":[]}"#
                } else {
                    "[]"
                };
                let _ = tell.send(request);
                let length = said.len();
                let answer = format!(
                    "HTTP/1.1 {status} So\r\ncontent-type: application/json\r\n\
                    content-length: {length}\r\nconnection: close\r\n\r\n{said}"
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        let profile = ServerProfile::new("home", format!("http://{address}"));
        let client = SealSkinClient::new(profile).expect("a client");
        let mut handoff = SessionHandoff::new("s", "desk.example", 443);
        handoff.session_url = Some(format!("http://{address}/reboot?access_token=x"));

        for far in [None, Some(IpAddr::from([1, 1, 1, 1]))] {
            *client.answered_from.lock() = far;
            let why = client.prepare_session_config(&handoff).await;
            assert!(why.is_err(), "{far:?}");
            assert!(asked.try_recv().is_err(), "nothing was asked of it");
        }
        handoff.session_url = Some(format!("http://{address}/s/"));
        let named = client.prepare_session_config(&handoff).await.expect("one");
        assert_eq!(
            named.reach,
            Reach::Abroad,
            "nor does its session open there"
        );

        // Its name leads home by now, where something answers, but not with its sessions.
        assert!(client.fetch_asset("/api/app_logo/x").await.is_err());
        assert_eq!(client.list_homedirs().await.expect("none"), [""; 0]);
        for _ in 0..2 {
            asked.recv().await.expect("it was asked");
        }
        let named = client.prepare_session_config(&handoff).await.expect("one");
        assert_eq!(named.reach, Reach::Abroad);

        // Once it has answered from there it is at home itself.
        client.list_sessions().await.expect("an answer");
        assert!(asked.recv().await.expect("one").contains("/api/sessions"));
        handoff.session_url = Some(format!("http://{address}/s/?access_token=x"));
        let named = client.prepare_session_config(&handoff).await.expect("one");
        assert_eq!(named.reach, Reach::Anywhere);
        assert!(asked.recv().await.expect("one").contains("/s/?access"));
    }

    #[tokio::test]
    async fn a_room_is_handed_over_as_the_stream_it_is_around() {
        let profile = ServerProfile::new("seal", "https://seal.example:8443");
        let client = SealSkinClient::new(profile).expect("a client");
        let room = "0c000000-0000-4000-8000-00000000000a";
        let mut info = SessionInfo {
            session_id: room.to_owned(),
            url: Some(format!("/room/{room}?token=the-hosts_0wn")),
            ..SessionInfo::default()
        };
        let handoff = client.session_handoff(&info, None);
        let config = client.prepare_session_config(&handoff).await;
        let config = config.expect("where it is");
        assert_eq!(
            config.endpoint,
            format!("https://seal.example:8443/{room}/")
        );
        let token = "the-hosts_0wn".to_owned();
        assert_eq!(config.cookies(), format!("collab_token_{room}={token}"));
        assert_eq!(
            config.auth,
            selkies_client_core::AuthConfig::Token { token }
        );

        for other in [
            format!("/room/{room}"),
            format!("/room/{room}?token=a;b=c"),
            format!("/room/{room}/x?token=abc"),
            format!("/{room}/?token=abc"),
        ] {
            info.url = Some(other.clone());
            let handoff = client.session_handoff(&info, None);
            let config = client.prepare_session_config(&handoff).await;
            let config = config.expect("where it is");
            assert!(config.cookies().is_empty(), "{other}");
            assert!(config.endpoint.ends_with(&other), "{}", config.endpoint);
        }
    }

    #[test]
    fn an_answer_that_is_not_sealed_is_refused_where_the_session_is() {
        let session = E2eeSession::new("s", [7; 32]);
        let json = Some("application/json");
        let said = br#"{"session_id":"x","status":"ready","url":"https://elsewhere.example/"}"#;
        let sealed = session.seal(said).expect("sealed");
        let sealed = Bytes::from(serde_json::to_vec(&sealed).expect("an envelope"));
        let opened = unwrap_e2ee_response(&session, &sealed, json, true).expect("opened");
        assert_eq!(opened.as_ref(), said);

        let plain = Bytes::from_static(said);
        assert!(unwrap_e2ee_response(&session, &plain, json, true).is_err());
        assert!(unwrap_e2ee_response(&session, &plain, Some("text/plain"), true).is_err());
        assert!(unwrap_e2ee_response(&session, &plain, json, false).is_err());
        let other = E2eeSession::new("s", [8; 32]);
        assert!(unwrap_e2ee_response(&other, &sealed, json, true).is_err());

        // A picture comes as it is, and so does an answer without a body.
        let picture = Bytes::from_static(b"\x89PNG");
        let png = Some("image/png");
        let passed = unwrap_e2ee_response(&session, &picture, png, false).expect("passed");
        assert_eq!(passed, picture);
        assert!(unwrap_e2ee_response(&session, &Bytes::new(), None, true).is_ok());
    }

    #[test]
    fn validate_path_segment_rejects_traversal_and_separators() {
        assert_eq!(
            validate_path_segment("app_id", "firefox").expect("valid"),
            "firefox"
        );
        assert!(validate_path_segment("app_id", "").is_err());
        assert!(validate_path_segment("app_id", "..").is_err());
        assert!(validate_path_segment("app_id", "../etc/passwd").is_err());
        assert!(validate_path_segment("session_id", "a/b").is_err());
        assert!(validate_path_segment("homedir", "dir?x=1").is_err());
    }

    #[test]
    fn validate_api_asset_path_accepts_relative_api_paths_and_rejects_traversal_and_injections() {
        for valid in [
            "/api/logos/2bff4e12a9c0",
            "/api/logos/2bff4e12a9c0.png",
            "/api/app_icon/chrome",
            "/api/sessions/sess-123/screenshot",
        ] {
            assert_eq!(
                validate_api_asset_path(valid).expect("valid asset path"),
                valid
            );
        }

        for invalid in [
            "",
            "/api/",
            "/api/logos/",
            "api/logos/2bff",
            "/logos/2bff",
            "https://evil.example/api/logos/2bff",
            "//evil.example/api/logos/2bff",
            "/api/../admin/status",
            "/api/logos/2bff/../../etc/passwd",
            "/api/./logos/2bff",
            "/api/logos/2bff?token=leak",
            "/api/logos/2bff#fragment",
            "/api/logos/2bff with space",
            " /api/logos/2bff",
            "/api/logos/2bff\n",
            "/api/logos/2bff\\evil",
            "/api//logos/2bff",
        ] {
            assert!(
                validate_api_asset_path(invalid).is_err(),
                "expected invalid asset path to be rejected: {invalid:?}"
            );
        }
    }

    #[test]
    fn application_deserializes_real_sealskin_catalog_payload_and_legacy_aliases() {
        let real_json = r#"{
            "id": "chrome-1",
            "name": "Chrome",
            "logo": "/api/logos/2bff4e12",
            "home_directories": true,
            "nvidia_support": true,
            "dri3_support": true,
            "url_support": true,
            "type": "browser"
        }"#;
        let app: Application = serde_json::from_str(real_json).expect("parse real SealSkin app");
        assert_eq!(app.id, "chrome-1");
        assert_eq!(app.name, "Chrome");
        assert_eq!(app.icon.as_deref(), Some("/api/logos/2bff4e12"));
        assert_eq!(app.category.as_deref(), Some("browser"));
        assert!(app.home_directories);
        assert!(app.nvidia_support);
        assert!(app.dri3_support);
        assert!(app.supports_url);

        // Legacy field names ("icon", "category", "supports_url") remain accepted.
        let legacy_json = r#"{
            "id": "firefox-1",
            "name": "Firefox",
            "icon": "/api/app_icon/firefox-1",
            "category": "web",
            "supports_url": true
        }"#;
        let legacy: Application = serde_json::from_str(legacy_json).expect("parse legacy app");
        assert_eq!(legacy.icon.as_deref(), Some("/api/app_icon/firefox-1"));
        assert_eq!(legacy.category.as_deref(), Some("web"));
        assert!(legacy.supports_url);
        assert!(!legacy.nvidia_support);
        assert!(!legacy.dri3_support);
        assert!(!legacy.home_directories);
    }

    #[tokio::test]
    async fn fetch_asset_rejects_invalid_paths_and_fetches_valid_logo_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind asset loopback");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept tcp");
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.expect("read http req");
            let req_text = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req_text.starts_with("GET /api/logos/2bff4e12 HTTP/1.1\r\n"),
                "unexpected request: {req_text}"
            );
            let body = b"\x89PNG\r\n\x1a\nlogo";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.expect("write hdr");
            stream.write_all(body).await.expect("write body");
        });

        let profile = ServerProfile::new("Loopback", format!("http://{addr}"));
        let client = SealSkinClient::new(profile).expect("build client");

        // Invalid paths fail locally with InvalidUrl before touching the server.
        assert!(matches!(
            client.fetch_asset("/api/../secret").await,
            Err(SealSkinError::InvalidUrl(_))
        ));
        assert!(matches!(
            client.fetch_asset("https://evil.example/api/logos/x").await,
            Err(SealSkinError::InvalidUrl(_))
        ));
        assert!(matches!(
            client.fetch_asset("/api/logos/x?q=1").await,
            Err(SealSkinError::InvalidUrl(_))
        ));

        let fetched = client
            .fetch_asset("/api/logos/2bff4e12")
            .await
            .expect("fetch valid logo asset");
        assert_eq!(&fetched[..], b"\x89PNG\r\n\x1a\nlogo");
        server.await.expect("server ok");
    }

    #[test]
    fn decode_screenshot_payload_unwraps_json_data_uris_and_passes_raw_images() {
        let jpeg_bytes = b"\xFF\xD8\xFF\xE0\x00\x10JFIF\xFF\xD9";
        let b64_jpeg = BASE64.encode(jpeg_bytes);

        let json_image = Bytes::from(format!(
            r#"{{"image":"data:image/jpeg;base64,{b64_jpeg}"}}"#
        ));
        let unwrapped = decode_screenshot_payload(json_image).expect("unwrap data URI image JSON");
        assert_eq!(&unwrapped[..], jpeg_bytes);

        let json_screenshot = Bytes::from(format!(
            r#"  {{"screenshot": " data:image/png;base64, {} "}}  "#,
            BASE64.encode(b"\x89PNG\r\n\x1a\nSHOT")
        ));
        let unwrapped_png =
            decode_screenshot_payload(json_screenshot).expect("unwrap screenshot field JSON");
        assert_eq!(&unwrapped_png[..], b"\x89PNG\r\n\x1a\nSHOT");

        let json_plain_b64 = Bytes::from(format!(r#"{{"data":"{b64_jpeg}"}}"#));
        let unwrapped_plain =
            decode_screenshot_payload(json_plain_b64).expect("unwrap data field base64");
        assert_eq!(&unwrapped_plain[..], jpeg_bytes);

        let raw_png = Bytes::from_static(b"\x89PNG\r\n\x1a\nRAW");
        assert_eq!(
            decode_screenshot_payload(raw_png.clone()).expect("pass raw PNG"),
            raw_png
        );

        let raw_jpeg = Bytes::from_static(jpeg_bytes);
        assert_eq!(
            decode_screenshot_payload(raw_jpeg.clone()).expect("pass raw JPEG"),
            raw_jpeg
        );

        let missing_field = Bytes::from_static(br#"{"status":"ok"}"#);
        assert!(matches!(
            decode_screenshot_payload(missing_field),
            Err(SealSkinError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn session_screenshot_handles_json_data_uri_and_raw_binary_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind screenshot loopback");
        let addr = listener.local_addr().expect("local addr");
        let jpeg_bytes = b"\xFF\xD8\xFF\xE0\x00\x10JFIF\xFF\xD9";
        let png_bytes = b"\x89PNG\r\n\x1a\nSHOT";
        let json_body = format!(
            r#"{{"image":"data:image/jpeg;base64,{}"}}"#,
            BASE64.encode(jpeg_bytes)
        );

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("accept tcp");
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).await.expect("read http req");
                let req_text = String::from_utf8_lossy(&buf[..n]);
                if idx == 0 {
                    assert!(
                        req_text.starts_with("GET /api/sessions/sess-json/screenshot HTTP/1.1\r\n"),
                        "unexpected request 0: {req_text}"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        json_body.len()
                    );
                    stream.write_all(resp.as_bytes()).await.expect("write hdr");
                    stream
                        .write_all(json_body.as_bytes())
                        .await
                        .expect("write json body");
                } else {
                    assert!(
                        req_text.starts_with("GET /api/sessions/sess-raw/screenshot HTTP/1.1\r\n"),
                        "unexpected request 1: {req_text}"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png_bytes.len()
                    );
                    stream.write_all(resp.as_bytes()).await.expect("write hdr");
                    stream
                        .write_all(png_bytes)
                        .await
                        .expect("write binary body");
                }
            }
        });

        let profile = ServerProfile::new("Loopback", format!("http://{addr}"));
        let client = SealSkinClient::new(profile).expect("build client");

        let from_json = client
            .session_screenshot("sess-json")
            .await
            .expect("fetch JSON screenshot");
        assert_eq!(&from_json[..], jpeg_bytes);

        let from_raw = client
            .session_screenshot("sess-raw")
            .await
            .expect("fetch raw PNG screenshot");
        assert_eq!(&from_raw[..], png_bytes);

        server.await.expect("server ok");
    }
}
