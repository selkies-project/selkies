/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The line kept beside a session: a WebSocket that says nothing. Of a program that is killed the
//! system closes the TCP connections and tells nobody of the QUIC ones, so by this one's end the
//! server knows to let go of the keys that were down (the server's `wt::line`).

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::task::JoinHandle;

use crate::types::ClientConfig;
use crate::ws::session::open_socket_as;

const ROUTE: &str = "/api/webtransport/line";
/// A line that stood for this long and broke is opened again after as long: the client may have
/// moved to another network with its session. One that breaks sooner has something against it.
const STOOD: Duration = Duration::from_secs(5);

/// Keeps the line until it is let go.
pub(super) struct Line(JoinHandle<()>);

impl Line {
    /// The line of the session that `ticket` opens, one the server has no route for being none.
    pub fn keep(config: &ClientConfig, ticket: &str) -> Line {
        let config = config.clone();
        let protocols = format!("selkies, selkies.line.{ticket}");
        Line(tokio::spawn(async move {
            loop {
                let mut line = match open_socket_as(&config, ROUTE, &protocols).await {
                    Ok((line, _)) => line,
                    Err(e) => {
                        log::debug!("no line beside the WebTransport session: {e}");
                        return;
                    }
                };
                let opened = Instant::now();
                // Reading answers the server's pings.
                while let Some(Ok(message)) = line.next().await {
                    if message.is_close() {
                        return;
                    }
                }
                if opened.elapsed() < STOOD {
                    return;
                }
                tokio::time::sleep(STOOD).await;
            }
        }))
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        self.0.abort();
    }
}
