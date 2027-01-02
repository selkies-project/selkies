/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pure-Rust SealSkin end-user API client with Application Keys, Key-File E2EE v2
//! (RSA-OAEP + ML-KEM-768), catalog discovery, session launch, and open-URL handoff.
//!
//! Modules:
//! - [`error`]: unified [`SealSkinError`] and [`Result`] alias.
//! - [`auth`]: [`ServerProfile`], [`ApplicationKey`], [`KeyFile`], [`ExportedAppKeyFile`],
//!   [`ParsedKeyFile`], and RS256 JWT signing ([`auth::sign_rs256_jwt`]).
//! - [`e2ee`]: SealSkin E2EE v2 hybrid RSA-OAEP + ML-KEM-768 handshake, [`e2ee::transcript`],
//!   [`e2ee::derive`], [`E2eeV2PinStore`] downgrade protection, and AES-256-GCM [`Envelope`]s.
//! - [`session_origin`]: session origin discovery (`/sealskin-origin` probing), domain matching,
//!   and [`SessionHandoff`] into [`selkies_client_core::ClientConfig`].
//! - [`qr`]: QR and invite pairing payload parser ([`PairingPayload`]).
//! - [`room`]: the collaboration room around a session: its link, its people, chat, and media.
//! - [`client`]: async [`SealSkinClient`] built on `hyper`, `hyper-rustls`, and the shared
//!   `selkies-client-core` TOFU/pinned TLS verifier.

pub mod auth;
pub mod client;
pub mod e2ee;
pub mod error;
pub mod homes;
pub mod qr;
pub mod room;
pub mod session_origin;

pub use auth::{
    APP_HEADER_NAME, APP_HEADER_VALUE, ApplicationKey, DEFAULT_API_PORT, DEFAULT_SESSION_PORT,
    ExportedAppKeyFile, KeyFile, ParsedKeyFile, SealSkinAuth, ServerProfile, parse_rsa_key_pair,
    sign_rs256_jwt,
};
pub use client::{
    AdminStatus, Application, IDEMPOTENCY_KEY_HEADER, LaunchFileRequest, LaunchProgress,
    LaunchRequest, LaunchResponse, LaunchResult, LaunchSimpleRequest, LaunchUrlRequest,
    SESSION_ID_HEADER, SealSkinClient, SessionInfo, Uploaded,
};
pub use e2ee::{
    CONFIRM_KEY_INFO, E2eeSession, E2eeV2PinStore, Envelope, HandshakeExchangeRequest,
    HandshakeExchangeResponse, HandshakeInitiateRequest, HandshakeInitiateResponse, MARK,
    ML_KEM_768, ML_KEM_BIT, MemoryE2eePinStore, NONCE_BYTES, NonceParts, PendingHandshake,
    SESSION_KEY_INFO, VERSION, build_nonce, derive, open_envelope, parse_nonce, seal_envelope,
    server_key_pin, transcript,
};
pub use error::{Result, SealSkinError};
pub use qr::{PairingPayload, parse_pairing_payload};
pub use session_origin::{
    SEALSKIN_ORIGIN_MARKER, SEALSKIN_ORIGIN_PATH, SessionHandoff, has_names_under, named_by,
    probe_session_origin, resolve_session_origin, session_host, sessions_out_of_reach,
};

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use aws_lc_rs::digest::{SHA256, digest};
    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::kem::{self, DecapsulationKey};
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::rsa::{
        KeyPair, KeySize, OAEP_SHA256_MGF1SHA256, OaepPrivateDecryptingKey, PrivateDecryptingKey,
    };
    use aws_lc_rs::signature::{
        KeyPair as _, RSA_PKCS1_2048_8192_SHA256, RSA_PSS_SHA256, UnparsedPublicKey,
    };
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD as BASE64URL};
    use parking_lot::Mutex;
    use rustls::ServerConfig;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use selkies_client_core::tls::{aws_lc_provider, sha256_fingerprint};
    use selkies_client_core::{AuthConfig, MemoryPinStore, TlsPinStore, TlsPolicy, TransportKind};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::auth::encode_pem;

    #[test]
    fn server_profile_round_trips_through_json() {
        let profile = ServerProfile::new("Local", "https://localhost:8080");
        let json = serde_json::to_string(&profile).expect("serialize server profile");
        let parsed: ServerProfile =
            serde_json::from_str(&json).expect("deserialize server profile");
        assert_eq!(parsed, profile);
    }

    struct RawReq {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    async fn read_http1_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<RawReq> {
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
        let mut parts = req_line.split_whitespace();
        let method = parts.next()?.to_owned();
        let target = parts.next()?.to_owned();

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
        Some(RawReq {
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

    struct PendingServerHandshake {
        nonce_bytes: [u8; NONCE_BYTES],
        kem_decap: DecapsulationKey<kem::AlgorithmId>,
        kem_pub: Vec<u8>,
    }

    struct MockSealSkinState {
        server_kp: KeyPair,
        server_pkcs8: Vec<u8>,
        server_spki: Vec<u8>,
        client_pub_pkcs1: Vec<u8>,
        expected_app_key: String,
        downgrade_to_v1: bool,
        expire_first_session_once: bool,
        handshake_count: usize,
        launch_gateway_503_once: bool,
        seen_idempotency_keys: Vec<String>,
        launch_polls: usize,
        opened_urls: Vec<(String, String)>,
        uploads: HashMap<String, Vec<Vec<u8>>>,
        homedirs: Vec<String>,
        sent_files: Vec<serde_json::Value>,
        pending: HashMap<String, PendingServerHandshake>,
        sessions: HashMap<String, [u8; 32]>,
    }

    impl MockSealSkinState {
        fn new(server_kp: KeyPair, client_pub_pkcs1: Vec<u8>, expected_app_key: &str) -> Self {
            let server_pkcs8 = server_kp.as_der().expect("server pkcs8").as_ref().to_vec();
            let server_spki = server_kp
                .public_key()
                .as_der()
                .expect("server spki")
                .as_ref()
                .to_vec();
            Self {
                server_kp,
                server_pkcs8,
                server_spki,
                client_pub_pkcs1,
                expected_app_key: expected_app_key.to_owned(),
                downgrade_to_v1: false,
                expire_first_session_once: false,
                handshake_count: 0,
                launch_gateway_503_once: true,
                seen_idempotency_keys: Vec::new(),
                launch_polls: 0,
                opened_urls: Vec::new(),
                uploads: HashMap::new(),
                homedirs: vec!["default".to_owned()],
                sent_files: Vec::new(),
                pending: HashMap::new(),
                sessions: HashMap::new(),
            }
        }

        fn verify_jwt(&self, auth_header: &str) -> bool {
            let Some(token) = auth_header.strip_prefix("Bearer ") else {
                return false;
            };
            let parts: Vec<&str> = token.split('.').collect();
            if parts.len() != 3 {
                return false;
            }
            let Ok(sig) = BASE64URL.decode(parts[2]) else {
                return false;
            };
            let signing_input = format!("{}.{}", parts[0], parts[1]);
            UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &self.client_pub_pkcs1)
                .verify(signing_input.as_bytes(), &sig)
                .is_ok()
        }

        fn handle_request(&mut self, req: &RawReq) -> (&'static str, &'static str, Vec<u8>) {
            // Origin probe route (unauthenticated).
            if req.method == "GET" && req.target == SEALSKIN_ORIGIN_PATH {
                return ("200 OK", "text/plain", b"sealskin\n".to_vec());
            }

            // Handshake initiate.
            if req.method == "POST" && req.target == "/api/handshake/initiate" {
                let auth = req
                    .headers
                    .get("authorization")
                    .map(String::as_str)
                    .unwrap_or_default();
                if !self.verify_jwt(auth) {
                    return (
                        "401 Unauthorized",
                        "application/json",
                        br#"{"error":"bad jwt"}"#.to_vec(),
                    );
                }
                if self.downgrade_to_v1 {
                    let v1 = serde_json::json!({
                        "version": 1,
                        "nonce": BASE64.encode(b"legacy-v1-nonce"),
                        "signature": BASE64.encode(b"v1-sig")
                    });
                    return (
                        "200 OK",
                        "application/json",
                        serde_json::to_vec(&v1).expect("json"),
                    );
                }
                let init: HandshakeInitiateRequest =
                    serde_json::from_slice(&req.body).expect("init req");
                let client_random: [u8; 32] = BASE64
                    .decode(&init.client_random)
                    .expect("b64")
                    .try_into()
                    .expect("32 bytes");
                let kem_decap =
                    DecapsulationKey::generate(&kem::ML_KEM_768).expect("ml-kem keygen");
                let kem_pub = kem_decap
                    .encapsulation_key()
                    .expect("encap")
                    .key_bytes()
                    .expect("bytes")
                    .as_ref()
                    .to_vec();
                let kem_hash: [u8; 32] = digest(&SHA256, &kem_pub)
                    .as_ref()
                    .try_into()
                    .expect("32 bytes");
                let mut hs_id = [0u8; 16];
                aws_lc_rs::rand::fill(&mut hs_id).expect("rand");
                let mut srv_rand = [0u8; 32];
                aws_lc_rs::rand::fill(&mut srv_rand).expect("rand");
                let parts = NonceParts {
                    client_random,
                    server_random: srv_rand,
                    handshake_id: hs_id,
                    offered: ML_KEM_BIT,
                    selected: ML_KEM_BIT,
                    kem_key_hash: kem_hash,
                };
                let nonce_bytes = build_nonce(&parts);
                let mut sig = vec![0u8; self.server_kp.public_modulus_len()];
                self.server_kp
                    .sign(
                        &RSA_PSS_SHA256,
                        &SystemRandom::new(),
                        &nonce_bytes,
                        &mut sig,
                    )
                    .expect("rsa-pss sign");
                let hs_id_str = BASE64.encode(hs_id);
                self.pending.insert(
                    hs_id_str.clone(),
                    PendingServerHandshake {
                        nonce_bytes,
                        kem_decap,
                        kem_pub: kem_pub.clone(),
                    },
                );
                let resp = HandshakeInitiateResponse {
                    version: Some(VERSION),
                    nonce: BASE64.encode(nonce_bytes),
                    signature: BASE64.encode(sig),
                    handshake_id: Some(hs_id_str),
                    kem: Some(ML_KEM_768.to_owned()),
                    kem_public_key: Some(BASE64.encode(kem_pub)),
                };
                return (
                    "200 OK",
                    "application/json",
                    serde_json::to_vec(&resp).expect("json"),
                );
            }

            // Handshake exchange.
            if req.method == "POST" && req.target == "/api/handshake/exchange" {
                let exch: HandshakeExchangeRequest =
                    serde_json::from_slice(&req.body).expect("exchange req");
                let pending = self
                    .pending
                    .remove(&exch.handshake_id)
                    .expect("pending handshake");
                let wrapped = BASE64
                    .decode(&exch.encrypted_session_key)
                    .expect("wrapped b64");
                let priv_dec =
                    PrivateDecryptingKey::from_pkcs8(&self.server_pkcs8).expect("priv decrypt key");
                let oaep = OaepPrivateDecryptingKey::new(priv_dec).expect("oaep");
                let mut rsa_buf = vec![0u8; oaep.min_output_size()];
                let rsa_secret = oaep
                    .decrypt(&OAEP_SHA256_MGF1SHA256, &wrapped, &mut rsa_buf, None)
                    .expect("oaep decrypt");
                let kem_ct = BASE64
                    .decode(exch.kem_ciphertext.as_deref().expect("kem ct"))
                    .expect("kem ct b64");
                let kem_ss = pending
                    .kem_decap
                    .decapsulate(kem_ct.as_slice().into())
                    .expect("kem decapsulate");
                let mut secret = Vec::new();
                secret.extend_from_slice(kem_ss.as_ref());
                secret.extend_from_slice(rsa_secret);
                let rec = transcript(
                    &pending.nonce_bytes,
                    &self.server_spki,
                    &pending.kem_pub,
                    &kem_ct,
                    &wrapped,
                );
                let (session_key, confirm) = derive(&secret, &rec);
                self.handshake_count += 1;
                let session_id = format!("e2ee-sess-{}", self.handshake_count);
                self.sessions.insert(session_id.clone(), session_key);
                let resp = HandshakeExchangeResponse {
                    session_id,
                    confirm: BASE64.encode(confirm),
                };
                return (
                    "200 OK",
                    "application/json",
                    serde_json::to_vec(&resp).expect("json"),
                );
            }

            // Authenticate either Application Key or KeyFile E2EE v2.
            let auth = req
                .headers
                .get("authorization")
                .map(String::as_str)
                .unwrap_or_default();
            let e2ee_key: Option<[u8; 32]> =
                if let Some(sess_id) = req.headers.get(SESSION_ID_HEADER) {
                    if !self.verify_jwt(auth) {
                        return (
                            "401 Unauthorized",
                            "application/json",
                            br#"{"error":"bad jwt"}"#.to_vec(),
                        );
                    }
                    if self.expire_first_session_once && sess_id == "e2ee-sess-1" {
                        self.expire_first_session_once = false;
                        return (
                            "401 Unauthorized",
                            "application/json",
                            br#"{"error":"session expired"}"#.to_vec(),
                        );
                    }
                    let Some(key) = self.sessions.get(sess_id).copied() else {
                        return (
                            "401 Unauthorized",
                            "application/json",
                            br#"{"error":"unknown session"}"#.to_vec(),
                        );
                    };
                    Some(key)
                } else {
                    let app_hdr = req
                        .headers
                        .get(APP_HEADER_NAME)
                        .map(String::as_str)
                        .unwrap_or_default();
                    if auth != format!("Bearer {}", self.expected_app_key)
                        || app_hdr != APP_HEADER_VALUE
                    {
                        return (
                            "401 Unauthorized",
                            "application/json",
                            br#"{"error":"unauthorized"}"#.to_vec(),
                        );
                    }
                    None
                };

            let plaintext_req = if let (Some(key), false) = (e2ee_key, req.body.is_empty()) {
                let env: Envelope = serde_json::from_slice(&req.body).expect("e2ee request env");
                open_envelope(&key, &env).expect("decrypt request env")
            } else {
                req.body.clone()
            };

            let (status, ct, plain_resp, is_json) =
                self.dispatch_api(&req.method, &req.target, &req.headers, &plaintext_req);
            if let Some(key) = e2ee_key
                && is_json
                && status.starts_with('2')
            {
                let env = seal_envelope(&key, &plain_resp).expect("seal resp");
                return (
                    status,
                    "application/json",
                    serde_json::to_vec(&env).expect("env json"),
                );
            }
            (status, ct, plain_resp)
        }

        fn dispatch_api(
            &mut self,
            method: &str,
            target: &str,
            headers: &HashMap<String, String>,
            body: &[u8],
        ) -> (&'static str, &'static str, Vec<u8>, bool) {
            match (method, target) {
                ("POST", "/api/admin/status") => (
                    "200 OK",
                    "application/json",
                    serde_json::to_vec(&serde_json::json!({
                        "status": "ok",
                        "version": "2.4.0",
                        "e2ee": 2,
                        "session_port": 8443
                    }))
                    .expect("json"),
                    true,
                ),
                ("POST", "/api/applications") => (
                    "200 OK",
                    "application/json",
                    serde_json::to_vec(&serde_json::json!({
                        "applications": [{
                            "id": "firefox",
                            "name": "Firefox",
                            "supports_url": true,
                            "supports_file": true
                        }]
                    }))
                    .expect("json"),
                    true,
                ),
                ("GET", "/api/app_icon/firefox") => (
                    "200 OK",
                    "image/png",
                    b"\x89PNG\r\n\x1a\nICON".to_vec(),
                    false,
                ),
                ("GET", "/api/sessions") => (
                    "200 OK",
                    "application/json",
                    serde_json::to_vec(&serde_json::json!({
                        "sessions": [{
                            "session_id": "sess-99",
                            "app_id": "firefox",
                            "status": "running",
                            "url": "/sessions/sess-99",
                            "token": "tok-sess-99"
                        }]
                    }))
                    .expect("json"),
                    true,
                ),
                ("DELETE", "/api/sessions/sess-99") => (
                    "200 OK",
                    "application/json",
                    br#"{"status":"stopped"}"#.to_vec(),
                    true,
                ),
                ("POST", "/api/launch/simple" | "/api/launch/url" | "/api/launch/file") => {
                    if let Some(idem) = headers.get(IDEMPOTENCY_KEY_HEADER) {
                        self.seen_idempotency_keys.push(idem.clone());
                    }
                    if self.launch_gateway_503_once {
                        self.launch_gateway_503_once = false;
                        return (
                            "503 Service Unavailable",
                            "text/plain",
                            b"gateway busy".to_vec(),
                            false,
                        );
                    }
                    (
                        "200 OK",
                        "application/json",
                        serde_json::to_vec(&serde_json::json!({
                            "launch_id": "launch-77",
                            "status": "starting"
                        }))
                        .expect("json"),
                        true,
                    )
                }
                ("GET", "/api/launch/progress/launch-77") => {
                    self.launch_polls += 1;
                    if self.launch_polls < 2 {
                        (
                            "200 OK",
                            "application/json",
                            serde_json::to_vec(&serde_json::json!({
                                "launch_id": "launch-77",
                                "status": "starting",
                                "progress": 50.0
                            }))
                            .expect("json"),
                            true,
                        )
                    } else {
                        (
                            "200 OK",
                            "application/json",
                            serde_json::to_vec(&serde_json::json!({
                                "launch_id": "launch-77",
                                "status": "ready",
                                "progress": 100.0,
                                "session_id": "sess-launched-77",
                                "url": "/sessions/sess-launched-77",
                                "token": "selkies-stream-tok"
                            }))
                            .expect("json"),
                            true,
                        )
                    }
                }
                ("POST", "/api/sessions/sess-launched-77/open_url") => {
                    let v: serde_json::Value = serde_json::from_slice(body).expect("open_url json");
                    let url = v["url"].as_str().expect("url").to_owned();
                    self.opened_urls.push(("sess-launched-77".to_owned(), url));
                    (
                        "200 OK",
                        "application/json",
                        br#"{"status":"ok"}"#.to_vec(),
                        true,
                    )
                }
                ("POST", "/api/sessions/sess-launched-77/send_file") => {
                    self.sent_files
                        .push(serde_json::from_slice(body).expect("send_file json"));
                    (
                        "200 OK",
                        "application/json",
                        br#"{"status":"success","message":"File 'report.txt' sent to session."}"#
                            .to_vec(),
                        true,
                    )
                }
                ("GET", "/api/sessions/sess-launched-77/screenshot") => (
                    "200 OK",
                    "image/png",
                    b"\x89PNG\r\n\x1a\nSHOT".to_vec(),
                    false,
                ),
                ("GET", "/api/homedirs") => {
                    let answer = serde_json::json!({ "home_dirs": self.homedirs });
                    (
                        "200 OK",
                        "application/json",
                        serde_json::to_vec(&answer).expect("json"),
                        true,
                    )
                }
                ("POST", "/api/homedirs") => {
                    let v: serde_json::Value = serde_json::from_slice(body).expect("homedir json");
                    let name = v["home_name"].as_str().expect("home_name").to_owned();
                    self.homedirs.push(name.clone());
                    let answer = serde_json::json!({ "status": "success", "home_name": name });
                    (
                        "201 Created",
                        "application/json",
                        serde_json::to_vec(&answer).expect("json"),
                        true,
                    )
                }
                ("DELETE", "/api/homedirs/work") => {
                    self.homedirs.retain(|n| n != "work");
                    (
                        "200 OK",
                        "application/json",
                        br#"{"status":"deleted"}"#.to_vec(),
                        true,
                    )
                }
                ("POST", "/api/upload/initiate") => {
                    let id = "up-55".to_owned();
                    self.uploads.insert(id.clone(), Vec::new());
                    (
                        "200 OK",
                        "application/json",
                        serde_json::to_vec(&serde_json::json!({ "upload_id": id })).expect("json"),
                        true,
                    )
                }
                ("POST", "/api/upload/chunk") => {
                    let v: serde_json::Value = serde_json::from_slice(body).expect("chunk json");
                    let id = v["upload_id"].as_str().expect("upload_id").to_owned();
                    let bytes = BASE64
                        .decode(v["chunk_data_b64"].as_str().expect("chunk_data_b64"))
                        .expect("chunk b64");
                    let held = self.uploads.entry(id).or_default();
                    assert_eq!(v["chunk_index"], held.len(), "in their order");
                    held.push(bytes);
                    let answer =
                        serde_json::json!({ "status": "ok", "chunk_index": held.len() - 1 });
                    (
                        "200 OK",
                        "application/json",
                        serde_json::to_vec(&answer).expect("json"),
                        true,
                    )
                }
                ("DELETE", "/api/upload/up-55") => {
                    self.uploads.remove("up-55");
                    (
                        "200 OK",
                        "application/json",
                        br#"{"status":"success"}"#.to_vec(),
                        true,
                    )
                }
                _ => ("404 Not Found", "text/plain", b"not found".to_vec(), false),
            }
        }
    }

    async fn spawn_mock_https_server(
        state: Arc<Mutex<MockSealSkinState>>,
        max_requests: usize,
    ) -> (std::net::SocketAddr, String, tokio::task::JoinHandle<()>) {
        let (acceptor, cert_fp) = build_self_signed_tls_acceptor();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        let handle = tokio::spawn(async move {
            for _ in 0..max_requests {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    if let Some(req) = read_http1_request(&mut tls).await {
                        let (status, ct, body) = state.lock().handle_request(&req);
                        write_http1_response(&mut tls, status, ct, &body).await;
                    }
                });
            }
        });
        (addr, cert_fp, handle)
    }

    #[tokio::test]
    async fn end_to_end_tofu_https_keyfile_e2ee_v2_and_app_key_flows() {
        let server_kp = KeyPair::generate(KeySize::Rsa2048).expect("server RSA");
        let server_pub_pem = encode_pem(
            "PUBLIC KEY",
            server_kp.public_key().as_der().expect("spki").as_ref(),
        );
        let client_kp = KeyPair::generate(KeySize::Rsa2048).expect("client RSA");
        let client_priv_pem =
            encode_pem("PRIVATE KEY", client_kp.as_der().expect("pkcs8").as_ref());
        let client_pub_pkcs1 = client_kp.public_key().as_ref().to_vec();

        let state = Arc::new(Mutex::new(MockSealSkinState::new(
            server_kp,
            client_pub_pkcs1,
            "ssk_demo_secret999",
        )));
        state.lock().expire_first_session_once = true;

        let (addr, cert_fp, server_task) = spawn_mock_https_server(Arc::clone(&state), 40).await;

        let tls_store = Arc::new(MemoryPinStore::new());
        let tls_policy = TlsPolicy::Tofu {
            store: tls_store.clone(),
        };

        // 1. Probe /sealskin-origin over a self-signed certificate, before and after it is trusted.
        let refused = probe_session_origin("127.0.0.1", addr.port(), &tls_policy).await;
        let refused = refused.expect_err("nobody has trusted it yet");
        let new = refused.untrusted().expect("an error of its own").clone();
        assert_eq!((&new.fingerprint, new.changed), (&cert_fp, false));
        assert_eq!(tls_store.get_pin(&new.host_key()), None);
        tls_store.set_pin(&new.host_key(), new.fingerprint);
        let origin_ok = probe_session_origin("127.0.0.1", addr.port(), &tls_policy)
            .await
            .expect("probe_session_origin");
        assert!(origin_ok);
        assert_eq!(
            tls_store.get_pin(&format!("127.0.0.1:{}", addr.port())),
            Some(cert_fp.clone())
        );

        // 2. Full KeyFile E2EE v2 (RSA-PSS + RSA-OAEP + ML-KEM-768) + one-shot re-handshake!
        let key_file = KeyFile {
            server_ip: "127.0.0.1".to_owned(),
            api_port: addr.port(),
            session_port: addr.port(),
            username: "alice".to_owned(),
            client_private_key: client_priv_pem.clone(),
            server_public_key: server_pub_pem.clone(),
            e2ee: Some(2),
            tls_fingerprint: None,
        };
        let e2ee_pins = Arc::new(MemoryE2eePinStore::new());
        let kf_profile = ServerProfile::from_key_file("KeyFileLab", key_file)
            .with_tls_policy(tls_policy.clone());
        let kf_client = SealSkinClient::with_pin_store(kf_profile, Arc::clone(&e2ee_pins) as _)
            .expect("keyfile client");

        // First status call triggers handshake #1, gets simulated 401 session expired, then
        // transparently runs handshake #2 and succeeds!
        let st = kf_client.status().await.expect("status over E2EE v2");
        assert_eq!(st.status, "ok");
        assert_eq!(st.e2ee, Some(2));
        assert_eq!(state.lock().handshake_count, 2);

        // Catalog + binary icon + sessions + homedirs + chunked upload over E2EE v2.
        let apps = kf_client.list_applications().await.expect("list apps");
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "firefox");
        let icon = kf_client.app_icon("firefox").await.expect("app icon");
        assert_eq!(icon.as_ref(), b"\x89PNG\r\n\x1a\nICON");

        let sessions = kf_client.list_sessions().await.expect("list sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "sess-99");
        kf_client
            .stop_session("sess-99")
            .await
            .expect("stop session");

        kf_client
            .create_homedir("work")
            .await
            .expect("create homedir");
        let dirs = kf_client.list_homedirs().await.expect("list homedirs");
        assert_eq!(dirs, ["default", "work"]);
        kf_client
            .delete_homedir("work")
            .await
            .expect("delete homedir");

        // One that ends before its size is given up, and one of more than two chunks arrives whole.
        let short = kf_client.upload("report.txt", 9, &b"short"[..], |_| {});
        assert!(short.await.is_err());
        assert!(!state.lock().uploads.contains_key("up-55"));
        let report: Vec<u8> = (0..2_500_000u32).map(|at| (at % 251) as u8).collect();
        let mut sent = Vec::new();
        let upload = kf_client
            .upload("report.txt", report.len() as u64, &report[..], |bytes| {
                sent.push(bytes);
            })
            .await
            .expect("chunked upload");
        assert_eq!(sent, [1_048_576, 2_097_152, 2_500_000]);
        assert_eq!((&upload.upload_id[..], upload.total_chunks), ("up-55", 3));
        assert!(state.lock().uploads["up-55"].concat() == report);

        // 3. Gateway-resilient launch_and_poll (survives initial 503 with same X-Idempotency-Key),
        //    open_url_in_session, send_file_to_session, screenshot, and SessionHandoff!
        let app_key =
            ApplicationKey::parse(&format!("ssk_demo_secret999@127.0.0.1:{}", addr.port()))
                .expect("app key");
        let ak_profile = ServerProfile::from_application_key("AppKeyLab", app_key, None)
            .expect("app key profile")
            .with_ports(Some(addr.port()), Some(addr.port()))
            .with_tls_policy(TlsPolicy::PinnedSha256(cert_fp.clone()));
        let ak_client = SealSkinClient::new(ak_profile).expect("app key client");

        let launched = ak_client
            .launch_and_poll(
                &LaunchRequest::Simple(LaunchSimpleRequest {
                    app_id: "firefox".to_owned(),
                    homedir: Some("default".to_owned()),
                    resolution: Some("1920x1080".to_owned()),
                    ..Default::default()
                }),
                Duration::from_millis(10),
                Duration::from_secs(5),
            )
            .await
            .expect("launch_and_poll");
        assert_eq!(launched.session_id, "sess-launched-77");
        assert_eq!(launched.token.as_deref(), Some("selkies-stream-tok"));
        {
            let guard = state.lock();
            assert_eq!(guard.seen_idempotency_keys.len(), 2);
            assert_eq!(
                guard.seen_idempotency_keys[0],
                guard.seen_idempotency_keys[1]
            );
        }

        ak_client
            .open_url_in_session("sess-launched-77", "https://selkies.io")
            .await
            .expect("open_url_in_session");
        assert_eq!(
            state.lock().opened_urls,
            vec![(
                "sess-launched-77".to_owned(),
                "https://selkies.io".to_owned()
            )]
        );

        ak_client
            .send_file_to_session("sess-launched-77", &upload)
            .await
            .expect("send_file_to_session");
        // What the server has to have, by these names.
        let taken = serde_json::json!({
            "filename": "report.txt", "upload_id": "up-55", "total_chunks": 3
        });
        assert_eq!(state.lock().sent_files, [taken]);
        let request = LaunchFileRequest {
            app_id: "firefox".to_owned(),
            file: upload,
            open_file_on_launch: true,
            homedir: Some("default".to_owned()),
            ..Default::default()
        };
        let asked = serde_json::json!({
            "application_id": "firefox", "filename": "report.txt", "upload_id": "up-55",
            "total_chunks": 3, "open_file_on_launch": true, "home_name": "default"
        });
        assert_eq!(serde_json::to_value(&request).expect("json"), asked);

        let shot = ak_client
            .session_screenshot("sess-launched-77")
            .await
            .expect("session_screenshot");
        assert_eq!(shot.as_ref(), b"\x89PNG\r\n\x1a\nSHOT");

        let handoff = ak_client.launch_result_handoff(&launched, Some("127.0.0.1"));
        let client_cfg = handoff.to_client_config().expect("handoff to ClientConfig");
        assert_eq!(
            client_cfg.endpoint,
            format!(
                "https://127.0.0.1:{}/sessions/sess-launched-77",
                addr.port()
            )
        );
        assert_eq!(client_cfg.transport, TransportKind::WebSockets);
        assert_eq!(
            client_cfg.auth,
            AuthConfig::Token {
                token: "selkies-stream-tok".to_owned()
            }
        );

        // 4. Server downgrade to E2EE v1 must be refused by pinned client!
        state.lock().downgrade_to_v1 = true;
        let kf_downgrade = KeyFile {
            server_ip: "127.0.0.1".to_owned(),
            api_port: addr.port(),
            session_port: addr.port(),
            username: "alice".to_owned(),
            client_private_key: client_priv_pem,
            server_public_key: server_pub_pem,
            e2ee: None,
            tls_fingerprint: None,
        };
        let dg_profile = ServerProfile::from_key_file("PinnedServer", kf_downgrade)
            .with_tls_policy(TlsPolicy::PinnedSha256(cert_fp));
        let dg_client = SealSkinClient::with_pin_store(dg_profile, e2ee_pins).expect("dg client");
        let err = dg_client
            .handshake()
            .await
            .expect_err("pinned server downgrade to v1 must fail");
        assert!(matches!(err, SealSkinError::E2eeDowngrade(_)));

        server_task.abort();
    }
}
