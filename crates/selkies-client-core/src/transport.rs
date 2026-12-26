/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Transport-agnostic [`NativeTransport`] contract shared by WebSockets and future WebRTC or
//! WebTransport client implementations.
//!
//! All session orchestration, decoding, input routing, and UI telemetry operate strictly through
//! [`NativeTransport`] and [`TransportEvent`] so adding `selkies-rtc` WebRTC or WebTransport
//! backends later requires zero changes in decoders, audio, input, or `selkies-app`.

use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;
use selkies_ui::contract::{ConnectionStatus, TelemetrySnapshot, TransportKind};
use serde_json::Value;

use crate::types::{ClientConfig, Result, TransportEvent};

/// Boxed `Send` future alias used by [`NativeTransport`] methods for clean dynamic dispatch.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Static capability flags reported by a [`NativeTransport`] backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportCapabilities {
    /// Transport protocol identifier (`WebSockets`, `WebRtc`, etc.).
    pub kind: TransportKind,
    /// Supports lossless `0x08` PNG still-screen paint-over tiles.
    pub supports_still_overlay: bool,
    /// Supports striped `0x03` JPEG fallback.
    pub supports_striped_jpeg: bool,
    /// Supports bidirectional microphone (`0x02`) Opus uplink.
    pub supports_microphone_uplink: bool,
    /// Supports bidirectional webcam (`0x06`) uplink.
    pub supports_webcam_uplink: bool,
    /// Supports gzip-compressed control messages (`0x05`).
    pub supports_control_gzip: bool,
}

/// Transport-agnostic native streaming session interface.
///
/// Implementations own the network connection and background I/O tasks, emitting decoded wire
/// events through [`Self::recv_event`] and accepting outbound control verbs, settings updates,
/// acknowledgments, and uplink media packets.
pub trait NativeTransport: Send + Sync {
    /// Returns static transport capability flags.
    fn capabilities(&self) -> TransportCapabilities;

    /// Returns the current connection lifecycle status.
    fn status(&self) -> ConnectionStatus;

    /// Returns the latest measured telemetry snapshot.
    fn telemetry(&self) -> TelemetrySnapshot;

    /// Receives the next inbound [`TransportEvent`], returning `None` once the session closes.
    fn recv_event(&self) -> BoxFuture<'_, Option<TransportEvent>>;

    /// Sends a Selkies control-plane text verb (for example `"kd,65,0"`, `"m,100,200,0,0"`,
    /// `"START_VIDEO"`, `"REQUEST_KEYFRAME"`). Large payloads are transparently gzip-wrapped
    /// when the session negotiated `_gz,1`.
    fn send_control(&self, text: String) -> BoxFuture<'_, Result<()>>;

    /// Sends a structured `SETTINGS,{json}` update to the server.
    fn send_settings(&self, settings: serde_json::Map<String, Value>) -> BoxFuture<'_, Result<()>>;

    /// Acknowledges a decoded video frame to drive server pacing and congestion control.
    fn send_frame_ack(&self, frame_id: u16, decode_ms: f32) -> BoxFuture<'_, Result<()>>;

    /// Sends one encoded microphone Opus packet upstream (`0x02` on WebSockets).
    fn send_mic_opus(&self, opus_packet: Bytes) -> BoxFuture<'_, Result<()>>;

    /// Sends one encoded webcam video frame upstream (`0x06` on WebSockets).
    fn send_webcam_frame(
        &self,
        codec_byte: u8,
        flags: u8,
        payload: Bytes,
    ) -> BoxFuture<'_, Result<()>>;

    /// Gracefully closes the transport session and stops all background tasks.
    fn close(&self) -> BoxFuture<'_, Result<()>>;
}

/// Factory helper opening a [`NativeTransport`] for `config`.
///
/// Currently routes [`TransportKind::WebSockets`] to [`crate::ws::WsTransport::connect`];
/// [`TransportKind::WebRtc`] returns [`crate::ClientCoreError::Unsupported`] until the
/// dedicated WebRTC/WebTransport client backend is plugged in.
pub async fn connect_transport(config: ClientConfig) -> Result<Box<dyn NativeTransport>> {
    match config.transport {
        TransportKind::WebSockets => {
            let ws = crate::ws::WsTransport::connect(config).await?;
            Ok(Box::new(ws))
        }
        TransportKind::WebRtc => Err(crate::ClientCoreError::Unsupported(
            "WebRTC native client transport is not enabled yet; use TransportKind::WebSockets"
                .to_owned(),
        )),
    }
}
