/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! SealSkin E2EE v2 handshake, key derivation, downgrade pinning, and AES-256-GCM envelopes.
//!
//! Implements the hybrid post-quantum SealSkin E2EE v2 client protocol using `aws-lc-rs`:
//! 1. Client sends a 32-byte `client_random` and `kem: ["ML-KEM-768"]` to `/api/handshake/initiate`.
//! 2. Server returns a 130-byte structured nonce signed with RSA-PSS SHA-256 (`MARK ||
//!    client_random || server_random || handshake_id || offered || selected || kem_key_hash`) and
//!    an ephemeral ML-KEM-768 encapsulation key when `selected == 1`.
//! 3. Client verifies the RSA-PSS signature, `client_random`, and `sha256(kem_public_key) ==
//!    kem_key_hash`, encapsulates an ML-KEM-768 shared secret (when selected), wraps a fresh
//!    32-byte random secret with the server's RSA public key via RSA-OAEP SHA-256, builds the
//!    length-prefixed 5-part [`transcript`], and runs [`derive()`] (HKDF-SHA256 + HMAC-SHA256) to
//!    obtain `(session_key, expected_confirm)`.
//! 4. Client posts the wrapped secret, `handshake_id`, and optional `kem_ciphertext` to
//!    `/api/handshake/exchange`, verifies the server's `confirm` tag in constant time, and pins
//!    the server's SHA-256 public key fingerprint in [`E2eeV2PinStore`] to refuse future v1
//!    downgrades.
//! 5. Authenticated JSON payloads are sealed and opened as [`Envelope`] objects with AES-256-GCM
//!    and fresh 12-byte random IVs.

use std::collections::HashSet;
use std::sync::Arc;

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Salt};
use aws_lc_rs::hmac;
use aws_lc_rs::kem::{self, EncapsulationKey};
use aws_lc_rs::rsa::{OAEP_SHA256_MGF1SHA256, OaepPublicEncryptingKey, PublicEncryptingKey};
use aws_lc_rs::signature::{RSA_PSS_2048_8192_SHA256, UnparsedPublicKey};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use parking_lot::RwLock;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::auth::{hex_encode_lower, parse_rsa_public_key_pem};
use crate::error::{Result, SealSkinError};

/// E2EE protocol version implemented by this module.
pub const VERSION: u32 = 2;

/// Fixed 16-byte domain prefix opening every E2EE v2 signed nonce.
pub const MARK: &[u8; 16] = b"SealSkin E2EE v2";

/// Post-quantum KEM algorithm identifier advertised in `/api/handshake/initiate`.
pub const ML_KEM_768: &str = "ML-KEM-768";

/// Capability bitmask bit indicating ML-KEM-768 support or selection in the signed nonce.
pub const ML_KEM_BIT: u8 = 1;

/// Exact byte length of a SealSkin E2EE v2 signed nonce (`16 + 32 + 32 + 16 + 1 + 1 + 32`).
pub const NONCE_BYTES: usize = 130;

/// HKDF info label for deriving the 32-byte AES-256-GCM session key.
pub const SESSION_KEY_INFO: &[u8] = b"SealSkin E2EE v2 session key";

/// HKDF info label for deriving the 32-byte HMAC-SHA256 confirmation key.
pub const CONFIRM_KEY_INFO: &[u8] = b"SealSkin E2EE v2 key confirmation";

/// Byte length of the random AES-256-GCM initialization vector carried in each [`Envelope`].
pub const AES_GCM_IV_BYTES: usize = 12;

/// Parsed fields of a 130-byte SealSkin E2EE v2 server-signed nonce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NonceParts {
    /// 32-byte random challenge echoed from the client's initiate request.
    pub client_random: [u8; 32],
    /// 32-byte server-chosen random value.
    pub server_random: [u8; 32],
    /// 16-byte binary handshake identifier.
    pub handshake_id: [u8; 16],
    /// Bitmask of KEM algorithms offered by the client (`ML_KEM_BIT = 1`).
    pub offered: u8,
    /// Bitmask of the KEM algorithm selected by the server (`0` for RSA-only, `1` for ML-KEM-768).
    pub selected: u8,
    /// SHA-256 digest of the server's ephemeral KEM public key (all zeroes when `selected == 0`).
    pub kem_key_hash: [u8; 32],
}

/// Parses a 130-byte SealSkin E2EE v2 nonce, returning `None` if its length or [`MARK`] prefix
/// does not match.
#[must_use]
pub fn parse_nonce(nonce: &[u8]) -> Option<NonceParts> {
    if nonce.len() != NONCE_BYTES || &nonce[0..16] != MARK {
        return None;
    }
    let mut client_random = [0u8; 32];
    let mut server_random = [0u8; 32];
    let mut handshake_id = [0u8; 16];
    let mut kem_key_hash = [0u8; 32];
    client_random.copy_from_slice(&nonce[16..48]);
    server_random.copy_from_slice(&nonce[48..80]);
    handshake_id.copy_from_slice(&nonce[80..96]);
    let offered = nonce[96];
    let selected = nonce[97];
    kem_key_hash.copy_from_slice(&nonce[98..130]);

    Some(NonceParts {
        client_random,
        server_random,
        handshake_id,
        offered,
        selected,
        kem_key_hash,
    })
}

/// Serializes [`NonceParts`] into the exact 130-byte wire layout signed by the server.
#[must_use]
pub fn build_nonce(parts: &NonceParts) -> [u8; NONCE_BYTES] {
    let mut out = [0u8; NONCE_BYTES];
    out[0..16].copy_from_slice(MARK);
    out[16..48].copy_from_slice(&parts.client_random);
    out[48..80].copy_from_slice(&parts.server_random);
    out[80..96].copy_from_slice(&parts.handshake_id);
    out[96] = parts.offered;
    out[97] = parts.selected;
    out[98..130].copy_from_slice(&parts.kem_key_hash);
    out
}

/// Builds the 5-part length-prefixed E2EE v2 handshake transcript.
///
/// Each part is preceded by its 4-byte big-endian byte length in the exact order:
/// `(signed, server_key_der, kem_key, kem_ciphertext, wrapped)`.
#[must_use]
pub fn transcript(
    signed: &[u8],
    server_key_der: &[u8],
    kem_key: &[u8],
    kem_ciphertext: &[u8],
    wrapped: &[u8],
) -> Vec<u8> {
    let parts = [signed, server_key_der, kem_key, kem_ciphertext, wrapped];
    let total = parts.iter().map(|p| 4 + p.len()).sum();
    let mut out = Vec::with_capacity(total);
    for part in parts {
        let len = u32::try_from(part.len()).expect("E2EE transcript part length fits in u32");
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// Fixed 32-byte HKDF output key length marker for `aws-lc-rs`.
struct KeyLen32;

impl KeyType for KeyLen32 {
    fn len(&self) -> usize {
        32
    }
}

/// Derives `(session_key, confirm)` from `secret` and transcript `record`.
///
/// Computes `salt = sha256(record)`, extracts a PRK with `HKDF-SHA256(salt, secret)`, expands
/// `session_key` under [`SESSION_KEY_INFO`] and `confirm_key` under [`CONFIRM_KEY_INFO`], and
/// computes `confirm = HMAC-SHA256(confirm_key, salt)`.
#[must_use]
pub fn derive(secret: &[u8], record: &[u8]) -> ([u8; 32], [u8; 32]) {
    let salt_digest = digest(&SHA256, record);
    let salt_bytes = salt_digest.as_ref();
    let prk = Salt::new(HKDF_SHA256, salt_bytes).extract(secret);

    let mut session_key = [0u8; 32];
    prk.expand(&[SESSION_KEY_INFO], KeyLen32)
        .expect("32-byte HKDF expand for session key")
        .fill(&mut session_key)
        .expect("fill 32-byte session key");

    let mut confirm_key = [0u8; 32];
    prk.expand(&[CONFIRM_KEY_INFO], KeyLen32)
        .expect("32-byte HKDF expand for confirm key")
        .fill(&mut confirm_key)
        .expect("fill 32-byte confirm key");

    let mac_key = hmac::Key::new(hmac::HMAC_SHA256, &confirm_key);
    let tag = hmac::sign(&mac_key, salt_bytes);
    let mut confirm = [0u8; 32];
    confirm.copy_from_slice(tag.as_ref());

    (session_key, confirm)
}

/// Computes the canonical lowercase SHA-256 pin identifier for a server's RSA public key DER.
#[must_use]
pub fn server_key_pin(server_key_der: &[u8]) -> String {
    let sum = digest(&SHA256, server_key_der);
    hex_encode_lower(sum.as_ref())
}

/// Persistence interface for E2EE v2 downgrade-protection pins keyed by the SHA-256 hex digest of
/// a server's RSA public key DER ([`server_key_pin`]).
pub trait E2eeV2PinStore: Send + Sync + std::fmt::Debug {
    /// Returns `true` if `server_key_sha256` has completed an E2EE v2 handshake and is pinned.
    fn is_pinned(&self, server_key_sha256: &str) -> bool;
    /// Records `server_key_sha256` as E2EE v2 pinned.
    fn pin(&self, server_key_sha256: &str);
    /// Removes any E2EE v2 pin for `server_key_sha256`.
    fn unpin(&self, server_key_sha256: &str);
}

/// In-memory [`E2eeV2PinStore`] backed by a lock-protected hash set.
#[derive(Debug, Default)]
pub struct MemoryE2eePinStore {
    pinned: RwLock<HashSet<String>>,
}

impl MemoryE2eePinStore {
    /// Creates an empty in-memory E2EE v2 pin store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl E2eeV2PinStore for MemoryE2eePinStore {
    fn is_pinned(&self, server_key_sha256: &str) -> bool {
        self.pinned.read().contains(server_key_sha256)
    }

    fn pin(&self, server_key_sha256: &str) {
        self.pinned.write().insert(server_key_sha256.to_owned());
    }

    fn unpin(&self, server_key_sha256: &str) {
        self.pinned.write().remove(server_key_sha256);
    }
}

/// Request payload posted to `POST /api/handshake/initiate`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeInitiateRequest {
    /// Base64-encoded 32-byte client random challenge.
    pub client_random: String,
    /// Post-quantum KEM algorithms offered by the client (`["ML-KEM-768"]`).
    pub kem: Vec<String>,
}

/// Response payload returned by `POST /api/handshake/initiate`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeInitiateResponse {
    /// Negotiated E2EE protocol version (`2` for E2EE v2; `1` or absent for legacy v1).
    #[serde(default)]
    pub version: Option<u32>,
    /// Base64-encoded 130-byte signed nonce.
    pub nonce: String,
    /// Base64-encoded RSA-PSS SHA-256 signature over the raw nonce bytes.
    pub signature: String,
    /// Optional server-formatted handshake identifier matching bytes `80..96` of the nonce.
    #[serde(default)]
    pub handshake_id: Option<String>,
    /// Optional selected KEM algorithm name (for example `"ML-KEM-768"`).
    #[serde(default)]
    pub kem: Option<String>,
    /// Optional base64-encoded ML-KEM-768 encapsulation key when `selected == 1`.
    #[serde(default, alias = "kemPublicKey")]
    pub kem_public_key: Option<String>,
}

/// Request payload posted to `POST /api/handshake/exchange`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeExchangeRequest {
    /// Base64-encoded RSA-OAEP SHA-256 wrapped 32-byte random secret.
    pub encrypted_session_key: String,
    /// Handshake identifier correlating this exchange with the initiate response.
    pub handshake_id: String,
    /// Base64-encoded ML-KEM-768 ciphertext when `selected == 1`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kem_ciphertext: Option<String>,
}

/// Response payload returned by `POST /api/handshake/exchange`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeExchangeResponse {
    /// Active E2EE session identifier sent in `X-Session-ID` on subsequent API calls.
    pub session_id: String,
    /// Base64-encoded 32-byte HMAC-SHA256 server key confirmation tag.
    pub confirm: String,
}

/// Established E2EE v2 session holding the server-assigned `session_id` and derived 32-byte
/// AES-256-GCM `session_key`.
#[derive(Clone)]
pub struct E2eeSession {
    session_id: String,
    session_key: [u8; 32],
}

impl std::fmt::Debug for E2eeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("E2eeSession")
            .field("session_id", &self.session_id)
            .field("session_key", &"<redacted>")
            .finish()
    }
}

impl E2eeSession {
    /// Constructs an [`E2eeSession`] from a session identifier and derived 32-byte key.
    #[must_use]
    pub fn new(session_id: impl Into<String>, session_key: [u8; 32]) -> Self {
        Self {
            session_id: session_id.into(),
            session_key,
        }
    }

    /// Returns the `X-Session-ID` header value for this E2EE session.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Returns the derived 32-byte AES-256-GCM session key.
    #[must_use]
    pub const fn session_key(&self) -> &[u8; 32] {
        &self.session_key
    }

    /// Encrypts raw `plaintext` bytes into an AES-256-GCM [`Envelope`].
    pub fn seal(&self, plaintext: &[u8]) -> Result<Envelope> {
        seal_envelope(&self.session_key, plaintext)
    }

    /// Decrypts an AES-256-GCM [`Envelope`] into raw plaintext bytes.
    pub fn open(&self, envelope: &Envelope) -> Result<Vec<u8>> {
        open_envelope(&self.session_key, envelope)
    }

    /// Serializes `value` as JSON and seals it into an [`Envelope`].
    pub fn seal_json<T: Serialize>(&self, value: &T) -> Result<Envelope> {
        let plaintext = serde_json::to_vec(value)?;
        self.seal(&plaintext)
    }

    /// Opens an [`Envelope`] and deserializes its plaintext JSON into `T`.
    pub fn open_json<T: DeserializeOwned>(&self, envelope: &Envelope) -> Result<T> {
        let plaintext = self.open(envelope)?;
        Ok(serde_json::from_slice(&plaintext)?)
    }
}

/// Client-side state for step 1 of an E2EE v2 handshake (after sending `/api/handshake/initiate`).
pub struct PendingHandshake {
    client_random: [u8; 32],
    server_spki_der: Vec<u8>,
    server_pkcs1_der: Vec<u8>,
    server_pin: String,
    require_v2: bool,
    pin_store: Arc<dyn E2eeV2PinStore>,
}

/// Client-side state for step 2 of an E2EE v2 handshake (waiting for `/api/handshake/exchange`
/// confirmation).
pub struct AwaitingConfirm {
    session_key: [u8; 32],
    expected_confirm: [u8; 32],
    server_pin: String,
    pin_store: Arc<dyn E2eeV2PinStore>,
}

impl PendingHandshake {
    /// Starts a new E2EE v2 client handshake against `server_public_key_pem`, returning the
    /// pending state and the [`HandshakeInitiateRequest`] body to post to `/api/handshake/initiate`.
    pub fn start(
        server_public_key_pem: &str,
        require_v2: bool,
        pin_store: Arc<dyn E2eeV2PinStore>,
    ) -> Result<(Self, HandshakeInitiateRequest)> {
        let parsed = parse_rsa_public_key_pem(server_public_key_pem)?;
        let server_pin = server_key_pin(&parsed.spki_der);
        let mut client_random = [0u8; 32];
        aws_lc_rs::rand::fill(&mut client_random).map_err(|_| {
            SealSkinError::Crypto("failed generating random client_random".to_owned())
        })?;
        let req = HandshakeInitiateRequest {
            client_random: BASE64.encode(client_random),
            kem: vec![ML_KEM_768.to_owned()],
        };
        let pending = Self {
            client_random,
            server_spki_der: parsed.spki_der,
            server_pkcs1_der: parsed.pkcs1_der,
            server_pin,
            require_v2,
            pin_store,
        };
        Ok((pending, req))
    }

    /// Returns the canonical SHA-256 pin identifier of the server's RSA public key DER.
    #[must_use]
    pub fn server_pin(&self) -> &str {
        &self.server_pin
    }

    /// Verifies the `/api/handshake/initiate` response, performs ML-KEM-768 encapsulation (when
    /// selected) and RSA-OAEP SHA-256 key wrapping, derives the session and confirmation keys, and
    /// produces the [`HandshakeExchangeRequest`] alongside the [`AwaitingConfirm`] state.
    pub fn process_initiate(
        self,
        resp: &HandshakeInitiateResponse,
    ) -> Result<(AwaitingConfirm, HandshakeExchangeRequest)> {
        let nonce_bytes = BASE64.decode(resp.nonce.as_bytes())?;
        let parsed_nonce = parse_nonce(&nonce_bytes);
        let is_v1_or_missing_v2 = resp.version.is_some_and(|v| v < VERSION)
            || (resp.version.is_none() && parsed_nonce.is_none());

        if is_v1_or_missing_v2 {
            if self.require_v2 || self.pin_store.is_pinned(&self.server_pin) {
                return Err(SealSkinError::E2eeDowngrade(format!(
                    "server {} attempted E2EE v1 downgrade (version={:?})",
                    self.server_pin, resp.version
                )));
            }
            return Err(SealSkinError::Handshake(format!(
                "server did not negotiate E2EE v2 (version={:?})",
                resp.version
            )));
        }

        if let Some(version) = resp.version
            && version != VERSION
        {
            return Err(SealSkinError::Handshake(format!(
                "unsupported E2EE protocol version {version}"
            )));
        }

        let parts = parsed_nonce.ok_or_else(|| {
            SealSkinError::Handshake(
                "invalid E2EE v2 nonce length or `SealSkin E2EE v2` mark".to_owned(),
            )
        })?;

        verify_slices_are_equal(&parts.client_random, &self.client_random).map_err(|_| {
            SealSkinError::Handshake("server nonce client_random does not match".to_owned())
        })?;

        let sig_bytes = BASE64.decode(resp.signature.as_bytes())?;
        UnparsedPublicKey::new(&RSA_PSS_2048_8192_SHA256, &self.server_pkcs1_der)
            .verify(&nonce_bytes, &sig_bytes)
            .map_err(|_| {
                SealSkinError::Handshake("server RSA-PSS SHA-256 nonce signature failed".to_owned())
            })?;

        let handshake_id = match &resp.handshake_id {
            Some(id) => {
                let decoded_id = decode_handshake_id_16(id).ok_or_else(|| {
                    SealSkinError::Handshake(format!("malformed handshake_id `{id}`"))
                })?;
                verify_slices_are_equal(&decoded_id, &parts.handshake_id).map_err(|_| {
                    SealSkinError::Handshake(
                        "response handshake_id does not match signed nonce".to_owned(),
                    )
                })?;
                id.clone()
            }
            None => hex_encode_lower(&parts.handshake_id),
        };

        let (kem_pub_bytes, kem_ct_bytes, kem_ss_bytes) = match parts.selected {
            0 => (Vec::new(), Vec::new(), Vec::new()),
            ML_KEM_BIT => {
                let kem_pub_b64 = resp.kem_public_key.as_deref().ok_or_else(|| {
                    SealSkinError::Handshake(
                        "server selected ML-KEM-768 without providing `kem_public_key`".to_owned(),
                    )
                })?;
                let kem_pub = BASE64.decode(kem_pub_b64.as_bytes())?;
                let kem_hash = digest(&SHA256, &kem_pub);
                verify_slices_are_equal(kem_hash.as_ref(), &parts.kem_key_hash).map_err(|_| {
                    SealSkinError::Handshake(
                        "ML-KEM-768 public key hash does not match signed nonce".to_owned(),
                    )
                })?;
                let encap_key =
                    EncapsulationKey::new(&kem::ML_KEM_768, &kem_pub).map_err(|_| {
                        SealSkinError::Handshake("invalid ML-KEM-768 encapsulation key".to_owned())
                    })?;
                let (ciphertext, shared_secret) = encap_key.encapsulate().map_err(|_| {
                    SealSkinError::Crypto("ML-KEM-768 encapsulation failed".to_owned())
                })?;
                (
                    kem_pub,
                    ciphertext.as_ref().to_vec(),
                    shared_secret.as_ref().to_vec(),
                )
            }
            other => {
                return Err(SealSkinError::Handshake(format!(
                    "unsupported KEM selection bitmask {other}"
                )));
            }
        };

        let mut rsa_secret = [0u8; 32];
        aws_lc_rs::rand::fill(&mut rsa_secret)
            .map_err(|_| SealSkinError::Crypto("failed generating random RSA secret".to_owned()))?;

        let pub_encrypting = PublicEncryptingKey::from_der(&self.server_spki_der).map_err(|e| {
            SealSkinError::InvalidKey(format!("invalid server RSA SPKI public key: {e}"))
        })?;
        let oaep_key = OaepPublicEncryptingKey::new(pub_encrypting).map_err(|_| {
            SealSkinError::Crypto("failed constructing RSA-OAEP encrypting key".to_owned())
        })?;
        let mut wrapped = vec![0u8; oaep_key.ciphertext_size()];
        let wrapped_len = oaep_key
            .encrypt(&OAEP_SHA256_MGF1SHA256, &rsa_secret, &mut wrapped, None)
            .map_err(|_| SealSkinError::Crypto("RSA-OAEP SHA-256 encryption failed".to_owned()))?
            .len();
        wrapped.truncate(wrapped_len);

        let record = transcript(
            &nonce_bytes,
            &self.server_spki_der,
            &kem_pub_bytes,
            &kem_ct_bytes,
            &wrapped,
        );
        let mut secret_input = Vec::with_capacity(kem_ss_bytes.len() + rsa_secret.len());
        secret_input.extend_from_slice(&kem_ss_bytes);
        secret_input.extend_from_slice(&rsa_secret);

        let (session_key, expected_confirm) = derive(&secret_input, &record);
        let exchange_req = HandshakeExchangeRequest {
            encrypted_session_key: BASE64.encode(&wrapped),
            handshake_id,
            kem_ciphertext: (!kem_ct_bytes.is_empty()).then(|| BASE64.encode(&kem_ct_bytes)),
        };

        let awaiting = AwaitingConfirm {
            session_key,
            expected_confirm,
            server_pin: self.server_pin,
            pin_store: self.pin_store,
        };
        Ok((awaiting, exchange_req))
    }
}

impl AwaitingConfirm {
    /// Verifies the server's `confirm` tag in constant time, pins the server in the configured
    /// [`E2eeV2PinStore`], and returns the established [`E2eeSession`].
    pub fn finish(self, resp: &HandshakeExchangeResponse) -> Result<E2eeSession> {
        if resp.session_id.trim().is_empty() {
            return Err(SealSkinError::Handshake(
                "exchange response missing `session_id`".to_owned(),
            ));
        }
        let confirm_bytes = BASE64.decode(resp.confirm.as_bytes())?;
        verify_slices_are_equal(&confirm_bytes, &self.expected_confirm).map_err(|_| {
            SealSkinError::Handshake("server key confirmation HMAC mismatch".to_owned())
        })?;

        self.pin_store.pin(&self.server_pin);
        Ok(E2eeSession::new(resp.session_id.clone(), self.session_key))
    }
}

/// Encrypted JSON envelope carried on Key-File E2EE v2 requests and responses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// Base64-encoded 12-byte AES-256-GCM initialization vector.
    pub iv: String,
    /// Base64-encoded AES-256-GCM ciphertext with appended 16-byte authentication tag.
    pub ciphertext: String,
}

/// Encrypts `plaintext` with `AES_256_GCM` under `key` using a fresh 12-byte random IV.
pub fn seal_envelope(key: &[u8; 32], plaintext: &[u8]) -> Result<Envelope> {
    let unbound = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| SealSkinError::Crypto("invalid AES-256-GCM key".to_owned()))?;
    let aead_key = LessSafeKey::new(unbound);

    let mut iv = [0u8; AES_GCM_IV_BYTES];
    aws_lc_rs::rand::fill(&mut iv)
        .map_err(|_| SealSkinError::Crypto("failed generating random AES-GCM IV".to_owned()))?;
    let nonce = Nonce::assume_unique_for_key(iv);

    let mut buf = plaintext.to_vec();
    aead_key
        .seal_in_place_append_tag(nonce, Aad::empty(), &mut buf)
        .map_err(|_| SealSkinError::Crypto("AES-256-GCM seal failed".to_owned()))?;

    Ok(Envelope {
        iv: BASE64.encode(iv),
        ciphertext: BASE64.encode(buf),
    })
}

/// Decrypts an AES-256-GCM [`Envelope`] under `key` and verifies its authentication tag.
pub fn open_envelope(key: &[u8; 32], envelope: &Envelope) -> Result<Vec<u8>> {
    let iv_bytes = BASE64.decode(envelope.iv.as_bytes())?;
    let iv: [u8; AES_GCM_IV_BYTES] = iv_bytes.try_into().map_err(|_| {
        SealSkinError::Crypto("AES-256-GCM envelope IV must be 12 bytes".to_owned())
    })?;
    let mut buf = BASE64.decode(envelope.ciphertext.as_bytes())?;

    let unbound = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| SealSkinError::Crypto("invalid AES-256-GCM key".to_owned()))?;
    let aead_key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(iv);

    let plaintext = aead_key
        .open_in_place(nonce, Aad::empty(), &mut buf)
        .map_err(|_| {
            SealSkinError::Crypto("AES-256-GCM decryption or authentication failed".to_owned())
        })?;
    Ok(plaintext.to_vec())
}

/// Decodes a 16-byte handshake identifier formatted as 32 hex chars (with optional UUID hyphens).
fn decode_handshake_id_16(raw: &str) -> Option<[u8; 16]> {
    let hex: String = raw.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    for (slot, chunk) in out.iter_mut().zip(pairs) {
        let s = std::str::from_utf8(chunk).ok()?;
        *slot = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::kem::DecapsulationKey;
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::rsa::{KeyPair, KeySize, OaepPrivateDecryptingKey, PrivateDecryptingKey};
    use aws_lc_rs::signature::{KeyPair as _, RSA_PSS_SHA256};

    use super::*;
    use crate::auth::encode_pem;

    #[test]
    fn parse_nonce_round_trips_exact_130_byte_layout() {
        let parts = NonceParts {
            client_random: [0x11; 32],
            server_random: [0x22; 32],
            handshake_id: [0x33; 16],
            offered: ML_KEM_BIT,
            selected: ML_KEM_BIT,
            kem_key_hash: [0x44; 32],
        };
        let wire = build_nonce(&parts);
        assert_eq!(wire.len(), NONCE_BYTES);
        assert_eq!(&wire[..16], MARK);
        assert_eq!(parse_nonce(&wire), Some(parts));

        let mut bad_mark = wire;
        bad_mark[0] = b'X';
        assert_eq!(parse_nonce(&bad_mark), None);
        assert_eq!(parse_nonce(&wire[..129]), None);
    }

    #[test]
    fn transcript_length_prefixes_all_five_parts_in_order() {
        let rec = transcript(b"a", b"bb", b"", b"ccc", b"dddd");
        let mut expected = Vec::new();
        for p in [
            b"a".as_slice(),
            b"bb".as_slice(),
            b"".as_slice(),
            b"ccc".as_slice(),
            b"dddd".as_slice(),
        ] {
            expected.extend_from_slice(&(u32::try_from(p.len()).expect("len")).to_be_bytes());
            expected.extend_from_slice(p);
        }
        assert_eq!(rec, expected);
    }

    #[test]
    fn full_ml_kem_768_and_rsa_oaep_handshake_completes_and_pins_against_downgrade() {
        let server_kp = KeyPair::generate(KeySize::Rsa2048).expect("server RSA keypair");
        let server_pkcs8 = server_kp.as_der().expect("server PKCS#8");
        let server_spki = server_kp.public_key().as_der().expect("server SPKI");
        let server_pub_pem = encode_pem("PUBLIC KEY", server_spki.as_ref());

        let pin_store = Arc::new(MemoryE2eePinStore::new());
        let (pending, init_req) =
            PendingHandshake::start(&server_pub_pem, false, pin_store.clone())
                .expect("start handshake");
        let server_pin = pending.server_pin().to_owned();
        assert_eq!(init_req.kem, vec![ML_KEM_768.to_owned()]);
        assert!(!pin_store.is_pinned(&server_pin));

        // Server side: generate ML-KEM-768 keypair and sign 130-byte nonce with RSA-PSS SHA-256.
        let client_random: [u8; 32] = BASE64
            .decode(&init_req.client_random)
            .expect("client_random b64")
            .try_into()
            .expect("32 bytes");
        let kem_decap = DecapsulationKey::generate(&kem::ML_KEM_768).expect("generate ML-KEM-768");
        let kem_pub_bytes = kem_decap
            .encapsulation_key()
            .expect("encap key")
            .key_bytes()
            .expect("encap bytes");
        let kem_hash: [u8; 32] = digest(&SHA256, kem_pub_bytes.as_ref())
            .as_ref()
            .try_into()
            .expect("32 bytes");
        let nonce_parts = NonceParts {
            client_random,
            server_random: [0xAB; 32],
            handshake_id: [0xCD; 16],
            offered: ML_KEM_BIT,
            selected: ML_KEM_BIT,
            kem_key_hash: kem_hash,
        };
        let nonce_bytes = build_nonce(&nonce_parts);
        let mut sig = vec![0u8; server_kp.public_modulus_len()];
        server_kp
            .sign(
                &RSA_PSS_SHA256,
                &SystemRandom::new(),
                &nonce_bytes,
                &mut sig,
            )
            .expect("RSA-PSS sign");

        let init_resp = HandshakeInitiateResponse {
            version: Some(VERSION),
            nonce: BASE64.encode(nonce_bytes),
            signature: BASE64.encode(&sig),
            handshake_id: Some(hex_encode_lower(&nonce_parts.handshake_id)),
            kem: Some(ML_KEM_768.to_owned()),
            kem_public_key: Some(BASE64.encode(kem_pub_bytes.as_ref())),
        };

        let (awaiting, exchange_req) = pending
            .process_initiate(&init_resp)
            .expect("process initiate");

        // Server side: unwrap RSA-OAEP secret, decapsulate ML-KEM-768 ciphertext, derive keys.
        let wrapped = BASE64
            .decode(&exchange_req.encrypted_session_key)
            .expect("wrapped b64");
        let priv_decrypt =
            PrivateDecryptingKey::from_pkcs8(server_pkcs8.as_ref()).expect("priv decrypt key");
        let oaep_priv = OaepPrivateDecryptingKey::new(priv_decrypt).expect("oaep priv");
        let mut rsa_plain = vec![0u8; oaep_priv.min_output_size()];
        let rsa_secret = oaep_priv
            .decrypt(&OAEP_SHA256_MGF1SHA256, &wrapped, &mut rsa_plain, None)
            .expect("RSA-OAEP decrypt");

        let kem_ct_bytes = BASE64
            .decode(exchange_req.kem_ciphertext.as_deref().expect("kem ct"))
            .expect("kem ct b64");
        let kem_ss = kem_decap
            .decapsulate(kem_ct_bytes.as_slice().into())
            .expect("ML-KEM decapsulate");

        let mut secret_input = Vec::new();
        secret_input.extend_from_slice(kem_ss.as_ref());
        secret_input.extend_from_slice(rsa_secret);
        let record = transcript(
            &nonce_bytes,
            server_spki.as_ref(),
            kem_pub_bytes.as_ref(),
            &kem_ct_bytes,
            &wrapped,
        );
        let (server_session_key, server_confirm) = derive(&secret_input, &record);

        let session = awaiting
            .finish(&HandshakeExchangeResponse {
                session_id: "sess-v2-01".to_owned(),
                confirm: BASE64.encode(server_confirm),
            })
            .expect("finish handshake");
        assert_eq!(session.session_id(), "sess-v2-01");
        assert_eq!(session.session_key(), &server_session_key);
        assert!(pin_store.is_pinned(&server_pin));

        // Round-trip AES-256-GCM envelope.
        let env = session.seal(br#"{"hello":"sealskin"}"#).expect("seal");
        let opened = open_envelope(&server_session_key, &env).expect("open");
        assert_eq!(opened, br#"{"hello":"sealskin"}"#);

        // Tampered ciphertext must fail authentication.
        let mut tampered = env;
        tampered.ciphertext.push_str("AA");
        assert!(open_envelope(&server_session_key, &tampered).is_err());

        // Subsequent v1 downgrade from pinned server must be refused with E2eeDowngrade.
        let (pending_downgrade, _) =
            PendingHandshake::start(&server_pub_pem, false, pin_store.clone())
                .expect("start second handshake");
        let v1_resp = HandshakeInitiateResponse {
            version: Some(1),
            nonce: BASE64.encode(b"legacy-v1-nonce"),
            signature: BASE64.encode(b"sig"),
            handshake_id: None,
            kem: None,
            kem_public_key: None,
        };
        let err = pending_downgrade
            .process_initiate(&v1_resp)
            .err()
            .expect("pinned server v1 downgrade must be refused");
        assert!(matches!(err, SealSkinError::E2eeDowngrade(_)));

        // Unpin removes the pin; key file requiring e2ee >= 2 still refuses downgrade.
        pin_store.unpin(&server_pin);
        assert!(!pin_store.is_pinned(&server_pin));
        let (pending_req_v2, _) = PendingHandshake::start(&server_pub_pem, true, pin_store)
            .expect("start with require_v2");
        let err = pending_req_v2
            .process_initiate(&v1_resp)
            .err()
            .expect("e2ee >= 2 key file must refuse downgrade");
        assert!(matches!(err, SealSkinError::E2eeDowngrade(_)));
    }

    #[test]
    fn handshake_supports_rsa_only_v2_and_rejects_tampered_signature_or_confirm() {
        let server_kp = KeyPair::generate(KeySize::Rsa2048).expect("server RSA keypair");
        let server_pkcs8 = server_kp.as_der().expect("server PKCS#8");
        let server_spki = server_kp.public_key().as_der().expect("server SPKI");
        let server_pub_pem = encode_pem("PUBLIC KEY", server_spki.as_ref());

        let pin_store = Arc::new(MemoryE2eePinStore::new());
        let (pending, init_req) = PendingHandshake::start(&server_pub_pem, true, pin_store.clone())
            .expect("start handshake");
        let client_random: [u8; 32] = BASE64
            .decode(&init_req.client_random)
            .expect("client_random b64")
            .try_into()
            .expect("32 bytes");
        let nonce_parts = NonceParts {
            client_random,
            server_random: [0x55; 32],
            handshake_id: [0x66; 16],
            offered: ML_KEM_BIT,
            selected: 0,
            kem_key_hash: [0u8; 32],
        };
        let nonce_bytes = build_nonce(&nonce_parts);
        let mut sig = vec![0u8; server_kp.public_modulus_len()];
        server_kp
            .sign(
                &RSA_PSS_SHA256,
                &SystemRandom::new(),
                &nonce_bytes,
                &mut sig,
            )
            .expect("RSA-PSS sign");

        // Tampered signature must be rejected.
        let mut bad_sig = sig.clone();
        bad_sig[0] ^= 0xFF;
        let bad_resp = HandshakeInitiateResponse {
            version: Some(VERSION),
            nonce: BASE64.encode(nonce_bytes),
            signature: BASE64.encode(&bad_sig),
            handshake_id: None,
            kem: None,
            kem_public_key: None,
        };
        let (pending_bad, _) = PendingHandshake::start(&server_pub_pem, true, pin_store.clone())
            .expect("start handshake");
        assert!(matches!(
            pending_bad.process_initiate(&bad_resp),
            Err(SealSkinError::Handshake(_))
        ));

        // Valid RSA-only v2 (selected == 0) completes without kem_ciphertext.
        let good_resp = HandshakeInitiateResponse {
            version: Some(VERSION),
            nonce: BASE64.encode(nonce_bytes),
            signature: BASE64.encode(&sig),
            handshake_id: None,
            kem: None,
            kem_public_key: None,
        };
        let (awaiting, exchange_req) = pending
            .process_initiate(&good_resp)
            .expect("process rsa-only initiate");
        assert!(exchange_req.kem_ciphertext.is_none());

        // Wrong confirmation HMAC must be rejected without pinning the server.
        let wrapped = BASE64
            .decode(&exchange_req.encrypted_session_key)
            .expect("wrapped");
        let priv_dec = PrivateDecryptingKey::from_pkcs8(server_pkcs8.as_ref()).expect("priv");
        let oaep = OaepPrivateDecryptingKey::new(priv_dec).expect("oaep");
        let mut rsa_plain = vec![0u8; oaep.min_output_size()];
        let rsa_secret = oaep
            .decrypt(&OAEP_SHA256_MGF1SHA256, &wrapped, &mut rsa_plain, None)
            .expect("decrypt");
        let rec = transcript(&nonce_bytes, server_spki.as_ref(), &[], &[], &wrapped);
        let (_key, mut wrong_confirm) = derive(rsa_secret, &rec);
        wrong_confirm[0] ^= 0x01;
        let err = awaiting
            .finish(&HandshakeExchangeResponse {
                session_id: "sess-bad".to_owned(),
                confirm: BASE64.encode(wrong_confirm),
            })
            .expect_err("wrong confirm must fail");
        assert!(matches!(err, SealSkinError::Handshake(_)));
        assert!(!pin_store.is_pinned(&server_key_pin(server_spki.as_ref())));
    }
}
