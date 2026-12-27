/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A session against a stand-in for the server, over a real UDP socket: what each end puts on the
//! streams and in datagrams, what is asked for again, and which certificate is taken.

use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use selkies_wt::frame::{self, Framed, Kind, header, lane_header};
use selkies_wt::repair::{Head, shards};
use tokio_websockets::Message;
use url::Url;
use web_transport_proto::{ConnectRequest, ConnectResponse, Settings, StreamUni, VarInt, http};

use super::*;
use crate::link::Incoming;
use crate::reach::Reach;
use crate::tls::{aws_lc_provider, sha256_fingerprint};

const S: Duration = Duration::from_secs(5);

/// A server that takes one session.
struct StandIn {
    endpoint: Endpoint,
    base: Url,
    offer: Offer,
}

/// The server's end of a session once its control stream came.
struct Taken {
    conn: Connection,
    say: SendStream,
    hear: RecvStream,
    framed: frame::Reader,
    origin: Option<String>,
    _connect: (SendStream, RecvStream),
    _settings: (SendStream, RecvStream),
}

fn stand_in() -> StandIn {
    let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).expect("made");
    let hash = sha256_fingerprint(made.cert.der());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()));
    let mut tls = rustls::ServerConfig::builder_with_provider(aws_lc_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key)
        .expect("a certificate");
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = QuicServerConfig::try_from(tls).expect("QUIC's TLS");
    let config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let endpoint = Endpoint::server(config, ([127, 0, 0, 1], 0).into()).expect("a socket");
    let port = endpoint.local_addr().expect("an address").port();
    StandIn {
        endpoint,
        base: format!("http://127.0.0.1:{port}").parse().expect("a URL"),
        offer: Offer {
            port: None,
            hashes: vec![hash.trim_start_matches("sha256:").to_owned()],
            ticket: "one-time".to_owned(),
        },
    }
}

impl StandIn {
    /// Take a connection's session, a trial's pings answered until its control stream comes.
    async fn take(&self) -> Taken {
        let conn = self
            .endpoint
            .accept()
            .await
            .expect("one")
            .await
            .expect("a connection");
        let mut settings = Settings::default();
        settings.enable_webtransport(1);
        let mut ours = conn.open_uni().await.expect("a stream");
        settings.write(&mut ours).await.expect("sent");
        let mut theirs = conn.accept_uni().await.expect("a stream");
        assert!(
            Settings::read(&mut theirs)
                .await
                .expect("settings")
                .supports_webtransport()
                > 0
        );
        let (mut send, mut recv) = conn.accept_bi().await.expect("a CONNECT");
        let request = ConnectRequest::read(&mut recv).await.expect("a request");
        assert_eq!(request.url.path(), "/one-time");
        let origin = request.headers.get(http::header::ORIGIN);
        let origin = origin.and_then(|o| o.to_str().ok()).map(str::to_owned);
        let answer = ConnectResponse::new(http::StatusCode::OK);
        answer.write(&mut send).await.expect("answered");
        let (say, mut hear) = loop {
            tokio::select! {
                stream = conn.accept_bi() => break stream.expect("a control stream"),
                ping = conn.read_datagram() => conn.send_datagram(ping.expect("a ping")).expect("sent"),
            }
        };
        for _ in 0..2 {
            VarInt::read(&mut hear).await.expect("the session's prefix");
        }
        Taken {
            conn,
            say,
            hear,
            framed: frame::Reader::new(1 << 20),
            origin,
            _connect: (send, recv),
            _settings: (ours, theirs),
        }
    }
}

impl Taken {
    async fn says(&mut self, kind: Kind, mark: u32, payload: &[u8]) {
        let head = header(kind, payload.len() as u32, mark);
        self.say
            .write_all(&[&head[..], payload].concat())
            .await
            .expect("sent");
    }

    /// The next message of `kind`.
    async fn hears(&mut self, kind: Kind) -> Framed {
        let hearing = async {
            loop {
                while let Some(framed) = self.framed.message().expect("framed") {
                    if framed.kind == kind {
                        return framed;
                    }
                }
                let chunk = self.hear.read_chunk(65_536, true).await.expect("read");
                self.framed.push(&chunk.expect("more").bytes);
            }
        };
        tokio::time::timeout(S, hearing).await.expect("in time")
    }
}

/// The next message, and the arrivals told of before it.
async fn next(link: &mut Link) -> (Vec<(usize, bool)>, Message) {
    let mut arrived = Vec::new();
    loop {
        let got = tokio::time::timeout(S, link.incoming.next())
            .await
            .expect("in time");
        match got.expect("open").expect("no error") {
            Incoming::Arrived { data, newest } => arrived.push((data.len(), newest)),
            Incoming::Message(message) => return (arrived, message),
        }
    }
}

fn video(number: u8, len: usize) -> Bytes {
    [4, 1, 0, number]
        .into_iter()
        .chain(std::iter::repeat_n(number, len))
        .collect()
}

fn cut(number: u32, controls: u32, data: &Bytes) -> Vec<Bytes> {
    let head = Head {
        number,
        controls,
        round_trip: Duration::from_millis(2),
    };
    shards(&[0], head, data, 1000, 0.0, 0)
}

#[tokio::test]
async fn each_kind_of_message_comes_and_goes_its_own_way() {
    let server = stand_in();
    let (mut taken, mut link) = joined(&server).await;

    // Two frames, a shard of the first lost, and a text sent between them.
    let frames = [video(1, 5_000), video(2, 3_000)];
    let first = cut(0, 0, &frames[0]);
    for (i, shard) in first.iter().enumerate().filter(|(i, _)| *i != 2) {
        taken
            .conn
            .send_datagram(shard.clone())
            .unwrap_or_else(|e| panic!("shard {i}: {e}"));
    }
    taken.says(Kind::Text, 1, b"after the first").await;
    for shard in cut(1, 1, &frames[1]) {
        taken.conn.send_datagram(shard).expect("sent");
    }
    taken
        .conn
        .send_datagram(Bytes::from_static(&[0, 1, 0, 42]))
        .expect("sent");
    let (arrived, sound) = next(&mut link).await;
    assert_eq!(
        sound.as_payload()[..],
        [1, 0, 42],
        "sound waits for nothing"
    );
    assert!(
        arrived.iter().all(|a| *a == (frames[1].len(), true)),
        "{arrived:?}"
    );

    let asked = taken.hears(Kind::Again).await;
    let (number, places) = frame::again(&asked.data).expect("a request");
    assert_eq!((number, places), (0, &[[0, 2]][..]));
    taken.conn.send_datagram(first[2].clone()).expect("sent");
    let mut order = Vec::new();
    for _ in 0..3 {
        let (_, message) = next(&mut link).await;
        order.push(message.into_payload().to_vec());
    }
    assert_eq!(order[0], frames[0]);
    assert_eq!(order[1], b"after the first");
    assert_eq!(order[2], frames[1]);

    // A ping is answered in its place, and says what was handed over.
    taken.says(Kind::Ping, 2, b"12345678").await;
    let pong = taken.hears(Kind::Pong).await;
    assert_eq!((pong.mark, &pong.data[..]), (2, &b"12345678"[..]));

    link.out.send(Message::text("kd,65,0")).await.expect("sent");
    assert_eq!(taken.hears(Kind::Text).await.data, b"kd,65,0"[..]);
    link.out
        .send(Message::binary(Bytes::from_static(&[2, 9, 9])))
        .await
        .expect("sent");
    let mic = tokio::time::timeout(S, taken.conn.read_datagram())
        .await
        .expect("in time");
    assert_eq!(mic.expect("a datagram"), [0, 2, 9, 9][..], "the microphone");
    link.out
        .send(Message::binary(Bytes::from_static(&[6, 1, 1, 7])))
        .await
        .expect("sent");
    let camera = tokio::time::timeout(S, taken.conn.accept_uni())
        .await
        .expect("in time");
    let mut camera = camera.expect("a stream");
    let kind = VarInt::read(&mut camera).await.expect("a kind");
    assert_eq!(StreamUni(kind), StreamUni::WEBTRANSPORT);
    VarInt::read(&mut camera).await.expect("the session");
    let mut framed = [0; 13];
    camera.read_exact(&mut framed).await.expect("a frame");
    assert_eq!(framed, [2, 0, 0, 0, 4, 0, 0, 0, 0, 6, 1, 1, 7]);

    // One that no datagram carries comes on a stream of its own, and is as good as its shards.
    let mut stream = taken.conn.open_uni().await.expect("a stream");
    let mut head = BytesMut::new();
    StreamUni::WEBTRANSPORT.encode(&mut head);
    VarInt::from_u32(0).encode(&mut head);
    head.extend_from_slice(&lane_header(0, 2, 1));
    head.extend_from_slice(&frames[0]);
    stream.write_all(&head).await.expect("sent");
    stream.finish().expect("finished");
    let (arrived, message) = next(&mut link).await;
    assert_eq!(arrived, [(frames[0].len(), true)]);
    assert_eq!(message.as_payload()[..], frames[0]);

    taken
        .says(
            Kind::Close,
            9,
            &[&4000u16.to_be_bytes()[..], b"gone"].concat(),
        )
        .await;
    let (_, close) = next(&mut link).await;
    let (code, reason) = close.as_close().expect("a close");
    assert_eq!((u16::from(code), reason), (4000, "gone"));
}

/// Both ends of a session, what the client opened it with checked.
async fn joined(server: &StandIn) -> (Taken, Link) {
    let (mut taken, link) = tokio::join!(server.take(), async {
        let session = Session::open(&server.base, Reach::Anywhere, &server.offer).await;
        session.expect("a session").begin().await.expect("a link")
    });
    let origin = server.base.origin().ascii_serialization();
    assert_eq!(taken.origin.as_ref(), Some(&origin));
    assert_eq!(
        taken.hears(Kind::Pong).await.data.len(),
        0,
        "the first word"
    );
    (taken, link)
}

#[tokio::test]
async fn only_the_certificate_of_the_offer_is_taken() {
    let server = stand_in();
    let endpoint = server.endpoint.clone();
    tokio::spawn(async move { endpoint.accept().await.expect("one").await.map(drop) });
    let mut offer = server.offer.clone();
    offer.hashes = vec!["0".repeat(64), "no hash".to_owned()];
    let refused = Session::open(&server.base, Reach::Anywhere, &offer).await;
    let refused = refused.err().expect("another certificate").to_string();
    assert!(refused.contains("none its offer named"), "{refused}");
}

#[tokio::test]
async fn a_path_is_tried_before_it_is_taken() {
    let server = stand_in();
    let (taken, session) = tokio::join!(server.take(), async {
        let session = Session::open(&server.base, Reach::Anywhere, &server.offer)
            .await
            .expect("a session");
        assert!(session.holds().await, "every ping was answered");
        session.begin().await.expect("a link")
    });
    drop(session);
    let closed = tokio::time::timeout(S, taken.conn.closed()).await;
    assert!(closed.is_ok(), "a link let go ends its session");
}

/// Pings the server does not answer, though the connection stands, tell of a path that is silent.
#[tokio::test]
async fn silence_is_told_of_and_so_is_its_end() {
    let server = stand_in();
    let (mut taken, link) = joined(&server).await;
    let mut silent = link.silent.clone().expect("a link that notices");
    let begun = std::time::Instant::now();
    tokio::time::timeout(S, silent.changed())
        .await
        .expect("in time")
        .expect("told");
    assert!(*silent.borrow_and_update() && begun.elapsed() >= Duration::from_millis(1900));
    taken.says(Kind::Text, 0, b"here").await;
    tokio::time::timeout(S, silent.changed())
        .await
        .expect("in time")
        .expect("told");
    assert!(!*silent.borrow());
}
