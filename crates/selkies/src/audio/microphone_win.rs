/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The microphone uplink of one connection on Windows: the client's Opus packets into a
//! WASAPI render endpoint.
//!
//! There is no sound-server control plane to provision a virtual microphone with, and WASAPI
//! owns its devices directly: the uplink opens a `pcmflux::AudioPlayback` on the first packet
//! into the render endpoint the settings name (`audio_device_name`), or the system default
//! where they name none, and hands every packet to it — `write` for the WebSockets uplink's
//! bare Opus, `write_red` for the RED framing of the WebRTC uplink. A deployment that wants
//! host applications to record the forwarded voice points the setting at a virtual cable
//! endpoint; against the default endpoint the voice is simply heard on the host. The playback
//! decodes on the caller's thread and queues PCM for its own thread, never blocking the
//! transport; a write that fails tears the playback down so the next packet reopens a fresh
//! one. What the uplink does not decide is who may speak: the transport gates a viewer's
//! packets and tells the page `MICROPHONE_DISABLED`; the uplink only says, through
//! [`MicWrite::Refused`], when the settings lock the microphone off.

use std::sync::Arc;

use log::{debug, error, info};
use pcmflux::{AudioPlayback, AudioPlaybackSettings};

use super::AudioEngine;
use crate::settings::settings;

/// The playback the microphone packets go into: the render endpoint the settings name (the
/// system default where they name none) at the 24 kHz mono the client's encoder produces,
/// buffered 40 ms.
pub fn microphone_playback_settings() -> AudioPlaybackSettings {
    playback_settings(settings().audio_device_name())
}

/// `microphone_playback_settings` for one engine's configured device.
fn playback_settings(device_name: &str) -> AudioPlaybackSettings {
    AudioPlaybackSettings {
        device_name: (!device_name.is_empty()).then(|| device_name.to_string()),
        sample_rate: 24000,
        channels: 1,
        latency_ms: 40,
        ..AudioPlaybackSettings::default()
    }
}

/// What became of one microphone packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicWrite {
    /// Queued for playback.
    Written,
    /// The microphone is off for this session: the settings lock it off.
    Refused,
    /// Dropped for now: an empty packet, a playback that failed to start (retried on the
    /// next packet), or one that failed mid-stream and reopens on the next packet.
    Skipped,
}

/// One connection's microphone path on Windows.
pub struct MicrophoneUplink {
    engine: Arc<AudioEngine>,
    peer: String,
    playback: Option<Arc<AudioPlayback>>,
}

impl MicrophoneUplink {
    /// An uplink for the connection `peer` names in the log, forwarding into the endpoint the
    /// engine's device names.
    pub fn new(engine: Arc<AudioEngine>, peer: &str) -> Self {
        MicrophoneUplink {
            engine,
            peer: peer.to_string(),
            playback: None,
        }
    }

    /// Whether the settings let a microphone be forwarded at all: audio on, and the microphone
    /// not locked off. An unlocked default-off microphone is only the client's toggle, so a
    /// runtime enable needs no reconnect.
    pub fn enabled_by_settings() -> bool {
        let s = settings();
        let microphone = s.microphone_enabled();
        s.audio_enabled().on && (microphone.on || !microphone.locked)
    }

    /// Ready where the settings allow a microphone: WASAPI needs no control connection to
    /// open, and the playback itself opens on the first packet. False where the settings
    /// lock the microphone off.
    pub async fn open(&mut self) -> bool {
        if !Self::enabled_by_settings() {
            debug!(target: "audio", "Audio/microphone disabled in settings. Skipping microphone setup.");
            return false;
        }
        info!(target: "audio", "Sound server control ready for the microphone (wasapi).");
        true
    }

    /// Whether packets are refused: only a locked-off microphone refuses data, since an
    /// unlocked default-off is the client toggle and data means it is on.
    pub fn refused(&self) -> bool {
        !Self::enabled_by_settings()
    }

    /// Play one bare Opus packet.
    pub async fn write(&mut self, packet: &[u8]) -> MicWrite {
        self.deliver(packet, |playback| playback.write(packet))
            .await
    }

    /// Play one RFC 2198 RED frame whose primary block's RTP timestamp is `primary_ts`.
    pub async fn write_red(&mut self, packet: &[u8], primary_ts: i64) -> MicWrite {
        self.deliver(packet, |playback| playback.write_red(packet, primary_ts))
            .await
    }

    async fn deliver(
        &mut self,
        packet: &[u8],
        play: impl FnOnce(&AudioPlayback) -> Result<(), pcmflux::Error>,
    ) -> MicWrite {
        if self.refused() {
            return MicWrite::Refused;
        }
        if packet.is_empty() {
            return MicWrite::Skipped;
        }
        if self.playback.is_none() {
            // Published only after a successful start, so a failed one is retried on the next
            // packet.
            let playback = Arc::new(AudioPlayback::new());
            let (starting, settings) = (
                playback.clone(),
                playback_settings(self.engine.audio_device_name()),
            );
            match tokio::task::spawn_blocking(move || starting.start(&settings)).await {
                Ok(Ok(())) => self.playback = Some(playback),
                Ok(Err(e)) => {
                    error!(target: "audio", "Rust mic playback error: {e}");
                    return MicWrite::Skipped;
                }
                Err(e) => {
                    error!(target: "audio", "Rust mic playback error: {e}");
                    return MicWrite::Skipped;
                }
            }
        }
        let Some(playback) = self.playback.as_ref() else {
            return MicWrite::Skipped;
        };
        match play(playback) {
            Ok(()) => MicWrite::Written,
            Err(e) => {
                error!(target: "audio", "Rust mic playback error: {e}");
                // Torn down so the next packet reopens a fresh stream.
                if let Some(dead) = self.playback.take() {
                    let _ = tokio::task::spawn_blocking(move || dead.stop()).await;
                }
                MicWrite::Skipped
            }
        }
    }

    /// Release the uplink: join the playback off the runtime.
    pub async fn close(&mut self) {
        if let Some(playback) = self.playback.take() {
            match tokio::task::spawn_blocking(move || playback.stop()).await {
                Ok(()) => debug!(target: "audio", "Stopped Rust mic playback for {}.", self.peer),
                Err(e) => {
                    error!(target: "audio", "Error stopping Rust mic playback for {}: {e}", self.peer)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Framing;
    use crate::audio::install_test_settings;

    #[test]
    fn the_playback_settings_follow_the_configured_device() {
        install_test_settings();
        let s = microphone_playback_settings();
        assert_eq!((s.sample_rate, s.channels, s.latency_ms), (24000, 1, 40));
        assert!(s.validate().is_ok());
    }

    #[tokio::test]
    #[ignore = "requires a WASAPI render endpoint"]
    async fn the_uplink_plays_into_the_render_endpoint() {
        install_test_settings();
        let engine = AudioEngine::new(Framing::Headered);
        let mut uplink = MicrophoneUplink::new(engine, "test-peer");
        assert!(
            MicrophoneUplink::enabled_by_settings(),
            "the defaults leave the microphone to the client toggle"
        );
        assert!(uplink.open().await, "WASAPI needs no control connection");
        assert!(!uplink.refused());
        // A packet of Opus silence: decodable, so it reaches the queue.
        assert_eq!(uplink.write(&[0xfc, 0xff, 0xfe]).await, MicWrite::Written);
        assert_eq!(
            uplink.write(&[0x00]).await,
            MicWrite::Written,
            "an undecodable packet is dropped, not an error"
        );
        uplink.close().await;
    }
}
