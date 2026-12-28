/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Transport-agnostic native Selkies streaming client core.
//!
//! Houses the [`transport::NativeTransport`] abstraction, the Selkies session ([`ws`])
//! over a WebSocket, a WebTransport session ([`wt`]) or a WebRTC peer connection ([`rtc`]), the
//! [`carrier`] that follows the server between them, TLS trust by the system's roots or by the
//! user's own word ([`tls`]), cross-platform hardware and
//! software video decoding + still-screen compositing ([`decode`]), Opus audio playback and
//! microphone encoding ([`audio`]), the pictures of a camera ([`camera`]),
//! input/grab/gamepad/clipboard state machines ([`input`]), the displays of a session
//! ([`monitors`]) and the connection of each beside the primary ([`display`]), and authenticated Selkies REST APIs ([`http`]).

mod address;
pub mod audio;
pub mod camera;
pub mod carrier;
pub mod chop;
pub mod decode;
pub mod display;
pub mod http;
pub mod input;
pub mod link;
pub mod monitors;
pub mod picture;
pub mod reach;
mod room;
pub mod rtc;
pub mod seamless;
pub mod stills;
pub mod tls;
pub mod transport;
pub mod types;
pub mod ws;
pub mod wt;

pub use selkies_ui::contract::TransportKind;
pub use transport::{NativeTransport, TransportCapabilities, connect_transport};
pub use types::{
    AudioPacket, AuthConfig, ClientConfig, ClientCoreError, Counted, DisplayPosition,
    EncodedJpegStripe, EncodedVideoFrame, InUse, MemoryPinStore, PathPacingHint, Result,
    StillTileUpdate, TlsPinStore, TlsPolicy, TransportChoice, TransportEvent, UntrustedCertificate,
    VideoCodec, Wire,
};

/// Validates a client-supplied display identifier against the Selkies display-ID rule
/// (`1..=32` ASCII alphanumeric, `-`, or `_` bytes, matching `selkies-rtc::signaling`).
#[must_use]
pub fn valid_display_id(id: &str) -> bool {
    id != "__agent__"
        && (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_config_round_trips_through_json() {
        let config = ClientConfig::new("https://localhost:8080");
        let json = serde_json::to_string(&config).expect("serialize client config");
        let parsed: ClientConfig = serde_json::from_str(&json).expect("deserialize client config");
        assert_eq!(parsed, config);
    }

    #[test]
    fn valid_display_id_matches_selkies_wire_rule() {
        assert!(valid_display_id("primary"));
        assert!(valid_display_id("display2"));
        assert!(valid_display_id("display_2-main"));
        assert!(!valid_display_id(""));
        assert!(!valid_display_id("__agent__"));
        assert!(!valid_display_id("../escape"));
        assert!(!valid_display_id("a".repeat(33).as_str()));
    }
}
