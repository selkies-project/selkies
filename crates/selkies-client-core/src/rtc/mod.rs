/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! WebRTC: the picture and the sound over RTP, everything else on a data channel, as a [`Link`] of
//! the WebSockets session's messages.
//!
//! [`link`] registers on the server's signaling socket ([`signaling`]), answers its offer, and opens
//! once the server's input channel does. What comes is told to the session as the messages a
//! WebSocket would have brought ([`messages`]); the losses of the path, the jitter, and the rate the
//! server may send at are RTP's own business (`selkies-rtc`'s receivers: NACK, a key frame asked for
//! where a loss was not mended, and transport-wide feedback).

mod awaited;
pub mod messages;
mod motion;
pub mod signaling;

mod peer;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use selkies_rtc::ice::IceServer;
use selkies_rtc::ice::rtc_config::{ice_servers_from_uris, parse_rtc_config};
use tokio::sync::{mpsc, oneshot, watch};

use crate::http::SelkiesHttpClient;
use crate::link::Link;
use crate::types::{ClientConfig, ClientCoreError, Result};

/// How long a session may take from the hello to its open channel: a relay is tried within it.
const OPENING: Duration = Duration::from_secs(20);
/// How long the server has for its STUN and TURN servers.
const SERVERS: Duration = Duration::from_secs(3);
/// The messages that may wait each way.
const WAITING: usize = 1024;

/// The STUN and TURN servers the server names; none where it names none, which leaves the addresses
/// both ends have.
async fn ice_servers(http: Option<&SelkiesHttpClient>) -> Vec<IceServer> {
    let Some(http) = http else {
        return Vec::new();
    };
    let named = match tokio::time::timeout(SERVERS, http.rtc_config()).await {
        Ok(Ok(named)) => named,
        Ok(Err(e)) => {
            log::debug!("no STUN or TURN servers: {e}");
            return Vec::new();
        }
        Err(_) => return Vec::new(),
    };
    match parse_rtc_config(&named) {
        Ok(config) => ice_servers_from_uris(&config.stun_uris, &config.turn_uris),
        Err(e) => {
            log::warn!("the server's STUN and TURN servers are not read: {e}");
            Vec::new()
        }
    }
}

/// Open a WebRTC session with the server `config` names. [`ClientCoreError::Blocked`] says that the
/// server was reached and its offer answered, and that the media path did not open.
pub async fn link(config: &ClientConfig, http: Option<&SelkiesHttpClient>) -> Result<Link> {
    let mut key = [0u8; 16];
    aws_lc_rs::rand::fill(&mut key)
        .map_err(|_| ClientCoreError::Transport("no randomness".to_owned()))?;
    let key: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    let blocked = ClientCoreError::Blocked { leave: false };
    let answered = AtomicBool::new(false);
    let opening = async {
        let (servers, signaling) =
            tokio::join!(ice_servers(http), signaling::Signaling::open(config, &key));
        let (inbox, incoming) = mpsc::channel(WAITING);
        let (outbox, outgoing) = mpsc::channel(WAITING);
        let (silence, silent) = watch::channel(false);
        let (opened, open) = oneshot::channel();
        let ends = peer::Ends {
            inbox,
            outgoing,
            silence,
            opened: Some(opened),
        };
        let peer = peer::Peer::answer(config, signaling?, servers, ends).await?;
        tokio::spawn(peer.run());
        answered.store(true, Ordering::Relaxed);
        let failed = |_| ClientCoreError::Blocked { leave: false };
        open.await.map_err(failed)?;
        Ok(peer::ends(outbox, incoming, silent))
    };
    match tokio::time::timeout(OPENING, opening).await {
        Ok(opened) => opened,
        Err(_) if answered.load(Ordering::Relaxed) => Err(blocked),
        Err(_) => Err(ClientCoreError::Transport(
            "WebRTC did not open in time".to_owned(),
        )),
    }
}
