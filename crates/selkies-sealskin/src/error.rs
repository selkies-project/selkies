/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Error types for the SealSkin end-user API client.

use thiserror::Error;

/// Unified error type returned by SealSkin authentication, E2EE v2 handshakes, pairing payload
/// parsing, session-origin probing, and HTTP API requests.
#[derive(Debug, Error)]
pub enum SealSkinError {
    /// Target URL or host hint is syntactically invalid or uses an unsupported scheme.
    #[error("invalid SealSkin URL: {0}")]
    InvalidUrl(String),
    /// Application Key, key-file JSON, or PEM key material is malformed.
    #[error("invalid SealSkin key material: {0}")]
    InvalidKey(String),
    /// QR or invite pairing payload could not be parsed.
    #[error("invalid pairing payload: {0}")]
    InvalidQrPayload(String),
    /// Cryptographic operation (RSA, ML-KEM-768, HKDF, HMAC, AES-256-GCM, or RNG) failed.
    #[error("cryptographic error: {0}")]
    Crypto(String),
    /// Server attempted to downgrade from E2EE v2 while pinned or required by the key file.
    #[error("refused E2EE v2 downgrade: {0}")]
    E2eeDowngrade(String),
    /// E2EE v2 handshake verification failed (nonce, signature, KEM key hash, or confirmation).
    #[error("E2EE v2 handshake failed: {0}")]
    Handshake(String),
    /// Authentication failed or credentials were rejected (`401`/`403`).
    #[error("authentication failed: {0}")]
    Auth(String),
    /// E2EE session expired or was rejected by the server.
    #[error("E2EE session expired: {0}")]
    SessionExpired(String),
    /// TLS certificate or TOFU pin verification failed.
    #[error("TLS verification error: {0}")]
    Tls(String),
    /// Server returned a non-success HTTP status code.
    #[error("HTTP {status} for {path}: {body}")]
    HttpStatus {
        /// HTTP status code returned by the server.
        status: u16,
        /// Request path that failed.
        path: String,
        /// Bounded diagnostic snippet from the response body.
        body: String,
    },
    /// Network or HTTP framing error occurred while talking to SealSkin.
    #[error("HTTP error: {0}")]
    Http(String),
    /// Session launch failed on the server or timed out before reaching ready state.
    #[error("session launch failed: {0}")]
    LaunchFailed(String),
    /// Server response violated expected SealSkin API protocol structure.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// JSON serialization or deserialization failed.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// Base64 decoding failed.
    #[error("base64 decode error: {0}")]
    Base64(#[from] base64::DecodeError),
    /// Underlying `selkies-client-core` TLS or configuration error.
    #[error("client core error: {0}")]
    ClientCore(#[from] selkies_client_core::ClientCoreError),
}

impl SealSkinError {
    /// The certificate nobody has trusted yet, where a request ended over one.
    #[must_use]
    pub fn untrusted(&self) -> Option<&selkies_client_core::UntrustedCertificate> {
        match self {
            Self::ClientCore(selkies_client_core::ClientCoreError::Untrusted(untrusted)) => {
                Some(untrusted)
            }
            _ => None,
        }
    }

    /// The error of a request that ended over such a certificate.
    pub(crate) fn of_certificate(error: &(dyn std::error::Error + 'static)) -> Option<Self> {
        let untrusted = selkies_client_core::UntrustedCertificate::behind(error)?;
        Some(selkies_client_core::ClientCoreError::from(untrusted).into())
    }
}

/// Convenience result alias for `selkies-sealskin`.
pub type Result<T> = std::result::Result<T, SealSkinError>;
