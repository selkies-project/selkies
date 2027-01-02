/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Authentication credentials, server profiles, PEM key parsing, and RS256 JWT signing.
//!
//! Supports both SealSkin end-user authentication mechanisms:
//! - [`ApplicationKey`]: bearer keys formatted as `ssk_<id>_<secret>` with an optional
//!   `@<host[:port]>` server hint. Requests carry `Authorization: Bearer <key>` (with the `@...`
//!   hint stripped) and `X-Sealskin-App: native`.
//! - [`KeyFile`]: SealSkin key-file JSON containing the user's RSA private key, the server's RSA
//!   public key, ports, username, and optional E2EE version requirement. Requests authenticate
//!   with short-lived RS256 JWTs (`{"alg":"RS256","typ":"JWT"}`) alongside an E2EE v2 session.
//!
//! Exported application-key JSON files (`{"signIn":"app_key","applicationKey":"..."}`) are
//! accepted by [`ParsedKeyFile::parse`] and [`KeyFile::parse_json`] alongside classic key files.

use std::fmt::{self, Write as _};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair, PublicKey as RsaPublicKey};
use aws_lc_rs::signature::RSA_PKCS1_SHA256;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD as BASE64URL};
use selkies_client_core::TlsPolicy;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Result, SealSkinError};

/// Header name identifying the native client on Application Key requests.
pub const APP_HEADER_NAME: &str = "x-sealskin-app";

/// Header value identifying the native client on Application Key requests.
pub const APP_HEADER_VALUE: &str = "native";

/// Default RS256 JWT lifetime in seconds, matching SealSkin's `jwt.rs`.
pub const JWT_TTL_SECONDS: u64 = 300;

/// Default SealSkin API port when omitted from a key file.
pub const DEFAULT_API_PORT: u16 = 8000;

/// Default SealSkin session origin port when omitted from a key file.
pub const DEFAULT_SESSION_PORT: u16 = 8443;

fn app_key() -> String {
    "app_key".to_owned()
}

const fn default_api_port() -> u16 {
    DEFAULT_API_PORT
}

const fn default_session_port() -> u16 {
    DEFAULT_SESSION_PORT
}

/// Parsed SealSkin Application Key (`ssk_<id>_<secret>` with optional `@<host[:port]>` hint).
///
/// The `@<host[:port]>` suffix is stripped from [`Self::token`] so only the secret credential is
/// sent in the `Authorization: Bearer` header.
#[derive(Clone, PartialEq, Eq)]
pub struct ApplicationKey {
    raw_token: String,
    key_id: String,
    host_hint: Option<String>,
    port_hint: Option<u16>,
}

impl ApplicationKey {
    /// Parses an Application Key string (`ssk_<id>_<secret>[@<host[:port]>]`).
    ///
    /// Rejects malformed prefixes, empty identifier or secret segments, control characters,
    /// internal whitespace, and invalid port numbers.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SealSkinError::InvalidKey(
                "application key must not be empty".to_owned(),
            ));
        }
        if trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(SealSkinError::InvalidKey(
                "application key contains whitespace or control characters".to_owned(),
            ));
        }

        let (key_part, hint_part) = match trimmed.split_once('@') {
            Some((k, h)) => (k, Some(h)),
            None => (trimmed, None),
        };

        let after_prefix = key_part.strip_prefix("ssk_").ok_or_else(|| {
            SealSkinError::InvalidKey("application key must start with `ssk_`".to_owned())
        })?;
        let (id, secret) = after_prefix.split_once('_').ok_or_else(|| {
            SealSkinError::InvalidKey(
                "application key must match `ssk_<id>_<secret>` format".to_owned(),
            )
        })?;
        if id.is_empty() || secret.is_empty() {
            return Err(SealSkinError::InvalidKey(
                "application key `<id>` and `<secret>` segments must be non-empty".to_owned(),
            ));
        }

        let (host_hint, port_hint) = match hint_part {
            Some(hint) => {
                let (host, port) = parse_host_port_hint(hint)?;
                (Some(host), port)
            }
            None => (None, None),
        };

        Ok(Self {
            raw_token: key_part.to_owned(),
            key_id: id.to_owned(),
            host_hint,
            port_hint,
        })
    }

    /// Returns the bearer secret (`ssk_<id>_<secret>`) with any `@<host[:port]>` hint stripped.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.raw_token
    }

    /// Returns the public key identifier `<id>` portion of `ssk_<id>_<secret>`.
    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Returns the optional hostname or IP address parsed from `@<host[:port]>`.
    #[must_use]
    pub fn host_hint(&self) -> Option<&str> {
        self.host_hint.as_deref()
    }

    /// Returns the optional TCP port parsed from `@<host[:port]>`.
    #[must_use]
    pub const fn port_hint(&self) -> Option<u16> {
        self.port_hint
    }

    /// Builds a suggested HTTPS base URL (`https://<host>[:<port>]`) when a host hint is present.
    #[must_use]
    pub fn suggested_base_url(&self) -> Option<String> {
        let host = self.host_hint.as_deref()?;
        Some(format_https_origin(host, self.port_hint))
    }

    /// Formats the `Authorization` header value (`Bearer ssk_<id>_<secret>`).
    #[must_use]
    pub fn authorization_header(&self) -> String {
        format!("Bearer {}", self.raw_token)
    }

    /// Formats the full key string including any `@<host[:port]>` hint for serialization.
    #[must_use]
    pub fn to_full_string(&self) -> String {
        match (&self.host_hint, self.port_hint) {
            (Some(host), Some(port)) => {
                if host.contains(':') {
                    format!("{}@[{host}]:{port}", self.raw_token)
                } else {
                    format!("{}@{host}:{port}", self.raw_token)
                }
            }
            (Some(host), None) => {
                if host.contains(':') {
                    format!("{}@[{host}]", self.raw_token)
                } else {
                    format!("{}@{host}", self.raw_token)
                }
            }
            (None, _) => self.raw_token.clone(),
        }
    }
}

impl fmt::Debug for ApplicationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApplicationKey")
            .field("key_id", &self.key_id)
            .field("token", &format_args!("ssk_{}_<redacted>", self.key_id))
            .field("host_hint", &self.host_hint)
            .field("port_hint", &self.port_hint)
            .finish()
    }
}

impl FromStr for ApplicationKey {
    type Err = SealSkinError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for ApplicationKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_full_string())
    }
}

impl<'de> Deserialize<'de> for ApplicationKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// A port as a key file has it: a number, or the text of a field somebody wrote it in, which may be
/// empty.
fn port<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Option<u16>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Written {
        Number(u16),
        Text(String),
    }
    match Option::<Written>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Written::Number(port)) => Ok(Some(port)),
        Some(Written::Text(text)) if text.trim().is_empty() => Ok(None),
        Some(Written::Text(text)) => {
            let port = text.trim().parse().map_err(serde::de::Error::custom)?;
            Ok(Some(port))
        }
    }
}

fn api_port<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<u16, D::Error> {
    Ok(port(deserializer)?.unwrap_or_else(default_api_port))
}

fn session_port<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<u16, D::Error> {
    Ok(port(deserializer)?.unwrap_or_else(default_session_port))
}

/// SealSkin key-file JSON credential bundle, with the names SealSkin writes in a file
/// (`{server_endpoint, api_port, session_port, username, private_key, server_public_key, e2ee}`) or
/// those its clients keep a connection by (`{serverIp, apiPort, sessionPort, username,
/// clientPrivateKey, serverPublicKey, e2ee}`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyFile {
    /// Server hostname or IP address hosting the SealSkin API.
    #[serde(alias = "server_endpoint")]
    pub server_ip: String,
    /// The port the SealSkin API has for plain HTTP, which this client does not speak to it.
    #[serde(
        default = "default_api_port",
        alias = "api_port",
        deserialize_with = "api_port"
    )]
    pub api_port: u16,
    /// HTTPS port of the SealSkin API and of its streaming sessions.
    #[serde(
        default = "default_session_port",
        alias = "session_port",
        deserialize_with = "session_port"
    )]
    pub session_port: u16,
    /// Authenticated SealSkin username (`sub` claim in RS256 JWTs).
    pub username: String,
    /// Client RSA private key in PKCS#8 (`BEGIN PRIVATE KEY`) or PKCS#1 (`BEGIN RSA PRIVATE KEY`)
    /// PEM format.
    #[serde(alias = "private_key")]
    pub client_private_key: String,
    /// Server RSA public key in SPKI (`BEGIN PUBLIC KEY`) or PKCS#1 (`BEGIN RSA PUBLIC KEY`)
    /// PEM format.
    #[serde(alias = "server_public_key")]
    pub server_public_key: String,
    /// Optional minimum E2EE protocol version requested by the key file (`>= 2` forbids downgrade).
    #[serde(default)]
    pub e2ee: Option<u32>,
    /// Optional SHA-256 TLS leaf certificate pin (`sha256:<hex>`).
    #[serde(default)]
    pub tls_fingerprint: Option<String>,
}

impl fmt::Debug for KeyFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyFile")
            .field("server_ip", &self.server_ip)
            .field("api_port", &self.api_port)
            .field("session_port", &self.session_port)
            .field("username", &self.username)
            .field("client_private_key", &"<redacted>")
            .field("server_public_key_len", &self.server_public_key.len())
            .field("e2ee", &self.e2ee)
            .field("tls_fingerprint", &self.tls_fingerprint)
            .finish()
    }
}

impl KeyFile {
    /// Parses a JSON string that may be either a classic SealSkin [`KeyFile`] or an exported
    /// application-key file (`{"signIn": "app_key", "applicationKey": "..."}`).
    pub fn parse_json(json: &str) -> Result<ParsedKeyFile> {
        ParsedKeyFile::parse(json)
    }

    /// Parses a classic SealSkin key-file JSON document directly and validates its PEM keys.
    pub fn from_json(json: &str) -> Result<Self> {
        let key_file: Self = serde_json::from_str(json)?;
        key_file.validate()?;
        Ok(key_file)
    }

    /// Validates that required fields are non-empty and both RSA PEM keys parse cleanly.
    pub fn validate(&self) -> Result<()> {
        if self.server_ip.trim().is_empty() {
            return Err(SealSkinError::InvalidKey(
                "key file `serverIp` must not be empty".to_owned(),
            ));
        }
        if self.username.trim().is_empty() {
            return Err(SealSkinError::InvalidKey(
                "key file `username` must not be empty".to_owned(),
            ));
        }
        let _ = parse_rsa_key_pair(&self.client_private_key)?;
        let _ = parse_rsa_public_key_pem(&self.server_public_key)?;
        Ok(())
    }

    /// Returns `true` when the key file requires E2EE v2 or newer (`e2ee >= 2`).
    #[must_use]
    pub const fn requires_e2ee_v2(&self) -> bool {
        matches!(self.e2ee, Some(v) if v >= 2)
    }

    /// Builds the HTTPS API base URL (`https://<serverIp>:<sessionPort>`).
    #[must_use]
    pub fn api_base_url(&self) -> String {
        format_https_origin(self.server_ip.trim(), Some(self.session_port))
    }

    /// Extracts the server RSA public key in canonical X.509 SubjectPublicKeyInfo DER format.
    pub fn server_public_key_spki_der(&self) -> Result<Vec<u8>> {
        Ok(parse_rsa_public_key_pem(&self.server_public_key)?.spki_der)
    }

    /// Signs a fresh RS256 JWT for this key file's [`Self::username`].
    pub fn sign_jwt(&self) -> Result<String> {
        sign_rs256_jwt(&self.client_private_key, &self.username)
    }
}

/// Exported SealSkin application-key JSON file (`{"server_endpoint": ..., "session_port": ...,
/// "username": ..., "application_key": ...}`, or `{"signIn": "app_key", "applicationKey": ...}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedAppKeyFile {
    /// Sign-in mode discriminator (expected `"app_key"`).
    #[serde(default = "app_key")]
    pub sign_in: String,
    /// Parsed Application Key credential (with optional embedded `@<host[:port]>` hint).
    #[serde(alias = "application_key")]
    pub application_key: ApplicationKey,
    /// Optional explicit server hostname or IP address.
    #[serde(default, alias = "server_endpoint")]
    pub server_ip: Option<String>,
    /// Optional explicit server base URL.
    #[serde(default)]
    pub server_url: Option<String>,
    /// Optional SealSkin API port.
    #[serde(default, alias = "api_port", deserialize_with = "port")]
    pub api_port: Option<u16>,
    /// Optional SealSkin session origin port.
    #[serde(default, alias = "session_port", deserialize_with = "port")]
    pub session_port: Option<u16>,
    /// Optional display name for the server profile.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional username associated with the exported key.
    #[serde(default)]
    pub username: Option<String>,
    /// Optional SHA-256 TLS leaf certificate pin (`sha256:<hex>`).
    #[serde(default)]
    pub tls_fingerprint: Option<String>,
}

impl ExportedAppKeyFile {
    /// Resolves the API base URL from `serverUrl`, `serverIp` with its port, or the embedded
    /// `@<host[:port]>` hint in [`Self::application_key`].
    #[must_use]
    pub fn resolve_base_url(&self) -> Option<String> {
        if let Some(url) = &self.server_url {
            let trimmed = url.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        if let Some(ip) = &self.server_ip {
            let trimmed = ip.trim();
            if !trimmed.is_empty() {
                return Some(format_https_origin(
                    trimmed,
                    self.api_port.or(self.session_port),
                ));
            }
        }
        self.application_key.suggested_base_url()
    }
}

/// Result of parsing a SealSkin JSON credential file, supporting both classic [`KeyFile`]
/// documents and exported [`ExportedAppKeyFile`] documents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedKeyFile {
    /// Classic RSA + E2EE v2 SealSkin key file.
    KeyFile(Box<KeyFile>),
    /// Exported Application Key JSON file (`{"signIn": "app_key", ...}`).
    AppKey(Box<ExportedAppKeyFile>),
}

impl ParsedKeyFile {
    /// Parses a SealSkin credential JSON string into either [`Self::AppKey`] or [`Self::KeyFile`].
    pub fn parse(json: &str) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        let sign_in = value
            .get("signIn")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let has = |name: &str| value.get(name).is_some();
        if sign_in == "app_key" || has("applicationKey") || has("application_key") {
            let exported: ExportedAppKeyFile = serde_json::from_value(value)?;
            if exported.sign_in != "app_key" {
                return Err(SealSkinError::InvalidKey(format!(
                    "unexpected exported app-key `signIn` value: {:?}",
                    exported.sign_in
                )));
            }
            return Ok(Self::AppKey(Box::new(exported)));
        }

        let key_file: KeyFile = serde_json::from_value(value)?;
        key_file.validate()?;
        Ok(Self::KeyFile(Box::new(key_file)))
    }

    /// Converts the parsed credential file into a ready-to-use [`ServerProfile`].
    pub fn into_server_profile(self, fallback_name: impl Into<String>) -> Result<ServerProfile> {
        match self {
            Self::KeyFile(kf) => Ok(ServerProfile::from_key_file(fallback_name, *kf)),
            Self::AppKey(exported) => {
                let url = exported.resolve_base_url().ok_or_else(|| {
                    SealSkinError::InvalidUrl(
                        "exported app-key file does not contain `serverUrl`, `serverIp`, or `@host` hint"
                            .to_owned(),
                    )
                })?;
                let name = exported
                    .name
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| fallback_name.into());
                let mut profile = ServerProfile::new(name, url);
                profile.api_port = exported
                    .api_port
                    .or_else(|| exported.application_key.port_hint());
                profile.session_port = exported.session_port;
                profile.username = exported.username;
                profile.tls_fingerprint = exported.tls_fingerprint;
                profile.auth = SealSkinAuth::ApplicationKey(exported.application_key);
                Ok(profile)
            }
        }
    }
}

/// Authentication method configured on a [`ServerProfile`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SealSkinAuth {
    /// Unauthenticated profile (suitable for probing or pre-login state).
    #[default]
    None,
    /// SealSkin Application Key bearer authentication (`Authorization: Bearer` +
    /// `X-Sealskin-App: native`).
    ApplicationKey(ApplicationKey),
    /// Classic SealSkin Key-File authentication (RS256 JWT + E2EE v2 AES-256-GCM envelopes).
    KeyFile(Box<KeyFile>),
}

/// A saved SealSkin server profile that the native client can authenticate against and launch
/// sessions from.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerProfile {
    /// Human-readable name displayed in the launcher.
    pub name: String,
    /// Base URL of the SealSkin or Selkies server.
    pub url: String,
    /// Optional explicit SealSkin API port override.
    #[serde(default)]
    pub api_port: Option<u16>,
    /// Optional explicit SealSkin session origin port (defaults to `8443` when absent).
    #[serde(default)]
    pub session_port: Option<u16>,
    /// Optional username associated with this profile.
    #[serde(default)]
    pub username: Option<String>,
    /// Configured SealSkin authentication credentials.
    #[serde(default)]
    pub auth: SealSkinAuth,
    /// Optional fixed TLS SHA-256 fingerprint pin (`"sha256:..."`) persisted with the profile.
    #[serde(default)]
    pub tls_fingerprint: Option<String>,
    /// Runtime TLS verification policy (not serialized to JSON).
    #[serde(skip)]
    pub tls_policy: TlsPolicy,
}

impl PartialEq for ServerProfile {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.url == other.url
            && self.api_port == other.api_port
            && self.session_port == other.session_port
            && self.username == other.username
            && self.auth == other.auth
            && self.tls_fingerprint == other.tls_fingerprint
    }
}

impl Eq for ServerProfile {}

impl ServerProfile {
    /// Creates a new server profile with a display `name` and target `url`.
    pub fn new(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            url: url.into(),
            api_port: None,
            session_port: None,
            username: None,
            auth: SealSkinAuth::None,
            tls_fingerprint: None,
            tls_policy: TlsPolicy::SystemRoots,
        }
    }

    /// Creates a server profile from an [`ApplicationKey`], using `url_override` if supplied or
    /// the key's `@<host[:port]>` hint otherwise.
    pub fn from_application_key(
        name: impl Into<String>,
        key: ApplicationKey,
        url_override: Option<&str>,
    ) -> Result<Self> {
        let url = match url_override {
            Some(u) if !u.trim().is_empty() => u.trim().to_owned(),
            _ => key.suggested_base_url().ok_or_else(|| {
                SealSkinError::InvalidUrl(
                    "application key has no `@host[:port]` hint and no server URL was provided"
                        .to_owned(),
                )
            })?,
        };
        let mut profile = Self::new(name, url);
        profile.api_port = key.port_hint();
        profile.auth = SealSkinAuth::ApplicationKey(key);
        Ok(profile)
    }

    /// Creates a server profile populated from a parsed SealSkin [`KeyFile`].
    pub fn from_key_file(name: impl Into<String>, key_file: KeyFile) -> Self {
        let url = key_file.api_base_url();
        let session_port = Some(key_file.session_port);
        let username = Some(key_file.username.clone());
        let tls_fingerprint = key_file.tls_fingerprint.clone();
        Self {
            name: name.into(),
            url,
            api_port: session_port,
            session_port,
            username,
            auth: SealSkinAuth::KeyFile(Box::new(key_file)),
            tls_fingerprint,
            tls_policy: TlsPolicy::SystemRoots,
        }
    }

    /// Attaches an authentication configuration to this profile.
    #[must_use]
    pub fn with_auth(mut self, auth: SealSkinAuth) -> Self {
        self.auth = auth;
        self
    }

    /// Configures optional API and session ports on this profile.
    #[must_use]
    pub const fn with_ports(mut self, api_port: Option<u16>, session_port: Option<u16>) -> Self {
        self.api_port = api_port;
        self.session_port = session_port;
        self
    }

    /// Sets the username associated with this profile.
    #[must_use]
    pub fn with_username(mut self, username: impl Into<String>) -> Self {
        self.username = Some(username.into());
        self
    }

    /// Sets a persisted SHA-256 TLS leaf certificate fingerprint pin (`"sha256:..."`).
    #[must_use]
    pub fn with_tls_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.tls_fingerprint = Some(fingerprint.into());
        self
    }

    /// Sets the runtime [`TlsPolicy`] (such as TOFU with a persistent pin store).
    #[must_use]
    pub fn with_tls_policy(mut self, policy: TlsPolicy) -> Self {
        self.tls_policy = policy;
        self
    }

    /// Resolves the effective [`TlsPolicy`], honoring [`Self::tls_fingerprint`] when
    /// [`Self::tls_policy`] is still [`TlsPolicy::SystemRoots`].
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

    /// Returns the effective session origin port (`session_port`, key-file `sessionPort`, or
    /// [`DEFAULT_SESSION_PORT`]).
    #[must_use]
    pub fn effective_session_port(&self) -> u16 {
        if let Some(port) = self.session_port {
            return port;
        }
        if let SealSkinAuth::KeyFile(kf) = &self.auth {
            return kf.session_port;
        }
        DEFAULT_SESSION_PORT
    }
}

/// Decoded RSA public key in both X.509 SPKI DER (for transcript/pin/OAEP) and PKCS#1
/// RSAPublicKey DER (for `aws-lc-rs` signature verification).
#[derive(Clone, Debug)]
pub(crate) struct ParsedRsaPublicKey {
    /// Canonical X.509 SubjectPublicKeyInfo DER bytes.
    pub(crate) spki_der: Vec<u8>,
    /// PKCS#1 RSAPublicKey DER bytes accepted by `UnparsedPublicKey`.
    pub(crate) pkcs1_der: Vec<u8>,
}

/// Decodes a single PEM block into `(label, der_bytes)`.
pub(crate) fn decode_pem_der(pem: &str) -> Result<(String, Vec<u8>)> {
    let mut lines = pem.lines().map(str::trim);
    let begin_line = lines
        .find(|line| line.starts_with("-----BEGIN ") && line.ends_with("-----"))
        .ok_or_else(|| SealSkinError::InvalidKey("PEM block missing BEGIN marker".to_owned()))?;
    let label = begin_line
        .strip_prefix("-----BEGIN ")
        .and_then(|s| s.strip_suffix("-----"))
        .ok_or_else(|| SealSkinError::InvalidKey("malformed PEM BEGIN header".to_owned()))?
        .trim();
    if label.is_empty() {
        return Err(SealSkinError::InvalidKey("empty PEM label".to_owned()));
    }

    let expected_end = format!("-----END {label}-----");
    let mut b64 = String::new();
    let mut found_end = false;
    for line in lines {
        if line == expected_end {
            found_end = true;
            break;
        }
        if line.starts_with("-----") {
            return Err(SealSkinError::InvalidKey(format!(
                "unexpected PEM marker before `{expected_end}`"
            )));
        }
        for ch in line.chars() {
            if !ch.is_ascii_whitespace() {
                b64.push(ch);
            }
        }
    }
    if !found_end {
        return Err(SealSkinError::InvalidKey(format!(
            "PEM block missing `{expected_end}` marker"
        )));
    }
    let der = BASE64
        .decode(b64.as_bytes())
        .map_err(|e| SealSkinError::InvalidKey(format!("invalid PEM base64 body: {e}")))?;
    Ok((label.to_owned(), der))
}

/// Encodes DER bytes into a PEM block with 64-character line wrapping.
#[cfg(test)]
pub(crate) fn encode_pem(label: &str, der: &[u8]) -> String {
    let encoded = BASE64.encode(der);
    let mut out = String::with_capacity(encoded.len() + label.len() * 2 + 48);
    let _ = writeln!(out, "-----BEGIN {label}-----");
    for chunk in encoded.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    let _ = writeln!(out, "-----END {label}-----");
    out
}

/// Parses an RSA private key from PKCS#8 (`BEGIN PRIVATE KEY`) or PKCS#1 (`BEGIN RSA PRIVATE KEY`)
/// PEM into an `aws-lc-rs` [`KeyPair`].
pub fn parse_rsa_key_pair(pem: &str) -> Result<KeyPair> {
    let (label, der) = decode_pem_der(pem)?;
    match label.as_str() {
        "PRIVATE KEY" => KeyPair::from_pkcs8(&der)
            .map_err(|e| SealSkinError::InvalidKey(format!("invalid PKCS#8 RSA private key: {e}"))),
        "RSA PRIVATE KEY" => KeyPair::from_der(&der)
            .map_err(|e| SealSkinError::InvalidKey(format!("invalid PKCS#1 RSA private key: {e}"))),
        other => Err(SealSkinError::InvalidKey(format!(
            "unsupported RSA private key PEM label `{other}`"
        ))),
    }
}

/// Parses an RSA public key from SPKI (`BEGIN PUBLIC KEY`) or PKCS#1 (`BEGIN RSA PUBLIC KEY`)
/// PEM, returning both canonical SPKI DER and PKCS#1 DER representations.
pub(crate) fn parse_rsa_public_key_pem(pem: &str) -> Result<ParsedRsaPublicKey> {
    let (label, der) = decode_pem_der(pem)?;
    match label.as_str() {
        "PUBLIC KEY" | "RSA PUBLIC KEY" => {}
        other => {
            return Err(SealSkinError::InvalidKey(format!(
                "unsupported RSA public key PEM label `{other}`"
            )));
        }
    }
    let parsed = RsaPublicKey::from_der(&der)
        .map_err(|e| SealSkinError::InvalidKey(format!("invalid RSA public key DER: {e}")))?;
    let spki_der = if label == "PUBLIC KEY" {
        der
    } else {
        parsed
            .as_der()
            .map_err(|_| {
                SealSkinError::Crypto("failed encoding RSA public key to SPKI DER".to_owned())
            })?
            .as_ref()
            .to_vec()
    };
    let pkcs1_der = parsed.as_ref().to_vec();
    Ok(ParsedRsaPublicKey {
        spki_der,
        pkcs1_der,
    })
}

/// JWT header matching SealSkin's `jwt.rs` (`{"alg":"RS256","typ":"JWT"}`).
#[derive(Serialize)]
struct JwtHeader<'a> {
    alg: &'a str,
    typ: &'a str,
}

/// JWT claims matching SealSkin's `jwt.rs` (`{"sub": username, "iat": now, "exp": now + 300,
/// "jti": random_hex}`).
#[derive(Serialize)]
struct JwtClaims<'a> {
    sub: &'a str,
    iat: u64,
    exp: u64,
    jti: &'a str,
}

/// Signs a SealSkin RS256 JWT for `username` using a PKCS#8 or PKCS#1 RSA private key PEM.
///
/// The JWT header is `{"alg":"RS256","typ":"JWT"}` and the claims payload contains `sub`, `iat`,
/// `exp` (`iat + 300`), and a cryptographically random 128-bit lowercase hex `jti`.
pub fn sign_rs256_jwt(private_key_pem: &str, username: &str) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| SealSkinError::Crypto(format!("system clock before UNIX epoch: {e}")))?
        .as_secs();
    let mut jti_bytes = [0u8; 16];
    aws_lc_rs::rand::fill(&mut jti_bytes)
        .map_err(|_| SealSkinError::Crypto("failed generating random JWT jti".to_owned()))?;
    let jti = hex_encode_lower(&jti_bytes);
    sign_rs256_jwt_with_params(private_key_pem, username, now, &jti)
}

/// Signs a SealSkin RS256 JWT with explicit `iat` timestamp and `jti` token identifier.
pub fn sign_rs256_jwt_with_params(
    private_key_pem: &str,
    username: &str,
    iat: u64,
    jti: &str,
) -> Result<String> {
    if username.trim().is_empty() {
        return Err(SealSkinError::InvalidKey(
            "JWT subject `username` must not be empty".to_owned(),
        ));
    }
    let key_pair = parse_rsa_key_pair(private_key_pem)?;
    let header_json = serde_json::to_vec(&JwtHeader {
        alg: "RS256",
        typ: "JWT",
    })?;
    let claims_json = serde_json::to_vec(&JwtClaims {
        sub: username,
        iat,
        exp: iat.saturating_add(JWT_TTL_SECONDS),
        jti,
    })?;
    let signing_input = format!(
        "{}.{}",
        BASE64URL.encode(header_json),
        BASE64URL.encode(claims_json)
    );
    let mut sig = vec![0u8; key_pair.public_modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signing_input.as_bytes(),
            &mut sig,
        )
        .map_err(|_| SealSkinError::Crypto("RS256 JWT signing failed".to_owned()))?;
    Ok(format!("{signing_input}.{}", BASE64URL.encode(sig)))
}

/// Encodes `bytes` as lowercase hexadecimal.
pub(crate) fn hex_encode_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Formats `https://<host>` or `https://<host>:<port>`, wrapping bare IPv6 literals in brackets.
pub(crate) fn format_https_origin(host: &str, port: Option<u16>) -> String {
    let clean = host.trim().trim_matches(|c| c == '[' || c == ']');
    let host_fmt = if clean.contains(':') {
        format!("[{clean}]")
    } else {
        clean.to_owned()
    };
    match port {
        Some(p) => format!("https://{host_fmt}:{p}"),
        None => format!("https://{host_fmt}"),
    }
}

/// Parses `<host[:port]>` or `[<ipv6>][:<port>]` from an Application Key `@` suffix.
fn parse_host_port_hint(hint: &str) -> Result<(String, Option<u16>)> {
    if hint.is_empty() {
        return Err(SealSkinError::InvalidKey(
            "application key `@` host hint must not be empty".to_owned(),
        ));
    }
    if let Some(rest) = hint.strip_prefix('[') {
        let (addr, after) = rest.split_once(']').ok_or_else(|| {
            SealSkinError::InvalidKey("unclosed IPv6 bracket in application key hint".to_owned())
        })?;
        if addr.is_empty() {
            return Err(SealSkinError::InvalidKey(
                "empty IPv6 host in application key hint".to_owned(),
            ));
        }
        let port = if after.is_empty() {
            None
        } else if let Some(port_str) = after.strip_prefix(':') {
            let parsed: u16 = port_str.parse().map_err(|_| {
                SealSkinError::InvalidKey(format!(
                    "invalid port `{port_str}` in application key hint"
                ))
            })?;
            Some(parsed)
        } else {
            return Err(SealSkinError::InvalidKey(format!(
                "invalid trailing characters `{after}` after IPv6 host hint"
            )));
        };
        return Ok((addr.to_owned(), port));
    }

    if let Some((host, port_str)) = hint.rsplit_once(':') {
        if host.contains(':') {
            return Err(SealSkinError::InvalidKey(
                "IPv6 host hint must be wrapped in `[...]` brackets".to_owned(),
            ));
        }
        if host.is_empty() {
            return Err(SealSkinError::InvalidKey(
                "empty host in application key hint".to_owned(),
            ));
        }
        let parsed: u16 = port_str.parse().map_err(|_| {
            SealSkinError::InvalidKey(format!("invalid port `{port_str}` in application key hint"))
        })?;
        return Ok((host.to_owned(), Some(parsed)));
    }

    Ok((hint.to_owned(), None))
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::rsa::KeySize;
    use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    use super::*;

    fn generate_test_rsa_pems() -> (String, String, Vec<u8>) {
        let kp = KeyPair::generate(KeySize::Rsa2048).expect("generate RSA 2048 keypair");
        let pkcs8_der = kp.as_der().expect("export PKCS#8 DER");
        let spki_der = kp.public_key().as_der().expect("export SPKI DER");
        let priv_pem = encode_pem("PRIVATE KEY", pkcs8_der.as_ref());
        let pub_pem = encode_pem("PUBLIC KEY", spki_der.as_ref());
        (priv_pem, pub_pem, kp.public_key().as_ref().to_vec())
    }

    #[test]
    fn application_key_parses_plain_host_port_and_ipv6_hints() {
        let plain = ApplicationKey::parse("ssk_abc123_my_secret_value").expect("plain key");
        assert_eq!(plain.key_id(), "abc123");
        assert_eq!(plain.token(), "ssk_abc123_my_secret_value");
        assert_eq!(plain.host_hint(), None);
        assert_eq!(plain.port_hint(), None);
        assert_eq!(
            plain.authorization_header(),
            "Bearer ssk_abc123_my_secret_value"
        );

        let with_host =
            ApplicationKey::parse("ssk_k1_sec99@sealskin.example.com:8443").expect("host+port key");
        assert_eq!(with_host.token(), "ssk_k1_sec99");
        assert_eq!(with_host.host_hint(), Some("sealskin.example.com"));
        assert_eq!(with_host.port_hint(), Some(8443));
        assert_eq!(
            with_host.suggested_base_url().as_deref(),
            Some("https://sealskin.example.com:8443")
        );

        let ipv6 = ApplicationKey::parse("ssk_k2_sec@[::1]:8443").expect("ipv6 key");
        assert_eq!(ipv6.token(), "ssk_k2_sec");
        assert_eq!(ipv6.host_hint(), Some("::1"));
        assert_eq!(ipv6.port_hint(), Some(8443));
        assert_eq!(
            ipv6.suggested_base_url().as_deref(),
            Some("https://[::1]:8443")
        );

        // Debug redacts the secret portion.
        let dbg = format!("{with_host:?}");
        assert!(!dbg.contains("sec99"));
        assert!(dbg.contains("ssk_k1_<redacted>"));

        assert!(ApplicationKey::parse("not_a_key").is_err());
        assert!(ApplicationKey::parse("ssk__secret").is_err());
        assert!(ApplicationKey::parse("ssk_id_").is_err());
        assert!(ApplicationKey::parse("ssk_id_sec@host:badport").is_err());
    }

    #[test]
    fn sign_rs256_jwt_matches_sealskin_header_claims_and_verifies() {
        let (priv_pem, _pub_pem, pub_pkcs1_der) = generate_test_rsa_pems();
        let token =
            sign_rs256_jwt_with_params(&priv_pem, "alice", 1_700_000_000, "0123456789abcdef")
                .expect("sign JWT");
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);

        let header: serde_json::Value =
            serde_json::from_slice(&BASE64URL.decode(parts[0]).expect("header b64"))
                .expect("header json");
        assert_eq!(header, serde_json::json!({"alg": "RS256", "typ": "JWT"}));

        let claims: serde_json::Value =
            serde_json::from_slice(&BASE64URL.decode(parts[1]).expect("claims b64"))
                .expect("claims json");
        assert_eq!(
            claims,
            serde_json::json!({
                "sub": "alice",
                "iat": 1_700_000_000_u64,
                "exp": 1_700_000_300_u64,
                "jti": "0123456789abcdef"
            })
        );

        let sig = BASE64URL.decode(parts[2]).expect("sig b64");
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &pub_pkcs1_der)
            .verify(signing_input.as_bytes(), &sig)
            .expect("RS256 signature must verify");
    }

    #[test]
    fn the_files_that_sealskin_writes_are_taken() {
        let (private, public, _) = generate_test_rsa_pems();
        // As its server writes the first administrator's, and its pages those of everybody else.
        let mut file = serde_json::json!({
            "server_endpoint": "seal.example",
            "api_port": 8000,
            "session_port": 443,
            "username": "admin",
            "private_key": private,
            "server_public_key": public,
            "e2ee": 2,
        });
        for ports in [None, Some("443")] {
            if let Some(typed) = ports {
                file["api_port"] = "".into();
                file["session_port"] = typed.into();
            }
            let parsed = ParsedKeyFile::parse(&file.to_string()).expect("a key file");
            let profile = parsed.into_server_profile("Seal").expect("a server");
            // Its API answers over TLS where the sessions are; the port named for it is plain HTTP.
            assert_eq!(profile.url, "https://seal.example:443");
            assert_eq!(profile.api_port, Some(443), "a URL drops the usual port");
            assert_eq!(profile.effective_session_port(), 443);
            let SealSkinAuth::KeyFile(key) = &profile.auth else {
                panic!("not its key: {profile:?}");
            };
            assert!(key.requires_e2ee_v2() && key.api_port == 8000);
        }
        // And what "Export Config" makes of a connection that signs in with an application key.
        for address in ["", "@seal.example:8443"] {
            let file = serde_json::json!({
                "server_endpoint": "seal.example",
                "session_port": "8443",
                "username": "ann",
                "application_key": format!("ssk_xyz_topsecret{address}"),
            });
            let parsed = ParsedKeyFile::parse(&file.to_string()).expect("a key file");
            let profile = parsed.into_server_profile("Seal").expect("a server");
            assert_eq!(profile.url, "https://seal.example:8443");
        }
    }

    #[test]
    fn key_file_parses_both_classic_and_exported_app_key_formats() {
        let (priv_pem, pub_pem, _) = generate_test_rsa_pems();
        let classic_json = serde_json::json!({
            "serverIp": "10.0.0.5",
            "apiPort": 8000,
            "sessionPort": 8443,
            "username": "bob",
            "clientPrivateKey": priv_pem,
            "serverPublicKey": pub_pem,
            "e2ee": 2
        })
        .to_string();

        match KeyFile::parse_json(&classic_json).expect("parse classic key file") {
            ParsedKeyFile::KeyFile(kf) => {
                assert_eq!(kf.server_ip, "10.0.0.5");
                assert_eq!(kf.api_port, 8000);
                assert_eq!(kf.session_port, 8443);
                assert_eq!(kf.username, "bob");
                assert!(kf.requires_e2ee_v2());
                let profile = ParsedKeyFile::KeyFile(kf)
                    .into_server_profile("Lab")
                    .expect("profile");
                assert_eq!(profile.url, "https://10.0.0.5:8443");
                assert_eq!(profile.effective_session_port(), 8443);
            }
            ParsedKeyFile::AppKey(_) => panic!("expected classic key file"),
        }

        let app_key_json = serde_json::json!({
            "signIn": "app_key",
            "applicationKey": "ssk_xyz_topsecret@apps.example.com:8443",
            "name": "Work Apps"
        })
        .to_string();

        match KeyFile::parse_json(&app_key_json).expect("parse exported app key") {
            ParsedKeyFile::AppKey(exported) => {
                assert_eq!(exported.application_key.token(), "ssk_xyz_topsecret");
                let profile = ParsedKeyFile::AppKey(exported)
                    .into_server_profile("Fallback")
                    .expect("profile");
                assert_eq!(profile.name, "Work Apps");
                assert_eq!(profile.url, "https://apps.example.com:8443");
            }
            ParsedKeyFile::KeyFile(_) => panic!("expected exported app key"),
        }
    }

    #[test]
    fn server_profile_preserves_minimal_json_compatibility() {
        let legacy_json = r#"{"name":"Local","url":"https://localhost:8080"}"#;
        let parsed: ServerProfile = serde_json::from_str(legacy_json).expect("deserialize legacy");
        assert_eq!(
            parsed,
            ServerProfile::new("Local", "https://localhost:8080")
        );
    }

    #[test]
    fn rsa_public_key_parser_accepts_both_spki_and_pkcs1_pem() {
        let (_priv_pem, spki_pem, pkcs1_der) = generate_test_rsa_pems();
        let pkcs1_pem = encode_pem("RSA PUBLIC KEY", &pkcs1_der);

        let from_spki = parse_rsa_public_key_pem(&spki_pem).expect("parse SPKI PEM");
        let from_pkcs1 = parse_rsa_public_key_pem(&pkcs1_pem).expect("parse PKCS#1 PEM");
        assert_eq!(from_spki.spki_der, from_pkcs1.spki_der);
        assert_eq!(from_spki.pkcs1_der, from_pkcs1.pkcs1_der);
    }
}
