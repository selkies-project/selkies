/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What carries the messages of a WebSockets session: a WebSocket, a WebTransport session
//! ([`crate::wt`]), which brings the same messages over QUIC, or a WebRTC peer connection
//! ([`crate::rtc`]), whose tracks and data channel are read as them. [`crate::ws::session`] runs on
//! each.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_websockets::{MaybeTlsStream, Message, WebSocketStream};

/// When bytes last came over a stream. A whole message may take long on a poor line, and the
/// first of its bytes show already that the line stands.
#[derive(Debug)]
pub struct LastByte {
    began: Instant,
    millis: AtomicU64,
}

impl LastByte {
    pub fn new(began: Instant) -> Self {
        Self {
            began,
            millis: AtomicU64::new(0),
        }
    }

    pub fn note(&self, now: Instant) {
        let millis = now.saturating_duration_since(self.began).as_millis();
        let millis = u64::try_from(millis).unwrap_or(u64::MAX);
        self.millis.store(millis, Ordering::Relaxed);
    }

    #[must_use]
    pub fn when(&self) -> Instant {
        self.began + Duration::from_millis(self.millis.load(Ordering::Relaxed))
    }
}

/// A stream that notes when bytes last came, below TLS and the WebSocket.
#[derive(Debug)]
pub struct Noted<S> {
    stream: S,
    last: Arc<LastByte>,
}

impl<S> Noted<S> {
    pub fn new(stream: S) -> Self {
        let last = Arc::new(LastByte::new(Instant::now()));
        Self { stream, last }
    }

    pub fn last(&self) -> Arc<LastByte> {
        Arc::clone(&self.last)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Noted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.stream).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.last.note(Instant::now());
        }
        read
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Noted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// A WebSocket to a server.
pub type Socket = WebSocketStream<MaybeTlsStream<Noted<TcpStream>>>;

/// Why a link ended.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("WebSocket: {0}")]
    WebSocket(#[from] tokio_websockets::Error),
    #[error("WebTransport: {0}")]
    WebTransport(String),
    #[error("the link is closed")]
    Closed,
}

/// What a link brings.
#[derive(Debug)]
pub enum Incoming {
    /// A message, in the order the session reads them in.
    Message(Message),
    /// A bulk message has arrived whole, ahead of its turn, and whether it is the newest to. On a
    /// link that hands these over in order, what the path delivered is this and not the turn, which
    /// also waits for a lost packet of an earlier one: the frame acks and the byte count say it.
    Arrived { data: Bytes, newest: bool },
}

/// The two ends of a link.
pub type LinkOut = Pin<Box<dyn Sink<Message, Error = LinkError> + Send>>;
pub type LinkIn = Pin<Box<dyn Stream<Item = Result<Incoming, LinkError>> + Send>>;

/// How a link carries the camera, which says how its queue is found ([`crate::room`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraWay {
    /// Among all else, in order.
    Among,
    /// Beside the rest, in an order of its own.
    Beside,
    /// The link finds out by itself what it has room for, and says so.
    Told,
}

/// An open link.
pub struct Link {
    pub out: LinkOut,
    pub incoming: LinkIn,
    /// Whether the link tells of arrivals ([`Incoming::Arrived`]).
    pub tells_arrivals: bool,
    pub camera: CameraWay,
    /// Whether the path has gone silent, for a link that finds that out.
    pub silent: Option<watch::Receiver<bool>>,
    /// When bytes last came, for one that does not.
    pub last: Option<Arc<LastByte>>,
}

impl Link {
    /// A WebSocket as a link.
    pub fn socket(socket: Socket, last: Arc<LastByte>) -> Link {
        let (out, incoming) = socket.split();
        Link {
            out: Box::pin(out.sink_map_err(LinkError::from)),
            incoming: Box::pin(incoming.map(|got| Ok(Incoming::Message(got?)))),
            tells_arrivals: false,
            camera: CameraWay::Among,
            silent: None,
            last: Some(last),
        }
    }
}
