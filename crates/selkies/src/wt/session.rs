/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! WebTransport over HTTP/3 on one QUIC connection: the settings, the CONNECT request that asks
//! for a session, and what stands ahead of the session's streams and datagrams.
//!
//! The parsing is `web-transport-proto`'s. A connection carries one session, which is all a page
//! opens; it serves no other HTTP/3 request.

use bytes::{BufMut, Bytes, BytesMut};
use quinn::{Connection, RecvStream, SendStream};
use web_transport_proto::{
    Capsule, ConnectRequest, ConnectResponse, Frame, Http3CapsuleReader, Settings, StreamUni,
    VarInt, http,
};

/// Why a connection became no session.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("settings: {0}")]
    Settings(#[from] web_transport_proto::SettingsError),
    #[error("request: {0}")]
    Connect(#[from] web_transport_proto::ConnectError),
    #[error("the peer does not speak WebTransport")]
    Unsupported,
}

/// A page's CONNECT, waiting for its answer.
pub struct Request {
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    /// The HTTP/3 control streams, which stay open for as long as the connection does.
    control: (SendStream, RecvStream),
    pub path: String,
    pub origin: Option<String>,
}

impl Request {
    /// Exchange settings on `conn` and read its CONNECT request.
    pub async fn read(conn: Connection) -> Result<Request, SessionError> {
        let ours = async {
            let mut settings = Settings::default();
            settings.enable_webtransport(1);
            let mut send = conn.open_uni().await?;
            settings.write(&mut send).await?;
            Ok::<_, SessionError>(send)
        };
        let theirs = async {
            let mut recv = conn.accept_uni().await?;
            let settings = Settings::read(&mut recv).await?;
            if settings.supports_webtransport() == 0 {
                return Err(SessionError::Unsupported);
            }
            Ok(recv)
        };
        let control = tokio::try_join!(ours, theirs)?;
        let (send, mut recv) = conn.accept_bi().await?;
        let request = ConnectRequest::read(&mut recv).await?;
        let origin = request
            .headers
            .get(http::header::ORIGIN)
            .and_then(|origin| origin.to_str().ok())
            .map(str::to_string);
        Ok(Request {
            path: request.url.path().to_string(),
            origin,
            conn,
            send,
            recv,
            control,
        })
    }

    /// Answer 200: the session is open.
    pub async fn accept(mut self) -> Result<Session, SessionError> {
        ConnectResponse::new(http::StatusCode::OK)
            .write(&mut self.send)
            .await?;
        let id = VarInt::try_from(quinn::VarInt::from(self.send.id()).into_inner())
            .map_err(|_| SessionError::Unsupported)?;
        Ok(Session {
            conn: self.conn,
            id,
            connect: (self.send, Http3CapsuleReader::new(self.recv)),
            _control: self.control,
        })
    }

    /// Answer `status` and end the connection once the page has read it, or after a second,
    /// whatever of the answer the peer takes until then.
    pub async fn refuse(mut self, status: http::StatusCode) {
        let answered = async {
            let answer = ConnectResponse::new(status);
            if answer.write(&mut self.send).await.is_ok() {
                let _ = self.send.finish();
                let _ = self.send.stopped().await;
            }
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), answered).await;
        self.conn.close(NO_ERROR, b"");
    }
}

/// HTTP/3's H3_NO_ERROR.
pub const NO_ERROR: quinn::VarInt = quinn::VarInt::from_u32(0x100);

/// An open session.
pub struct Session {
    pub conn: Connection,
    id: VarInt,
    connect: (SendStream, Http3CapsuleReader<RecvStream>),
    _control: (SendStream, RecvStream),
}

/// What a stream or datagram of the session starts with.
#[derive(Clone, Debug)]
pub struct Prefixes {
    /// Of a unidirectional stream.
    pub uni: Bytes,
    /// Of a datagram: the quarter stream id of the session.
    pub datagram: Bytes,
}

impl Session {
    pub fn prefixes(&self) -> Prefixes {
        let mut uni = BytesMut::new();
        StreamUni::WEBTRANSPORT.encode(&mut uni);
        self.id.encode(&mut uni);
        let mut datagram = BytesMut::new();
        VarInt::try_from(self.id.into_inner() / 4)
            .expect("a quarter of a stream id")
            .encode(&mut datagram);
        Prefixes {
            uni: uni.freeze(),
            datagram: datagram.freeze(),
        }
    }

    /// Resolve once the page ends the session, with the code it gave: its CONNECT stream closes,
    /// with a capsule that says so or without, which is code 0. Not to be dropped and called
    /// again, which would lose half a capsule.
    pub async fn ended(&mut self) -> u32 {
        while let Ok(Some(capsule)) = self.connect.1.read().await {
            if let Capsule::CloseWebTransportSession { code, .. } = capsule {
                return code;
            }
        }
        0
    }
}

/// Whether a stream the page opened belongs to its session. Its other streams are HTTP/3's own
/// (its settings and the QPACK tables, which stay empty) and are left unread.
pub async fn is_session_uni(recv: &mut RecvStream) -> bool {
    match VarInt::read(recv).await {
        Ok(kind) if StreamUni(kind) == StreamUni::WEBTRANSPORT => VarInt::read(recv).await.is_ok(),
        _ => false,
    }
}

/// `is_session_uni` for a bidirectional stream.
pub async fn is_session_bi(recv: &mut RecvStream) -> bool {
    match VarInt::read(recv).await {
        Ok(kind) if Frame(kind) == Frame::WEBTRANSPORT => VarInt::read(recv).await.is_ok(),
        _ => false,
    }
}

/// `payload` behind the datagram prefix.
pub fn datagram(prefix: &Bytes, payload: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(prefix.len() + payload.len());
    out.put_slice(prefix);
    out.put_slice(payload);
    out.freeze()
}
