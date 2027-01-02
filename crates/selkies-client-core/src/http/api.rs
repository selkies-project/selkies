/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Authenticated Selkies REST API client built on `hyper`, `hyper-util`, and `hyper-rustls`.
//!
//! Shares [`crate::tls::build_rustls_client_config`] with the WebSockets transport so direct
//! connections to self-signed HTTPS Selkies servers verify cleanly under Trust-On-First-Use
//! (TOFU) or exact SHA-256 certificate pinning without insecure certificate skipping.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Incoming;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Deserializer, Serialize};
use url::Url;

use crate::reach::{Reach, Ways};
use crate::tls::build_rustls_client_config;
use crate::types::{
    AuthConfig, ClientConfig, ClientCoreError, Result, TlsPolicy, Unreached, UntrustedCertificate,
};

/// Custom token header attached for [`AuthConfig::Token`] alongside `Authorization: Bearer`.
pub const SELKIES_TOKEN_HEADER: &str = "x-selkies-token";

/// Upload destination header expected by Selkies `POST /api/upload`.
pub const UPLOAD_PATH_HEADER: &str = "x-upload-path";

/// Maximum response size accepted for JSON/metadata API endpoints (4 MiB).
const MAX_JSON_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// How long a server has for the answer to a request that sends `bytes`, which may go up at 16 KB a
/// second. One that is there and says nothing would otherwise be waited for without an end.
#[must_use]
pub const fn patience(bytes: usize) -> Duration {
    Duration::from_secs(60 + bytes as u64 / 16_384)
}

/// How much of a file one upload request carries.
const UPLOAD_SLICE_BYTES: u64 = 8 * 1024 * 1024;

/// Maximum response size accepted by [`SelkiesHttpClient::fetch`] (256 MiB).
const MAX_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;

/// A string, empty where it is `null`.
fn or_empty<'de, D: Deserializer<'de>>(from: D) -> std::result::Result<String, D::Error> {
    Option::<String>::deserialize(from).map(Option::unwrap_or_default)
}

/// Response payload returned by `GET /api/status`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStatus {
    /// Active streaming mode (`"websockets"`, `"webtransport"`, or `"webrtc"`), empty while the server
    /// is between two of them.
    #[serde(default, deserialize_with = "or_empty")]
    pub current_mode: String,
    /// Streaming modes available on this server.
    #[serde(default)]
    pub available_modes: Vec<String>,
    /// Whether live mode switching (`/api/switch`) is enabled.
    #[serde(default)]
    pub enable_dual_mode: bool,
    /// Configured legacy web UI layout, if reported.
    #[serde(default)]
    pub ui_layout: Option<String>,
    /// Allowed legacy web UI layouts.
    #[serde(default)]
    pub ui_layout_allowed: Vec<String>,
    /// Whether the opt-in pure-Rust UI is enabled.
    #[serde(default)]
    pub ui_rust: bool,
    /// Active pure-Rust UI shell name, if reported.
    #[serde(default)]
    pub ui_rust_shell: Option<String>,
    /// Allowed pure-Rust UI shell names.
    #[serde(default)]
    pub ui_rust_shell_allowed: Vec<String>,
    /// Whether the Pelorus assistant panel is served.
    #[serde(default)]
    pub pelorus: bool,
}

/// Response payload returned by `GET|POST|DELETE /api/recording`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordingStatus {
    /// Whether a recording is currently active.
    #[serde(default)]
    pub active: bool,
    /// Active or most recently written output path relative to the file root.
    #[serde(default)]
    pub path: Option<String>,
    /// Display name recorded (`"primary"`, `"display2"`, etc.).
    #[serde(default)]
    pub display: Option<String>,
    /// Encoded video frames written so far.
    #[serde(default)]
    pub frames: u64,
    /// Encoded audio frames written so far.
    #[serde(default)]
    pub audio_frames: u64,
    /// Total bytes written to disk.
    #[serde(default)]
    pub bytes: u64,
    /// Recording duration in seconds.
    #[serde(default)]
    pub duration_s: f64,
    /// Recorded video width in pixels.
    #[serde(default)]
    pub width: u32,
    /// Recorded video height in pixels.
    #[serde(default)]
    pub height: u32,
    /// Optional recorder error string.
    #[serde(default)]
    pub error: Option<String>,
}

/// Single file or directory entry returned by `GET /api/file-manager/browse`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseEntry {
    /// Entry basename.
    pub name: String,
    /// Normalized path relative to the file-manager root.
    pub path: String,
    /// `true` when the entry is a directory.
    pub is_dir: bool,
    /// File size in bytes (`None` for directories).
    #[serde(default)]
    pub size: Option<u64>,
    /// Last modification timestamp string.
    #[serde(default)]
    pub mtime: String,
}

/// Response payload returned by `GET /api/file-manager/browse`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseResponse {
    /// Status string (typically `"ok"`).
    #[serde(default)]
    pub status: String,
    /// Normalized directory path relative to the file-manager root.
    #[serde(default)]
    pub path: String,
    /// Entries contained in `path`.
    #[serde(default)]
    pub entries: Vec<BrowseEntry>,
}

/// A client that connects where a [`Reach`] lets it.
type Named = Client<HttpsConnector<Ways>, Full<Bytes>>;

/// The client that may be sent to `url`, which the server named.
fn client_abroad(url: &Url) -> Result<Named> {
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https" || host.is_empty() {
        let why = format!("{url} is not asked: it is no address with https");
        return Err(ClientCoreError::InvalidUrl(why));
    }
    let tls = build_rustls_client_config(&TlsPolicy::SystemRoots, host)?;
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config((*tls).clone())
        .https_only()
        .enable_http1()
        .wrap_connector(Reach::Abroad.connector());
    Ok(Client::builder(TokioExecutor::new()).build(connector))
}

/// Authenticated async HTTP/HTTPS client for Selkies REST APIs.
#[derive(Clone, Debug)]
pub struct SelkiesHttpClient {
    client: Named,
    reach: Reach,
    base_url: Url,
    base_prefix: String,
    host_key: String,
    auth: AuthConfig,
    /// What each request has in its `Cookie` header.
    cookies: String,
}

impl SelkiesHttpClient {
    /// Builds a [`SelkiesHttpClient`] from `config`, normalizing `ws://`/`wss://` endpoints to
    /// `http://`/`https://` and wiring the shared [`crate::tls::build_rustls_client_config`]
    /// verifier so TOFU and pinned self-signed HTTPS endpoints work seamlessly.
    pub fn new(config: &ClientConfig) -> Result<Self> {
        let (base_url, base_prefix, host_key) = parse_base_endpoint(&config.endpoint)?;
        let tls_config = build_rustls_client_config(&config.effective_tls_policy(), &host_key)?;
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config((*tls_config).clone())
            .https_or_http()
            .enable_http1()
            .wrap_connector(config.reach.connector());
        let client = Client::builder(TokioExecutor::new()).build(connector);

        Ok(Self {
            client,
            reach: config.reach,
            base_url,
            base_prefix,
            host_key,
            auth: config.auth.clone(),
            cookies: config.cookies(),
        })
    }

    /// Returns the normalized HTTP(S) base URL.
    #[must_use]
    pub const fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Where the session's connections may lead.
    pub(crate) const fn reach(&self) -> Reach {
        self.reach
    }

    /// Returns the canonical `"host:port"` key used for TLS TOFU pinning.
    #[must_use]
    pub fn host_key(&self) -> &str {
        &self.host_key
    }

    /// Fetches `GET /api/status`.
    pub async fn status(&self) -> Result<ServerStatus> {
        let url = self.api_url("/api/status")?;
        let bytes = self
            .send_bytes(
                Method::GET,
                &url,
                None,
                Bytes::new(),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| ClientCoreError::Http(format!("failed to parse /api/status JSON: {e}")))
    }

    /// Asks for a WebTransport session with `POST /api/webtransport`, as the role and the player's
    /// slot the endpoint names: the answer's bytes, empty where the server offers none. The server
    /// ties what it gives out to the origin it was asked from.
    pub async fn webtransport_offer(
        &self,
        role: Option<String>,
        slot: Option<String>,
    ) -> Result<Bytes> {
        let mut url = self.api_url("/api/webtransport")?;
        for (name, value) in [("role", role), ("slot", slot)] {
            if let Some(value) = value {
                url.query_pairs_mut().append_pair(name, &value);
            }
        }
        let origin = self.base_url.origin().ascii_serialization();
        let headers = [("origin", origin.as_str())];
        let most = MAX_JSON_RESPONSE_BYTES;
        self.send_bytes(Method::POST, &url, None, Bytes::new(), &headers, most)
            .await
    }

    /// Fetches the STUN and TURN servers of `GET /api/turn`, credentials and all, as the server wrote
    /// them.
    pub async fn rtc_config(&self) -> Result<Bytes> {
        let url = self.api_url("/api/turn")?;
        let most = MAX_JSON_RESPONSE_BYTES;
        self.send_bytes(Method::GET, &url, None, Bytes::new(), &[], most)
            .await
    }

    /// Switches the server, and with it every client, to another streaming mode with
    /// `POST /api/switch`.
    pub async fn switch_mode(&self, mode: &str) -> Result<()> {
        let url = self.api_url("/api/switch")?;
        let body = Bytes::from(serde_json::json!({ "mode": mode }).to_string());
        let kind = Some("application/json");
        let origin = self.base_url.origin().ascii_serialization();
        let headers = [("origin", origin.as_str())];
        let most = MAX_JSON_RESPONSE_BYTES;
        self.send_bytes(Method::POST, &url, kind, body, &headers, most)
            .await
            .map(drop)
    }

    /// Fetches the raw JSON preset catalog from `GET /api/ui/presets`.
    pub async fn presets_json(&self) -> Result<String> {
        let url = self.api_url("/api/ui/presets")?;
        let bytes = self
            .send_bytes(
                Method::GET,
                &url,
                None,
                Bytes::new(),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        String::from_utf8(bytes.to_vec())
            .map_err(|e| ClientCoreError::Http(format!("/api/ui/presets was not valid UTF-8: {e}")))
    }

    /// Fetches current recorder state via `GET /api/recording`.
    pub async fn recording_status(&self) -> Result<RecordingStatus> {
        let url = self.api_url("/api/recording")?;
        let bytes = self
            .send_bytes(
                Method::GET,
                &url,
                None,
                Bytes::new(),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| ClientCoreError::Http(format!("failed to parse /api/recording JSON: {e}")))
    }

    /// Starts server-side MP4 recording via `POST /api/recording`.
    pub async fn start_recording(
        &self,
        path: Option<&str>,
        display: Option<&str>,
    ) -> Result<RecordingStatus> {
        let url = self.api_url("/api/recording")?;
        let mut payload = serde_json::Map::new();
        if let Some(p) = path
            && !p.is_empty()
        {
            payload.insert("path".to_owned(), serde_json::Value::String(p.to_owned()));
        }
        if let Some(d) = display
            && !d.is_empty()
        {
            payload.insert(
                "display".to_owned(),
                serde_json::Value::String(d.to_owned()),
            );
        }
        let body = serde_json::to_vec(&payload).map_err(|e| {
            ClientCoreError::Http(format!("failed to encode recording request: {e}"))
        })?;
        let bytes = self
            .send_bytes(
                Method::POST,
                &url,
                Some("application/json"),
                Bytes::from(body),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| {
            ClientCoreError::Http(format!("failed to parse POST /api/recording JSON: {e}"))
        })
    }

    /// Stops server-side MP4 recording via `DELETE /api/recording`.
    pub async fn stop_recording(&self) -> Result<RecordingStatus> {
        let url = self.api_url("/api/recording")?;
        let bytes = self
            .send_bytes(
                Method::DELETE,
                &url,
                None,
                Bytes::new(),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| {
            ClientCoreError::Http(format!("failed to parse DELETE /api/recording JSON: {e}"))
        })
    }

    /// Lists files and subdirectories via `GET /api/file-manager/browse?path=<path>`.
    pub async fn browse_files(&self, path: &str) -> Result<BrowseResponse> {
        let mut url = self.api_url("/api/file-manager/browse")?;
        url.query_pairs_mut().append_pair("path", path);
        let bytes = self
            .send_bytes(
                Method::GET,
                &url,
                None,
                Bytes::new(),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| {
            ClientCoreError::Http(format!(
                "failed to parse /api/file-manager/browse JSON: {e}"
            ))
        })
    }

    /// Creates a directory relative to the server's file-manager root via
    /// `POST /api/file-manager/mkdir`.
    pub async fn mkdir(&self, path: &str) -> Result<()> {
        let trimmed = path.trim_matches(['/', '\\']);
        if trimmed.is_empty() {
            return Err(ClientCoreError::Http(
                "mkdir path must not be empty".to_owned(),
            ));
        }
        let url = self.api_url("/api/file-manager/mkdir")?;
        let body = serde_json::to_vec(&serde_json::json!({ "path": trimmed }))
            .map_err(|e| ClientCoreError::Http(format!("failed to encode mkdir body: {e}")))?;
        let _ = self
            .send_bytes(
                Method::POST,
                &url,
                Some("application/json"),
                Bytes::from(body),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        Ok(())
    }

    /// Downloads what a route under `/api` serves, whole into memory.
    pub async fn fetch(&self, route: &str) -> Result<Bytes> {
        let url = self.api_url(route)?;
        self.send_bytes(
            Method::GET,
            &url,
            None,
            Bytes::new(),
            &[],
            MAX_DOWNLOAD_BYTES,
        )
        .await
    }

    /// Posts JSON to a route under `/api`.
    pub async fn post_json(&self, route: &str, body: &serde_json::Value) -> Result<()> {
        let url = self.api_url(route)?;
        let _ = self
            .send_bytes(
                Method::POST,
                &url,
                Some("application/json"),
                Bytes::from(body.to_string()),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        Ok(())
    }

    /// Uploads a file of this device through an upload route, in slices the server joins, so that
    /// no more than one of them is in memory.
    pub async fn upload_from(&self, route: &str, path: &str, file: &std::path::Path) -> Result<()> {
        let open = opens(file.to_owned());
        let sent = AtomicU64::new(0);
        self.upload_open(route, path, &file.display().to_string(), open, &sent)
            .await
    }

    /// The same for the file `open` gives, which is `named` where it fails, with what the server has
    /// taken added to `sent` slice by slice.
    pub async fn upload_open(
        &self,
        route: &str,
        path: &str,
        named: &str,
        open: impl FnOnce() -> std::io::Result<std::fs::File> + Send + 'static,
        sent: &AtomicU64,
    ) -> Result<()> {
        use std::io::Read as _;

        let failed = |e: std::io::Error| ClientCoreError::Http(format!("{named}: {e}"));
        let url = self.api_url(route)?;
        let to = percent_encode_upload_path(&validated_relative_segments(path)?.join("/"));
        let opened = on_disk(move || {
            let source = open()?;
            let total = source.metadata()?.len();
            Ok((source, total))
        });
        let (mut source, total) = opened.await.map_err(failed)?;
        let mut name = [0_u8; 16];
        aws_lc_rs::rand::fill(&mut name)
            .map_err(|_| ClientCoreError::Http("no random numbers for an upload".to_owned()))?;
        let id = format!("{:032x}", u128::from_be_bytes(name));
        let mut offset = 0_u64;
        loop {
            let read = on_disk(move || {
                let mut slice = Vec::new();
                let mut part = source.by_ref().take(UPLOAD_SLICE_BYTES);
                part.read_to_end(&mut slice)?;
                Ok((source, slice))
            });
            let slice;
            (source, slice) = read.await.map_err(failed)?;
            let next = offset + slice.len() as u64;
            // A file that shrank or grew meanwhile ends where it was said to.
            let last = next >= total || slice.is_empty();
            let (at, all) = (offset.to_string(), total.to_string());
            let mut headers = vec![(UPLOAD_PATH_HEADER, to.as_str())];
            if total > UPLOAD_SLICE_BYTES {
                headers.extend([
                    ("X-Upload-Id", id.as_str()),
                    ("X-Upload-Offset", at.as_str()),
                    ("X-Upload-Total", all.as_str()),
                ]);
                if last {
                    headers.push(("X-Upload-Final", "1"));
                }
            }
            let _ = self
                .send_bytes(
                    Method::POST,
                    &url,
                    Some("application/octet-stream"),
                    Bytes::from(slice),
                    &headers,
                    MAX_JSON_RESPONSE_BYTES,
                )
                .await?;
            sent.fetch_add(next - offset, Ordering::Relaxed);
            if last {
                return Ok(());
            }
            offset = next;
        }
    }

    /// Uploads a file via `POST /api/upload` with the URL-encoded target path in `X-Upload-Path`.
    pub async fn upload_file(&self, dir: &str, filename: &str, bytes: Bytes) -> Result<()> {
        let clean_name = filename.trim();
        if clean_name.is_empty()
            || clean_name == "."
            || clean_name == ".."
            || clean_name.contains('/')
            || clean_name.contains('\\')
        {
            return Err(ClientCoreError::Http(format!(
                "invalid upload filename: {filename:?}"
            )));
        }
        let mut segments = if dir.trim_matches(['/', '\\']).is_empty() {
            Vec::new()
        } else {
            validated_relative_segments(dir)?
        };
        segments.push(clean_name);
        let rel_path = segments.join("/");
        let encoded_path = percent_encode_upload_path(&rel_path);

        let url = self.api_url("/api/upload")?;
        let extra_headers = [(UPLOAD_PATH_HEADER, encoded_path.as_str())];
        let _ = self
            .send_bytes(
                Method::POST,
                &url,
                Some("application/octet-stream"),
                bytes,
                &extra_headers,
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?;
        Ok(())
    }

    /// Fetches the apps catalog YAML document either from the URL the server published (without
    /// session credentials; from the server itself or a place on the internet alone) or from the
    /// session's local `GET /api/apps/metadata.yml` endpoint (with session auth).
    pub async fn fetch_apps_catalog_yaml(
        &self,
        remote_catalog_url: Option<&str>,
    ) -> Result<String> {
        let bytes = if let Some(remote) = remote_catalog_url
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        {
            let url = Url::parse(remote).map_err(|e| {
                ClientCoreError::InvalidUrl(format!("invalid apps_catalog URL {remote:?}: {e}"))
            })?;
            self.get_named(&url, MAX_JSON_RESPONSE_BYTES).await?
        } else {
            let url = self.api_url("/api/apps/metadata.yml")?;
            self.send_bytes(
                Method::GET,
                &url,
                None,
                Bytes::new(),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await?
        };
        String::from_utf8(bytes.to_vec())
            .map_err(|e| ClientCoreError::Http(format!("apps catalog YAML is not UTF-8: {e}")))
    }

    /// Fetches one catalog application icon either from `<remote_catalog_base>/img/<icon_name>`
    /// (without session credentials) or from the session's local `GET /api/apps/img/<icon_name>`.
    pub async fn fetch_apps_icon(
        &self,
        remote_catalog_url: Option<&str>,
        icon_name: &str,
    ) -> Result<Bytes> {
        let clean = icon_name.trim();
        if clean.is_empty()
            || clean == "."
            || clean == ".."
            || clean.contains('/')
            || clean.contains('\\')
            || clean.contains('?')
            || clean.contains('#')
        {
            return Err(ClientCoreError::InvalidUrl(format!(
                "invalid app icon filename: {icon_name:?}"
            )));
        }
        if let Some(remote) = remote_catalog_url
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        {
            let base = Url::parse(remote).map_err(|e| {
                ClientCoreError::InvalidUrl(format!("invalid apps_catalog URL {remote:?}: {e}"))
            })?;
            let encoded = percent_encode_upload_path(clean);
            let url = base.join(&format!("img/{encoded}")).map_err(|e| {
                ClientCoreError::InvalidUrl(format!("failed to resolve app icon URL: {e}"))
            })?;
            self.get_named(&url, MAX_JSON_RESPONSE_BYTES).await
        } else {
            let mut url = self.api_url("/api/apps/img")?;
            url.path_segments_mut()
                .map_err(|()| ClientCoreError::InvalidUrl("cannot modify URL path".to_owned()))?
                .push(clean);
            self.send_bytes(
                Method::GET,
                &url,
                None,
                Bytes::new(),
                &[],
                MAX_JSON_RESPONSE_BYTES,
            )
            .await
        }
    }

    /// Fetches the picture of what the session's player plays, by the id the server gave it.
    pub async fn fetch_media_artwork(&self, id: &str) -> Result<Bytes> {
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(ClientCoreError::InvalidUrl(format!(
                "no picture's id: {id:?}"
            )));
        }
        let url = self.api_url(&format!("/api/media/artwork/{id}"))?;
        let most = MAX_JSON_RESPONSE_BYTES;
        self.send_bytes(Method::GET, &url, None, Bytes::new(), &[], most)
            .await
    }

    /// Gets a document at an address the server named, without what signs in to it: from the server
    /// itself, or, over HTTPS, from a place on the internet ([`Reach::Abroad`]).
    async fn get_named(&self, url: &Url, max_response_bytes: usize) -> Result<Bytes> {
        let uri: http::Uri = url
            .as_str()
            .parse()
            .map_err(|e| ClientCoreError::InvalidUrl(format!("invalid HTTP URI {url}: {e}")))?;
        let answered = async {
            let response = if url.origin() == self.base_url.origin() {
                self.client.get(uri).await
            } else {
                client_abroad(url)?.get(uri).await
            };
            let response = response
                .map_err(|e| ClientCoreError::Http(format!("HTTP request to {url} failed: {e}")))?;
            let status = response.status();
            if !status.is_success() {
                let status = status.as_u16();
                return Err(ClientCoreError::Http(format!("HTTP {status} from {url}")));
            }
            Self::collected(response, url, max_response_bytes).await
        };
        within(patience(0), url, answered).await
    }

    /// Where a browser finds the assistant's page, without what this client logged in with.
    pub fn assistant_page(&self) -> Result<String> {
        let mut url = self.api_url("/pelorus/")?;
        // Neither fails for an address with a host.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        Ok(url.into())
    }

    /// Resolves a Selkies `/api/...` route under the client's normalized base URL and subfolder
    /// prefix.
    pub(super) fn api_url(&self, route: &str) -> Result<Url> {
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

    /// Executes one HTTP request with auth headers and enforces bounded response reading, within
    /// [`patience`]: whoever asked shows that it is under way until this ends.
    async fn send_bytes(
        &self,
        method: Method,
        url: &Url,
        content_type: Option<&str>,
        body: Bytes,
        extra_headers: &[(&str, &str)],
        max_response_bytes: usize,
    ) -> Result<Bytes> {
        let patience = patience(body.len());
        let answered = async {
            let response = self
                .respond(method, url, content_type, body, extra_headers)
                .await?;
            Self::collected(response, url, max_response_bytes).await
        };
        within(patience, url, answered).await
    }

    /// Reads a response that has at most `max_response_bytes`.
    async fn collected(
        response: Response<Incoming>,
        url: &Url,
        max_response_bytes: usize,
    ) -> Result<Bytes> {
        let collected = Limited::new(response.into_body(), max_response_bytes)
            .collect()
            .await
            .map_err(|e| {
                ClientCoreError::Http(format!(
                    "failed reading response body from {url} (limit {max_response_bytes} bytes): {e}"
                ))
            })?;
        Ok(collected.to_bytes())
    }

    /// Executes one HTTP request with auth headers and returns the response once it has begun, or
    /// what an error response says.
    pub(super) async fn respond(
        &self,
        method: Method,
        url: &Url,
        content_type: Option<&str>,
        body: Bytes,
        extra_headers: &[(&str, &str)],
    ) -> Result<Response<Incoming>> {
        let uri: http::Uri = url
            .as_str()
            .parse()
            .map_err(|e| ClientCoreError::InvalidUrl(format!("invalid HTTP URI {url}: {e}")))?;

        let mut req_builder = Request::builder().method(method).uri(uri);

        if let Some(ct) = content_type {
            req_builder = req_builder.header(header::CONTENT_TYPE, ct);
        }

        match &self.auth {
            AuthConfig::None => {}
            AuthConfig::Basic { username, password } => {
                let encoded = BASE64.encode(format!("{username}:{password}").as_bytes());
                req_builder = req_builder.header(header::AUTHORIZATION, format!("Basic {encoded}"));
            }
            AuthConfig::Token { token } => {
                let token_val = HeaderValue::from_str(token).map_err(|e| {
                    ClientCoreError::Auth(format!("invalid characters in token header: {e}"))
                })?;
                let bearer_val =
                    HeaderValue::from_str(&format!("Bearer {token}")).map_err(|e| {
                        ClientCoreError::Auth(format!("invalid characters in Bearer header: {e}"))
                    })?;
                req_builder = req_builder
                    .header(HeaderName::from_static(SELKIES_TOKEN_HEADER), token_val)
                    .header(header::AUTHORIZATION, bearer_val);
            }
            AuthConfig::Cookie { .. } => {}
        }
        if !self.cookies.is_empty() {
            let cookie_val = HeaderValue::from_str(&self.cookies).map_err(|e| {
                ClientCoreError::Auth(format!("invalid characters in Cookie header: {e}"))
            })?;
            req_builder = req_builder.header(header::COOKIE, cookie_val);
        }

        for &(name, value) in extra_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                ClientCoreError::Http(format!("invalid HTTP header name {name:?}: {e}"))
            })?;
            let header_val = HeaderValue::from_str(value).map_err(|e| {
                ClientCoreError::Http(format!("invalid HTTP header value for {name:?}: {e}"))
            })?;
            req_builder = req_builder.header(header_name, header_val);
        }

        let request = req_builder
            .body(Full::new(body))
            .map_err(|e| ClientCoreError::Http(format!("failed to construct HTTP request: {e}")))?;

        let response = self.client.request(request).await.map_err(|err| {
            if let Some(untrusted) = UntrustedCertificate::behind(&err) {
                return untrusted.into();
            }
            let msg = format!("{err:?}");
            if msg.contains("TLS")
                || msg.contains("TOFU")
                || msg.contains("certificate")
                || msg.contains("Handshake")
            {
                ClientCoreError::Tls(format!("HTTPS request to {} failed: {err}", self.host_key))
            } else if err.is_connect() {
                log::info!(target: "http", "{} was not asked for: {msg}", url.path());
                ClientCoreError::Unreached {
                    why: if msg.contains("ConnectionRefused") {
                        Unreached::Refused
                    } else {
                        Unreached::NoAnswer
                    },
                    detail: "the server was not reached".to_owned(),
                }
            } else {
                log::info!(target: "http", "the request to {} broke: {msg}", url.path());
                ClientCoreError::Broken
            }
        })?;

        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let answer = Self::collected(response, url, MAX_JSON_RESPONSE_BYTES).await?;
        let words = said_in(&answer);
        let said = format!(
            "HTTP {} for {}: {}",
            status.as_u16(),
            url.path(),
            body_snippet(&answer)
        );
        Err(match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ClientCoreError::Auth(said),
            StatusCode::NOT_FOUND => ClientCoreError::NotFound(said),
            _ => match words {
                Some(words) => {
                    log::info!(target: "http", "{said}");
                    ClientCoreError::Refused {
                        status: status.as_u16(),
                        said: words,
                    }
                }
                None => ClientCoreError::Http(said),
            },
        })
    }
}

/// The answer of `url`, where it comes in time.
async fn within(
    patience: Duration,
    url: &Url,
    answered: impl Future<Output = Result<Bytes>>,
) -> Result<Bytes> {
    tokio::time::timeout(patience, answered)
        .await
        .unwrap_or_else(|_| {
            let after = patience.as_secs();
            Err(ClientCoreError::Http(format!(
                "no answer from {url} in {after} s"
            )))
        })
}

/// Normalizes `endpoint` into `(http(s) base_url, subfolder_prefix, "host:port")`, by the last of which
/// a certificate is trusted.
///
/// # Errors
///
/// Where it is no address of a server.
pub fn parse_base_endpoint(endpoint: &str) -> Result<(Url, String, String)> {
    let mut url = Url::parse(endpoint.trim())
        .map_err(|e| ClientCoreError::InvalidUrl(format!("not an address: {e}")))?;
    match url.scheme() {
        "http" | "https" => {}
        "ws" => {
            url.set_scheme("http").map_err(|()| {
                ClientCoreError::InvalidUrl("failed converting ws:// to http://".to_owned())
            })?;
        }
        "wss" => {
            url.set_scheme("https").map_err(|()| {
                ClientCoreError::InvalidUrl("failed converting wss:// to https://".to_owned())
            })?;
        }
        other => {
            return Err(ClientCoreError::InvalidUrl(format!(
                "unsupported endpoint scheme {other:?}"
            )));
        }
    }
    let host = url
        .host_str()
        .ok_or_else(|| ClientCoreError::InvalidUrl("the address names no host".to_owned()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ClientCoreError::InvalidUrl("the address names no port".to_owned()))?;
    let host_key = format!("{host}:{port}");

    let raw_path = url.path().trim_end_matches('/');
    let stripped = raw_path
        .strip_suffix("/api/websockets")
        .or_else(|| raw_path.strip_suffix("/websockets"))
        .or_else(|| raw_path.strip_suffix("/ws"))
        .unwrap_or(raw_path)
        .trim_end_matches('/');
    let base_prefix = if stripped.is_empty() {
        String::new()
    } else if stripped.starts_with('/') {
        stripped.to_owned()
    } else {
        format!("/{stripped}")
    };

    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok((url, base_prefix, host_key))
}

/// Validates and splits a root-relative file path, rejecting empty or traversal (`..`) segments.
pub(super) fn validated_relative_segments(path: &str) -> Result<Vec<&str>> {
    let normalized = path.trim_matches(['/', '\\']);
    if normalized.is_empty() {
        return Err(ClientCoreError::Http(
            "relative file path must not be empty".to_owned(),
        ));
    }
    let mut segments = Vec::new();
    for part in normalized.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return Err(ClientCoreError::Http(format!(
                "invalid relative path component {part:?} in {path:?}"
            )));
        }
        segments.push(part);
    }
    Ok(segments)
}

/// Runs `work` with a file on a thread that may wait for the disk.
async fn on_disk<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(std::io::Error::other)?
}

/// Opens a file of this device, on whichever thread it is called.
fn opens(file: std::path::PathBuf) -> impl FnOnce() -> std::io::Result<std::fs::File> + Send {
    move || std::fs::File::open(file)
}

/// Percent-encodes a root-relative path for Selkies' `X-Upload-Path` header, keeping RFC 3986
/// unreserved characters and `/` separators readable.
fn percent_encode_upload_path(rel: &str) -> String {
    let mut out = String::with_capacity(rel.len());
    for byte in rel.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// What a server's answer says to a user, the `message` of its JSON, short enough to be shown.
fn said_in(answer: &[u8]) -> Option<String> {
    const SHOWN: usize = 300;
    let answer: serde_json::Value = serde_json::from_slice(answer).ok()?;
    let words = answer.get("message")?.as_str()?.trim();
    let shown = words.chars().filter(|c| !c.is_control()).take(SHOWN);
    Some(shown.collect()).filter(|words: &String| !words.is_empty())
}

/// Extracts a bounded UTF-8 diagnostic snippet from an HTTP error response body.
fn body_snippet(body: &[u8]) -> String {
    let slice = &body[..body.len().min(400)];
    String::from_utf8_lossy(slice).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use parking_lot::Mutex;
    use rustls::ServerConfig;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::tls::{aws_lc_provider, sha256_fingerprint};
    use crate::types::{MemoryPinStore, TlsPinStore, TlsPolicy};

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    async fn read_http1_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<RecordedRequest> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let header_text = String::from_utf8_lossy(&buf[..header_end - 4]);
        let mut lines = header_text.split("\r\n");
        let req_line = lines.next()?;
        let mut req_parts = req_line.split_whitespace();
        let method = req_parts.next()?.to_owned();
        let target = req_parts.next()?.to_owned();

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_len);
        Some(RecordedRequest {
            method,
            target,
            headers,
            body,
        })
    }

    async fn write_http1_response<S: AsyncWrite + Unpin>(
        stream: &mut S,
        status: &str,
        content_type: &str,
        body: &[u8],
    ) {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(body).await;
        let _ = stream.flush().await;
    }

    fn route_mock_response(req: &RecordedRequest) -> (&'static str, &'static str, Vec<u8>) {
        match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/api/status") => (
                "200 OK",
                "application/json",
                br#"{"current_mode":"websockets","available_modes":["websockets","webrtc"],"enable_dual_mode":true,"ui_rust":true,"pelorus":false}"#.to_vec(),
            ),
            ("GET", "/api/ui/presets") => (
                "200 OK",
                "application/json",
                br#"{"version":1,"presets":[{"id":"balanced","label":"Balanced"}]}"#.to_vec(),
            ),
            ("POST", "/api/recording") => (
                "200 OK",
                "application/json",
                br#"{"active":true,"path":"demo.mp4","display":"primary","frames":1,"bytes":1024}"#
                    .to_vec(),
            ),
            ("DELETE", "/api/recording") => (
                "200 OK",
                "application/json",
                br#"{"active":false,"path":"demo.mp4","display":"primary","frames":120,"bytes":65536}"#
                    .to_vec(),
            ),
            ("GET", target) if target.starts_with("/api/file-manager/browse") => (
                "200 OK",
                "application/json",
                br#"{"status":"ok","path":"docs","entries":[{"name":"readme.txt","path":"docs/readme.txt","is_dir":false,"size":11,"mtime":"2026-01-01T00:00:00"}]}"#.to_vec(),
            ),
            ("POST", "/api/file-manager/mkdir") => {
                ("200 OK", "application/json", br#"{"status":"ok"}"#.to_vec())
            }
            ("GET", "/api/files/docs/readme.txt") => {
                ("200 OK", "application/octet-stream", b"hello file!".to_vec())
            }
            ("POST", "/api/upload") => (
                "200 OK",
                "application/json",
                br#"{"status":"ok"}"#.to_vec(),
            ),
            ("GET", "/api/recording") => (
                "401 Unauthorized",
                "application/json",
                br#"{"status":"error","message":"unauthorized"}"#.to_vec(),
            ),
            _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
        }
    }

    fn build_self_signed_tls_acceptor() -> (TlsAcceptor, String) {
        let cert = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .expect("generate self-signed cert");
        let der = cert.cert.der().to_vec();
        let fp = sha256_fingerprint(&der);
        let cert_chain = vec![CertificateDer::from(der)];
        let key_der =
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
        let server_cfg = ServerConfig::builder_with_provider(aws_lc_provider())
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(cert_chain, key_der)
            .expect("server cert");
        (TlsAcceptor::from(Arc::new(server_cfg)), fp)
    }

    #[test]
    fn what_the_server_names_elsewhere_is_asked_over_https_alone() {
        let made = |url: &str| client_abroad(&Url::parse(url).expect("a URL")).is_ok();
        assert!(made("https://apps.example/metadata.yml"));
        assert!(!made("http://apps.example/metadata.yml"));
    }

    #[tokio::test]
    async fn a_catalog_and_its_icons_lead_to_nobody_at_home() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("its address").port();
        let http = SelkiesHttpClient::new(&ClientConfig::new("https://desk.example"));
        let http = http.expect("a client");
        for host in ["localhost", "127.0.0.1", "2130706433", "[::ffff:7f00:1]"] {
            let named = format!("https://{host}:{port}/metadata.yml");
            let catalog = http.fetch_apps_catalog_yaml(Some(&named)).await;
            let icon = http.fetch_apps_icon(Some(&named), "a.png").await;
            assert!(catalog.is_err() && icon.is_err(), "{host}");
            let nobody = listener.accept().expect_err("nobody came");
            assert_eq!(nobody.kind(), std::io::ErrorKind::WouldBlock, "{host}");
        }
    }

    #[tokio::test]
    async fn a_file_goes_up_in_slices_that_are_the_whole_of_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let addr = listener.local_addr().expect("its address");
        let server = tokio::spawn(async move {
            let mut came = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("a request");
                came.push(read_http1_request(&mut stream).await.expect("whole"));
                write_http1_response(&mut stream, "200 OK", "application/json", b"{}").await;
            }
            came
        });
        let sent: Vec<u8> = (0..UPLOAD_SLICE_BYTES + 10)
            .map(|at| (at % 251) as u8)
            .collect();
        let file = std::env::temp_dir().join(format!("selkies-slices-{}", std::process::id()));
        std::fs::write(&file, &sent).expect("written");
        let config = ClientConfig::new(format!("http://{addr}"));
        let http = SelkiesHttpClient::new(&config).expect("a client");
        let done = http.upload_from("/api/upload", "trip/a.bin", &file).await;
        let _ = std::fs::remove_file(&file);
        done.expect("sent");

        let came = server.await.expect("served");
        let said = |nth: usize, name: &str| came[nth].headers.get(name).cloned();
        assert_eq!(said(0, "x-upload-offset").as_deref(), Some("0"));
        assert_eq!(
            said(1, "x-upload-offset"),
            Some(UPLOAD_SLICE_BYTES.to_string())
        );
        assert_eq!(said(0, "x-upload-id"), said(1, "x-upload-id"));
        assert_eq!(
            (said(0, "x-upload-final"), said(1, "x-upload-final")),
            (None, Some("1".to_owned()))
        );
        let joined = [&came[0].body[..], &came[1].body[..]].concat();
        assert!(joined == sent, "the slices are the file");
        let missing = http.upload_from("/api/upload", "b", &file).await;
        assert!(missing.is_err(), "a file that is gone is said");
    }

    #[tokio::test]
    async fn http_client_exercises_all_rest_endpoints_and_auth_headers() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let seen = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
        let seen_srv = Arc::clone(&seen);

        let server = tokio::spawn(async move {
            for _ in 0..9 {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let Some(req) = read_http1_request(&mut stream).await else {
                    continue;
                };
                let (status, ct, body) = route_mock_response(&req);
                seen_srv.lock().push(req);
                write_http1_response(&mut stream, status, ct, &body).await;
            }
        });

        let mut cfg = ClientConfig::new(format!("http://{addr}"));
        cfg.auth = AuthConfig::Token {
            token: "tok-secret-123".to_owned(),
        };
        cfg.cookie = "proxy=lets-in".to_owned();
        let client = SelkiesHttpClient::new(&cfg).expect("create http client");

        let status = client.status().await.expect("GET /api/status");
        assert_eq!(status.current_mode, "websockets");
        assert!(status.ui_rust);

        let presets = client.presets_json().await.expect("GET /api/ui/presets");
        assert!(presets.contains("\"balanced\""));

        let started = client
            .start_recording(Some("demo.mp4"), Some("primary"))
            .await
            .expect("POST /api/recording");
        assert!(started.active);

        let stopped = client
            .stop_recording()
            .await
            .expect("DELETE /api/recording");
        assert!(!stopped.active);
        assert_eq!(stopped.frames, 120);

        let browse = client.browse_files("docs").await.expect("browse_files");
        assert_eq!(browse.entries.len(), 1);
        assert_eq!(browse.entries[0].name, "readme.txt");

        client.mkdir("docs/new folder").await.expect("mkdir");

        let file_bytes = client
            .fetch("/api/files/docs/readme.txt")
            .await
            .expect("fetch");
        assert_eq!(file_bytes.as_ref(), b"hello file!");

        client
            .upload_file("docs", "hello world.txt", Bytes::from_static(b"uploaded!"))
            .await
            .expect("upload_file");

        let auth_err = client
            .recording_status()
            .await
            .expect_err("401 must map to ClientCoreError::Auth");
        assert!(matches!(auth_err, ClientCoreError::Auth(_)));

        server.await.expect("server join");

        let recorded = seen.lock();
        assert_eq!(recorded.len(), 9);
        for req in recorded.iter() {
            assert_eq!(
                req.headers.get(SELKIES_TOKEN_HEADER).map(String::as_str),
                Some("tok-secret-123")
            );
            assert_eq!(
                req.headers.get("authorization").map(String::as_str),
                Some("Bearer tok-secret-123")
            );
            let cookie = req.headers.get("cookie").map(String::as_str);
            assert_eq!(cookie, Some("proxy=lets-in"));
        }
        let upload_req = &recorded[7];
        assert_eq!(
            upload_req
                .headers
                .get(UPLOAD_PATH_HEADER)
                .map(String::as_str),
            Some("docs/hello%20world.txt")
        );
        assert_eq!(upload_req.body, b"uploaded!");
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_says_nothing_is_not_waited_for_without_an_end() {
        let silent = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let address = silent.local_addr().expect("its address");
        let config = ClientConfig::new(format!("http://{address}"));
        let http = SelkiesHttpClient::new(&config).expect("a client");
        let answer = tokio::time::timeout(Duration::from_secs(3600), http.browse_files("")).await;
        let why = answer
            .expect("given up within the hour")
            .expect_err("nothing");
        assert!(why.to_string().contains("in 60 s"), "{why}");
        assert!(patience(8 * 1024 * 1024) > Duration::from_secs(500));
    }

    #[tokio::test]
    async fn https_sends_a_login_to_a_trusted_certificate_alone() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind tls loopback");
        let addr = listener.local_addr().expect("local addr");
        let (acceptor_a, fp_a) = build_self_signed_tls_acceptor();
        let (acceptor_b, fp_b) = build_self_signed_tls_acceptor();
        assert_ne!(fp_a, fp_b);

        let basic_seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let basic_srv = Arc::clone(&basic_seen);

        let server = tokio::spawn(async move {
            // Cert A before and after its user trusts it, then cert B.
            for (idx, acceptor) in [&acceptor_a, &acceptor_a, &acceptor_b]
                .into_iter()
                .enumerate()
            {
                let (tcp, _) = listener.accept().await.expect("accept tls");
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    assert_ne!(idx, 1, "the trusted one is taken");
                    continue;
                };
                if let Some(req) = read_http1_request(&mut tls).await {
                    basic_srv
                        .lock()
                        .push(req.headers.get("authorization").cloned());
                    let (status, ct, body) = route_mock_response(&req);
                    write_http1_response(&mut tls, status, ct, &body).await;
                }
            }
        });

        let pin_store = Arc::new(MemoryPinStore::new());
        let mut cfg = ClientConfig::new(format!("https://127.0.0.1:{}", addr.port()));
        cfg.auth = AuthConfig::Basic {
            username: "abc".to_owned(),
            password: "secret".to_owned(),
        };
        cfg.tls_policy = TlsPolicy::Tofu {
            store: pin_store.clone(),
        };

        // Nobody has trusted cert A yet: the login is not sent.
        let client1 = SelkiesHttpClient::new(&cfg).expect("client 1");
        let ClientCoreError::Untrusted(new) = client1.status().await.expect_err("asked about")
        else {
            panic!("an error of its own");
        };
        assert_eq!(
            (new.host_key(), &new.fingerprint, new.changed),
            (addr.to_string(), &fp_a, false)
        );
        assert_eq!(pin_store.get_pin(client1.host_key()), None);

        // Trusted, it is.
        pin_store.set_pin(&new.host_key(), new.fingerprint);
        let st = client1
            .status()
            .await
            .expect("status over a trusted certificate");
        assert_eq!(st.current_mode, "websockets");

        // The server presents another one, cert B.
        let client3 = SelkiesHttpClient::new(&cfg).expect("client 3");
        let refused = client3.status().await.expect_err("asked about");
        assert!(matches!(refused, ClientCoreError::Untrusted(cert) if cert.changed));

        server.await.expect("tls server join");

        // Nothing listens there any more.
        let client4 = SelkiesHttpClient::new(&cfg).expect("client 4");
        let gone = client4.status().await.expect_err("not reached");
        assert!(matches!(
            gone,
            ClientCoreError::Unreached {
                why: Unreached::Refused,
                ..
            }
        ));
        assert_eq!(gone.to_string(), "the server was not reached");

        let expected_basic = format!("Basic {}", BASE64.encode(b"abc:secret"));
        let recorded_auth = basic_seen.lock();
        assert_eq!(
            *recorded_auth,
            [Some(expected_basic)],
            "one login, to the trusted one"
        );
    }

    #[test]
    fn the_assistants_page_carries_no_login() {
        let page = |endpoint: &str| {
            let http = SelkiesHttpClient::new(&ClientConfig::new(endpoint)).expect("a client");
            http.assistant_page().expect("an address")
        };
        assert_eq!(
            page("wss://me:secret@host.example:8443/desk/websockets?token=abc#x"),
            "https://host.example:8443/desk/pelorus/"
        );
        assert_eq!(
            page("http://10.0.0.2:8080"),
            "http://10.0.0.2:8080/pelorus/"
        );
    }

    #[test]
    fn a_socket_endpoint_and_its_page_have_the_same_routes() {
        for (endpoint, status) in [
            ("https://desk.example", "https://desk.example/api/status"),
            (
                "wss://desk.example/api/websockets",
                "https://desk.example/api/status",
            ),
            (
                "wss://desk.example/sub/api/websockets",
                "https://desk.example/sub/api/status",
            ),
            ("ws://127.0.0.1:9000/ws", "http://127.0.0.1:9000/api/status"),
        ] {
            let client = SelkiesHttpClient::new(&ClientConfig::new(endpoint)).expect("client");
            assert_eq!(client.api_url("/api/status").expect("url").as_str(), status);
        }
    }
}
