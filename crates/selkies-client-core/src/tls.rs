/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shared TLS client configuration and Trust-On-First-Use (TOFU) SHA-256 certificate pinning.
//!
//! Both the WebSockets client (`crate::ws`) and the authenticated HTTP REST client (`crate::http`)
//! build their `rustls::ClientConfig` through [`build_rustls_client_config`] so direct connections
//! to self-signed HTTPS/WSS servers (such as `linuxserver/webtop` on port `3001`) verify cleanly
//! with strict SHA-256 pin enforcement and zero insecure certificate skipping.

use std::fmt::Write as _;
use std::sync::Arc;

use aws_lc_rs::digest::{SHA256, digest};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig as RustlsClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore,
    SignatureScheme,
};

use crate::types::{ClientCoreError, Result, TlsPinStore, TlsPolicy};

/// Computes the canonical lowercase `"sha256:<64-hex>"` fingerprint of a DER-encoded X.509
/// certificate.
#[must_use]
pub fn sha256_fingerprint(cert_der: &[u8]) -> String {
    let sum = digest(&SHA256, cert_der);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for byte in sum.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Normalizes a user-supplied SHA-256 fingerprint (`"sha256:AB:CD..."` or raw hex) into canonical
/// `"sha256:<lowercase-64-hex>"` form, returning `None` if it is not a valid 32-byte SHA-256 digest.
#[must_use]
pub fn normalize_sha256_pin(raw: &str) -> Option<String> {
    let stripped = raw
        .trim()
        .strip_prefix("sha256:")
        .or_else(|| raw.trim().strip_prefix("SHA256:"))
        .unwrap_or_else(|| raw.trim());
    let hex: String = stripped
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("sha256:{hex}"))
}

/// Ensures the process-wide `rustls` AWS-LC crypto provider is installed and returns a cloned
/// handle to it.
#[must_use]
pub fn aws_lc_provider() -> Arc<CryptoProvider> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let _ = CryptoProvider::install_default(rustls::crypto::aws_lc_rs::default_provider());
    provider
}

/// Loads OS native root certificates into a [`RootCertStore`], tolerating partial store warnings.
#[must_use]
pub fn load_native_root_store() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    let result = rustls_native_certs::load_native_certs();
    for cert in result.certs {
        let _ = roots.add(cert);
    }
    roots
}

/// Builds a [`RustlsClientConfig`] enforcing `policy` for `host_key` (typically `"host:port"`).
pub fn build_rustls_client_config(
    policy: &TlsPolicy,
    host_key: &str,
) -> Result<Arc<RustlsClientConfig>> {
    let provider = aws_lc_provider();
    let roots = Arc::new(load_native_root_store());

    let cfg = match policy {
        TlsPolicy::SystemRoots => RustlsClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| ClientCoreError::Tls(format!("TLS protocol setup failed: {e}")))?
            .with_root_certificates((*roots).clone())
            .with_no_client_auth(),
        TlsPolicy::Tofu { store } => {
            let webpki: Option<Arc<dyn ServerCertVerifier>> =
                rustls::client::WebPkiServerVerifier::builder_with_provider(
                    roots,
                    Arc::clone(&provider),
                )
                .build()
                .ok()
                .map(|v| v as Arc<dyn ServerCertVerifier>);
            let verifier = Arc::new(TofuCertVerifier {
                host_key: host_key.to_owned(),
                mode: PinMode::Tofu(Arc::clone(store)),
                webpki,
                provider: Arc::clone(&provider),
            });
            RustlsClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| ClientCoreError::Tls(format!("TLS protocol setup failed: {e}")))?
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth()
        }
        TlsPolicy::PinnedSha256(pin) => {
            let normalized = normalize_sha256_pin(pin).ok_or_else(|| {
                ClientCoreError::Tls(format!("invalid SHA-256 TLS pin format: {pin}"))
            })?;
            let verifier = Arc::new(TofuCertVerifier {
                host_key: host_key.to_owned(),
                mode: PinMode::ExactPin(normalized),
                webpki: None,
                provider: Arc::clone(&provider),
            });
            RustlsClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| ClientCoreError::Tls(format!("TLS protocol setup failed: {e}")))?
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth()
        }
    };

    Ok(Arc::new(cfg))
}

#[derive(Debug)]
enum PinMode {
    Tofu(Arc<dyn TlsPinStore>),
    ExactPin(String),
}

/// Custom `rustls` verifier implementing Trust-On-First-Use (TOFU) and exact SHA-256 certificate
/// pinning while preserving full TLS 1.2/1.3 handshake signature verification.
#[derive(Debug)]
struct TofuCertVerifier {
    host_key: String,
    mode: PinMode,
    webpki: Option<Arc<dyn ServerCertVerifier>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for TofuCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        let actual = sha256_fingerprint(end_entity.as_ref());

        match &self.mode {
            PinMode::ExactPin(expected) => {
                if actual == *expected {
                    Ok(ServerCertVerified::assertion())
                } else {
                    Err(RustlsError::General(format!(
                        "TLS certificate pin mismatch for {}: expected {expected}, got {actual}",
                        self.host_key
                    )))
                }
            }
            PinMode::Tofu(store) => {
                // If an explicit TOFU pin already exists for this host, enforce it strictly first
                // so a MITM with any different certificate is rejected immediately.
                if let Some(expected_raw) = store.get_pin(&self.host_key) {
                    let expected = normalize_sha256_pin(&expected_raw).unwrap_or(expected_raw);
                    if actual == expected {
                        return Ok(ServerCertVerified::assertion());
                    }
                    // Allow seamless rotation ONLY when the new cert chains cleanly to a trusted
                    // OS CA root; reject any untrusted self-signed substitution.
                    if let Some(webpki) = &self.webpki
                        && webpki
                            .verify_server_cert(
                                end_entity,
                                intermediates,
                                server_name,
                                ocsp_response,
                                now,
                            )
                            .is_ok()
                    {
                        store.set_pin(&self.host_key, actual);
                        return Ok(ServerCertVerified::assertion());
                    }
                    return Err(RustlsError::General(format!(
                        "TOFU TLS fingerprint changed for {}: pinned {expected}, received {actual}",
                        self.host_key
                    )));
                }

                // First connection to this host: record leaf SHA-256 pin and accept.
                store.set_pin(&self.host_key, actual);
                Ok(ServerCertVerified::assertion())
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MemoryPinStore;

    #[test]
    fn sha256_fingerprint_and_normalization_round_trip() {
        let fp = sha256_fingerprint(b"selkies-cert-der");
        assert!(fp.starts_with("sha256:"));
        assert_eq!(fp.len(), 7 + 64);

        let spaced = fp
            .trim_start_matches("sha256:")
            .to_ascii_uppercase()
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).expect("ascii"))
            .collect::<Vec<_>>()
            .join(":");
        assert_eq!(normalize_sha256_pin(&format!("SHA256:{spaced}")), Some(fp));
        assert_eq!(normalize_sha256_pin("sha256:not-valid"), None);
    }

    #[test]
    fn tofu_verifier_pins_on_first_use_and_rejects_mismatched_self_signed_cert() {
        let cert_a = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
            .expect("generate cert A");
        let cert_b = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
            .expect("generate cert B");
        let der_a = CertificateDer::from(cert_a.cert.der().to_vec());
        let der_b = CertificateDer::from(cert_b.cert.der().to_vec());

        let store = Arc::new(MemoryPinStore::new());
        let verifier = TofuCertVerifier {
            host_key: "localhost:3001".to_owned(),
            mode: PinMode::Tofu(store.clone()),
            webpki: None,
            provider: aws_lc_provider(),
        };
        let server_name = ServerName::try_from("localhost").expect("server name");

        // First use succeeds and pins cert A.
        assert!(
            verifier
                .verify_server_cert(&der_a, &[], &server_name, &[], UnixTime::now())
                .is_ok()
        );
        assert_eq!(
            store.get_pin("localhost:3001"),
            Some(sha256_fingerprint(der_a.as_ref()))
        );

        // Repeat with cert A succeeds.
        assert!(
            verifier
                .verify_server_cert(&der_a, &[], &server_name, &[], UnixTime::now())
                .is_ok()
        );

        // Different self-signed cert B fails closed!
        let err = verifier
            .verify_server_cert(&der_b, &[], &server_name, &[], UnixTime::now())
            .expect_err("mismatched self-signed cert must be rejected");
        assert!(err.to_string().contains("TOFU TLS fingerprint changed"));
    }
}
