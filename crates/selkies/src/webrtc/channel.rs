/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A peer's input channel as the server writes to it: typed JSON messages through one writer task.
//!
//! Sends on a peer's channel come from many tasks and must not interleave or wait on a slow peer,
//! so each goes through an unbounded queue to one writer task that awaits the association's
//! answer. A payload of 512 bytes or more (cursor PNGs, settings, clipboard, stats) is gzipped for
//! a channel that completed the `_gz,1` handshake, on the writer task; smaller ones are not worth
//! the CPU or the risk to input latency. A message larger than the peer's negotiated
//! `a=max-message-size` is dropped and logged, which beats the peer hard-closing the channel; one
//! that finds the channel no longer open is dropped like any not-ready channel's. A page that sent
//! `_still,1` is sent the still screen's updates as binary messages (`ws::protocol::still_message`,
//! which the WebSockets transport carries as they are): a clear or a reset at once, a tile in
//! parts that leave the path room where it sent `_stillparts,1` first, else once the peer
//! acknowledged everything the channel sent before it (`send_still`).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use log::{debug, error};
use pixelflux::sink::StillUpdate;
use selkies_rtc::sctp::{DATA_CHANNEL_BULK_HIGH_WATER, DataChannel, Message, SendError};
use serde_json::{Value as Json, json};
use tokio::sync::mpsc;

use crate::capture::still::{StillTiles, StillWindow};

/// The bytes a message must reach before it is worth compressing.
pub const GZIP_MIN_BYTES: usize = 512;

/// How long a still tile waits for the peer to acknowledge what the channel sent before it goes
/// anyway.
const STILL_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

/// How often what the peer acknowledged of the still tiles' parts is read while any is out.
const STILL_POLL: Duration = Duration::from_millis(2);

/// One message on its way out.
#[derive(Debug, Clone, PartialEq)]
pub enum ChannelOut {
    Text(String),
    Binary(Bytes),
}

/// The still tiles' parts toward one page.
struct StillFlight {
    window: StillWindow,
    /// The length of each part the peer has not acknowledged, and when it went.
    out: VecDeque<(usize, Instant)>,
    since: Instant,
}

/// What sits behind a channel's writer.
#[derive(Clone)]
enum Sink {
    Channel(DataChannel),
    /// A suite's recording of what would have been sent.
    Record,
}

/// The writing end of a peer's input channel.
#[derive(Clone)]
pub struct ChannelTx {
    tx: mpsc::UnboundedSender<ChannelOut>,
    /// Messages queued for the writer or being handed over by it.
    writing: Arc<AtomicUsize>,
    sink: Sink,
    gz: Arc<AtomicBool>,
    open: Arc<AtomicBool>,
    /// The page lays the still screen's exact pixels over its video (`_still,1`), and the tiles
    /// waiting for the channel to drain.
    still: Arc<(AtomicBool, StillTiles)>,
}

/// Compress for the wire at gzip's default level.
fn gzip(text: &str) -> Option<Bytes> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(text.len() / 2),
        flate2::Compression::new(6),
    );
    encoder.write_all(text.as_bytes()).ok()?;
    encoder.finish().ok().map(Bytes::from)
}

impl ChannelTx {
    /// A channel's writer, on a task of its own.
    pub fn spawn(channel: DataChannel) -> ChannelTx {
        let (tx, mut rx) = mpsc::unbounded_channel::<ChannelOut>();
        let open = Arc::new(AtomicBool::new(true));
        let writer_open = open.clone();
        let writer = channel.clone();
        let writing = Arc::new(AtomicUsize::new(0));
        let written = writing.clone();
        tokio::spawn(async move {
            while let Some(out) = rx.recv().await {
                let sent = match out {
                    ChannelOut::Text(text) => writer.send_text(text).await,
                    ChannelOut::Binary(bytes) => writer.send_binary(bytes).await,
                };
                match sent {
                    Ok(()) => {}
                    Err(SendError::TooLarge { .. }) => {
                        error!(target: "webrtc", "dropping oversized data channel message: {}", sent.unwrap_err());
                    }
                    Err(e) => {
                        debug!(target: "webrtc", "skipping message because the data channel closed mid-send: {e}");
                        writer_open.store(false, Ordering::Relaxed);
                    }
                }
                written.fetch_sub(1, Ordering::Release);
            }
        });
        ChannelTx {
            tx,
            writing,
            sink: Sink::Channel(channel),
            gz: Arc::new(AtomicBool::new(false)),
            open,
            still: Arc::default(),
        }
    }

    /// A writer recording what it sends, for the suites.
    pub fn recording() -> (ChannelTx, mpsc::UnboundedReceiver<ChannelOut>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            ChannelTx {
                sink: Sink::Record,
                tx,
                writing: Arc::default(),
                gz: Arc::new(AtomicBool::new(false)),
                open: Arc::new(AtomicBool::new(true)),
                still: Arc::default(),
            },
            rx,
        )
    }

    /// Queue a message for the writer.
    fn write(&self, out: ChannelOut) {
        self.writing.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(out);
    }

    /// Whether the channel still takes messages.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }

    /// Mark the channel closed; later sends are dropped.
    pub fn mark_closed(&self) {
        self.open.store(false, Ordering::Relaxed);
    }

    /// Mark this channel for gzip'd sends (`_gz,1`).
    pub fn set_gz(&self) {
        self.gz.store(true, Ordering::Relaxed);
    }

    /// Whether the channel completed the gzip handshake.
    pub fn gz(&self) -> bool {
        self.gz.load(Ordering::Relaxed)
    }

    /// Send a string as it is.
    pub fn send_text(&self, text: impl Into<String>) {
        if self.is_open() {
            self.write(ChannelOut::Text(text.into()));
        }
    }

    /// Send one typed message: `{"type": ..., "data": ...}`.
    pub fn send_typed(&self, msg_type: &str, data: &Json) {
        let payload = json!({"type": msg_type, "data": data}).to_string();
        self.send_prepared(payload, None);
    }

    /// Send a serialized message, compressed where the channel takes it; `gz` reuses a compression
    /// made once for many channels.
    pub fn send_prepared(&self, payload: String, gz: Option<Bytes>) {
        if !self.is_open() {
            return;
        }
        if self.gz() {
            if let Some(bytes) = gz {
                self.write(ChannelOut::Binary(bytes));
                return;
            }
            if payload.len() >= GZIP_MIN_BYTES
                && let Some(bytes) = gzip(&payload)
            {
                self.write(ChannelOut::Binary(bytes));
                return;
            }
        }
        self.write(ChannelOut::Text(payload));
    }

    /// Mark the page as joining the parts of a still tile's message (`_stillparts,1`).
    pub fn join_still_parts(&self) {
        self.still.1.set_parts();
    }

    /// Mark the page as laying still tiles over its video (`_still,1`) and start their writer,
    /// until the channel closes; once. To a page that joins parts it sends them within a
    /// `StillWindow`; to another it sends a tile once the peer acknowledged everything the
    /// channel sent before it, so a frame shares the path with one at most.
    pub fn start_still(&self) {
        if self.still.0.swap(true, Ordering::Relaxed) {
            return;
        }
        let channel = self.clone();
        tokio::spawn(async move {
            let tiles = &channel.still.1;
            let mut flight = StillFlight {
                window: StillWindow::default(),
                out: VecDeque::new(),
                since: Instant::now(),
            };
            // What is out is watched with nothing queued too, or a tile that comes later would
            // find its answer late.
            while !flight.out.is_empty() || tiles.ready(|| channel.is_open()).await {
                if tiles.parts() {
                    if !channel.still_part(&mut flight).await {
                        tokio::time::sleep(STILL_POLL).await;
                    }
                    if !channel.is_open() {
                        return;
                    }
                    continue;
                }
                let Some(tile) = tiles.tile() else {
                    continue;
                };
                channel.settle(STILL_DRAIN_TIMEOUT).await;
                channel.send_binary(tile);
            }
        });
    }

    /// Read what the peer acknowledged of the still tiles' parts and send the next one the
    /// window has room for; whether one went.
    async fn still_part(&self, flight: &mut StillFlight) -> bool {
        let StillFlight { window, out, since } = flight;
        let held = match &self.sink {
            // What the writer has not handed over is not counted as unacknowledged yet.
            Sink::Channel(_) if self.writing.load(Ordering::Acquire) > 0 => usize::MAX,
            Sink::Channel(channel) => channel.unacknowledged_amount().await,
            Sink::Record => 0,
        };
        let now = since.elapsed().as_secs_f64();
        // Parts arrive in order, so what is held back is the newest of them.
        let mut behind: usize = out.iter().map(|(len, _)| len).sum();
        while let Some(&(len, at)) = out.front() {
            behind -= len;
            if held > behind && at.elapsed() < STILL_DRAIN_TIMEOUT {
                break;
            }
            out.pop_front();
            window.answered(len, at.elapsed().as_secs_f64(), now);
        }
        if !window.room() {
            return false;
        }
        let Some(part) = self.still.1.part(window.part()) else {
            return false;
        };
        window.sent(part.len(), now);
        out.push_back((part.len(), Instant::now()));
        self.send_binary(part);
        true
    }

    /// Wait until the peer acknowledged everything the channel sent, or `timeout` passed.
    async fn settle(&self, timeout: Duration) {
        let Sink::Channel(channel) = &self.sink else {
            tokio::time::sleep(Duration::from_millis(1)).await;
            return;
        };
        let deadline = tokio::time::Instant::now() + timeout;
        while (self.writing.load(Ordering::Acquire) > 0
            || channel.unacknowledged_amount().await > 0)
            && self.is_open()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// One still update toward a page laying them over its video, as `message`: a tile to the
    /// writer `start_still` began, a clear or a reset at once, a reset dropping the tiles queued.
    pub fn send_still(&self, update: &StillUpdate, message: Bytes) {
        if !self.still.0.load(Ordering::Relaxed) {
            return;
        }
        match update {
            StillUpdate::Tile {
                stamp, rect, more, ..
            } => self.still.1.push(message, *stamp, *rect, *more),
            StillUpdate::Reset { .. } => {
                self.still.1.reset();
                self.send_binary(message);
            }
            StillUpdate::Clear { stamp, rects, .. } => {
                self.still.1.clear(*stamp, rects);
                self.send_binary(message);
            }
        }
    }

    fn send_binary(&self, bytes: Bytes) {
        if self.is_open() {
            self.write(ChannelOut::Binary(bytes));
        }
    }

    /// A `system` action, as the page's channel handler reads it.
    pub fn send_system(&self, action: &str) {
        self.send_typed("system", &json!({"action": action}));
    }

    /// Wait until what the channel has unacknowledged is within its bulk bound, about twice the
    /// path's bandwidth-delay product and at least `DATA_CHANNEL_BULK_HIGH_WATER`; false where
    /// it did not within `timeout`, or the channel closed.
    pub async fn drain(&self, timeout: Duration) -> bool {
        match &self.sink {
            Sink::Channel(channel) => {
                channel.drain(DATA_CHANNEL_BULK_HIGH_WATER, timeout).await && self.is_open()
            }
            Sink::Record => {
                // As a queue does, so a later payload can overtake a transfer in a suite.
                tokio::time::sleep(Duration::from_millis(1)).await;
                self.is_open()
            }
        }
    }
}

/// The payload of a `Message` a peer sent, as the engine reads it: text, with a gzip'd binary
/// inflated under the shared bound; `Err` for a frame past the verbs.
pub fn message_text(message: Message) -> Result<String, MessageRefused> {
    match message {
        Message::Text(text) => Ok(text),
        Message::Binary(bytes) if bytes.starts_with(&[0x1f, 0x8b]) => {
            crate::ws::protocol::inflate_gz_bounded(&bytes).map_err(|_| MessageRefused::Undecodable)
        }
        Message::Binary(_) => Err(MessageRefused::Binary),
    }
}

/// Why a channel message reaches no verb.
#[derive(Debug, PartialEq, Eq)]
pub enum MessageRefused {
    /// Compressed and undecodable.
    Undecodable,
    /// A binary frame: every verb is text.
    Binary,
}
