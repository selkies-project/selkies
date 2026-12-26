/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shared TLS client configuration, and the SHA-256 pins of certificates a user trusts by hand.
//!
//! The system's roots are asked first, the server's name included, and what they accept needs no pin.
//! Any other certificate has to be the one trusted for the address: a new or a changed one ends the
//! handshake, before a login, a cookie or a token is sent, with an error that says which it was
//! ([`UntrustedCertificate`]). Nothing here writes a pin.
//!
//! Both the WebSockets client (`crate::ws`) and the authenticated HTTP REST client (`crate::http`)
//! build their `rustls::ClientConfig` through [`build_rustls_client_config`] so direct connections
//! to self-signed HTTPS/WSS servers (such as `linuxserver/webtop` on port `3001`) go by one rule.

use std::fmt::Write as _;
use std::sync::Arc;

use aws_lc_rs::digest::{SHA256, digest};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig as RustlsClientConfig, DigitallySignedStruct,
    Error as RustlsError, OtherError, RootCertStore, SignatureScheme,
};

use crate::types::{ClientCoreError, Result, TlsPinStore, TlsPolicy, UntrustedCertificate};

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

/// The authorities the system trusts. Android keeps them in a folder of its own, which the usual
/// search does not know: the newer ones are updated apart from the system, and an older system
/// has the second folder alone.
fn system_certs() -> rustls_native_certs::CertificateResult {
    #[cfg(target_os = "android")]
    {
        let folders = [
            "/apex/com.android.conscrypt/cacerts",
            "/system/etc/security/cacerts",
        ];
        if let Some(folder) = folders
            .map(std::path::Path::new)
            .iter()
            .find(|f| f.is_dir())
        {
            return rustls_native_certs::load_certs_from_paths(None, Some(folder));
        }
    }
    rustls_native_certs::load_native_certs()
}

/// Loads OS native root certificates into a [`RootCertStore`], tolerating partial store warnings.
#[must_use]
pub fn load_native_root_store() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    let result = system_certs();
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
    config_with_roots(policy, host_key, load_native_root_store())
}

fn config_with_roots(
    policy: &TlsPolicy,
    host_key: &str,
    roots: RootCertStore,
) -> Result<Arc<RustlsClientConfig>> {
    let provider = aws_lc_provider();
    let roots = Arc::new(roots);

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

/// Custom `rustls` verifier for certificates trusted by hand and for exact SHA-256 pins,
/// while preserving full TLS 1.2/1.3 handshake signature verification.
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
                let by_roots = self.webpki.as_ref().is_some_and(|webpki| {
                    let verified = webpki.verify_server_cert(
                        end_entity,
                        intermediates,
                        server_name,
                        ocsp_response,
                        now,
                    );
                    verified.is_ok()
                });
                let pinned = store.get_pin(&self.host_key);
                let pinned = pinned.map(|pin| normalize_sha256_pin(&pin).unwrap_or(pin));
                if by_roots || pinned.as_ref() == Some(&actual) {
                    return Ok(ServerCertVerified::assertion());
                }
                let (host, port) = self
                    .host_key
                    .rsplit_once(':')
                    .unwrap_or((&self.host_key, ""));
                let untrusted = UntrustedCertificate {
                    host: host.to_owned(),
                    port: port.parse().unwrap_or(443),
                    fingerprint: actual,
                    changed: pinned.is_some(),
                };
                let other = CertificateError::Other(OtherError(Arc::new(untrusted)));
                Err(RustlsError::InvalidCertificate(other))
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

    /// A TLS server with `cert` and what a client that connects to `name` by `store` comes to: what it
    /// was told, and what the server read of it.
    async fn connects(
        chain: Vec<CertificateDer<'static>>,
        key: &rcgen::KeyPair,
        name: &str,
        store: &Arc<MemoryPinStore>,
        roots: RootCertStore,
    ) -> (std::result::Result<(), UntrustedCertificate>, Vec<u8>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
        let server = rustls::ServerConfig::builder_with_provider(aws_lc_provider())
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(chain, key.into())
            .expect("a certificate");
        let policy = TlsPolicy::Tofu {
            store: Arc::clone(store) as Arc<dyn TlsPinStore>,
        };
        let config = config_with_roots(&policy, &format!("{name}:3001"), roots).expect("a config");
        let (ours, theirs) = tokio::io::duplex(65_536);
        let server = tokio::spawn(async move {
            let mut read = Vec::new();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
            if let Ok(mut tls) = acceptor.accept(theirs).await {
                let _ = tls.read_to_end(&mut read).await;
            }
            read
        });
        let connector = tokio_rustls::TlsConnector::from(config);
        let name = ServerName::try_from(name.to_owned()).expect("a name");
        let told = match connector.connect(name, ours).await {
            Ok(mut tls) => {
                tls.write_all(b"login").await.expect("sent");
                tls.shutdown().await.expect("closed");
                // The server's session tickets are on their way: stay until it has read all.
                let _ = tls.read_to_end(&mut Vec::new()).await;
                Ok(())
            }
            Err(e) => Err(UntrustedCertificate::behind(&e).expect("an error of its own")),
        };
        (told, server.await.expect("a server"))
    }

    /// A root the "system" trusts, and a certificate of its for `name`.
    fn of_a_root(name: &str) -> (RootCertStore, CertificateDer<'static>, rcgen::KeyPair) {
        let root_key = rcgen::KeyPair::generate().expect("a key");
        let mut params = rcgen::CertificateParams::new(Vec::new()).expect("parameters");
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let root = params.self_signed(&root_key).expect("a root");
        let mut roots = RootCertStore::empty();
        roots.add(root.der().clone()).expect("a root");
        let issuer = rcgen::Issuer::new(params, root_key);
        let key = rcgen::KeyPair::generate().expect("a key");
        let leaf = rcgen::CertificateParams::new(vec![name.to_owned()]).expect("parameters");
        let leaf = leaf.signed_by(&key, &issuer).expect("a certificate");
        (roots, leaf.der().clone(), key)
    }

    #[tokio::test]
    async fn what_the_systems_roots_accept_passes_without_a_pin() {
        let store = Arc::new(MemoryPinStore::new());
        let (roots, cert, key) = of_a_root("desk.example");
        let went = connects(
            vec![cert.clone()],
            &key,
            "desk.example",
            &store,
            roots.clone(),
        )
        .await;
        assert_eq!(went, (Ok(()), b"login".to_vec()));
        assert_eq!(
            store.get_pin("desk.example:3001"),
            None,
            "nothing is written"
        );
        // One that was trusted by hand before gives way to it.
        store.set_pin("desk.example:3001", format!("sha256:{}", "0".repeat(64)));
        let went = connects(vec![cert], &key, "desk.example", &store, roots).await;
        assert_eq!(went.0, Ok(()));
    }

    #[tokio::test]
    async fn a_certificate_nobody_vouched_for_is_sent_nothing() {
        let store = Arc::new(MemoryPinStore::new());
        let made =
            rcgen::generate_simple_self_signed(vec!["desk.example".to_owned()]).expect("made");
        let cert = made.cert.der().clone();
        let untrusted = |fingerprint: String, changed| UntrustedCertificate {
            host: "desk.example".to_owned(),
            port: 3001,
            fingerprint,
            changed,
        };
        let connect = |cert: &CertificateDer<'static>, key| {
            let (chain, store) = (vec![cert.clone()], &store);
            connects(chain, key, "desk.example", store, RootCertStore::empty())
        };
        let new = untrusted(sha256_fingerprint(&cert), false);
        assert_eq!(
            connect(&cert, &made.signing_key).await,
            (Err(new.clone()), Vec::new())
        );
        assert_eq!(
            store.get_pin(&new.host_key()),
            None,
            "asking is not trusting"
        );

        // Its user trusts it, and it passes; another in its place does not.
        store.set_pin(&new.host_key(), new.fingerprint);
        assert_eq!(
            connect(&cert, &made.signing_key).await,
            (Ok(()), b"login".to_vec())
        );
        let other =
            rcgen::generate_simple_self_signed(vec!["desk.example".to_owned()]).expect("made");
        let changed = untrusted(sha256_fingerprint(other.cert.der()), true);
        let went = connect(&other.cert.der().clone(), &other.signing_key).await;
        assert_eq!(went, (Err(changed), Vec::new()));
        assert_eq!(
            store.get_pin("desk.example:3001"),
            Some(sha256_fingerprint(&cert))
        );
    }

    #[tokio::test]
    async fn a_good_certificate_of_another_name_is_asked_about() {
        let store = Arc::new(MemoryPinStore::new());
        let (roots, cert, key) = of_a_root("other.example");
        let (told, sent) = connects(vec![cert], &key, "desk.example", &store, roots).await;
        assert!(
            told.is_err_and(|untrusted| !untrusted.changed && untrusted.host == "desk.example")
        );
        assert_eq!(sent, b"");
    }
}
