/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What carries the messages of a WebSockets session: a WebSocket, a WebTransport session
//! ([`crate::wt`]), which brings the same messages over QUIC, or a WebRTC peer connection
//! ([`crate::rtc`]), whose tracks and data channel are read as them. [`crate::ws::session`] runs on
//! each.

use std::pin::Pin;

use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_websockets::{MaybeTlsStream, Message, WebSocketStream};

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

/// An open link.
pub struct Link {
    pub out: LinkOut,
    pub incoming: LinkIn,
    /// Whether the link tells of arrivals ([`Incoming::Arrived`]).
    pub tells_arrivals: bool,
    /// Whether the path has gone silent, for a link that finds that out.
    pub silent: Option<watch::Receiver<bool>>,
}

impl Link {
    /// A WebSocket as a link.
    pub fn socket(socket: WebSocketStream<MaybeTlsStream<TcpStream>>) -> Link {
        let (out, incoming) = socket.split();
        Link {
            out: Box::pin(out.sink_map_err(LinkError::from)),
            incoming: Box::pin(incoming.map(|got| Ok(Incoming::Message(got?)))),
            tells_arrivals: false,
            silent: None,
        }
    }
}
