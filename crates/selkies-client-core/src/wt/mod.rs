/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! WebTransport: the messages of a WebSockets session over QUIC, where a lost packet holds up the
//! frame it was part of rather than everything sent after it.
//!
//! [`offer`] asks the server on its own HTTP address, as the page does, for the UDP port, a one-time
//! ticket, and the hashes of the certificate it will present there. That certificate is trusted for
//! being named by the answer and for nothing else, so the answer has to have come over a connection
//! whose own certificate was verified or pinned ([`can_ask`]). [`Session::open`] connects, and
//! [`Session::begin`] makes a [`Link`] of it. [`line`] is what the server learns by that this program
//! was killed.

pub mod session;

mod line;
mod reader;
#[cfg(test)]
#[path = "tests.rs"]
mod session_tests;

use std::time::Duration;

use serde::Deserialize;
use url::{Host, Url};

use crate::http::SelkiesHttpClient;
use crate::link::Link;
use crate::types::{ClientConfig, Result};
pub use session::Session;

/// How long the server has for its offer.
const OFFER: Duration = Duration::from_secs(3);
/// How long a session may take to open once offered. Up to twice as long where the offer was long in
/// coming, as a handshake that lost a packet takes more round trips.
const PATIENCE: Duration = Duration::from_millis(1500);

/// What `POST /api/webtransport` answers.
#[derive(Clone, Debug, Deserialize)]
pub struct Offer {
    /// The UDP port, none for the one the request went to.
    #[serde(default)]
    pub port: Option<u16>,
    /// SHA-256 hashes, in hex, of the certificates the server may present.
    #[serde(default)]
    pub hashes: Vec<String>,
    /// The one-time path that stands for this client.
    pub ticket: String,
}

/// What became of asking for a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Opened,
    /// The server offers none, or this address cannot be asked for one.
    None,
    /// The server made its offer and nothing came of it: the network carries no UDP.
    Blocked,
    /// The server was not reached at all.
    Unreached,
}

/// Whether an address may be asked for a session: over TLS, or on this machine. The hashes of an
/// answer that anyone on the way could have written would vouch for anyone's certificate.
pub fn can_ask(endpoint: &str) -> bool {
    let Ok(url) = Url::parse(endpoint.trim()) else {
        return false;
    };
    let local = match url.host() {
        Some(Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    matches!(url.scheme(), "https" | "wss") || local
}

/// Ask the server of `http` for a session: `None` where it has none for this client.
pub async fn offer(http: &SelkiesHttpClient, config: &ClientConfig) -> Result<Option<Offer>> {
    let url = Url::parse(config.endpoint.trim()).ok();
    let query: Vec<_> = url.iter().flat_map(Url::query_pairs).collect();
    let named = query.iter().map(|(name, value)| (&**name, &**value));
    let mut asked: Vec<(&str, &str)> = ["role", "slot"]
        .iter()
        .filter_map(|wanted| named.clone().find(|(name, _)| name == wanted))
        .collect();
    asked.extend(config.introduction());
    let answer = http.webtransport_offer(&asked).await?;
    // 204: nothing to offer.
    Ok(serde_json::from_slice::<Offer>(&answer)
        .ok()
        .filter(|offer| !offer.ticket.is_empty() && !offer.hashes.is_empty()))
}

/// Ask for a session and open it; with `trial`, only where its path has shown that it carries what is
/// sent on it. The server knows nothing of a client until [`Session::begin`].
pub async fn open(
    http: &SelkiesHttpClient,
    config: &ClientConfig,
    trial: bool,
) -> (Option<Session>, Outcome) {
    let endpoint = &config.endpoint;
    if !can_ask(endpoint) {
        return (None, Outcome::None);
    }
    let asked = std::time::Instant::now();
    let offer = match tokio::time::timeout(OFFER, offer(http, config)).await {
        Ok(Ok(Some(offer))) => offer,
        // The server answered, and not with a session.
        Ok(
            Ok(None) | Err(crate::ClientCoreError::Auth(_) | crate::ClientCoreError::NotFound(_)),
        ) => return (None, Outcome::None),
        Ok(Err(e)) => {
            log::debug!("no WebTransport offer: {e}");
            let refused = match &e {
                crate::ClientCoreError::Refused { status, .. } => (400..500).contains(status),
                crate::ClientCoreError::Http(text) => text.starts_with("HTTP 4"),
                _ => false,
            };
            let outcome = if refused {
                Outcome::None
            } else {
                Outcome::Unreached
            };
            return (None, outcome);
        }
        Err(_) => return (None, Outcome::Unreached),
    };
    let patience = PATIENCE + (asked.elapsed() * 6).min(PATIENCE);
    let line = line::Line::keep(config, &offer.ticket);
    let session = match tokio::time::timeout(
        patience,
        Session::open(http.base_url(), http.reach(), &offer),
    )
    .await
    {
        Ok(Ok(session)) => session.with(line),
        Ok(Err(e)) => {
            log::debug!("no WebTransport session: {e}");
            return (None, Outcome::Blocked);
        }
        Err(_) => return (None, Outcome::Blocked),
    };
    if trial && !session.holds().await {
        session.cut().await;
        return (None, Outcome::Blocked);
    }
    (Some(session), Outcome::Opened)
}

/// Ask for a session and make a link of it.
pub async fn link(http: &SelkiesHttpClient, config: &ClientConfig) -> (Option<Link>, Outcome) {
    let (session, outcome) = open(http, config, false).await;
    let Some(session) = session else {
        return (None, outcome);
    };
    match session.begin().await {
        Ok(link) => (Some(link), outcome),
        Err(e) => {
            log::debug!("the WebTransport session did not begin: {e}");
            (None, Outcome::Blocked)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_verified_or_a_local_address_is_asked() {
        for (endpoint, may) in [
            ("https://desk.example", true),
            ("wss://10.0.0.5:3001/api/websockets", true),
            ("http://localhost:8080", true),
            ("http://127.0.0.1:8080", true),
            ("http://[::1]:8080", true),
            ("http://10.0.0.5:8080", false),
            ("ws://desk.example", false),
            ("http://localhost.example", false),
            ("nonsense", false),
        ] {
            assert_eq!(can_ask(endpoint), may, "{endpoint}");
        }
    }
}
