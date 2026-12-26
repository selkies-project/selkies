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
//! and hands every packet to it, `write` for the WebSockets uplink's bare Opus, `write_red` for
//! the RED framing of the WebRTC uplink. Where it plays is `pcmflux::microphone_endpoint`'s to
//! say: a virtual cable, whose other end host applications record, else the default endpoint,
//! where the voice is simply heard on the host, and never the endpoint that is recorded for the
//! clients, which would send everyone the voice back. Without another one the uplink refuses the
//! microphone and says so once. The playback
//! decodes on the caller's thread and queues PCM for its own thread, never blocking the
//! transport; a write that fails tears the playback down so the next packet reopens a fresh
//! one. What the uplink does not decide is who may speak: the transport gates a viewer's
//! packets and tells the page `MICROPHONE_DISABLED`; the uplink only says, through
//! [`MicWrite::Refused`], when the settings lock the microphone off or it has nowhere to go.

use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use pcmflux::{AudioPlayback, AudioPlaybackSettings};

use super::AudioEngine;
use crate::settings::settings;

/// The playback the microphone packets go into: the default render endpoint, for an uplink to name
/// another, at the 24 kHz mono the client's encoder produces, buffered 40 ms.
pub fn microphone_playback_settings() -> AudioPlaybackSettings {
    AudioPlaybackSettings {
        device_name: None,
        sample_rate: 24000,
        channels: 1,
        latency_ms: 40,
        ..AudioPlaybackSettings::default()
    }
}

/// How long after a playback that did not start or that failed the next packet opens another. There
/// are fifty a second, and a host without a sound device refuses each.
const RETRY: Duration = Duration::from_secs(2);

/// Why a playback did not start.
enum NoPlayback {
    /// The only endpoint is the one that is recorded.
    Echo,
    /// It failed, and may not the next time.
    Failed(String),
}

/// Start `playback` beside a capture of `channels` that records `captured`.
fn start(playback: &AudioPlayback, captured: &str, channels: i32) -> Result<(), NoPlayback> {
    let captured = (!captured.is_empty()).then_some(captured);
    let endpoint = pcmflux::microphone_endpoint(captured, channels)
        .map_err(|e| NoPlayback::Failed(e.to_string()))?
        .ok_or(NoPlayback::Echo)?;
    playback
        .start(&AudioPlaybackSettings {
            device_name: Some(endpoint),
            ..microphone_playback_settings()
        })
        .map_err(|e| NoPlayback::Failed(e.to_string()))
}

/// What became of one microphone packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicWrite {
    /// Queued for playback.
    Written,
    /// The microphone is off for this session: the settings lock it off, or it has nowhere to go.
    Refused,
    /// Dropped for now: an empty packet, or a playback that failed to start or mid-stream, which
    /// a packet opens again after a moment.
    Skipped,
}

/// One connection's microphone path on Windows.
pub struct MicrophoneUplink {
    engine: Arc<AudioEngine>,
    peer: String,
    playback: Option<Arc<AudioPlayback>>,
    retry_at: Option<Instant>,
    /// The only endpoint is the one that is recorded.
    echoes: bool,
}

impl MicrophoneUplink {
    /// An uplink for the connection `peer` names in the log, forwarding into the endpoint the
    /// engine's device names.
    pub fn new(engine: Arc<AudioEngine>, peer: &str) -> Self {
        MicrophoneUplink {
            engine,
            peer: peer.to_string(),
            playback: None,
            retry_at: None,
            echoes: false,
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

    /// Whether packets are refused: a locked-off microphone refuses data, where an unlocked
    /// default-off is the client toggle and data means it is on, and so does one that would only
    /// come back to the clients.
    pub fn refused(&self) -> bool {
        self.echoes || !Self::enabled_by_settings()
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
            if self.retry_at.is_some_and(|at| Instant::now() < at) {
                return MicWrite::Skipped;
            }
            // Published only after a successful start, so a failed one is tried again.
            let playback = Arc::new(AudioPlayback::new());
            let (starting, captured, channels) = (
                playback.clone(),
                self.engine.audio_device_name().to_string(),
                super::capture_channels(),
            );
            let started =
                tokio::task::spawn_blocking(move || start(&starting, &captured, channels)).await;
            match started.unwrap_or_else(|e| Err(NoPlayback::Failed(e.to_string()))) {
                Ok(()) => self.playback = Some(playback),
                Err(NoPlayback::Echo) => {
                    warn!(target: "audio",
                        "The microphone of {} is off: this host has no playback device but the one that is recorded, \
                         so everyone who listens would hear the voice come back. Install a virtual cable, such as \
                         VB-CABLE, or make another device the default.",
                        self.peer);
                    self.echoes = true;
                    return MicWrite::Refused;
                }
                Err(NoPlayback::Failed(e)) => {
                    error!(target: "audio", "Rust mic playback error: {e}");
                    self.retry_at = Some(Instant::now() + RETRY);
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
                self.retry_at = Some(Instant::now() + RETRY);
                // Torn down, for a later packet to open a fresh stream.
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

    /// A device nobody has is asked for once and not with every packet.
    #[tokio::test]
    async fn a_playback_that_does_not_start_is_left_alone_for_a_moment() {
        install_test_settings();
        let engine = AudioEngine::new(Framing::Headered);
        let mut uplink = MicrophoneUplink::new(engine, "test-peer");
        uplink.retry_at = Some(Instant::now() + RETRY);
        assert_eq!(uplink.write(&[0xfc, 0xff, 0xfe]).await, MicWrite::Skipped);
        assert!(uplink.playback.is_none(), "not opened");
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
