/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Sessions over a real UDP socket, with a page's end written on quinn and the protocol crate:
//! the offer, the ticket, the origin, and the messages as a browser reads them.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use bytes::{Bytes, BytesMut};
use serde_json::Value as Json;
use web_transport_proto::{Capsule, ConnectRequest, ConnectResponse, Frame, Settings, VarInt};

use super::*;
use crate::core::Role;
use crate::http::auth::principal_for_tests;
use crate::ws::client::Frame as Out;
use crate::ws::clock_tests::{advance, reset_clock};
use crate::ws::now;
use crate::ws::server::{RETURNS_FREE, RETURNS_WINDOW_S};
use crate::ws::testkit::*;
use crate::wt::frame::{HEADER, Kind, Reader, header};
use crate::wt::repair::OPCODE_SHARD;

/// The message its shards make, `None` where they are too few.
pub fn rebuild(shards: &[Bytes]) -> Option<Bytes> {
    let mut joiner = selkies_wt::join::Joiner::default();
    let now = Instant::now();
    let mut came = shards.iter().map(|shard| joiner.push(shard, now).unwrap());
    came.find_map(|whole| whole).map(|whole| whole.data)
}

pub const ORIGIN: &str = "https://desk.example:8443";

/// Trusts the certificate whose hash the offer named, as a browser does.
#[derive(Debug)]
struct Pinned(Vec<String>);

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, cert);
        let hex: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        if self.0.contains(&hex) {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("not the pinned certificate".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        unreachable!("QUIC is TLS 1.3")
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let algorithms = provider().signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, &algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// What a browser's connection allows the server, and as many datagrams kept as the page asks of it:
/// the server runs beside the test, and sends a frame before the test reads.
pub fn transport() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_receive_buffer_size(Some(4 * 1024 * 1024));
    transport
}

/// A client that trusts the certificates `offer` names.
pub fn client(offer: &Json, transport: quinn::TransportConfig) -> quinn::ClientConfig {
    let mut config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(client_tls(offer)).unwrap(),
    ));
    config.transport_config(Arc::new(transport));
    config
}

pub fn client_tls(offer: &Json) -> rustls::ClientConfig {
    let hashes = offer["hashes"].as_array().unwrap().iter();
    let pinned = Pinned(hashes.map(|h| h.as_str().unwrap().into()).collect());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(pinned))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls
}

/// A served rig and the address its sessions go to.
pub struct Served {
    pub rig: Rig,
    pub wt: Arc<WebTransport>,
    pub addr: SocketAddr,
}

pub fn served() -> Served {
    serve(Rig::new())
}

pub fn serve(rig: Rig) -> Served {
    let wt = WebTransport::new(rig.service.clone(), String::new());
    let addr = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    wt.beside(vec![addr]);
    wt.serve(&[addr], false).unwrap();
    Served { rig, wt, addr }
}

/// The capsule a browser ends its session with, in the HTTP/3 frame it comes in.
pub fn goodbye(code: u32) -> BytesMut {
    let mut capsule = BytesMut::new();
    let reason = String::new();
    Capsule::CloseWebTransportSession { code, reason }.encode(&mut capsule);
    let mut framed = BytesMut::from(&[0][..]);
    VarInt::from_u32(capsule.len() as u32).encode(&mut framed);
    framed.extend_from_slice(&capsule);
    framed
}

impl Served {
    /// The only page's client.
    pub fn client(&self) -> Arc<crate::ws::client::Client> {
        let reg = self.rig.service.reg.lock();
        reg.clients.values().next().unwrap().clone()
    }

    /// The route's answer to a page of `role` at [`ORIGIN`].
    pub async fn ask(&self, role: Role, query: &str, headers: &[(&'static str, &str)]) -> Response {
        let mut parts = axum::http::Request::new(()).into_parts().0;
        parts.uri = format!("/api/webtransport{query}").parse().unwrap();
        parts.headers = headers
            .iter()
            .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
            .collect::<HeaderMap>();
        parts.extensions.insert(principal_for_tests(role));
        offer(State(self.wt.clone()), parts).await
    }

    pub async fn offered(&self, role: Role, query: &str) -> Json {
        let response = self
            .ask(
                role,
                query,
                &[("host", "desk.example:8443"), ("origin", ORIGIN)],
            )
            .await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// A QUIC connection as a page makes it for `offer`, to `to`, with no request on it yet.
    pub async fn quic(
        &self,
        offer: &Json,
        to: SocketAddr,
        transport: quinn::TransportConfig,
    ) -> (quinn::Endpoint, quinn::Connection) {
        let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let connecting = endpoint.connect_with(client(offer, transport), to, "localhost");
        let conn = connecting.unwrap().await.unwrap();
        (endpoint, conn)
    }

    /// Connect as a page of `origin` with the offer's ticket: the answer's status and the page.
    pub async fn connect(&self, offer: &Json, origin: Option<&str>) -> (u16, Option<Page>) {
        let quic = self.quic(offer, self.addr, transport()).await;
        self.ask_for_session(offer, origin, quic).await
    }

    /// The CONNECT of [`Served::connect`] on a connection of the test's own.
    pub async fn ask_for_session(
        &self,
        offer: &Json,
        origin: Option<&str>,
        quic: (quinn::Endpoint, quinn::Connection),
    ) -> (u16, Option<Page>) {
        match self.try_out(offer, origin, quic).await {
            (status, Some(trial)) => (status, Some(trial.begin().await)),
            (status, None) => (status, None),
        }
    }

    /// The CONNECT alone, whose session has no control stream yet.
    pub async fn try_out(
        &self,
        offer: &Json,
        origin: Option<&str>,
        (endpoint, conn): (quinn::Endpoint, quinn::Connection),
    ) -> (u16, Option<Trial>) {
        let mut settings = Settings::default();
        settings.enable_webtransport(1);
        let mut h3 = conn.open_uni().await.unwrap();
        settings.write(&mut h3).await.unwrap();
        let mut theirs = conn.accept_uni().await.unwrap();
        Settings::read(&mut theirs).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let ticket = offer["ticket"].as_str().unwrap();
        let url: url::Url = format!("https://desk.example:8443/{ticket}")
            .parse()
            .unwrap();
        let mut request = ConnectRequest::new(url);
        if let Some(origin) = origin {
            request = request.with_header(
                web_transport_proto::http::header::ORIGIN,
                origin.parse().unwrap(),
            );
        }
        request.write(&mut send).await.unwrap();
        let status = ConnectResponse::read(&mut recv).await.unwrap().status;
        if status != 200 {
            return (status.as_u16(), None);
        }
        let trial = Trial {
            conn,
            session: send,
            held: (endpoint, h3, theirs, recv),
        };
        (200, Some(trial))
    }

    /// A session that stands, whose control stream its page has not opened.
    pub async fn trial(&self, role: Role) -> Trial {
        let offer = self.offered(role, "").await;
        let quic = self.quic(&offer, self.addr, transport()).await;
        let (status, trial) = self.try_out(&offer, Some(ORIGIN), quic).await;
        assert_eq!(status, 200);
        trial.unwrap()
    }

    pub async fn page(&self, role: Role, query: &str) -> Page {
        let offer = self.offered(role, query).await;
        let (status, page) = self.connect(&offer, Some(ORIGIN)).await;
        assert_eq!(status, 200);
        page.unwrap()
    }
}

/// What a page holds of its session until it opens the control stream.
pub struct Trial {
    pub conn: quinn::Connection,
    session: quinn::SendStream,
    held: Held,
}

impl Trial {
    /// Try the path: a ping, and the server's answer to it.
    pub async fn ping(&self) {
        let ping = Bytes::from_static(&[0, 0x0B]);
        self.conn.send_datagram(ping.clone()).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), self.conn.read_datagram());
        assert_eq!(answer.await.expect("an answer").unwrap(), ping);
    }

    /// Open the control stream, which makes the server take the page.
    pub async fn begin(self) -> Page {
        let Trial {
            conn,
            session: send,
            held,
        } = self;
        let session = VarInt::try_from(quinn::VarInt::from(send.id()).into_inner()).unwrap();
        let (mut control, reader) = conn.open_bi().await.unwrap();
        let mut head = BytesMut::new();
        Frame::WEBTRANSPORT.encode(&mut head);
        session.encode(&mut head);
        control.write_all(&head).await.unwrap();
        let mut page = Page {
            conn,
            control,
            reader,
            frames: Reader::new(1 << 20),
            session: send,
            _held: held,
        };
        page.say(Kind::Pong, b"").await;
        page
    }
}

/// The endpoint and the streams that stay open for as long as the connection does.
type Held = (
    quinn::Endpoint,
    quinn::SendStream,
    quinn::RecvStream,
    quinn::RecvStream,
);

/// A page's end of a session.
pub struct Page {
    pub conn: quinn::Connection,
    pub control: quinn::SendStream,
    pub reader: quinn::RecvStream,
    frames: Reader,
    /// The page's end of its CONNECT.
    pub session: quinn::SendStream,
    _held: Held,
}

impl Page {
    /// End the session as a browser does, with `code`.
    pub async fn end(&mut self, code: u32) {
        self.session.write_all(&goodbye(code)).await.unwrap();
        self.session.finish().unwrap();
    }

    pub async fn say(&mut self, kind: Kind, payload: &[u8]) {
        self.say_having(0, kind, payload).await;
    }

    /// Say it having handed over `taken` bulk messages.
    pub async fn say_having(&mut self, taken: u32, kind: Kind, payload: &[u8]) {
        let head = header(kind, payload.len() as u32, taken);
        self.control.write_all(&head).await.unwrap();
        self.control.write_all(payload).await.unwrap();
    }

    /// The next control message, `None` once the stream ended.
    pub async fn next(&mut self) -> Option<(Kind, Bytes)> {
        loop {
            if let Some(framed) = self.frames.message().unwrap() {
                return Some((framed.kind, framed.data));
            }
            let read = self.reader.read_chunk(65536, true);
            let read = tokio::time::timeout(Duration::from_secs(5), read).await;
            let chunk = read.expect("a message in 5 s").ok()??;
            self.frames.push(&chunk.bytes);
        }
    }

    /// The code the server closes the session with.
    pub async fn close_code(&mut self) -> u16 {
        loop {
            let (kind, data) = self.next().await.expect("a close");
            if kind == Kind::Close {
                return u16::from_be_bytes([data[0], data[1]]);
            }
        }
    }

    /// The next text that holds `part`, pings answered on the way.
    pub async fn text(&mut self, part: &str) -> String {
        loop {
            let (kind, data) = self.next().await.expect("a text");
            if kind == Kind::Ping {
                self.say(Kind::Pong, &data).await;
            }
            let text = String::from_utf8_lossy(&data);
            if kind == Kind::Text && text.contains(part) {
                return text.into_owned();
            }
        }
    }
}

#[test]
fn localhost_is_served_where_browsers_look_for_it_first() {
    let beside = |addrs: &[&str]| {
        let addrs: Vec<SocketAddr> = addrs.iter().map(|a| a.parse().unwrap()).collect();
        super::localhost_beside(&addrs).map(|a| a.to_string())
    };
    assert_eq!(beside(&["127.0.0.1:8080"]).as_deref(), Some("[::1]:8080"));
    assert_eq!(beside(&["0.0.0.0:8080"]).as_deref(), Some("[::1]:8080"));
    assert_eq!(beside(&["127.0.0.1:8080", "[::1]:8080"]), None);
    assert_eq!(beside(&["0.0.0.0:8080", "[::]:8080"]), None);
    assert_eq!(beside(&["192.0.2.1:8080"]), None, "no loopback, none added");
}

#[tokio::test]
async fn localhost_that_is_taken_or_missing_leaves_the_rest_served() {
    let rig = Rig::new();
    let wt = WebTransport::new(rig.service.clone(), String::new());
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap();
    drop(free);
    // Where the machine has no IPv6 loopback there is nothing to take.
    let _taken = std::net::UdpSocket::bind(("::1", addr.port()));
    wt.serve(&[addr], false).unwrap();
    wt.stop().await;
}

#[tokio::test]
async fn a_page_gets_its_session_with_the_ticket_of_its_offer() {
    let served = served();
    let mut page = served.page(Role::Controller, "").await;
    assert_eq!(page.text("MODE").await, "MODE websockets");
    page.text("server_settings").await;
    page.say(Kind::Text, b"_sent,7").await;
    assert_eq!(page.text("_sent").await, "_sent,7");
}

#[tokio::test]
async fn a_ticket_is_spent_and_belongs_to_the_page_it_went_to() {
    let served = served();
    let offer = served.offered(Role::Controller, "").await;
    let (status, _) = served.connect(&offer, Some("https://evil.example")).await;
    assert_eq!(status, 403, "another site's page");
    let (status, _) = served.connect(&offer, Some(ORIGIN)).await;
    assert_eq!(status, 403, "the ticket was spent on the attempt");
    let offer = served.offered(Role::Controller, "").await;
    assert_eq!(served.connect(&offer, None).await.0, 403, "no origin");
    let offer = served.offered(Role::Controller, "").await;
    let (status, page) = served.connect(&offer, Some(ORIGIN)).await;
    assert_eq!((status, page.is_some()), (200, true));
    assert_eq!(served.connect(&offer, Some(ORIGIN)).await.0, 403, "spent");
}

#[tokio::test]
async fn another_sites_page_is_offered_nothing() {
    let served = served();
    for headers in [
        &[("host", "desk.example"), ("origin", "https://evil.example")][..],
        &[("host", "desk.example"), ("sec-fetch-site", "cross-site")],
        &[("host", "desk.example")],
    ] {
        let response = served.ask(Role::Controller, "", headers).await;
        assert_eq!(response.status(), 403, "{headers:?}");
    }
}

#[tokio::test]
async fn only_a_controller_picks_its_role() {
    let served = served();
    for (role, query, expected) in [
        (Role::Viewer, "?role=controller", "viewer"),
        (Role::Viewer, "", "viewer"),
        (Role::Controller, "?role=viewer", "viewer"),
        (Role::Controller, "", ""),
    ] {
        let offer = served.offered(role, query).await;
        let ticket = offer["ticket"].as_str().unwrap();
        let (claim, _) = served.wt.tickets.take(ticket, Instant::now()).unwrap();
        assert_eq!(claim.role, expected, "{role:?} asking {query:?}");
    }
}

#[tokio::test]
async fn an_unserved_transport_offers_nothing() {
    let served = served();
    served.wt.stop().await;
    let response = served
        .ask(
            Role::Controller,
            "",
            &[("host", "desk.example:8443"), ("origin", ORIGIN)],
        )
        .await;
    assert_eq!(response.status(), 204);
}

/// Whether nothing holds the UDP port `addr`, or lets go of it within a second.
async fn free(addr: SocketAddr) -> bool {
    for _ in 0..100 {
        if std::net::UdpSocket::bind(addr).is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// The mode left and taken up again: the sessions end with the port, which nothing holds then, and
/// the same port opens anew at once, for a page with a new offer.
#[tokio::test]
async fn the_port_is_open_in_its_mode_alone() {
    let served = served();
    for _ in 0..3 {
        let page = served.page(Role::Controller, "").await;
        served.wt.stop().await;
        let ended = tokio::time::timeout(Duration::from_secs(2), page.conn.closed()).await;
        assert!(ended.is_ok(), "its session ends with it");
        assert!(free(served.addr).await, "nobody holds the port");
        served.wt.open().await.unwrap();
        served.wt.open().await.expect("open already");
        // Left and taken up with nothing between.
        served.wt.stop().await;
        served.wt.open().await.unwrap();
    }
    served.wt.stop().await;
    assert!(free(served.addr).await);
    let _holder = std::net::UdpSocket::bind(served.addr).unwrap();
    let refused = served.wt.open().await.unwrap_err().to_string();
    assert!(refused.contains("cannot bind UDP"), "{refused}");
    served.wt.beside(Vec::new());
    assert!(!served.wt.has_addrs());
    assert!(matches!(served.wt.open().await, Err(ServeError::Nowhere)));
}

/// Audio comes in datagrams, and bulk messages in shards of their own, numbered; a page is told
/// once no more follow, and gets again what it asks for.
#[tokio::test]
async fn each_kind_of_message_takes_its_own_way() {
    let served = served();
    let mut page = served.page(Role::Controller, "").await;
    page.text("server_settings").await;
    let client = served.client();
    let video: Vec<u8> = [4u8, 1, 0, 9].into_iter().chain([7; 40_000]).collect();
    client.fire(Out::Binary(video.clone().into()));
    client.fire(Out::Binary(video.clone().into()));
    client.fire(Out::Binary(Bytes::from_static(&[1, 0, 42])));
    let mut shards: [Vec<Bytes>; 2] = Default::default();
    let mut audio = None;
    while audio.is_none() || shards.iter().any(|got| rebuild(got).is_none()) {
        let datagram = page.conn.read_datagram().await.unwrap();
        // Behind the quarter stream id of the only session, one byte.
        let body = datagram.slice(1..);
        if body[0] == OPCODE_SHARD {
            let number = u32::from_be_bytes(body[1..5].try_into().unwrap());
            shards[number as usize].push(body);
        } else {
            audio = Some(body);
        }
    }
    assert!(shards.iter().all(|got| rebuild(got).unwrap() == video));
    assert_eq!(audio.unwrap(), [1, 0, 42][..]);
    while page.next().await.unwrap().0 != Kind::Quiet {}

    let ask = |places: &[u8]| [&1u32.to_be_bytes()[..], places].concat();
    page.say(Kind::Again, &ask(&[0, 3])).await;
    assert_eq!(page.conn.read_datagram().await.unwrap()[1..], shards[1][3]);
    // All of them once, though asked for twice before the first answer could be there.
    tokio::time::sleep(Duration::from_millis(50)).await;
    page.say(Kind::Again, &ask(&[])).await;
    page.say(Kind::Again, &ask(&[])).await;
    for shard in &shards[1] {
        assert_eq!(page.conn.read_datagram().await.unwrap()[1..], shard[..]);
    }
    // What the page has is let go, and a request that crossed the word of it is no error.
    page.say_having(2, Kind::Again, &ask(&[])).await;
    client.fire(Out::Binary(video.clone().into()));
    let next = page.conn.read_datagram().await.unwrap();
    assert_eq!(next[2..6], 2u32.to_be_bytes(), "the next message follows");
    page.say_having(2, Kind::Again, &ask(&[])).await;
    page.conn
        .send_datagram(Bytes::from_static(&[0, 0x0B]))
        .unwrap();
    while page.conn.read_datagram().await.unwrap()[1..] != [0x0B] {}
    assert!(page.conn.close_reason().is_none());
}

/// A frame says after which control message it comes: the last that changes how it is read, and not
/// the cursor's or an echo, whose lost packet would keep a frame that came whole from the screen.
#[tokio::test]
async fn a_frame_waits_for_no_message_that_stands_alone() {
    let served = served();
    let mut page = served.page(Role::Viewer, "").await;
    page.text("server_settings").await;
    let client = served.client();
    let mut after = Vec::new();
    for text in [
        "",
        "cursor,{}",
        "_sent,7",
        r#"{"type":"stream_resolution"}"#,
        "cursor,{}",
    ] {
        if !text.is_empty() {
            client.fire(Out::text(text.to_owned()));
        }
        client.fire(Out::Binary(Bytes::from_static(&[4, 1, 0, 9, 7])));
        let shard = page.conn.read_datagram().await.unwrap().slice(1..);
        assert_eq!(shard[0], OPCODE_SHARD);
        after.push(u32::from_be_bytes(shard[5..9].try_into().unwrap()));
    }
    let first = after[0];
    let waits: Vec<u32> = after.iter().map(|count| count - first).collect();
    assert_eq!(
        waits,
        [0, 0, 0, 3, 3],
        "control messages each frame waits for"
    );
}

#[tokio::test]
async fn a_message_over_the_limit_ends_the_session() {
    let served = served();
    let mut page = served.page(Role::Controller, "").await;
    page.text("MODE").await;
    let head: [u8; HEADER] = header(Kind::Text, u32::MAX, 0);
    page.control.write_all(&head).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), page.conn.closed()).await;
    assert!(closed.is_ok(), "the server ends the connection");
}

/// A page tries the path of a session before it takes it, which costs nobody else anything.
#[tokio::test]
async fn a_trial_is_answered_and_known_to_nobody() {
    let served = served();
    let offer = served.offered(Role::Controller, "").await;
    let quic = served.quic(&offer, served.addr, transport()).await;
    let (status, trial) = served.try_out(&offer, Some(ORIGIN), quic).await;
    assert_eq!(status, 200);
    let trial = trial.unwrap();
    for _ in 0..3 {
        let ping = Bytes::from_static(&[0, 0x0B]);
        trial.conn.send_datagram(ping.clone()).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), trial.conn.read_datagram());
        assert_eq!(answer.await.expect("an answer").unwrap(), ping);
    }
    assert!(served.rig.service.clients().is_empty(), "no page yet");
    trial.begin().await.text("MODE").await;
    assert_eq!(served.rig.service.clients().len(), 1);
}

/// Pages of one address that lost UDP together try it again at about the same time. The guard
/// against pages that reload in a loop turns none of them away as it takes its session.
#[tokio::test]
async fn a_tried_session_is_not_debounced() {
    let served = served();
    let trial = served.trial(Role::Controller).await;
    trial.ping().await;
    let mut other = served.page(Role::Viewer, "").await;
    other.text("MODE").await;
    trial.begin().await.text("MODE").await;
    assert_eq!(served.rig.service.clients().len(), 2);
}

/// One that takes its session without trying it may be a page that reloads in a loop.
#[tokio::test]
async fn a_session_taken_at_once_is_debounced() {
    let served = served();
    let other = served.trial(Role::Viewer).await;
    let mut page = served.page(Role::Controller, "").await;
    page.text("MODE").await;
    assert_eq!(other.begin().await.close_code().await, 4029);
    assert_eq!(served.rig.service.clients().len(), 1);
}

/// That a page tried its session is its own word: one that reloads in a loop and says so passes the
/// guard a few times a minute.
#[tokio::test]
async fn a_loop_that_tries_its_sessions_is_debounced() {
    let served = served();
    let reload = async || {
        let trial = served.trial(Role::Controller).await;
        trial.ping().await;
        // The last connection a moment ago, however slow the machine.
        let just = |(_, at): &mut (String, f64)| *at = now();
        let service = &served.rig.service;
        service.st.lock().last_connections.iter_mut().for_each(just);
        let mut page = trial.begin().await;
        let passed = loop {
            match page.next().await.expect("a word") {
                (Kind::Close, code) => {
                    assert_eq!(code[..2], 4029u16.to_be_bytes());
                    break false;
                }
                (Kind::Text, text) if text.starts_with(b"MODE") => break true,
                _ => {}
            }
        };
        drop(page);
        for _ in 0..500 {
            if service.clients().is_empty() {
                return passed;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the page is still there");
    };
    assert!(reload().await, "the first of its address");
    for _ in 0..RETURNS_FREE {
        assert!(reload().await);
    }
    assert!(!reload().await);
    advance(RETURNS_WINDOW_S);
    assert!(reload().await, "a minute later");
    reset_clock();
}

/// A room of pages behind one address goes back together: one for each that is connected passes.
#[tokio::test]
async fn as_many_return_as_an_address_has_pages() {
    let rig = Rig::new();
    let mut state = rig.service.st.lock();
    let (room, other) = ([192, 0, 2, 1].into(), [192, 0, 2, 2].into());
    // Each has let go of its WebSocket, and those before it are back.
    for _ in 0..30 {
        assert!(state.takes_return(room, 1.0, 29));
    }
    assert!(state.takes_return(other, 1.0, 0), "another address");
    assert!(!state.takes_return(room, 1.0, 0));
    assert!(state.takes_return(room, 1.0 + RETURNS_WINDOW_S, 0));
}

/// After a switch of the link each page is awaited once. One that comes back on a session it tried
/// uses that up, so that no other page of its address passes the guard on it.
#[tokio::test]
async fn a_tried_session_uses_up_the_return_awaited() {
    let served = served();
    let (tried, other) = (
        served.trial(Role::Controller).await,
        served.trial(Role::Viewer).await,
    );
    tried.ping().await;
    let mut page = served.page(Role::Controller, "").await;
    page.text("MODE").await;
    served.rig.service.expect_back();
    served.rig.service.st.lock().moving.1 += 60.0;
    let mut back = tried.begin().await;
    back.text("MODE").await;
    assert_eq!(other.begin().await.close_code().await, 4029);
}
