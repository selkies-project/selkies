/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The line a client keeps beside its session: a WebSocket that says nothing.
//!
//! A client that is killed ends its session without a word. The system closes a TCP connection of
//! its own accord and nothing tells of a QUIC one, whose peer is silent just as it is through a
//! stall of the path: the session would wait out [`super::IDLE`] and keep the client's keys down
//! for as long. So a client opens a WebSocket on `/api/webtransport/line`, its ticket among the
//! subprotocols, and keeps it. Where that ends without a close the path is asked, and a session
//! that answers nothing either is cut ([`watch`]) as a WebSocket is whose client was killed, with
//! the same time to come back, from the moment the line ended.
//!
//! The line's end alone ends nothing, as a proxy may drop it or the client move to another
//! network, and the path's silence alone does not either. A client without a line is waited for as
//! QUIC waits.

use std::collections::VecDeque;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use log::debug;
use parking_lot::Mutex;
use tokio::sync::{Notify, watch};
use tokio_websockets::Message;

use super::WebTransport;
use crate::ws::now;
use crate::ws::upgrade::{UpgradeRejection, WebSocket, WebSocketUpgrade};

/// What stands ahead of the ticket in the subprotocol that names it.
const PROTOCOL: &str = "selkies.line.";
/// The subprotocol the server selects.
const SELECTED: &str = "selkies";
/// The largest message a line may bring: it has none to send.
const MESSAGE_MAX: usize = 1024;
/// How often a line is pinged, which keeps a proxy from dropping it as idle.
const BEAT: Duration = Duration::from_secs(30);
/// How long the path has to answer once the line ended, beside two round trips, and how often it is
/// asked meanwhile.
const ANSWERS_IN: Duration = Duration::from_millis(500);
const ASKED_EVERY: Duration = Duration::from_millis(100);
/// The sockets one session may hold: its line, and the next of a client that moved to another
/// network, whose last one ends only once somebody finds out.
const LINES_MAX: usize = 2;

/// The line of one session, as the session holds it.
#[derive(Debug, Default)]
pub struct Line {
    /// When one last ended without a close (`ws::now`).
    ended: watch::Sender<Option<f64>>,
    /// The same, once the session was cut for it.
    cut: OnceLock<f64>,
    /// What each socket that is the line now is told to go by, the oldest first.
    held: Mutex<VecDeque<Arc<Notify>>>,
}

impl Line {
    /// Take a socket in, the oldest going where there are too many: what it is told to go by.
    fn take(&self) -> Arc<Notify> {
        let goes = Arc::new(Notify::new());
        let mut held = self.held.lock();
        held.push_back(goes.clone());
        if held.len() > LINES_MAX
            && let Some(oldest) = held.pop_front()
        {
            oldest.notify_one();
        }
        goes
    }

    #[cfg(test)]
    pub fn ended(&self) -> Option<f64> {
        *self.ended.borrow()
    }

    /// When the client left, once the session was cut for the line's end.
    pub fn cut_at(&self) -> Option<f64> {
        self.cut.get().copied()
    }
}

/// `GET /api/webtransport/line`: the line of the session whose ticket it names, 403 where none is.
pub async fn open(
    State(wt): State<Arc<WebTransport>>,
    parts: Parts,
    upgrade: Result<WebSocketUpgrade, UpgradeRejection>,
) -> Response {
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    let line = parts
        .headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|offered| offered.to_str().ok())
        .flat_map(|offered| offered.split(','))
        .find_map(|protocol| protocol.trim().strip_prefix(PROTOCOL))
        .and_then(|ticket| wt.tickets.line(ticket));
    let Some(line) = line else {
        return (StatusCode::FORBIDDEN, "No session of this ticket").into_response();
    };
    upgrade
        .protocols([SELECTED])
        .max_message_size(MESSAGE_MAX)
        .on_upgrade(move |socket| hold(socket, line))
}

/// Keep `socket` until its session is over or holds newer ones enough, and tell the session if it
/// ends first.
async fn hold(mut socket: WebSocket, line: Weak<Line>) {
    let held = line
        .upgrade()
        .map(|line| (line.ended.subscribe(), line.take()));
    let Some((mut session, goes)) = held else {
        return;
    };
    kept(&mut socket, &line, &mut session, &goes).await;
    if let Some(line) = line.upgrade() {
        line.held.lock().retain(|held| !Arc::ptr_eq(held, &goes));
    }
}

/// [`hold`]'s waiting.
async fn kept(
    socket: &mut WebSocket,
    line: &Weak<Line>,
    session: &mut watch::Receiver<Option<f64>>,
    goes: &Notify,
) {
    let mut beat = tokio::time::interval(BEAT);
    let mut answered = true;
    loop {
        tokio::select! {
            got = socket.next() => match got {
                Some(Ok(message)) if message.is_close() => return,
                Some(Ok(_)) => answered = true,
                Some(Err(_)) | None => {
                    if let Some(line) = line.upgrade() {
                        line.ended.send_replace(Some(now()));
                    }
                    return;
                }
            },
            // Another line of the session's may have ended; the session itself is over once nobody
            // holds the sender.
            changed = session.changed() => if changed.is_err() {
                let _ = tokio::time::timeout(ANSWERS_IN, socket.close()).await;
                return;
            },
            () = goes.notified() => {
                let _ = tokio::time::timeout(ANSWERS_IN, socket.close()).await;
                return;
            }
            _ = beat.tick() => {
                // A line cut without a word says nothing of the session.
                if !std::mem::take(&mut answered) {
                    return;
                }
                let ping = socket.send(Message::ping(Bytes::new()));
                if !matches!(tokio::time::timeout(BEAT, ping).await, Ok(Ok(()))) {
                    return;
                }
            }
        }
    }
}

/// Each time a line of the session on `conn` ends, ask the path with `ping`; end the connection
/// where nothing comes of it.
pub async fn watch(conn: quinn::Connection, line: Arc<Line>, ping: Bytes) {
    let mut ends = line.ended.subscribe();
    // One that ended before the session opened counts too.
    ends.mark_changed();
    while ends.changed().await.is_ok() {
        let Some(ended) = *ends.borrow_and_update() else {
            continue;
        };
        if !answers(&conn, &ping).await {
            debug!(target: "ws", "The client of {} is gone: its line ended and its path is silent.", conn.remote_address());
            let _ = line.cut.set(ended);
            conn.close(super::NO_ERROR, b"");
            return;
        }
    }
}

/// Whether anything comes from the peer now. What was on its way as the line ended still arrives,
/// so only what comes once that had its time counts for it.
async fn answers(conn: &quinn::Connection, ping: &Bytes) -> bool {
    let time = ANSWERS_IN + 2 * conn.rtt();
    let asked = Instant::now();
    let (mut heard, mut count) = (asked, conn.stats().udp_rx.datagrams);
    loop {
        let _ = conn.send_datagram(ping.clone());
        tokio::time::sleep(ASKED_EVERY).await;
        let came = conn.stats().udp_rx.datagrams;
        if came != count {
            count = came;
            heard = Instant::now();
            if asked.elapsed() >= time {
                return true;
            }
        } else if heard.elapsed() >= time {
            return false;
        }
    }
}
