/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Chunked UTF-8 and binary MIME clipboard encoder and receiver for Selkies.
//!
//! Client-to-server transfers use Selkies' single-shot `cw,<b64>` / `cb,<mime>,<b64>` verbs for
//! small payloads and chunked `cws`/`cwd`/`cwe` (text) or `cbs`/`cbd`/`cbe` (binary) multipart
//! transfers above [`CLIPBOARD_CHUNK_BYTES`], plus `cr` and `REQUEST_CLIPBOARD` for fetches.
//! Server-to-client announcements arrive as `clipboard` / `clipboard_binary` or
//! `clipboard_start` / `clipboard_data` / `clipboard_finish`, optionally preceded by
//! `clipboard_secret` or `clipboard_reply,<verb>`. All transfers enforce a hard byte ceiling
//! ([`CLIPBOARD_MAX_BYTES`] = 64 MiB) matching Selkies' server limit.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;

use crate::types::{ClientCoreError, Result};

/// Maximum byte size permitted for any single or multipart clipboard transfer (64 MiB), matching
/// Selkies' `MULTIPART_MAX_BYTES`.
pub const CLIPBOARD_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Raw bytes per multipart clipboard chunk (16,383 bytes, divisible by 3 for padding-free base64),
/// matching Selkies' `CHUNK_SIZE`.
pub const CLIPBOARD_CHUNK_BYTES: usize = (16 * 1024 / 3) * 3;

/// Complete clipboard entry received from or sent to Selkies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardPayload {
    /// MIME media type (for example `"text/plain"` or `"image/png"`).
    pub mime: String,
    /// Raw payload bytes.
    pub data: Bytes,
    /// `true` when the sender marked this entry secret (password manager / sensitive copy).
    pub secret: bool,
    /// Optional requesting verb (for example `"cr"`) when answering an explicit fetch.
    pub reply_to: Option<String>,
}

impl ClipboardPayload {
    /// Returns the payload as a UTF-8 string slice when `mime` is `"text/plain"` (or starts with
    /// `"text/"`) and `data` is valid UTF-8.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        if self.mime.starts_with("text/") {
            std::str::from_utf8(&self.data).ok()
        } else {
            None
        }
    }
}

/// Validates a MIME type token so it cannot inject commas or control characters into CSV verbs.
fn validate_mime(mime: &str) -> Result<()> {
    if mime.is_empty()
        || mime.len() > 128
        || mime
            .bytes()
            .any(|b| b == b',' || b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(ClientCoreError::Protocol(format!(
            "invalid clipboard MIME type: {mime:?}"
        )));
    }
    Ok(())
}

/// Client-to-server clipboard verb encoder supporting single-shot and chunked transfers.
#[derive(Clone, Debug)]
pub struct ClipboardEncoder {
    next_transfer_id: u64,
    chunk_bytes: usize,
    max_bytes: usize,
}

impl Default for ClipboardEncoder {
    fn default() -> Self {
        Self::new(CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES)
    }
}

impl ClipboardEncoder {
    /// Creates an encoder with custom chunk and ceiling sizes (useful for tests).
    #[must_use]
    pub fn new(chunk_bytes: usize, max_bytes: usize) -> Self {
        let aligned_chunk = (chunk_bytes.max(3) / 3) * 3;
        Self {
            next_transfer_id: 1,
            chunk_bytes: aligned_chunk,
            max_bytes: max_bytes.max(aligned_chunk),
        }
    }

    /// Encodes a UTF-8 text clipboard write into `cw,...` or `cws`/`cwd`/`cwe` verbs.
    pub fn encode_text(&mut self, text: &str) -> Result<Vec<String>> {
        let bytes = text.as_bytes();
        if bytes.len() > self.max_bytes {
            return Err(ClientCoreError::Protocol(format!(
                "clipboard text size {} exceeds limit {}",
                bytes.len(),
                self.max_bytes
            )));
        }
        if bytes.len() < self.chunk_bytes {
            return Ok(vec![format!("cw,{}", BASE64.encode(bytes))]);
        }
        let id = self.alloc_id();
        let mut verbs = Vec::with_capacity(bytes.len().div_ceil(self.chunk_bytes) + 2);
        verbs.push(format!("cws,{id},{}", bytes.len()));
        for chunk in bytes.chunks(self.chunk_bytes) {
            verbs.push(format!("cwd,{id},{}", BASE64.encode(chunk)));
        }
        verbs.push(format!("cwe,{id}"));
        Ok(verbs)
    }

    /// Encodes a binary MIME clipboard write into `cb,...` or `cbs`/`cbd`/`cbe` verbs.
    pub fn encode_binary(&mut self, mime: &str, data: &[u8]) -> Result<Vec<String>> {
        validate_mime(mime)?;
        if data.len() > self.max_bytes {
            return Err(ClientCoreError::Protocol(format!(
                "clipboard binary size {} exceeds limit {}",
                data.len(),
                self.max_bytes
            )));
        }
        if data.len() < self.chunk_bytes {
            return Ok(vec![format!("cb,{mime},{}", BASE64.encode(data))]);
        }
        let id = self.alloc_id();
        let mut verbs = Vec::with_capacity(data.len().div_ceil(self.chunk_bytes) + 2);
        verbs.push(format!("cbs,{id},{mime},{}", data.len()));
        for chunk in data.chunks(self.chunk_bytes) {
            verbs.push(format!("cbd,{id},{}", BASE64.encode(chunk)));
        }
        verbs.push(format!("cbe,{id}"));
        Ok(verbs)
    }

    /// Formats a clipboard read request (`cr`).
    #[must_use]
    pub fn read_request() -> String {
        "cr".to_owned()
    }

    /// Formats a shortcut-triggered clipboard fetch (`REQUEST_CLIPBOARD`).
    #[must_use]
    pub fn request_clipboard() -> String {
        "REQUEST_CLIPBOARD".to_owned()
    }

    fn alloc_id(&mut self) -> String {
        let id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
        format!("cb{id}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveKind {
    ServerMultipart,
    ClientText,
    ClientBinary,
}

#[derive(Debug)]
struct InFlightTransfer {
    id: Option<String>,
    kind: ActiveKind,
    mime: String,
    declared_len: usize,
    buffer: Vec<u8>,
}

/// Stateful clipboard wire reassembler handling both server-to-client announcements
/// (`clipboard*`) and client-dialect verbs (`cw`/`cb`/`cws`/`cwd`/`cwe`/`cbs`/`cbd`/`cbe`).
#[derive(Debug)]
pub struct ClipboardReceiver {
    max_bytes: usize,
    in_flight: Option<InFlightTransfer>,
    pending_secret: bool,
    pending_reply_to: Option<String>,
}

impl Default for ClipboardReceiver {
    fn default() -> Self {
        Self::new(CLIPBOARD_MAX_BYTES)
    }
}

impl ClipboardReceiver {
    /// Creates a receiver enforcing a `max_bytes` ceiling on every transfer.
    #[must_use]
    pub const fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            in_flight: None,
            pending_secret: false,
            pending_reply_to: None,
        }
    }

    /// Aborts any in-progress multipart transfer and clears pending metadata tags.
    pub fn reset(&mut self) {
        self.in_flight = None;
        self.pending_secret = false;
        self.pending_reply_to = None;
    }

    /// Returns `true` when a multipart transfer is currently being reassembled.
    #[must_use]
    pub const fn in_progress(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Feeds one control-plane clipboard verb and returns `Ok(Some(payload))` when a single-shot
    /// or multipart transfer completes.
    pub fn feed_verb(&mut self, msg: &str) -> Result<Option<ClipboardPayload>> {
        let mut parts = msg.splitn(4, ',');
        let verb = parts.next().unwrap_or("");
        match verb {
            "clipboard_secret" => {
                self.pending_secret = true;
                Ok(None)
            }
            "clipboard_reply" => {
                let req = parts.next().unwrap_or("").trim();
                self.pending_reply_to = (!req.is_empty()).then(|| req.to_owned());
                Ok(None)
            }
            "clipboard" | "cw" => {
                let b64 = msg.split_once(',').map_or("", |(_, rest)| rest);
                let data = self.decode_bounded_b64(b64, self.max_bytes)?;
                self.in_flight = None;
                Ok(Some(self.finish_payload("text/plain".to_owned(), data)))
            }
            "clipboard_binary" | "cb" => {
                let mime = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol(format!("{verb}: missing MIME type"))
                })?;
                validate_mime(mime)?;
                let b64 = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol(format!("{verb}: missing base64 payload"))
                })?;
                let data = self.decode_bounded_b64(b64, self.max_bytes)?;
                self.in_flight = None;
                Ok(Some(self.finish_payload(mime.to_owned(), data)))
            }
            "clipboard_start" => {
                let mime = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol("clipboard_start: missing MIME type".to_owned())
                })?;
                validate_mime(mime)?;
                let declared: usize = parts
                    .next()
                    .ok_or_else(|| {
                        ClientCoreError::Protocol("clipboard_start: missing size".to_owned())
                    })?
                    .trim()
                    .parse()
                    .map_err(|_| {
                        ClientCoreError::Protocol("clipboard_start: invalid size".to_owned())
                    })?;
                self.start_transfer(None, ActiveKind::ServerMultipart, mime, declared)?;
                Ok(None)
            }
            "clipboard_data" => {
                let b64 = msg.split_once(',').map_or("", |(_, rest)| rest);
                self.append_chunk(None, ActiveKind::ServerMultipart, b64)?;
                Ok(None)
            }
            "clipboard_finish" => self.complete_transfer(None, ActiveKind::ServerMultipart),
            "cws" => {
                let id = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol("cws: missing transfer id".to_owned())
                })?;
                let declared: usize = parts
                    .next()
                    .ok_or_else(|| ClientCoreError::Protocol("cws: missing size".to_owned()))?
                    .trim()
                    .parse()
                    .map_err(|_| ClientCoreError::Protocol("cws: invalid size".to_owned()))?;
                self.start_transfer(Some(id), ActiveKind::ClientText, "text/plain", declared)?;
                Ok(None)
            }
            "cbs" => {
                let id = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol("cbs: missing transfer id".to_owned())
                })?;
                let mime = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol("cbs: missing MIME type".to_owned())
                })?;
                validate_mime(mime)?;
                let declared: usize = parts
                    .next()
                    .ok_or_else(|| ClientCoreError::Protocol("cbs: missing size".to_owned()))?
                    .trim()
                    .parse()
                    .map_err(|_| ClientCoreError::Protocol("cbs: invalid size".to_owned()))?;
                self.start_transfer(Some(id), ActiveKind::ClientBinary, mime, declared)?;
                Ok(None)
            }
            "cwd" | "cbd" => {
                let kind = if verb == "cwd" {
                    ActiveKind::ClientText
                } else {
                    ActiveKind::ClientBinary
                };
                let id = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol(format!("{verb}: missing transfer id"))
                })?;
                let b64 = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol(format!("{verb}: missing base64 chunk"))
                })?;
                self.append_chunk(Some(id), kind, b64)?;
                Ok(None)
            }
            "cwe" | "cbe" => {
                let kind = if verb == "cwe" {
                    ActiveKind::ClientText
                } else {
                    ActiveKind::ClientBinary
                };
                let id = parts.next().ok_or_else(|| {
                    ClientCoreError::Protocol(format!("{verb}: missing transfer id"))
                })?;
                self.complete_transfer(Some(id), kind)
            }
            _ => Err(ClientCoreError::Protocol(format!(
                "unrecognized clipboard verb: {verb:?}"
            ))),
        }
    }

    fn start_transfer(
        &mut self,
        id: Option<&str>,
        kind: ActiveKind,
        mime: &str,
        declared_len: usize,
    ) -> Result<()> {
        if declared_len > self.max_bytes {
            self.in_flight = None;
            return Err(ClientCoreError::Protocol(format!(
                "clipboard declared size {declared_len} exceeds ceiling {}",
                self.max_bytes
            )));
        }
        self.in_flight = Some(InFlightTransfer {
            id: id.map(str::to_owned),
            kind,
            mime: mime.to_owned(),
            declared_len,
            buffer: Vec::with_capacity(declared_len.min(64 * 1024)),
        });
        Ok(())
    }

    fn append_chunk(&mut self, id: Option<&str>, kind: ActiveKind, b64: &str) -> Result<()> {
        let Some(transfer) = self.in_flight.as_mut() else {
            return Err(ClientCoreError::Protocol(
                "clipboard data chunk received with no active transfer".to_owned(),
            ));
        };
        if transfer.kind != kind || transfer.id.as_deref() != id {
            return Err(ClientCoreError::Protocol(
                "clipboard data chunk does not match active transfer id/kind".to_owned(),
            ));
        }
        let remaining = transfer.declared_len.saturating_sub(transfer.buffer.len());
        let decoded = match self.decode_bounded_b64(b64, remaining) {
            Ok(bytes) => bytes,
            Err(err) => {
                self.in_flight = None;
                return Err(err);
            }
        };
        // Re-borrow after decode_bounded_b64 succeeded.
        if let Some(transfer) = self.in_flight.as_mut() {
            transfer.buffer.extend_from_slice(&decoded);
        }
        Ok(())
    }

    fn complete_transfer(
        &mut self,
        id: Option<&str>,
        kind: ActiveKind,
    ) -> Result<Option<ClipboardPayload>> {
        let matches = self
            .in_flight
            .as_ref()
            .is_some_and(|t| t.kind == kind && t.id.as_deref() == id);
        if !matches {
            self.in_flight = None;
            return Err(ClientCoreError::Protocol(
                "clipboard end verb does not match active transfer".to_owned(),
            ));
        }
        let Some(transfer) = self.in_flight.take() else {
            return Ok(None);
        };
        if transfer.buffer.len() != transfer.declared_len {
            return Err(ClientCoreError::Protocol(format!(
                "clipboard transfer size mismatch: expected {}, received {}",
                transfer.declared_len,
                transfer.buffer.len()
            )));
        }
        Ok(Some(self.finish_payload(transfer.mime, transfer.buffer)))
    }

    fn decode_bounded_b64(&self, b64: &str, max_decoded: usize) -> Result<Vec<u8>> {
        // Upper bound on base64 decoded bytes: 3 bytes per 4 base64 chars (rounded up).
        let estimated = b64.len().div_ceil(4).saturating_mul(3);
        if estimated > max_decoded.saturating_add(3) {
            return Err(ClientCoreError::Protocol(format!(
                "base64 clipboard chunk exceeds remaining ceiling {max_decoded}"
            )));
        }
        let bytes = BASE64
            .decode(b64)
            .map_err(|e| ClientCoreError::Protocol(format!("invalid clipboard base64: {e}")))?;
        if bytes.len() > max_decoded {
            return Err(ClientCoreError::Protocol(format!(
                "decoded clipboard payload {} exceeds ceiling {max_decoded}",
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    fn finish_payload(&mut self, mime: String, data: Vec<u8>) -> ClipboardPayload {
        let secret = std::mem::take(&mut self.pending_secret);
        let reply_to = self.pending_reply_to.take();
        ClipboardPayload {
            mime,
            data: Bytes::from(data),
            secret,
            reply_to,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_and_chunked_text_and_binary_clipboard_round_trip() {
        let mut enc = ClipboardEncoder::new(12, 1024);
        let mut rx = ClipboardReceiver::new(1024);

        // Small text -> single `cw,` verb.
        let small = enc.encode_text("hello").expect("encode small text");
        assert_eq!(small.len(), 1);
        assert!(small[0].starts_with("cw,"));
        let decoded = rx.feed_verb(&small[0]).expect("decode small").unwrap();
        assert_eq!(decoded.as_text(), Some("hello"));
        assert!(!decoded.secret);

        // Large text -> `cws` / `cwd`... / `cwe`.
        let long_text = "Selkies native clipboard chunking test! ".repeat(4);
        let chunks = enc.encode_text(&long_text).expect("encode chunked text");
        assert!(chunks.len() > 3);
        assert!(chunks[0].starts_with("cws,"));
        assert!(chunks.last().unwrap().starts_with("cwe,"));

        let mut received = None;
        for verb in &chunks {
            if let Some(payload) = rx.feed_verb(verb).expect("feed text chunk") {
                received = Some(payload);
            }
        }
        assert_eq!(received.unwrap().as_text(), Some(long_text.as_str()));

        // Chunked binary MIME -> `cbs` / `cbd`... / `cbe`.
        let png_bytes: Vec<u8> = (0..40u8).collect();
        let bin_verbs = enc
            .encode_binary("image/png", &png_bytes)
            .expect("encode chunked binary");
        assert!(bin_verbs[0].starts_with("cbs,"));
        assert!(bin_verbs.last().unwrap().starts_with("cbe,"));
        let mut bin_out = None;
        for verb in &bin_verbs {
            if let Some(payload) = rx.feed_verb(verb).expect("feed bin chunk") {
                bin_out = Some(payload);
            }
        }
        let bin_out = bin_out.unwrap();
        assert_eq!(bin_out.mime, "image/png");
        assert_eq!(bin_out.data.as_ref(), png_bytes.as_slice());

        assert_eq!(ClipboardEncoder::read_request(), "cr");
        assert_eq!(ClipboardEncoder::request_clipboard(), "REQUEST_CLIPBOARD");
    }

    #[test]
    fn server_clipboard_announcements_and_size_ceilings_are_enforced() {
        let mut rx = ClipboardReceiver::new(64);
        assert_eq!(rx.feed_verb("clipboard_reply,cr").unwrap(), None);
        assert_eq!(rx.feed_verb("clipboard_secret").unwrap(), None);
        let secret_msg = format!("clipboard,{}", BASE64.encode(b"hunter2"));
        let payload = rx.feed_verb(&secret_msg).unwrap().unwrap();
        assert_eq!(payload.as_text(), Some("hunter2"));
        assert!(payload.secret);
        assert_eq!(payload.reply_to.as_deref(), Some("cr"));

        // Server multipart with size > ceiling is rejected immediately.
        assert!(rx.feed_verb("clipboard_start,image/png,100").is_err());
        assert!(!rx.in_progress());

        // Server multipart chunk overflow aborts the transfer.
        rx.feed_verb("clipboard_start,text/plain,4").unwrap();
        let overflow = format!("clipboard_data,{}", BASE64.encode(b"12345"));
        assert!(rx.feed_verb(&overflow).is_err());
        assert!(!rx.in_progress());

        // Encoder also enforces max_bytes ceiling.
        let mut enc = ClipboardEncoder::new(12, 32);
        assert!(enc.encode_text(&"x".repeat(33)).is_err());
        assert!(enc.encode_binary("bad,mime", b"abc").is_err());
    }
}
