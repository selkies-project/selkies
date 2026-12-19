/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The USB redirection host interface, and the wire helpers the input channel uses to talk to it.
//!
//! A browser cannot hand raw USB devices to a Windows bus driver, so a companion application
//! owns the client side and the verbs travel the session's data socket like any other input.
//! The verbs are controller-only by authority (they are not in the viewer lists). A host is
//! installed by the platform that has a signed virtual bus driver; where none is installed, the
//! verbs answer that devices are unavailable rather than pretending a transfer succeeded.
//!
//! Transfers are bounded so one client cannot pin the input worker with a huge payload, and
//! device ids are checked before they are echoed back to a system action.

use std::sync::Arc;
use std::sync::OnceLock;

use base64::Engine;

/// The largest transfer the wire accepts, in bytes.
pub(crate) const MAX_TRANSFER_BYTES: usize = 16 * 1024;
/// The largest device id the wire accepts.
const MAX_ID_LEN: usize = 128;

/// A device the host can claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDevice {
    /// The id the client names in every other verb.
    pub id: String,
    /// The USB vendor id.
    pub vendor: u16,
    /// The USB product id.
    pub product: u16,
    /// A human-readable name for the companion app's picker.
    pub description: String,
}

/// The platform's device host, normally backed by a signed virtual bus driver.
pub trait UsbHost: Send + Sync {
    /// The devices currently available to this session.
    fn list(&self) -> Vec<UsbDevice>;
    /// Claim a device for this session; false when another session holds it.
    fn claim(&self, id: &str) -> bool;
    /// Release a device this session claimed.
    fn release(&self, id: &str) -> bool;
    /// Submit one transfer to an endpoint, with its response bytes.
    fn submit(&self, id: &str, endpoint: u8, data: &[u8]) -> Result<Vec<u8>, String>;
    /// Cancel transfers outstanding on an endpoint.
    fn cancel(&self, id: &str, endpoint: u8) -> bool;
}

static HOST: OnceLock<Arc<dyn UsbHost>> = OnceLock::new();

/// Install the host; a second install leaves the first in place.
pub fn install(host: Arc<dyn UsbHost>) {
    let _ = HOST.set(host);
}

/// The installed host, or `None` where this platform cannot redirect devices.
pub(crate) fn host() -> Option<&'static Arc<dyn UsbHost>> {
    HOST.get()
}

/// Whether an id is safe to echo back in a system action.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

/// Decode a transfer's payload, refusing one beyond the wire's bound.
pub(crate) fn decode(data: &str) -> Result<Vec<u8>, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("invalid transfer data: {e}"))?;
    if bytes.len() > MAX_TRANSFER_BYTES {
        return Err("transfer exceeds the wire's bound".to_string());
    }
    Ok(bytes)
}

/// Encode a transfer's response.
pub(crate) fn encode(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_accept_device_names_but_not_injected_actions() {
        assert!(valid_id("bus-1:2.0"));
        assert!(!valid_id(""));
        assert!(!valid_id("a,b"));
        assert!(!valid_id("a b"));
        assert!(!valid_id(&"x".repeat(MAX_ID_LEN + 1)));
    }

    #[test]
    fn transfers_round_trip_and_respect_the_bound() {
        let payload = vec![7u8; 64];
        let encoded = encode(&payload);
        assert_eq!(decode(&encoded).unwrap(), payload);
        assert!(decode(&encode(&vec![0u8; MAX_TRANSFER_BYTES + 1])).is_err());
        assert!(decode("not base64!").is_err());
    }
}
