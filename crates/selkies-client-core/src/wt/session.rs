/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A client's WebTransport session: the QUIC connection to the certificate the offer named, the
//! CONNECT with its ticket, and the ends of it as a [`Link`].

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use futures_util::stream::FuturesUnordered;
use futures_util::{StreamExt, sink, stream};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use selkies_wt::frame::{Kind, header};
use tokio::sync::{mpsc, watch};
use tokio_websockets::Message;
use url::Url;
use web_transport_proto::{
    Capsule, ConnectRequest, ConnectResponse, Frame, Settings, StreamUni, VarInt, http,
};

use super::Offer;
use super::line::Line;
use super::reader::Reader;
use crate::link::{CameraWay, Link, LinkError};
use crate::reach::Reach;
use crate::tls::{aws_lc_provider, normalize_sha256_pin, sha256_fingerprint};
use crate::ws::protocol::{OPCODE_MIC, OPCODE_WEBCAM};

/// The ALPN of HTTP/3.
const ALPN: &[u8] = b"h3";
/// HTTP/3's H3_NO_ERROR.
const NO_ERROR: quinn::VarInt = quinn::VarInt::from_u32(0x100);
/// The streams the server may have open: HTTP/3's own, and one for each message no datagram carries.
const SERVER_UNI_STREAMS: u32 = 128;
/// The bytes the server may have on the way on one stream, and on all of them; and in datagrams that
/// are not read yet, which is a few key frames.
const STREAM_WINDOW: u32 = 8 * 1024 * 1024;
const WINDOW: u32 = 16 * 1024 * 1024;
const DATAGRAMS: usize = 4 * 1024 * 1024;
/// What the system is asked to hold of them until this reads: a large frame, which on a quick network
/// arrives within a millisecond. Windows holds 64 KiB unasked, half a frame of 60 Mbit/s, and drops
/// the rest; Linux gives what it allows.
const SOCKET_HOLDS: usize = 1024 * 1024;
/// A path silent for this long is dead to QUIC, and how often it is asked. The link itself notices
/// sooner ([`super::reader`]).
const IDLE: Duration = Duration::from_secs(10);
const KEEP_ALIVE: Duration = Duration::from_secs(2);
/// The addresses of a host that are tried, and how long each has before the next is tried beside it.
const ADDRESSES: usize = 4;
const NEXT_ADDRESS: Duration = Duration::from_millis(200);
/// A ping and its answer, a datagram of this byte: on a stream either would wait behind messages
/// that are not read yet.
pub(super) const OPCODE_HERE: u8 = 0x0B;
/// The pings a trial sends, how far apart, and how many have to be answered: a path that lets a
/// handshake through may carry little after it.
const TRIAL_PINGS: usize = 8;
const TRIAL_ANSWERS: usize = 5;
pub(super) const LOOK: Duration = Duration::from_millis(250);
/// What a session is closed with by a client that comes back, so that the server keeps its keys down.
const CODE_CUT: u32 = 1;
/// How long an end that was written has to reach the server.
const ENDING: Duration = Duration::from_millis(500);
/// The messages that may wait for the control stream and for the webcam's.
const OUTBOX: usize = 256;

/// Trusts the certificates whose hashes the offer named, and no other.
#[derive(Debug)]
struct Named {
    hashes: Vec<String>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Named {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if self.hashes.contains(&sha256_fingerprint(end_entity)) {
            Ok(ServerCertVerified::assertion())
        } else {
            let refused = "the server's certificate is none its offer named";
            Err(TlsError::General(refused.into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("QUIC is TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = &self.provider.signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}

fn failed(what: impl std::fmt::Display) -> LinkError {
    LinkError::WebTransport(what.to_string())
}

fn client_config(hashes: &[String]) -> Result<quinn::ClientConfig, LinkError> {
    let provider = aws_lc_provider();
    let named = Named {
        hashes: hashes
            .iter()
            .filter_map(|h| normalize_sha256_pin(h))
            .collect(),
        provider: Arc::clone(&provider),
    };
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(failed)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(named))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(failed)?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_uni_streams(SERVER_UNI_STREAMS.into())
        .max_concurrent_bidi_streams(0u32.into())
        .stream_receive_window(STREAM_WINDOW.into())
        .receive_window(WINDOW.into())
        .datagram_receive_buffer_size(Some(DATAGRAMS))
        .initial_rtt(Duration::from_millis(100))
        .keep_alive_interval(Some(KEEP_ALIVE))
        .max_idle_timeout(quinn::IdleTimeout::try_from(IDLE).ok());
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// A socket of a session's own at `any`.
fn socket(any: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    let socket = std::net::UdpSocket::bind(any)?;
    let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(SOCKET_HOLDS);
    Ok(socket)
}

/// Connect to the first of `addrs` that answers, each tried a moment after the one before.
async fn connect(
    addrs: &[SocketAddr],
    name: &str,
    config: &quinn::ClientConfig,
) -> Result<(Endpoint, Connection), LinkError> {
    let mut tries: FuturesUnordered<_> = addrs
        .iter()
        .zip(0u32..)
        .map(|(addr, nth)| async move {
            tokio::time::sleep(NEXT_ADDRESS * nth).await;
            let any = if addr.is_ipv4() {
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
            } else {
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
            };
            let endpoint = Endpoint::new(
                quinn::EndpointConfig::default(),
                None,
                socket(any).map_err(failed)?,
                Arc::new(quinn::TokioRuntime),
            );
            let endpoint = endpoint.map_err(failed)?;
            let connecting = endpoint.connect_with(config.clone(), *addr, name);
            let conn = connecting.map_err(failed)?.await.map_err(failed)?;
            Ok((endpoint, conn))
        })
        .collect();
    let mut last = failed("the server's name has no address");
    while let Some(tried) = tries.next().await {
        match tried {
            Ok(connected) => return Ok(connected),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// The capsule a session ends with, in the HTTP/3 frame it comes in.
fn goodbye(code: u32) -> Bytes {
    let mut capsule = BytesMut::new();
    let reason = String::new();
    Capsule::CloseWebTransportSession { code, reason }.encode(&mut capsule);
    let mut framed = BytesMut::from(&[0][..]);
    VarInt::from_u32(capsule.len() as u32).encode(&mut framed);
    framed.extend_from_slice(&capsule);
    framed.freeze()
}

/// The streams and the socket that stay for as long as the connection does.
pub(super) struct Held {
    _endpoint: Endpoint,
    _settings: (SendStream, RecvStream),
    _line: Option<Line>,
}

/// An open session of which the server knows no client yet.
pub struct Session {
    conn: Connection,
    connect: (SendStream, RecvStream),
    held: Held,
    id: VarInt,
}

/// Ends the connection with the last of what holds it.
struct Ends {
    conn: Connection,
    connect: Option<SendStream>,
}

/// End the session with `code`, and give that a moment to arrive.
async fn end(conn: Connection, mut connect: SendStream, code: u32) {
    let _ = tokio::time::timeout(ENDING, async {
        if connect.write_chunk(goodbye(code)).await.is_ok() && connect.finish().is_ok() {
            conn.closed().await;
        }
    })
    .await;
    conn.close(NO_ERROR, b"");
}

impl Ends {
    async fn end(&mut self, code: u32) {
        if let Some(connect) = self.connect.take() {
            end(self.conn.clone(), connect, code).await;
        }
    }
}

impl Drop for Ends {
    /// A session let go without a word is one its client comes back from. The task that says so holds
    /// nothing that would start another: a runtime that shuts down drops it as it is spawned.
    fn drop(&mut self) {
        let Some(connect) = self.connect.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn(end(self.conn.clone(), connect, CODE_CUT))),
            Err(_) => self.conn.close(NO_ERROR, b""),
        }
    }
}

impl Session {
    /// Connect to the server at `base` as `offer` says, and ask for the session of its ticket.
    pub async fn open(base: &Url, reach: Reach, offer: &Offer) -> Result<Session, LinkError> {
        let host = base.host().ok_or_else(|| failed("no host"))?;
        let port = offer.port.or(base.port_or_known_default()).unwrap_or(443);
        let name = match &host {
            url::Host::Domain(name) => (*name).to_owned(),
            url::Host::Ipv4(ip) => ip.to_string(),
            url::Host::Ipv6(ip) => ip.to_string(),
        };
        let mut addrs = reach.look_up(&name, port).await.map_err(failed)?;
        addrs.truncate(ADDRESSES);
        let config = client_config(&offer.hashes)?;
        let (endpoint, conn) = connect(&addrs, &name, &config).await?;

        let mut settings = Settings::default();
        settings.enable_webtransport(1);
        let mut ours = conn.open_uni().await.map_err(failed)?;
        settings.write(&mut ours).await.map_err(failed)?;
        let mut theirs = conn.accept_uni().await.map_err(failed)?;
        let settings = Settings::read(&mut theirs).await.map_err(failed)?;
        if settings.supports_webtransport() == 0 {
            return Err(failed("the server's HTTP/3 has no WebTransport"));
        }
        let (mut send, mut recv) = conn.open_bi().await.map_err(failed)?;
        let url: Url = format!("https://{host}:{port}/{}", offer.ticket)
            .parse()
            .map_err(failed)?;
        // The ticket is good for the origin it was asked from alone.
        let origin = base.origin().ascii_serialization();
        let origin = http::HeaderValue::from_str(&origin).map_err(failed)?;
        let request = ConnectRequest::new(url).with_header(http::header::ORIGIN, origin);
        request.write(&mut send).await.map_err(failed)?;
        let answer = ConnectResponse::read(&mut recv).await.map_err(failed)?;
        if answer.status != http::StatusCode::OK {
            return Err(failed(format_args!(
                "the server answered {}",
                answer.status
            )));
        }
        let id = VarInt::try_from(quinn::VarInt::from(send.id()).into_inner()).map_err(failed)?;
        Ok(Session {
            conn,
            connect: (send, recv),
            held: Held {
                _endpoint: endpoint,
                _settings: (ours, theirs),
                _line: None,
            },
            id,
        })
    }

    /// Keep `line` for as long as the session's reader runs.
    #[must_use]
    pub(super) fn with(mut self, line: Line) -> Session {
        self.held._line = Some(line);
        self
    }

    /// `payload` as a datagram of the session, behind the quarter of its stream id.
    fn datagram(&self) -> Bytes {
        let mut prefix = BytesMut::new();
        VarInt::try_from(self.id.into_inner() / 4)
            .expect("a quarter of a stream id")
            .encode(&mut prefix);
        prefix.freeze()
    }

    /// Whether the path carries what is sent on it, both ways: enough pings answered in two seconds.
    pub async fn holds(&self) -> bool {
        let mut ping = BytesMut::from(self.datagram().as_ref());
        ping.put_u8(OPCODE_HERE);
        let ping = ping.freeze();
        let mut answers = 0;
        for _ in 0..TRIAL_PINGS {
            if self.conn.send_datagram(ping.clone()).is_err() {
                return false;
            }
            let until = tokio::time::Instant::now() + LOOK;
            while let Ok(got) = tokio::time::timeout_at(until, self.conn.read_datagram()).await {
                match got {
                    Ok(got) if got == ping => answers += 1,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        }
        answers >= TRIAL_ANSWERS
    }

    /// Give up a session that was not begun.
    pub async fn cut(self) {
        end(self.conn, self.connect.0, CODE_CUT).await;
    }

    /// Open the control stream, by which the server takes this end for a client.
    pub async fn begin(self) -> Result<Link, LinkError> {
        let prefix = self.datagram();
        let Session {
            conn,
            connect: (connect, connect_reader),
            held,
            id,
        } = self;
        let ends = Ends {
            conn: conn.clone(),
            connect: Some(connect),
        };
        let (mut control, incoming) = conn.open_bi().await.map_err(failed)?;
        let mut head = BytesMut::new();
        Frame::WEBTRANSPORT.encode(&mut head);
        id.encode(&mut head);
        // The server learns of the stream from its first bytes, and speaks first on it.
        head.extend_from_slice(&header(Kind::Pong, 0, 0));
        // What is typed goes ahead of the camera's frames that wait in here.
        let _ = control.set_priority(1);
        control.write_all(&head).await.map_err(failed)?;

        let taken = Arc::new(AtomicU32::new(0));
        let (outbox, waiting) = mpsc::channel(OUTBOX);
        let (camera, frames) = mpsc::channel(OUTBOX);
        let mut uni = BytesMut::new();
        StreamUni::WEBTRANSPORT.encode(&mut uni);
        id.encode(&mut uni);
        tokio::spawn(write_control(control, waiting, Arc::clone(&taken), ends));
        tokio::spawn(write_camera(conn.clone(), uni.freeze(), frames));
        let (silence, silent) = watch::channel(false);
        let (inbox, mut messages) = mpsc::channel(OUTBOX);
        let reader = Reader {
            conn: conn.clone(),
            outbox: outbox.clone(),
            prefix: prefix.clone(),
            taken,
            silence,
            inbox,
            _held: held,
        };
        tokio::spawn(reader.run(incoming, connect_reader));

        let writer = Writer {
            conn,
            prefix,
            outbox,
            camera,
        };
        let out = sink::unfold(writer, |writer, message| async move {
            writer.send(message).await?;
            Ok(writer)
        });
        Ok(Link {
            out: Box::pin(out),
            incoming: Box::pin(stream::poll_fn(move |cx| messages.poll_recv(cx))),
            tells_arrivals: true,
            camera: CameraWay::Beside,
            silent: Some(silent),
            last: None,
        })
    }
}

/// A message for the control stream.
pub(super) type Outgoing = (Kind, Bytes);

/// How long a server may leave the control stream unread before its session counts as over.
const UNREAD: Duration = Duration::from_secs(30);

/// Write what waits to the control stream, each marked with the bulk messages handed over by then,
/// until a close has gone or nobody can write any more.
async fn write_control(
    mut control: SendStream,
    mut waiting: mpsc::Receiver<Outgoing>,
    taken: Arc<AtomicU32>,
    mut ends: Ends,
) {
    while let Some((kind, payload)) = waiting.recv().await {
        let Ok(len) = u32::try_from(payload.len()) else {
            continue;
        };
        let head = header(kind, len, taken.load(Ordering::Relaxed));
        let mut parts = [Bytes::copy_from_slice(&head), payload];
        let written = tokio::time::timeout(UNREAD, control.write_all_chunks(&mut parts)).await;
        if !matches!(written, Ok(Ok(()))) {
            return;
        }
        if kind == Kind::Close {
            let _ = control.finish();
            ends.end(0).await;
            return;
        }
    }
}

/// Write the webcam's frames to a stream of their own, so that none holds up the input.
async fn write_camera(conn: Connection, head: Bytes, mut frames: mpsc::Receiver<Bytes>) {
    let mut stream: Option<SendStream> = None;
    while let Some(frame) = frames.recv().await {
        let Ok(len) = u32::try_from(frame.len()) else {
            continue;
        };
        let mut parts = vec![Bytes::copy_from_slice(&header(Kind::Binary, len, 0)), frame];
        if stream.is_none() {
            let Ok(opened) = conn.open_uni().await else {
                return;
            };
            stream = Some(opened);
            parts.insert(0, head.clone());
        }
        if let Some(stream) = &mut stream
            && stream.write_all_chunks(&mut parts).await.is_err()
        {
            return;
        }
    }
}

/// Where the session's messages go.
struct Writer {
    conn: Connection,
    prefix: Bytes,
    outbox: mpsc::Sender<Outgoing>,
    camera: mpsc::Sender<Bytes>,
}

impl Writer {
    async fn send(&self, message: Message) -> Result<(), LinkError> {
        let kind = if message.is_text() {
            Kind::Text
        } else if message.is_close() {
            Kind::Close
        } else if message.is_binary() {
            Kind::Binary
        } else {
            // A WebSocket's own pings: this link has others.
            return Ok(());
        };
        let data = Bytes::from(message.into_payload());
        match data.first() {
            Some(&OPCODE_MIC) if kind == Kind::Binary => {
                let mut framed = BytesMut::with_capacity(self.prefix.len() + data.len());
                framed.put_slice(&self.prefix);
                framed.put_slice(&data);
                match self.conn.send_datagram(framed.freeze()) {
                    Ok(()) => return Ok(()),
                    Err(quinn::SendDatagramError::ConnectionLost(e)) => return Err(failed(e)),
                    // Too large for one: on the stream it is late rather than lost.
                    Err(_) => {}
                }
            }
            Some(&OPCODE_WEBCAM) if kind == Kind::Binary => {
                return self.camera.send(data).await.map_err(|_| LinkError::Closed);
            }
            _ => {}
        }
        let queued = self.outbox.send((kind, data)).await;
        queued.map_err(|_| LinkError::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_holds_more_than_it_does_unasked() {
        let any = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let holds = |socket: &std::net::UdpSocket| {
            socket2::SockRef::from(socket).recv_buffer_size().unwrap()
        };
        let unasked = holds(&std::net::UdpSocket::bind(any).unwrap());
        assert!(holds(&socket(any).unwrap()) > unasked);
    }
}
