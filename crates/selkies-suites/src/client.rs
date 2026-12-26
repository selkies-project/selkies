/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A page on the data WebSocket, speaking the wire protocol by hand.
//!
//! The server streams to an attached display for as long as the session lives, and a client that
//! stops reading stops answering pings with it, so the connection would die mid-test rather than
//! where the test is looking. One task therefore owns the socket from the handshake on: it reads
//! everything, keeps every text message and the head of every binary one with its arrival time,
//! and sends what the test hands it. The test waits on what was kept.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_websockets::{ClientBuilder, Limits, Message};

use crate::Server;
use crate::server::PageSender;

/// How long the server is given to accept the socket and send its first message.
const HELLO: Duration = Duration::from_secs(10);

/// A binary message as it arrived: when, its first twelve bytes (a video message's header), and
/// its length.
#[derive(Clone, Copy)]
pub struct Binary {
    pub at: Instant,
    pub head: [u8; 12],
    pub len: usize,
}

impl Binary {
    /// The frame id a video message carries, `None` for any other binary message.
    pub fn video_frame_id(&self) -> Option<u16> {
        (self.len >= 4 && matches!(self.head[0], 0x03 | 0x04))
            .then(|| u16::from_be_bytes([self.head[2], self.head[3]]))
    }

    /// Whether this is a full-frame video message, whose header names its codec, whether it
    /// decodes alone, and the frame it predicts from.
    pub fn is_full_frame(&self) -> bool {
        self.len > 12 && self.head[0] == 0x04
    }

    /// The wire id of a full frame's codec.
    pub fn codec(&self) -> u8 {
        self.head[1] >> 4
    }

    /// Whether a full frame decodes alone.
    pub fn is_key(&self) -> bool {
        self.head[1] & 0x0f == 0x01
    }

    /// The id of the frame a full frame predicts from; its own id where it names none.
    pub fn reference(&self) -> u16 {
        u16::from_be_bytes([self.head[10], self.head[11]])
    }
}

/// What the socket delivered so far.
#[derive(Default)]
struct Inbox {
    texts: Vec<String>,
    binaries: Vec<Binary>,
    /// Whole binary payloads, kept once [`Client::keep_payloads`] asks for them.
    payloads: Option<Vec<Vec<u8>>>,
    closed: bool,
}

/// A connected page.
pub struct Client {
    outgoing: PageSender,
    inbox: Arc<Mutex<Inbox>>,
    arrived: Arc<Notify>,
    pump: JoinHandle<()>,
}

impl Client {
    /// Connect to `server`'s data WebSocket with `query` (`?role=viewer`, or nothing) and wait
    /// for the server's first message.
    ///
    /// # Panics
    ///
    /// When the socket is refused or the server sends nothing within ten seconds; the message
    /// carries the server's log.
    pub async fn connect(server: &Server, query: &str) -> Client {
        Client::connect_at(server, &server.websocket(query)).await
    }

    /// Connect to `uri`, a way to `server`'s data WebSocket other than its own port (a relay in
    /// front of it), and wait for the server's first message.
    ///
    /// # Panics
    ///
    /// As [`Client::connect`].
    pub async fn connect_at(server: &Server, uri: &str) -> Client {
        let uri = uri.to_owned();
        let mut turn = server.page_turn().await;
        let connecting = async {
            ClientBuilder::new()
                .uri(&uri)
                .expect("a WebSocket address")
                .limits(Limits::unlimited())
                .connect()
                .await
        };
        let mut socket = match tokio::time::timeout(HELLO, connecting).await {
            Ok(Ok((socket, _))) => socket,
            Ok(Err(e)) => panic!("{uri} refused the socket: {e}\n{}", server.log_tail()),
            Err(_) => panic!(
                "{uri} did not accept the socket within {HELLO:?}\n{}",
                server.log_tail()
            ),
        };
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let arrived = Arc::new(Notify::new());
        let (outgoing, mut queued) = mpsc::unbounded_channel::<Option<Message>>();
        let pump = tokio::spawn({
            let inbox = Arc::clone(&inbox);
            let arrived = Arc::clone(&arrived);
            async move {
                loop {
                    tokio::select! {
                        message = socket.next() => {
                            let mut inbox = inbox.lock().unwrap_or_else(PoisonError::into_inner);
                            match message {
                                Some(Ok(message)) => {
                                    if let Some(text) = message.as_text() {
                                        inbox.texts.push(text.to_owned());
                                    } else if message.is_binary() {
                                        let payload = message.as_payload();
                                        let mut head = [0u8; 12];
                                        let taken = payload.len().min(12);
                                        head[..taken].copy_from_slice(&payload[..taken]);
                                        inbox.binaries.push(Binary {
                                            at: Instant::now(),
                                            head,
                                            len: payload.len(),
                                        });
                                        if let Some(kept) = inbox.payloads.as_mut() {
                                            kept.push(payload.to_vec());
                                        }
                                    }
                                }
                                _ => inbox.closed = true,
                            }
                            let closed = inbox.closed;
                            drop(inbox);
                            arrived.notify_waiters();
                            if closed {
                                return;
                            }
                        }
                        message = queued.recv() => {
                            let Some(Some(message)) = message else {
                                let _ = socket.close().await;
                                inbox.lock().unwrap_or_else(PoisonError::into_inner).closed = true;
                                arrived.notify_waiters();
                                return;
                            };
                            if socket.send(message).await.is_err() {
                                inbox.lock().unwrap_or_else(PoisonError::into_inner).closed = true;
                                arrived.notify_waiters();
                                return;
                            }
                        }
                    }
                }
            }
        });
        server.attach(outgoing.clone());
        let client = Client {
            outgoing,
            inbox,
            arrived,
            pump,
        };
        assert!(
            client.text(0, HELLO, |_| true).await.is_some(),
            "{uri} sent nothing within {HELLO:?}\n{}",
            server.log_tail()
        );
        *turn = Some(Instant::now());
        client
    }

    /// Send the text message `verb`. A socket the server closed takes nothing; the checks that
    /// follow say so.
    pub fn send(&self, verb: &str) {
        let _ = self.outgoing.send(Some(Message::text(verb.to_owned())));
    }

    /// Whether the socket has closed, from either end.
    pub fn closed(&self) -> bool {
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }

    /// How many text messages have arrived: a mark for [`Client::text`].
    pub fn texts(&self) -> usize {
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .texts
            .len()
    }

    /// The server's first message, which names the transport (`MODE websockets`).
    pub fn hello(&self) -> String {
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .texts
            .first()
            .cloned()
            .unwrap_or_default()
    }

    /// The first text message from index `mark` on that `wanted` accepts, waiting up to `timeout`
    /// for it; `None` when none arrived.
    pub async fn text(
        &self,
        mark: usize,
        timeout: Duration,
        wanted: impl Fn(&str) -> bool,
    ) -> Option<String> {
        self.text_at(mark, timeout, wanted)
            .await
            .map(|(_, text)| text)
    }

    /// As [`Client::text`], with the message's index: one past it is the mark for what follows.
    pub async fn text_at(
        &self,
        mark: usize,
        timeout: Duration,
        wanted: impl Fn(&str) -> bool,
    ) -> Option<(usize, String)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let arrival = self.arrived.notified();
            tokio::pin!(arrival);
            // Registered before the look, so a message landing between the two still wakes it.
            arrival.as_mut().enable();
            {
                let inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
                let found = inbox
                    .texts
                    .iter()
                    .enumerate()
                    .skip(mark)
                    .find(|(_, text)| wanted(text));
                if let Some((at, text)) = found {
                    return Some((at, text.clone()));
                }
                if inbox.closed {
                    return None;
                }
            }
            if tokio::time::timeout_at(deadline, arrival).await.is_err() {
                return None;
            }
        }
    }

    /// The value the connect-time settings payload publishes for the setting `name`, `None` when
    /// no payload arrived within ten seconds or it carries no such setting.
    pub async fn published_setting(&self, name: &str) -> Option<serde_json::Value> {
        let payload = self
            .text(0, HELLO, |text| {
                text.starts_with('{') && text.contains("\"server_settings\"")
            })
            .await?;
        let payload: serde_json::Value = serde_json::from_str(&payload).ok()?;
        payload.get("settings")?.get(name)?.get("value").cloned()
    }

    /// Every text message from index `mark` on that `wanted` accepts, read for the whole of
    /// `window`.
    pub async fn texts_during(
        &self,
        mark: usize,
        window: Duration,
        wanted: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        tokio::time::sleep(window).await;
        let inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
        inbox
            .texts
            .iter()
            .skip(mark)
            .filter(|t| wanted(t))
            .cloned()
            .collect()
    }

    /// Keep every binary payload that arrives from now on, whole, for [`Client::take_payloads`].
    /// Off unless asked for, so a page that streams for minutes holds only headers.
    pub fn keep_payloads(&self) {
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .payloads
            .get_or_insert_with(Vec::new);
    }

    /// The binary payloads kept since the last take, in arrival order; keeping goes on.
    pub fn take_payloads(&self) -> Vec<Vec<u8>> {
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .payloads
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// The last text message that `wanted` accepts.
    pub fn last_text(&self, wanted: impl Fn(&str) -> bool) -> Option<String> {
        let inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
        inbox.texts.iter().rfind(|text| wanted(text)).cloned()
    }

    /// The newest video frame to arrive: its id and when it came.
    pub fn newest_frame(&self) -> Option<(u16, Instant)> {
        let inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
        inbox
            .binaries
            .iter()
            .rev()
            .find_map(|binary| Some((binary.video_frame_id()?, binary.at)))
    }

    /// How many binary messages have arrived: a mark for [`Client::binaries`].
    pub fn binary_count(&self) -> usize {
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .binaries
            .len()
    }

    /// The binary messages that have arrived from index `mark` on.
    pub fn binaries(&self, mark: usize) -> Vec<Binary> {
        let inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
        inbox.binaries.iter().skip(mark).copied().collect()
    }

    /// Close the socket and wait until the close went out.
    pub async fn close(mut self) {
        let _ = self.outgoing.send(None);
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut self.pump).await;
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.pump.abort();
    }
}
