/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Session origin discovery, reachability checks, and handoff into `selkies-client-core`.
//!
//! Ports SealSkin's `session-origin.ts` domain/host resolution helpers ([`named_by`],
//! [`session_host`], [`has_names_under`], [`sessions_out_of_reach`], and
//! [`probe_session_origin`]) and provides [`SessionHandoff`] to turn a launched or running
//! SealSkin session into a [`selkies_client_core::ClientConfig`] ready for
//! `WsTransport::connect`.

use std::net::IpAddr;

use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use selkies_client_core::tls::build_rustls_client_config;
use selkies_client_core::{AuthConfig, ClientConfig, TlsPolicy, TransportKind};
use url::Url;

use crate::auth::format_https_origin;
use crate::error::{Result, SealSkinError};

/// Route probed on candidate session origins (`GET /sealskin-origin`).
pub const SEALSKIN_ORIGIN_PATH: &str = "/sealskin-origin";

/// Exact trimmed body expected from [`SEALSKIN_ORIGIN_PATH`].
pub const SEALSKIN_ORIGIN_MARKER: &str = "sealskin";

/// Maximum body size accepted from `/sealskin-origin` (4 KiB).
const MAX_ORIGIN_PROBE_BYTES: usize = 4096;

/// Normalizes a hostname or wildcard pattern by trimming whitespace, brackets, and trailing dots,
/// and converting ASCII uppercase letters to lowercase.
fn normalize_dns_label(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Returns `true` when `host` parses as an IPv4 or IPv6 literal address.
fn is_ip_literal(host: &str) -> bool {
    let clean = host.trim().trim_matches(|c| c == '[' || c == ']');
    clean.parse::<IpAddr>().is_ok()
}

/// Returns `true` when `host` is matched by `pattern` (either an exact DNS domain match, a strict
/// subdomain under `pattern`, or a wildcard `*.domain` pattern).
///
/// IP address literals match only when `host` and `pattern` are identical; they are never treated
/// as DNS subdomains.
#[must_use]
pub fn named_by(host: &str, pattern: &str) -> bool {
    let norm_host = normalize_dns_label(host);
    let norm_pat = normalize_dns_label(pattern);
    if norm_host.is_empty() || norm_pat.is_empty() {
        return false;
    }

    if let Some(base) = norm_pat.strip_prefix("*.") {
        if base.is_empty() || is_ip_literal(&norm_host) {
            return false;
        }
        return norm_host
            .strip_suffix(base)
            .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1);
    }

    if norm_host == norm_pat {
        return true;
    }
    if is_ip_literal(&norm_host) || is_ip_literal(&norm_pat) {
        return false;
    }
    norm_host
        .strip_suffix(&norm_pat)
        .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1)
}

/// Resolves the candidate session hostname from an `api_host` (or full URL) and an optional
/// server-advertised `session_domain` or `session_subdomain`.
///
/// Strips any URL scheme, port, brackets, or trailing dots so the returned value is a bare
/// hostname or IP literal ready for [`probe_session_origin`] or [`SessionHandoff`].
#[must_use]
pub fn session_host(api_host: &str, advertised_host: Option<&str>) -> String {
    if let Some(hint) = advertised_host {
        let extracted = extract_bare_host(hint);
        if !extracted.is_empty() {
            return extracted;
        }
    }
    extract_bare_host(api_host)
}

/// Extracts a bare normalized host from either a full URL or a `host[:port]` string.
fn extract_bare_host(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains("://")
        && let Ok(url) = Url::parse(trimmed)
        && let Some(host) = url.host_str()
    {
        return normalize_dns_label(host);
    }
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((ipv6, _)) = rest.split_once(']')
    {
        return normalize_dns_label(ipv6);
    }
    if let Some((host, port_part)) = trimmed.rsplit_once(':')
        && !host.contains(':')
        && port_part.parse::<u16>().is_ok()
    {
        return normalize_dns_label(host);
    }
    normalize_dns_label(trimmed)
}

/// Returns `true` if at least one hostname in `names` is matched under `domain` according to
/// [`named_by`].
#[must_use]
pub fn has_names_under(names: &[String], domain: &str) -> bool {
    names.iter().any(|name| named_by(name, domain))
}

/// Determines whether SealSkin streaming sessions are unreachable from the client's viewpoint.
///
/// Sessions are considered reachable (`false`) whenever:
/// - `probed_origin` is `Some(_)` (a candidate answered `/sealskin-origin` with `"sealskin"`), or
/// - `advertised_names` contains at least one name matching `api_host` (or `advertised_names` is
///   empty and `api_host` is non-empty, meaning sessions share the API host).
///
/// Sessions are out of reach (`true`) when no probed origin succeeded and the server's advertised
/// session hostnames do not cover `api_host` (or `api_host` itself is empty).
#[must_use]
pub fn sessions_out_of_reach(
    api_host: &str,
    advertised_names: &[String],
    probed_origin: Option<&str>,
) -> bool {
    if let Some(origin) = probed_origin
        && !origin.trim().is_empty()
    {
        return false;
    }
    let host = extract_bare_host(api_host);
    if host.is_empty() {
        return true;
    }
    if advertised_names.is_empty() {
        return false;
    }
    !advertised_names
        .iter()
        .any(|pat| named_by(&host, pat) || named_by(pat, &host))
}

/// Probes `https://<candidate>:<port>/sealskin-origin` using the shared `selkies-client-core`
/// rustls TOFU/pinned TLS verifier and returns `Ok(true)` if the endpoint answers HTTP `200` with
/// trimmed body `"sealskin"`.
///
/// TLS verification or pin-mismatch failures are surfaced as [`SealSkinError::Tls`] rather than
/// swallowed, while non-200 HTTP responses, wrong bodies, and unreachable TCP endpoints return
/// `Ok(false)`.
pub async fn probe_session_origin(
    candidate: &str,
    port: u16,
    tls_policy: &TlsPolicy,
) -> Result<bool> {
    let host = extract_bare_host(candidate);
    if host.is_empty() {
        return Err(SealSkinError::InvalidUrl(
            "session origin candidate host must not be empty".to_owned(),
        ));
    }
    let host_key = format!("{host}:{port}");
    let tls_config = build_rustls_client_config(tls_policy, &host_key)?;
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config((*tls_config).clone())
        .https_only()
        .enable_http1()
        .build();
    let client = Client::builder(TokioExecutor::new()).build(connector);

    let url_str = format!(
        "{}{SEALSKIN_ORIGIN_PATH}",
        format_https_origin(&host, Some(port))
    );
    let uri: http::Uri = url_str
        .parse()
        .map_err(|e| SealSkinError::InvalidUrl(format!("invalid probe URI `{url_str}`: {e}")))?;

    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Full::new(Bytes::new()))
        .map_err(|e| SealSkinError::Http(format!("failed building origin probe request: {e}")))?;

    let resp = match client.request(req).await {
        Ok(resp) => resp,
        Err(err) => {
            if let Some(untrusted) = SealSkinError::of_certificate(&err) {
                return Err(untrusted);
            }
            let diag = format!("{err:?}");
            if diag.contains("TLS")
                || diag.contains("TOFU")
                || diag.contains("certificate")
                || diag.contains("Handshake")
            {
                return Err(SealSkinError::Tls(format!(
                    "TLS verification failed probing `{host_key}`: {err}"
                )));
            }
            return Ok(false);
        }
    };

    if resp.status() != StatusCode::OK {
        return Ok(false);
    }
    let body = match Limited::new(resp.into_body(), MAX_ORIGIN_PROBE_BYTES)
        .collect()
        .await
    {
        Ok(c) => c.to_bytes(),
        Err(_) => return Ok(false),
    };
    let text = String::from_utf8_lossy(&body);
    Ok(text.trim() == SEALSKIN_ORIGIN_MARKER)
}

/// Probes each candidate hostname in order on `port` and returns the first hostname whose
/// `/sealskin-origin` endpoint replies `"sealskin"`.
pub async fn resolve_session_origin(
    candidates: &[String],
    port: u16,
    tls_policy: &TlsPolicy,
) -> Result<Option<String>> {
    for candidate in candidates {
        if probe_session_origin(candidate, port, tls_policy).await? {
            return Ok(Some(extract_bare_host(candidate)));
        }
    }
    Ok(None)
}

/// Descriptor converting a launched or running SealSkin session into a
/// [`selkies_client_core::ClientConfig`] ready for `WsTransport::connect`.
#[derive(Clone, Debug)]
pub struct SessionHandoff {
    /// SealSkin session identifier.
    pub session_id: String,
    /// Optional absolute URL or origin-relative path returned by the SealSkin server.
    pub session_url: Option<String>,
    /// Resolved session origin hostname or IP address.
    pub origin_host: String,
    /// Session origin HTTPS port.
    pub session_port: u16,
    /// Optional session bearer/Selkies token returned for authenticating to the Selkies stream.
    pub token: Option<String>,
    /// Optional Basic auth username for direct Selkies session handoff.
    pub username: Option<String>,
    /// Optional Basic auth password for direct Selkies session handoff.
    pub password: Option<String>,
    /// Optional SHA-256 TLS leaf certificate pin (`"sha256:..."`).
    pub tls_fingerprint: Option<String>,
    /// Runtime TLS verification policy inherited from the SealSkin client.
    pub tls_policy: TlsPolicy,
    /// Optional display identifier (`"primary"` by default).
    pub display_id: Option<String>,
    /// Optional initial viewport width in pixels.
    pub initial_width: Option<u32>,
    /// Optional initial viewport height in pixels.
    pub initial_height: Option<u32>,
}

impl SessionHandoff {
    /// Creates a [`SessionHandoff`] for `session_id` targeting `origin_host:session_port`.
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        origin_host: impl Into<String>,
        session_port: u16,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            session_url: None,
            origin_host: origin_host.into(),
            session_port,
            token: None,
            username: None,
            password: None,
            tls_fingerprint: None,
            tls_policy: TlsPolicy::SystemRoots,
            display_id: None,
            initial_width: None,
            initial_height: None,
        }
    }

    /// Resolves the Selkies HTTPS endpoint URL for this handoff.
    pub fn endpoint_url(&self) -> Result<String> {
        if let Some(raw_url) = &self.session_url {
            let trimmed = raw_url.trim();
            if trimmed.starts_with("http://")
                || trimmed.starts_with("https://")
                || trimmed.starts_with("ws://")
                || trimmed.starts_with("wss://")
            {
                let parsed = Url::parse(trimmed).map_err(|e| {
                    SealSkinError::InvalidUrl(format!("invalid session URL `{trimmed}`: {e}"))
                })?;
                return Ok(parsed.into());
            }
            if !trimmed.is_empty() {
                let host = extract_bare_host(&self.origin_host);
                if host.is_empty() {
                    return Err(SealSkinError::InvalidUrl(
                        "session handoff missing origin host for relative session path".to_owned(),
                    ));
                }
                let origin = format_https_origin(&host, Some(self.session_port));
                let rel = if trimmed.starts_with('/') {
                    trimmed.to_owned()
                } else {
                    format!("/{trimmed}")
                };
                let full = format!("{origin}{rel}");
                let parsed = Url::parse(&full).map_err(|e| {
                    SealSkinError::InvalidUrl(format!("invalid resolved session URL `{full}`: {e}"))
                })?;
                return Ok(parsed.into());
            }
        }

        let host = extract_bare_host(&self.origin_host);
        if host.is_empty() {
            return Err(SealSkinError::InvalidUrl(
                "session handoff missing origin host".to_owned(),
            ));
        }
        if self.session_id.trim().is_empty() {
            return Err(SealSkinError::InvalidUrl(
                "session handoff missing session_id".to_owned(),
            ));
        }
        let origin = format_https_origin(&host, Some(self.session_port));
        let full = format!("{origin}/{}/", self.session_id.trim_matches('/'));
        let parsed = Url::parse(&full)
            .map_err(|e| SealSkinError::InvalidUrl(format!("invalid session URL `{full}`: {e}")))?;
        Ok(parsed.into())
    }

    /// Converts this handoff into a [`ClientConfig`] ready for `WsTransport::connect`.
    pub fn to_client_config(&self) -> Result<ClientConfig> {
        let endpoint = self.endpoint_url()?;
        let mut cfg = ClientConfig::new(endpoint);
        cfg.transport = TransportKind::WebSockets;
        cfg.auth = if let Some(token) = &self.token {
            AuthConfig::Token {
                token: token.clone(),
            }
        } else if let (Some(username), Some(password)) = (&self.username, &self.password) {
            AuthConfig::Basic {
                username: username.clone(),
                password: password.clone(),
            }
        } else {
            AuthConfig::None
        };
        cfg.tls_fingerprint.clone_from(&self.tls_fingerprint);
        cfg.tls_policy = self.tls_policy.clone();
        if let Some(display_id) = &self.display_id {
            cfg.display_id.clone_from(display_id);
        }
        if let Some(w) = self.initial_width {
            cfg.initial_width = w;
        }
        if let Some(h) = self.initial_height {
            cfg.initial_height = h;
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_by_and_has_names_under_enforce_label_boundaries() {
        assert!(named_by("sealskin.example.com", "example.com"));
        assert!(named_by("EXAMPLE.COM.", "example.com"));
        assert!(named_by(
            "app.sealskin.example.com",
            "*.sealskin.example.com"
        ));
        assert!(!named_by("sealskin.example.com", "*.sealskin.example.com"));
        assert!(!named_by("notexample.com", "example.com"));
        assert!(!named_by("192.168.1.5", "1.5"));
        assert!(named_by("192.168.1.5", "192.168.1.5"));

        let names = vec![
            "a.internal.lan".to_owned(),
            "sessions.example.com".to_owned(),
        ];
        assert!(has_names_under(&names, "example.com"));
        assert!(!has_names_under(&names, "other.org"));
    }

    #[test]
    fn session_host_and_reachability_helpers_handle_urls_and_ips() {
        assert_eq!(
            session_host("https://sealskin.example.com:8000/api", None),
            "sealskin.example.com"
        );
        assert_eq!(
            session_host("10.0.0.5:8000", Some("https://sessions.example.com:8443")),
            "sessions.example.com"
        );
        assert_eq!(session_host("[::1]:8000", None), "::1");

        let advertised = vec!["*.sessions.example.com".to_owned()];
        assert!(sessions_out_of_reach("10.0.0.5", &advertised, None));
        assert!(!sessions_out_of_reach(
            "10.0.0.5",
            &advertised,
            Some("10.0.0.5")
        ));
        assert!(!sessions_out_of_reach(
            "app.sessions.example.com",
            &advertised,
            None
        ));
    }

    #[test]
    fn session_handoff_builds_client_config_for_relative_and_absolute_urls() {
        let mut handoff = SessionHandoff::new("sess-42", "sealskin.local", 8443);
        handoff.session_url = Some("/sessions/sess-42".to_owned());
        handoff.token = Some("selkies-tok".to_owned());
        handoff.tls_fingerprint = Some(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
        );

        let cfg = handoff.to_client_config().expect("to_client_config");
        assert_eq!(cfg.endpoint, "https://sealskin.local:8443/sessions/sess-42");
        assert_eq!(cfg.transport, TransportKind::WebSockets);
        assert_eq!(
            cfg.auth,
            AuthConfig::Token {
                token: "selkies-tok".to_owned()
            }
        );
        assert!(matches!(
            cfg.effective_tls_policy(),
            TlsPolicy::PinnedSha256(_)
        ));
    }
}
