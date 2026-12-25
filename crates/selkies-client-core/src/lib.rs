/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Native Selkies streaming client core.
//!
//! Phase 0 skeleton: owns the transport-agnostic session configuration and will house signaling,
//! WebRTC and WebSocket transport drivers, media pipeline integration, and input routing over
//! `selkies-rtc` and `selkies-ui`.

use serde::{Deserialize, Serialize};

pub use selkies_ui::contract::TransportKind;

/// Session configuration for connecting a native client to a Selkies server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientConfig {
    /// Target server endpoint URL.
    pub endpoint: String,
    /// Transport protocol used for the session.
    pub transport: TransportKind,
}

impl ClientConfig {
    /// Creates a client configuration for `endpoint` using the default WebRTC transport.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            transport: TransportKind::WebRtc,
        }
    }
}

/// Validates a client-supplied display identifier against the authoritative `selkies-rtc` rule.
pub fn valid_display_id(id: &str) -> bool {
    selkies_rtc::signaling::valid_display_id(id)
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
    fn valid_display_id_delegates_to_rtc_signaling_validator() {
        assert!(valid_display_id("primary"));
        assert!(valid_display_id("display2"));
        assert!(!valid_display_id(""));
        assert!(!valid_display_id("../escape"));
    }
}
