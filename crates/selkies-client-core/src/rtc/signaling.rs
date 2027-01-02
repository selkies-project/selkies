/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The signaling socket of a WebRTC session: a hello, the session's start, and the descriptions and
//! candidates of both ends in lines behind the peer's id. The server offers and the client answers.
//!
//! A socket that is cut while the media run on is opened again with the same key, for which the server
//! holds the session a few seconds.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use selkies_ui::contract::SessionRole;
use serde_json::{Value, json};
use tokio_websockets::Message;

use crate::decode::Abilities;
use crate::link::Socket;
use crate::types::{AuthConfig, ClientConfig, ClientCoreError, Result};
use crate::ws::session::{Ending, MOST_PINGS, open_socket};

/// Where the signaling socket is, beside the session's other routes.
const ROUTE: &str = "/api/webrtc/signaling";
/// How long the server holds a session whose socket was cut.
const HELD: Duration = Duration::from_secs(3);
/// The code a hello is refused with.
const REFUSED: u16 = 4000;
/// How long the server has for each step up to its offer.
const STEP: Duration = Duration::from_secs(8);
/// How soon a server whose own peer is not there yet is asked again, the longest and the first time:
/// one that has just gone over to WebRTC has it a moment later.
const NOT_YET: Duration = Duration::from_millis(500);
const NOT_YET_FIRST: Duration = Duration::from_millis(50);

/// What the server says once the session is under way.
#[derive(Debug, PartialEq)]
pub enum Signal {
    Offer(String),
    /// A candidate, none for the end of them.
    Candidate(Option<String>),
    Error(String),
}

pub struct Signaling {
    socket: Socket,
    hello: String,
    /// The server's id, which stands ahead of each line to it.
    peer: String,
}

fn broken(what: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Transport(format!("signaling: {what}"))
}

/// The hello's metadata, as a page sends it.
fn hello(config: &ClientConfig, key: &str) -> String {
    let query = url::Url::parse(config.endpoint.trim()).ok();
    let asked = |name: &str| {
        let mut pairs = query.as_ref()?.query_pairs();
        pairs
            .find(|(k, _)| k == name)
            .map(|(_, value)| value.into_owned())
    };
    let strict = config.watches();
    let viewer = strict || config.only_watches.load(Ordering::Relaxed);
    let role = if viewer {
        SessionRole::Viewer
    } else {
        SessionRole::Controller
    };
    let slot = asked("slot").and_then(|slot| slot.parse::<u8>().ok());
    let token = match &config.auth {
        AuthConfig::Token { token } => Some(token.as_str()),
        _ => None,
    };
    let position = config.display_position.unwrap_or_default();
    let ours = Abilities::ours();
    let meta = json!({
        "client_type": if role == SessionRole::Viewer { "viewer" } else { "controller" },
        // The controller is the first player, and who only watches is none.
        "client_slot": slot.map_or(if viewer { -1 } else { 1 }, i16::from),
        "client_strict_viewer": strict && slot.is_none(),
        "client_token": token,
        "display_id": config.display_id,
        "display_position": position.as_str(),
        "client_tab_id": config.client_id,
        "client_browser_id": config.device_id,
        "resume_key": key,
        "page_size": [config.initial_width, config.initial_height],
        "fullcolor_codecs": ours.full_color_codecs(),
        "tenbit_codecs": ours.ten_bit_formats(),
    });
    format!("HELLO client {meta}")
}

/// One line of the server's behind its peer id; `None` for one that says nothing here.
fn signal(line: &str) -> Option<Signal> {
    if let Some(error) = line.strip_prefix("ERROR") {
        return Some(Signal::Error(error.trim().to_owned()));
    }
    let (_, body) = line.split_once(' ')?;
    let body: Value = serde_json::from_str(body).ok()?;
    if let Some(sdp) = body.get("sdp") {
        let offers = sdp.get("type").and_then(Value::as_str) == Some("offer");
        let text = sdp.get("sdp").and_then(Value::as_str).filter(|_| offers)?;
        return Some(Signal::Offer(text.to_owned()));
    }
    let candidate = body.get("ice")?.get("candidate")?.as_str()?.trim();
    let candidate = candidate.strip_prefix("candidate:").unwrap_or(candidate);
    Some(Signal::Candidate(
        (!candidate.is_empty()).then(|| candidate.to_owned()),
    ))
}

impl Signaling {
    async fn register(config: &ClientConfig, hello: &str) -> Result<(Signaling, String)> {
        let mut signaling = Signaling {
            socket: open_socket(config, ROUTE).await?.0,
            hello: hello.to_owned(),
            peer: String::new(),
        };
        signaling.say(hello.to_owned()).await?;
        let answer = signaling.line().await?;
        Ok((signaling, answer))
    }

    /// Register, and have the server start a session.
    pub async fn open(config: &ClientConfig, key: &str) -> Result<Signaling> {
        let (mut signaling, answer) = Self::register(config, &hello(config, key)).await?;
        if answer != "HELLO" {
            return Err(ClientCoreError::Auth(format!(
                "the server refused: {answer}"
            )));
        }
        let started = async {
            let mut wait = NOT_YET_FIRST;
            loop {
                signaling.say("SESSION server".to_owned()).await?;
                let answer = signaling.line().await?;
                if let Some(peer) = answer.strip_prefix("SESSION_OK") {
                    peer.trim().clone_into(&mut signaling.peer);
                    return Ok(());
                }
                if !answer.contains("not found") {
                    return Err(broken(answer));
                }
                tokio::time::sleep(wait).await;
                wait = (2 * wait).min(NOT_YET);
            }
        };
        tokio::time::timeout(STEP, started)
            .await
            .map_err(|_| broken("no session in time"))??;
        Ok(signaling)
    }

    /// Open the socket again for the session it was cut from, for as long as the server holds that;
    /// `None` where it does no longer.
    pub async fn resume(self, config: ClientConfig) -> Option<Signaling> {
        let resuming = async {
            loop {
                match Self::register(&config, &self.hello).await {
                    Ok((mut signaling, answer)) => {
                        answer
                            .strip_prefix("RESUMED ")?
                            .trim()
                            .clone_into(&mut signaling.peer);
                        return Some(signaling);
                    }
                    Err(ClientCoreError::Transport(_)) => tokio::time::sleep(NOT_YET).await,
                    Err(_) => return None,
                }
            }
        };
        tokio::time::timeout(HELD, resuming).await.ok()?
    }

    async fn say(&mut self, line: String) -> Result<()> {
        self.socket.send(Message::text(line)).await.map_err(broken)
    }

    /// The next line, within the time of a step.
    async fn line(&mut self) -> Result<String> {
        let reading = async {
            while let Some(message) = self.socket.next().await {
                let message = message.map_err(broken)?;
                if let Some(text) = message.as_text() {
                    return Ok(text.to_owned());
                }
                if let Some((code, reason)) = message.as_close() {
                    let ending = Ending::Closed {
                        code: code.into(),
                        reason: reason.to_owned(),
                    };
                    // A server that is changing its mode closes too, and is there again soon.
                    let refused = u16::from(code) == REFUSED;
                    return Err(match ending.for_good() {
                        Some(why) => ClientCoreError::Auth(why),
                        None if refused => ClientCoreError::Auth(reason.to_owned()),
                        None => broken(format!("closed: {reason}")),
                    });
                }
            }
            Err(broken("the server closed the socket"))
        };
        tokio::time::timeout(STEP, reading)
            .await
            .map_err(|_| broken("no answer in time"))?
    }

    /// The next signal; how the socket ended once it has. Safe to drop and call again.
    pub async fn next(&mut self) -> std::result::Result<Signal, Ending> {
        // The answer to each ping is queued without a limit where the server does not read.
        let (mut pings, mut since) = (0, Instant::now());
        while let Some(message) = self.socket.next().await {
            let Ok(message) = message else { break };
            if message.is_ping() {
                if since.elapsed() > Duration::from_secs(1) {
                    (pings, since) = (0, Instant::now());
                }
                pings += 1;
                if pings > MOST_PINGS {
                    break;
                }
            }
            if let Some((code, reason)) = message.as_close() {
                return Err(Ending::Closed {
                    code: code.into(),
                    reason: reason.to_owned(),
                });
            }
            if let Some(signal) = message.as_text().and_then(signal) {
                return Ok(signal);
            }
        }
        Err(Ending::Broken)
    }

    pub async fn answer(&mut self, sdp: &str) -> Result<()> {
        let body = json!({"sdp": {"type": "answer", "sdp": sdp}});
        self.say(format!("{} {body}", self.peer)).await
    }

    pub async fn candidate(&mut self, candidate: &str) -> Result<()> {
        let ice = json!({"candidate": format!("candidate:{candidate}"), "sdpMid": "0", "sdpMLineIndex": 0});
        self.say(format!("{} {}", self.peer, json!({ "ice": ice })))
            .await
    }

    pub async fn close(&mut self) {
        let _ = self.socket.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_an_offer_a_candidate_or_nothing() {
        let offer = json!({"sdp": {"type": "offer", "sdp": "v=0"}});
        assert_eq!(
            signal(&format!("1 {offer}")),
            Some(Signal::Offer("v=0".into()))
        );
        let answer = json!({"sdp": {"type": "answer", "sdp": "v=0"}});
        assert_eq!(signal(&format!("1 {answer}")), None, "the server offers");
        let ice = json!({"ice": {"candidate": "candidate:1 1 udp 1 10.0.0.1 9 typ host"}});
        let named = Signal::Candidate(Some("1 1 udp 1 10.0.0.1 9 typ host".into()));
        assert_eq!(signal(&format!("1 {ice}")), Some(named));
        let end = json!({"ice": {"candidate": ""}});
        assert_eq!(signal(&format!("1 {end}")), Some(Signal::Candidate(None)));
        assert_eq!(
            signal("ERROR no such peer"),
            Some(Signal::Error("no such peer".into()))
        );
        for nonsense in ["", "1", "1 {", "1 []", "1 {\"ice\":5}", "HELLO"] {
            assert_eq!(signal(nonsense), None, "{nonsense}");
        }
    }

    #[test]
    fn the_hello_says_who_comes_and_for_what() {
        let mut config = ClientConfig::new("https://desk.example/?role=viewer&slot=2");
        config.client_id = "me".to_owned();
        let hello = hello(&config, "key");
        let meta: Value = serde_json::from_str(hello.trim_start_matches("HELLO client ")).unwrap();
        assert_eq!(
            (&meta["client_type"], &meta["client_slot"]),
            (&json!("viewer"), &json!(2))
        );
        assert_eq!(
            (&meta["client_tab_id"], &meta["resume_key"]),
            (&json!("me"), &json!("key"))
        );
        assert_eq!(meta["client_strict_viewer"], json!(false), "a player");
        for (endpoint, slot) in [
            ("https://desk.example", 1),
            ("https://desk.example/?role=viewer", -1),
        ] {
            let hello = super::hello(&ClientConfig::new(endpoint), "key");
            let meta: Value =
                serde_json::from_str(hello.trim_start_matches("HELLO client ")).unwrap();
            assert_eq!(meta["client_slot"], json!(slot), "{endpoint}");
        }
    }

    #[test]
    fn a_client_told_to_watch_asks_for_no_more_as_it_comes_back() {
        let mut config = ClientConfig::new("https://desk.example");
        config.device_id = "mine".to_owned();
        config.only_watches.store(true, Ordering::Relaxed);
        let hello = hello(&config, "key");
        let meta: Value = serde_json::from_str(hello.trim_start_matches("HELLO client ")).unwrap();
        assert_eq!(
            (&meta["client_type"], &meta["client_slot"]),
            (&json!("viewer"), &json!(-1))
        );
        assert_eq!(meta["client_browser_id"], json!("mine"));
        assert_eq!(
            meta["client_strict_viewer"],
            json!(false),
            "no view-only link, which a server may have turned off"
        );
    }
}
