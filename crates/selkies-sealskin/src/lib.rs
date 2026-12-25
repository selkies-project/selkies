/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Sealskin connection profiles and session discovery protocol.
//!
//! Phase 0 skeleton: defines the serializable server profile model and will hold Sealskin
//! server catalog, authentication, and session launch integration for the native client.

use serde::{Deserialize, Serialize};

/// A saved Sealskin server profile that the native client can launch or connect to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerProfile {
    /// Human-readable name displayed in the launcher.
    pub name: String,
    /// Base URL of the Sealskin or Selkies server.
    pub url: String,
}

impl ServerProfile {
    /// Creates a new server profile with a display `name` and target `url`.
    pub fn new(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            url: url.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_profile_round_trips_through_json() {
        let profile = ServerProfile::new("Local", "https://localhost:8080");
        let json = serde_json::to_string(&profile).expect("serialize server profile");
        let parsed: ServerProfile =
            serde_json::from_str(&json).expect("deserialize server profile");
        assert_eq!(parsed, profile);
    }
}
