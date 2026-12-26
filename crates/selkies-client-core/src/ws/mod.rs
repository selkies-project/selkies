/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Selkies WebSockets transport backend implementing [`crate::transport::NativeTransport`].

use selkies_ui::contract::{ConnectionStatus, TelemetrySnapshot, TransportKind};

use crate::transport::{BoxFuture, NativeTransport, TransportCapabilities};
use crate::types::{ClientConfig, ClientCoreError, Result, TransportEvent};

/// Placeholder WebSockets transport handle replaced by the `ws-transport` lane.
pub struct WsTransport;

impl WsTransport {
    /// Connects to a Selkies WebSockets endpoint.
    pub async fn connect(_config: ClientConfig) -> Result<Self> {
        Err(ClientCoreError::Unsupported(
            "WsTransport::connect pending ws-transport lane".to_owned(),
        ))
    }
}

impl NativeTransport for WsTransport {
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            kind: TransportKind::WebSockets,
            supports_still_overlay: true,
            supports_striped_jpeg: true,
            supports_microphone_uplink: true,
            supports_webcam_uplink: true,
            supports_control_gzip: true,
        }
    }

    fn status(&self) -> ConnectionStatus {
        ConnectionStatus::Disconnected
    }

    fn telemetry(&self) -> TelemetrySnapshot {
        TelemetrySnapshot::default()
    }

    fn recv_event(&self) -> BoxFuture<'_, Option<TransportEvent>> {
        Box::pin(async { None })
    }

    fn send_control(&self, _text: String) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn send_settings(
        &self,
        _settings: serde_json::Map<String, serde_json::Value>,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn send_frame_ack(&self, _frame_id: u16, _decode_ms: f32) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn send_mic_opus(&self, _opus_packet: bytes::Bytes) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn send_webcam_frame(
        &self,
        _codec_byte: u8,
        _flags: u8,
        _payload: bytes::Bytes,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}
