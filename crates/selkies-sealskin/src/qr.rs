/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! QR code and invite string pairing payload parser.
//!
//! Accepts all SealSkin and direct Selkies onboarding payload formats:
//! - Raw Application Keys (`ssk_<id>_<secret>` or `ssk_<id>_<secret>@<host[:port]>`)
//! - Custom `sealskin://` pairing URIs (`sealskin://pair?url=...&key=...&tls_pin=...`,
//!   `sealskin://host:8443?key=...`, or `sealskin://ssk_<id>_<secret>@host:8443`)
//! - Direct `https://`, `http://`, `wss://`, or `ws://` Selkies URLs (with optional `tls_pin` /
//!   `pin` / `token` query parameters or Basic userinfo)
//! - JSON pairing payloads (SealSkin classic key files, exported app-key files, or structured
//!   pairing JSON with optional `tls_pin` SHA-256 fingerprint)

use selkies_client_core::tls::normalize_sha256_pin;
use selkies_client_core::{AuthConfig, ClientConfig, TransportKind};
use serde::Deserialize;
use url::Url;

use crate::auth::{
    ApplicationKey, KeyFile, ParsedKeyFile, SealSkinAuth, ServerProfile, format_https_origin,
};
use crate::error::{Result, SealSkinError};

/// Parsed onboarding payload scanned from a QR code or pasted as an invite string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingPayload {
    /// SealSkin Application Key pairing credential with optional server URL, label, and TLS pin.
    ApplicationKey {
        /// Parsed Application Key (`ssk_<id>_<secret>`).
        key: ApplicationKey,
        /// Optional explicit SealSkin server URL (falls back to `key.suggested_base_url()`).
        server_url: Option<String>,
        /// Optional human-readable profile name.
        name: Option<String>,
        /// Optional canonical `sha256:<64-hex>` TLS leaf certificate pin.
        tls_pin: Option<String>,
    },
    /// SealSkin server pairing payload backed by either an Application Key, a classic KeyFile, or
    /// server endpoint details.
    SealSkinServer {
        /// Base URL of the SealSkin API server.
        url: String,
        /// Optional human-readable profile name.
        name: Option<String>,
        /// Optional Application Key credential.
        app_key: Option<ApplicationKey>,
        /// Optional classic KeyFile credential.
        key_file: Option<Box<KeyFile>>,
        /// Optional API port hint.
        api_port: Option<u16>,
        /// Optional session port hint.
        session_port: Option<u16>,
        /// Optional canonical `sha256:<64-hex>` TLS leaf certificate pin.
        tls_pin: Option<String>,
    },
    /// Direct Selkies streaming server target (`https://`, `http://`, `wss://`, or `ws://`).
    DirectSelkies {
        /// Normalized target URL for `selkies-client-core`.
        url: String,
        /// Optional Basic authentication username.
        username: Option<String>,
        /// Optional Basic authentication password.
        password: Option<String>,
        /// Optional Selkies bearer/session token.
        token: Option<String>,
        /// Optional canonical `sha256:<64-hex>` TLS leaf certificate pin.
        tls_pin: Option<String>,
    },
}

impl PairingPayload {
    /// Returns the validated canonical `sha256:<64-hex>` TLS pin carried by this payload, if any.
    #[must_use]
    pub fn tls_pin(&self) -> Option<&str> {
        match self {
            Self::ApplicationKey { tls_pin, .. }
            | Self::SealSkinServer { tls_pin, .. }
            | Self::DirectSelkies { tls_pin, .. } => tls_pin.as_deref(),
        }
    }

    /// Converts a SealSkin pairing payload into a [`ServerProfile`].
    ///
    /// Returns [`SealSkinError::InvalidQrPayload`] when called on a [`Self::DirectSelkies`]
    /// payload.
    pub fn into_server_profile(self, fallback_name: impl Into<String>) -> Result<ServerProfile> {
        match self {
            Self::ApplicationKey {
                key,
                server_url,
                name,
                tls_pin,
            } => {
                let display_name = name
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| fallback_name.into());
                let mut profile =
                    ServerProfile::from_application_key(display_name, key, server_url.as_deref())?;
                if let Some(pin) = tls_pin {
                    profile.tls_fingerprint = Some(pin);
                }
                Ok(profile)
            }
            Self::SealSkinServer {
                url,
                name,
                app_key,
                key_file,
                api_port,
                session_port,
                tls_pin,
            } => {
                let display_name = name
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| fallback_name.into());
                let mut profile = if let Some(kf) = key_file {
                    let mut p = ServerProfile::from_key_file(display_name, *kf);
                    if !url.trim().is_empty() {
                        p.url = url;
                    }
                    p
                } else {
                    let mut p = ServerProfile::new(display_name, url);
                    if let Some(key) = app_key {
                        p.auth = SealSkinAuth::ApplicationKey(key);
                    }
                    p
                };
                if let Some(p) = api_port {
                    profile.api_port = Some(p);
                }
                if let Some(p) = session_port {
                    profile.session_port = Some(p);
                }
                if let Some(pin) = tls_pin {
                    profile.tls_fingerprint = Some(pin);
                }
                Ok(profile)
            }
            Self::DirectSelkies { .. } => Err(SealSkinError::InvalidQrPayload(
                "direct Selkies URL payload cannot be converted into a SealSkin ServerProfile"
                    .to_owned(),
            )),
        }
    }

    /// Converts a [`Self::DirectSelkies`] payload into a [`ClientConfig`] ready for
    /// `WsTransport::connect`.
    pub fn into_direct_client_config(self) -> Result<ClientConfig> {
        match self {
            Self::DirectSelkies {
                url,
                username,
                password,
                token,
                tls_pin,
            } => {
                let mut cfg = ClientConfig::new(url);
                cfg.transport = TransportKind::WebSockets;
                cfg.auth = if let Some(tok) = token {
                    AuthConfig::Token { token: tok }
                } else if let (Some(u), Some(p)) = (username, password) {
                    AuthConfig::Basic {
                        username: u,
                        password: p,
                    }
                } else {
                    AuthConfig::None
                };
                cfg.tls_fingerprint = tls_pin;
                Ok(cfg)
            }
            _ => Err(SealSkinError::InvalidQrPayload(
                "SealSkin pairing payload must be authenticated via SealSkinClient first"
                    .to_owned(),
            )),
        }
    }
}

/// Parses a QR code or pasted invite string into a [`PairingPayload`].
pub fn parse_pairing_payload(raw: &str) -> Result<PairingPayload> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SealSkinError::InvalidQrPayload(
            "pairing payload must not be empty".to_owned(),
        ));
    }

    if trimmed.starts_with('{') {
        return parse_json_pairing(trimmed);
    }
    if trimmed.starts_with("ssk_") {
        let key = ApplicationKey::parse(trimmed)?;
        let server_url = key.suggested_base_url();
        return Ok(PairingPayload::ApplicationKey {
            key,
            server_url,
            name: None,
            tls_pin: None,
        });
    }
    if let Some(rest) = trimmed
        .strip_prefix("sealskin://")
        .or_else(|| trimmed.strip_prefix("SEALSKIN://"))
    {
        return parse_sealskin_uri(rest);
    }
    if trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("wss://")
        || trimmed.starts_with("ws://")
    {
        return parse_direct_url(trimmed);
    }

    Err(SealSkinError::InvalidQrPayload(
        "unrecognized pairing payload format (expected `ssk_...`, `sealskin://`, `https://`, `wss://`, or JSON)"
            .to_owned(),
    ))
}

/// Normalizes and validates an optional SHA-256 TLS pin string.
fn validate_tls_pin(raw: Option<String>) -> Result<Option<String>> {
    match raw {
        None => Ok(None),
        Some(pin) => {
            let trimmed = pin.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            normalize_sha256_pin(trimmed).map(Some).ok_or_else(|| {
                SealSkinError::InvalidQrPayload(format!(
                    "invalid SHA-256 `tls_pin` value: `{trimmed}`"
                ))
            })
        }
    }
}

/// Parses a `sealskin://...` pairing URI.
fn parse_sealskin_uri(after_scheme: &str) -> Result<PairingPayload> {
    // Handle direct `sealskin://ssk_<id>_<secret>[@host[:port]][?tls_pin=...]` form.
    if after_scheme.starts_with("ssk_") {
        let (key_str, query_str) = match after_scheme.split_once('?') {
            Some((k, q)) => (k, Some(q)),
            None => (after_scheme, None),
        };
        let key = ApplicationKey::parse(key_str.trim_end_matches('/'))?;
        let mut name = None;
        let mut tls_pin = None;
        let mut server_url = key.suggested_base_url();
        if let Some(q) = query_str {
            let dummy = Url::parse(&format!("https://placeholder.local/?{q}"))
                .map_err(|e| SealSkinError::InvalidQrPayload(format!("invalid query: {e}")))?;
            for (k, v) in dummy.query_pairs() {
                match k.as_ref() {
                    "url" | "server" => server_url = Some(v.into_owned()),
                    "name" => name = Some(v.into_owned()),
                    "tls_pin" | "pin" | "fingerprint" => tls_pin = Some(v.into_owned()),
                    _ => {}
                }
            }
        }
        return Ok(PairingPayload::ApplicationKey {
            key,
            server_url,
            name,
            tls_pin: validate_tls_pin(tls_pin)?,
        });
    }

    let parsed = Url::parse(&format!("sealskin://{after_scheme}"))
        .map_err(|e| SealSkinError::InvalidQrPayload(format!("invalid sealskin:// URI: {e}")))?;

    let mut url_param: Option<String> = None;
    let mut key_param: Option<String> = None;
    let mut name: Option<String> = None;
    let mut tls_pin: Option<String> = None;
    let mut api_port: Option<u16> = None;
    let mut session_port: Option<u16> = None;

    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "url" | "server" => url_param = Some(v.into_owned()),
            "key" | "app_key" | "application_key" | "applicationKey" => {
                key_param = Some(v.into_owned());
            }
            "name" => name = Some(v.into_owned()),
            "tls_pin" | "pin" | "fingerprint" | "tlsFingerprint" => tls_pin = Some(v.into_owned()),
            "api_port" | "apiPort" => {
                api_port = Some(v.parse::<u16>().map_err(|_| {
                    SealSkinError::InvalidQrPayload(format!("invalid `api_port`: `{v}`"))
                })?);
            }
            "session_port" | "sessionPort" => {
                session_port = Some(v.parse::<u16>().map_err(|_| {
                    SealSkinError::InvalidQrPayload(format!("invalid `session_port`: `{v}`"))
                })?);
            }
            _ => {}
        }
    }

    let tls_pin = validate_tls_pin(tls_pin)?;
    let key = match key_param {
        Some(raw_key) => Some(ApplicationKey::parse(&raw_key)?),
        None => None,
    };

    let host_from_uri = parsed
        .host_str()
        .filter(|h| *h != "pair" && *h != "connect");
    let resolved_url = if let Some(explicit) = url_param {
        Some(explicit)
    } else if let Some(host) = host_from_uri {
        Some(format_https_origin(host, parsed.port().or(api_port)))
    } else {
        key.as_ref().and_then(ApplicationKey::suggested_base_url)
    };

    if api_port.is_none()
        && session_port.is_none()
        && let Some(app_key) = key
    {
        return Ok(PairingPayload::ApplicationKey {
            key: app_key,
            server_url: resolved_url,
            name,
            tls_pin,
        });
    }

    let url = resolved_url.ok_or_else(|| {
        SealSkinError::InvalidQrPayload(
            "sealskin:// URI must specify a host, `url` query parameter, or key with `@host` hint"
                .to_owned(),
        )
    })?;

    Ok(PairingPayload::SealSkinServer {
        url,
        name,
        app_key: key,
        key_file: None,
        api_port,
        session_port,
        tls_pin,
    })
}

/// Parses a direct `http(s)://` or `ws(s)://` Selkies URL payload.
fn parse_direct_url(raw: &str) -> Result<PairingPayload> {
    let mut parsed = Url::parse(raw)
        .map_err(|e| SealSkinError::InvalidUrl(format!("invalid direct URL `{raw}`: {e}")))?;

    let username = (!parsed.username().is_empty()).then(|| parsed.username().to_owned());
    let password = parsed.password().map(ToOwned::to_owned);
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);

    let mut token: Option<String> = None;
    let mut tls_pin: Option<String> = None;
    let mut kept_pairs: Vec<(String, String)> = Vec::new();
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "token" => token = Some(v.into_owned()),
            "tls_pin" | "pin" | "fingerprint" => tls_pin = Some(v.into_owned()),
            _ => kept_pairs.push((k.into_owned(), v.into_owned())),
        }
    }
    if kept_pairs.is_empty() {
        parsed.set_query(None);
    } else {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in kept_pairs {
            qp.append_pair(&k, &v);
        }
    }

    let tls_pin = validate_tls_pin(tls_pin)?;
    Ok(PairingPayload::DirectSelkies {
        url: parsed.into(),
        username,
        password,
        token,
        tls_pin,
    })
}

/// Flexible JSON pairing payload schema covering SealSkin and direct Selkies QR objects.
#[derive(Deserialize)]
struct GenericPairingJson {
    #[serde(default, rename = "type", alias = "kind")]
    kind: Option<String>,
    #[serde(default, alias = "serverUrl", alias = "server_url")]
    url: Option<String>,
    #[serde(default, alias = "serverIp", alias = "server_ip")]
    server_ip: Option<String>,
    #[serde(default, alias = "apiPort")]
    api_port: Option<u16>,
    #[serde(default, alias = "sessionPort")]
    session_port: Option<u16>,
    #[serde(default)]
    name: Option<String>,
    #[serde(
        default,
        alias = "applicationKey",
        alias = "application_key",
        alias = "app_key"
    )]
    key: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(
        default,
        alias = "tlsPin",
        alias = "pin",
        alias = "tls_fingerprint",
        alias = "tlsFingerprint"
    )]
    tls_pin: Option<String>,
}

/// Parses a JSON pairing payload (classic KeyFile, exported app-key file, or generic pairing JSON).
fn parse_json_pairing(raw: &str) -> Result<PairingPayload> {
    let value: serde_json::Value = serde_json::from_str(raw)?;
    let obj = value.as_object().ok_or_else(|| {
        SealSkinError::InvalidQrPayload("JSON pairing payload must be an object".to_owned())
    })?;

    // Classic SealSkin KeyFile or exported app-key file.
    if obj.contains_key("clientPrivateKey")
        || (obj.contains_key("server_endpoint")
            && (obj.contains_key("private_key") || obj.contains_key("application_key")))
        || obj.get("signIn").and_then(|v| v.as_str()) == Some("app_key")
    {
        let parsed = ParsedKeyFile::parse(raw)?;
        return match parsed {
            ParsedKeyFile::KeyFile(kf) => {
                let tls_pin = validate_tls_pin(kf.tls_fingerprint.clone())?;
                let url = kf.api_base_url();
                let session_port = Some(kf.session_port);
                Ok(PairingPayload::SealSkinServer {
                    url,
                    name: None,
                    app_key: None,
                    key_file: Some(kf),
                    api_port: session_port,
                    session_port,
                    tls_pin,
                })
            }
            ParsedKeyFile::AppKey(exported) => {
                let tls_pin = validate_tls_pin(exported.tls_fingerprint.clone())?;
                let server_url = exported.resolve_base_url();
                Ok(PairingPayload::ApplicationKey {
                    key: exported.application_key,
                    server_url,
                    name: exported.name,
                    tls_pin,
                })
            }
        };
    }

    let generic: GenericPairingJson = serde_json::from_value(value)?;
    let tls_pin = validate_tls_pin(generic.tls_pin)?;
    let resolved_url = generic.url.or_else(|| {
        generic
            .server_ip
            .as_deref()
            .map(|ip| format_https_origin(ip, generic.api_port))
    });

    if let Some(raw_key) = generic.key {
        let key = ApplicationKey::parse(&raw_key)?;
        let server_url = resolved_url.or_else(|| key.suggested_base_url());
        return Ok(PairingPayload::ApplicationKey {
            key,
            server_url,
            name: generic.name,
            tls_pin,
        });
    }

    let url = resolved_url.ok_or_else(|| {
        SealSkinError::InvalidQrPayload(
            "JSON pairing payload must include `url`, `serverIp`, or `application_key`".to_owned(),
        )
    })?;

    let is_direct = matches!(
        generic.kind.as_deref(),
        Some("selkies" | "direct" | "direct_selkies")
    ) || generic.token.is_some()
        || generic.password.is_some();

    if is_direct {
        return Ok(PairingPayload::DirectSelkies {
            url,
            username: generic.username,
            password: generic.password,
            token: generic.token,
            tls_pin,
        });
    }

    Ok(PairingPayload::SealSkinServer {
        url,
        name: generic.name,
        app_key: None,
        key_file: None,
        api_port: generic.api_port,
        session_port: generic.session_port,
        tls_pin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PIN: &str =
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn parses_raw_app_key_sealskin_uri_direct_url_and_json_payloads() {
        let p1 = parse_pairing_payload("ssk_a1_secret@apps.local:8443").expect("raw app key");
        assert!(matches!(
            p1,
            PairingPayload::ApplicationKey {
                ref server_url,
                ..
            } if server_url.as_deref() == Some("https://apps.local:8443")
        ));

        let p2 = parse_pairing_payload(&format!(
            "sealskin://pair?url=https%3A%2F%2Fss.example.com%3A8443&key=ssk_b2_s3cr3t&name=Home&tls_pin={SAMPLE_PIN}"
        ))
        .expect("sealskin:// pair uri");
        assert_eq!(p2.tls_pin(), Some(SAMPLE_PIN));
        let profile = p2.into_server_profile("Fallback").expect("profile");
        assert_eq!(profile.name, "Home");
        assert_eq!(profile.url, "https://ss.example.com:8443");
        assert_eq!(profile.tls_fingerprint.as_deref(), Some(SAMPLE_PIN));

        let p3 = parse_pairing_payload(&format!(
            "wss://10.0.0.8:3001/websockets?token=tok123&tls_pin={SAMPLE_PIN}"
        ))
        .expect("direct wss url");
        let cfg = p3
            .into_direct_client_config()
            .expect("direct client config");
        assert_eq!(cfg.endpoint, "wss://10.0.0.8:3001/websockets");
        assert_eq!(
            cfg.auth,
            AuthConfig::Token {
                token: "tok123".to_owned()
            }
        );
        assert_eq!(cfg.tls_fingerprint.as_deref(), Some(SAMPLE_PIN));

        let json_payload = serde_json::json!({
            "url": "https://sealskin.lan:8443",
            "application_key": "ssk_j1_tok",
            "name": "LAN",
            "tls_pin": SAMPLE_PIN
        })
        .to_string();
        let p4 = parse_pairing_payload(&json_payload).expect("json pairing");
        assert_eq!(p4.tls_pin(), Some(SAMPLE_PIN));
        let profile4 = p4.into_server_profile("Default").expect("profile4");
        assert_eq!(profile4.name, "LAN");
        assert_eq!(profile4.url, "https://sealskin.lan:8443");

        // Invalid TLS pin is rejected.
        assert!(
            parse_pairing_payload("https://10.0.0.8:3001/?tls_pin=sha256:not-a-valid-hex").is_err()
        );
    }
}
