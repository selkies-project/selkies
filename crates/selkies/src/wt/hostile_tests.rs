/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a peer that means harm gets: a stranger before a ticket, and a page after it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use serde_json::Value as Json;
use tokio::net::UdpSocket;
use tokio::time::timeout;
use web_transport_proto::{StreamUni, VarInt};

use super::tests::{ORIGIN, Page, Served, client, client_tls, rebuild, serve, served, transport};
use super::*;
use crate::core::Role;
use crate::ws::client::{Frame as Out, Liveness};
use crate::ws::host::TokenEntry;
use crate::ws::server::Timings;
use crate::ws::testkit::Rig;
use crate::wt::frame::{HEADER, Kind, header};
use crate::wt::handshakes::{PLACES_OF_ONE, UNPROVEN_OF_ONE};
use crate::wt::repair::OPCODE_SHARD;

/// Write to `send` until the peer takes no more for a while: what it took.
async fn fill(send: &mut quinn::SendStream, most: usize) -> usize {
    let chunk = vec![0u8; 64 * 1024];
    let mut taken = 0;
    while taken < most {
        match timeout(Duration::from_millis(400), send.write(&chunk)).await {
            Ok(Ok(n)) => taken += n,
            _ => break,
        }
    }
    taken
}

/// A wide client window, so that what stops the client is the server.
fn eager() -> quinn::TransportConfig {
    let mut transport = transport();
    transport.send_window(1 << 30);
    transport
}

/// A relay in front of the server, which counts what comes back, can move to another port, can
/// lose everything for a while, and can deliver out of order.
struct Relay {
    addr: SocketAddr,
    back: Arc<AtomicUsize>,
    moved: Arc<tokio::sync::Notify>,
    dark: Arc<AtomicBool>,
    /// Of so many of the server's next large packets every other one is lost.
    holes: Arc<AtomicUsize>,
    /// The largest packet of the server's so far.
    largest: Arc<AtomicUsize>,
    /// Every fifth of the server's packets comes a few milliseconds after those sent behind it.
    jumbled: Arc<AtomicBool>,
    /// Of a hundred packets so many are lost at random, each way.
    stray: Arc<AtomicUsize>,
}

/// Relay to `server`; past `most` datagrams of the client's nothing goes on.
async fn relay(server: SocketAddr, most: usize) -> Relay {
    relay_late(server, most, Duration::ZERO).await
}

/// The same, each datagram `late` on its way.
async fn relay_late(server: SocketAddr, most: usize, late: Duration) -> Relay {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = front.local_addr().unwrap();
    let back = Arc::new(AtomicUsize::new(0));
    let moved = Arc::new(tokio::sync::Notify::new());
    let dark = Arc::new(AtomicBool::new(false));
    let holes = Arc::new(AtomicUsize::new(0));
    let (count, moving, night) = (back.clone(), moved.clone(), dark.clone());
    let largest = Arc::new(AtomicUsize::new(0));
    let (left, most_back) = (holes.clone(), largest.clone());
    let jumbled = Arc::new(AtomicBool::new(false));
    let jumbling = jumbled.clone();
    let stray = Arc::new(AtomicUsize::new(0));
    let straying = stray.clone();
    tokio::spawn(async move {
        let mut up = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let mut client = None;
        let mut dice = 7919u64;
        let mut send = |socket: &Arc<UdpSocket>, data: &[u8], to: SocketAddr, more: Duration| {
            dice = dice
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let strays = (dice >> 33) as usize % 100 < straying.load(Ordering::Relaxed);
            if strays || night.load(Ordering::Relaxed) {
                return;
            }
            let (socket, data) = (socket.clone(), data.to_vec());
            tokio::spawn(async move {
                tokio::time::sleep(late + more).await;
                let _ = socket.send_to(&data, to).await;
            });
        };
        let (mut a, mut b) = (vec![0u8; 65536], vec![0u8; 65536]);
        let (mut sent, mut returned) = (0, 0);
        loop {
            tokio::select! {
                Ok((n, from)) = front.recv_from(&mut a) => {
                    client = Some(from);
                    sent += 1;
                    if sent <= most {
                        send(&up, &a[..n], server, Duration::ZERO);
                    }
                }
                Ok((n, _)) = up.recv_from(&mut b) => {
                    count.fetch_add(n, Ordering::Relaxed);
                    most_back.fetch_max(n, Ordering::Relaxed);
                    let holes = left.load(Ordering::Relaxed);
                    let counts = n > 1000 && holes > 0;
                    if counts {
                        left.store(holes - 1, Ordering::Relaxed);
                    }
                    let hole = counts && holes % 2 == 0;
                    returned += 1;
                    let overtaken = jumbling.load(Ordering::Relaxed) && returned % 5 == 0;
                    let more = Duration::from_millis(if overtaken { 5 } else { 0 });
                    if let Some(client) = client.filter(|_| !hole) {
                        send(&front, &b[..n], client, more);
                    }
                }
                () = moving.notified() => {
                    up = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                }
            }
        }
    });
    Relay {
        addr,
        back,
        moved,
        dark,
        holes,
        largest,
        jumbled,
        stray,
    }
}

/// Send one connection's first datagram and nothing after it: the relay, and the client's end.
async fn first_datagram(served: &Served) -> (Relay, quinn::Endpoint, quinn::Connecting) {
    let offer = served.offered(Role::Viewer, "").await;
    let relay = relay(served.addr, 1).await;
    let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let connecting = endpoint
        .connect_with(client(&offer, transport()), relay.addr, "localhost")
        .unwrap();
    (relay, endpoint, connecting)
}

#[tokio::test]
async fn a_stranger_holds_little_of_the_server_before_a_ticket() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let (_endpoint, conn) = served.quic(&offer, served.addr, eager()).await;
    let mut taken = 0;
    let mut streams = Vec::new();
    // HTTP/3's own first stream, a request that never ends, and whatever else may be opened.
    while let Ok(Ok(mut send)) = timeout(Duration::from_millis(200), conn.open_uni()).await {
        taken += fill(&mut send, 64 << 20).await;
        streams.push(send);
    }
    while let Ok(Ok((mut send, _recv))) = timeout(Duration::from_millis(200), conn.open_bi()).await
    {
        taken += fill(&mut send, 64 << 20).await;
        streams.push(send);
    }
    assert!(taken <= 128 * 1024, "{taken} bytes held for a stranger");
}

/// The certificate is small and the answer waits for the address: a forged sender is sent at most
/// three times what was sent in its name.
#[tokio::test]
async fn a_first_datagram_is_answered_with_three_times_its_size_at_most() {
    let served = served();
    let (relay, _endpoint, _connecting) = first_datagram(&served).await;
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let back = relay.back.load(Ordering::Relaxed);
    assert!(back > 0 && back <= 3 * 1200, "{back} bytes for 1200");
}

/// Past a few open handshakes a new address proves itself first, for less than it sent.
#[tokio::test]
async fn many_open_handshakes_have_the_next_prove_its_address() {
    let served = served();
    let mut held = Vec::new();
    for _ in 0..UNPROVEN_OF_ONE {
        held.push(first_datagram(&served).await);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (relay, _endpoint, _connecting) = first_datagram(&served).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let back = relay.back.load(Ordering::Relaxed);
    assert!(back > 0 && back < 400, "{back} bytes, more than a Retry");
    let page = timeout(Duration::from_secs(4), served.page(Role::Controller, "")).await;
    assert!(page.is_ok(), "a page still gets its session");
}

/// One address fills its share with connections that ask for nothing: the next is not answered, and
/// a page is once one of them ended.
#[tokio::test]
async fn an_address_past_its_share_waits_for_a_place_of_its_own() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let open = || served.quic(&offer, served.addr, transport());
    let mut held = futures::future::join_all((0..PLACES_OF_ONE).map(|_| open())).await;
    let next = timeout(Duration::from_millis(500), open()).await;
    assert!(next.is_err(), "one more than its share");
    let (_endpoint, conn) = held.pop().unwrap();
    conn.close(0u32.into(), b"");
    let page = timeout(Duration::from_secs(3), served.page(Role::Controller, "")).await;
    assert!(page.is_ok(), "a place given back is not taken again");
}

/// Nothing is taken from a connection before its handshake, where it could be replayed.
#[tokio::test]
async fn no_data_is_taken_ahead_of_the_handshake() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let mut tls = client_tls(&offer);
    tls.enable_early_data = true;
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let config = quinn::ClientConfig::new(Arc::new(crypto));
    let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let connect = || {
        endpoint
            .connect_with(config.clone(), served.addr, "localhost")
            .unwrap()
    };
    let first = connect().await.unwrap();
    // The session tickets come behind the handshake.
    tokio::time::sleep(Duration::from_millis(200)).await;
    first.close(0u32.into(), b"");
    assert!(connect().into_0rtt().is_err(), "resumed with early data");
}

#[tokio::test]
async fn a_connection_that_asks_for_no_session_ends() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let (_endpoint, conn) = served.quic(&offer, served.addr, transport()).await;
    let ended = timeout(HANDSHAKE_TIME + Duration::from_secs(1), conn.closed()).await;
    assert!(ended.is_ok(), "still open");
}

/// The answer to a made-up ticket ends the connection, though the peer takes none of it: one that
/// stayed would keep a place among the handshakes for good.
#[tokio::test]
async fn a_refusal_nobody_reads_still_ends_the_connection() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let mut transport = transport();
    // Less than any answer has.
    transport.stream_receive_window(2u32.into());
    transport.keep_alive_interval(Some(Duration::from_millis(500)));
    let (_endpoint, conn) = served.quic(&offer, served.addr, transport).await;
    let mut theirs = conn.accept_uni().await.unwrap();
    web_transport_proto::Settings::read(&mut theirs)
        .await
        .unwrap();
    let mut h3 = conn.open_uni().await.unwrap();
    let mut settings = web_transport_proto::Settings::default();
    settings.enable_webtransport(1);
    settings.write(&mut h3).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    let url: url::Url = "https://desk.example:8443/made-up".parse().unwrap();
    let request = web_transport_proto::ConnectRequest::new(url);
    request.write(&mut send).await.unwrap();
    let ended = timeout(Duration::from_secs(4), conn.closed()).await;
    assert!(ended.is_ok(), "still open");
}

/// A viewer who only asks cannot spend the tickets of everybody else, not with more asks than
/// there is room for (`TICKETS_MAX`).
#[tokio::test]
async fn one_who_only_asks_takes_no_other_pages_ticket() {
    let served = served();
    let controllers = served.offered(Role::Controller, "").await;
    for _ in 0..300 {
        served.offered(Role::Viewer, "").await;
    }
    let (status, _) = served.connect(&controllers, Some(ORIGIN)).await;
    assert_eq!(status, 200);
}

fn table(tokens: &[&str]) -> Option<Vec<(String, TokenEntry)>> {
    let entry = TokenEntry {
        role: "controller".into(),
        slot: Json::Null,
    };
    Some(
        tokens
            .iter()
            .map(|t| (t.to_string(), entry.clone()))
            .collect(),
    )
}

/// A ticket is worth no more than its token is when it is used, nor a session later.
#[tokio::test]
async fn a_revoked_token_opens_no_session_and_keeps_none() {
    let served = served();
    let mut offer = served.offered(Role::Controller, "").await;
    *served.rig.tokens.table.lock() = table(&["one", "two"]);
    let claim = |token: &str| Claim {
        token: token.into(),
        role: String::new(),
        slot: None,
        page: Default::default(),
        watches: false,
        origin: ORIGIN.into(),
    };
    let mut with = |token: &str| {
        offer["ticket"] = served.wt.tickets.issue(claim(token), Instant::now()).into();
        offer.clone()
    };
    let (late, early) = (with("one"), with("two"));
    let (status, page) = served.connect(&early, Some(ORIGIN)).await;
    assert_eq!(status, 200);
    let mut page = page.unwrap();
    page.text("MODE").await;
    *served.rig.tokens.table.lock() = table(&[]);
    served.rig.service.reconcile_clients().await;
    let closed = |mut page: super::tests::Page| async move {
        loop {
            match page.next().await {
                Some((Kind::Close, data)) => return u16::from_be_bytes([data[0], data[1]]),
                Some((Kind::Text, data)) if data.starts_with(b"MODE") => panic!("a session"),
                Some(_) => {}
                None => return 0,
            }
        }
    };
    assert_eq!(closed(page).await, 4002, "the open session ends");
    let (_, page) = served.connect(&late, Some(ORIGIN)).await;
    let code = closed(page.unwrap()).await;
    assert!(code >= 4000, "refused as the socket is: {code}");
}

/// A page's request for shards is no longer than a message has shards.
#[tokio::test]
async fn a_request_for_more_shards_than_there_are_ends_the_session() {
    let served = served();
    let mut page = served.page(Role::Viewer, "").await;
    page.text("MODE").await;
    let head: [u8; HEADER] = header(Kind::Again, 4 + 2 * 1024 * 1024, 0);
    page.control.write_all(&head).await.unwrap();
    assert!(
        timeout(Duration::from_secs(3), page.conn.closed())
            .await
            .is_ok()
    );
}

/// Audio with no way to go is let go, not kept for a stream the page never allows.
#[tokio::test]
async fn audio_a_page_takes_no_way_is_dropped() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let mut transport = transport();
    transport.datagram_receive_buffer_size(Some(64));
    transport.max_concurrent_uni_streams(1u32.into());
    let quic = served.quic(&offer, served.addr, transport).await;
    let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    let client = served.client();
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = tasks();
    for _ in 0..400 {
        client.fire(Out::Binary(Bytes::from(vec![1u8; 300])));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let more = tasks().saturating_sub(before);
    assert!(more <= 16, "{more} packets wait for a stream");
}

/// The page's close is read out of the HTTP/3 frame browsers put it in, its stream still open.
#[tokio::test]
async fn a_close_capsule_ends_the_session() {
    let served = served();
    let mut page = served.page(Role::Controller, "").await;
    page.text("MODE").await;
    let framed = super::tests::goodbye(0);
    // In two parts, as a path may cut it.
    page.session.write_all(&framed[..5]).await.unwrap();
    page.say(Kind::Text, b"_sent,1").await;
    page.text("_sent").await;
    page.session.write_all(&framed[5..]).await.unwrap();
    assert!(
        timeout(Duration::from_secs(3), page.conn.closed())
            .await
            .is_ok()
    );
}

/// Only the webcam's stream is read beside the control stream, one at a time.
#[tokio::test]
async fn streams_of_a_page_are_read_one_at_a_time() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let quic = served.quic(&offer, served.addr, eager()).await;
    let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    let mut page = page.unwrap();
    page.text("MODE").await;
    let conn = page.conn.clone();
    let answering = tokio::spawn(async move {
        while let Some((kind, data)) = page.next().await {
            if kind == Kind::Ping {
                page.say(Kind::Pong, &data).await;
            }
        }
    });
    let mut taken = 0;
    let mut streams = Vec::new();
    while let Ok(Ok(mut send)) = timeout(Duration::from_millis(200), conn.open_uni()).await {
        let mut head = BytesMut::new();
        StreamUni::WEBTRANSPORT.encode(&mut head);
        VarInt::from_u32(0).encode(&mut head);
        // A message that never ends.
        head.extend_from_slice(&header(Kind::Binary, 8 << 20, 0));
        head.put_u8(6);
        if !matches!(
            timeout(Duration::from_millis(200), send.write_all(&head)).await,
            Ok(Ok(()))
        ) {
            break;
        }
        taken += fill(&mut send, 7 << 20).await;
        streams.push(send);
    }
    assert!(conn.close_reason().is_none());
    answering.abort();
    assert!(taken <= 13 << 20, "{} MiB held", taken >> 20);
}

/// A page that takes no frames, though it goes on asking, is let go before what waits for it grows
/// past a bound.
#[tokio::test]
async fn frames_a_page_takes_no_way_do_not_pile_up() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_receive_buffer_size(None);
    transport.max_concurrent_uni_streams(1u32.into());
    let quic = served.quic(&offer, served.addr, transport).await;
    let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    let client = served.client();
    let conn = page.conn.clone();
    // A reply releases the frame held ahead of it.
    let mut frame = vec![7; 1 << 20];
    frame[..4].copy_from_slice(&[4, 1, 0, 9]);
    let frame = Bytes::from(frame);
    for i in 0..40 {
        client.fire(Out::Binary(frame.clone()));
        let echo = format!("_sent,{i}");
        let head = header(Kind::Text, echo.len() as u32, 0);
        let _ = page.control.write_all(&head).await;
        let _ = page.control.write_all(echo.as_bytes()).await;
        let echoed = async { while page.next().await.is_some_and(|(_, data)| data != echo) {} };
        let _ = timeout(Duration::from_millis(100), echoed).await;
        if conn.close_reason().is_some() {
            break;
        }
    }
    assert!(conn.close_reason().is_some(), "40 MiB held");
}

/// A page that keeps its connection alive and reads nothing of its control stream is let go as one
/// whose socket takes nothing: whoever sends to it waits for it until then.
#[tokio::test]
async fn a_page_that_reads_nothing_is_let_go() {
    let served = serve(Rig::with_timings(Timings {
        reconnect_grace_s: 0.05,
        hidden_owner_handoff_s: 0.05,
        idle_owner_handoff_s: 3.0,
        backpressure_check_s: 3600.0,
        liveness: Liveness {
            stall_s: 1.0,
            probe_s: 0.05,
        },
    }));
    let offer = served.offered(Role::Viewer, "").await;
    let quic = served.quic(&offer, served.addr, transport()).await;
    let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    let client = served.client();
    client.fire(Out::text("x".repeat(8 << 20)));
    page.say(Kind::Text, b"_sent,1").await;
    // The answer to each ping is acknowledged.
    for _ in 0..30 {
        let _ = page.conn.send_datagram(Bytes::from_static(&[0, 0x0B]));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(client.aborted(), "still waited for");
}

/// What the server takes a session's end for, once it has seen it.
async fn close_code(client: &crate::ws::client::Client) -> Option<u16> {
    let ended = async {
        while client.close_code().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let _ = timeout(Duration::from_secs(10), ended).await;
    client.close_code()
}

/// A page whose stream is let to bring it `window` bytes ahead of what it reads.
async fn narrow(served: &Served, role: Role, window: u32) -> Page {
    let offer = served.offered(role, "").await;
    let mut transport = transport();
    transport.stream_receive_window(window.into());
    let quic = served.quic(&offer, served.addr, transport).await;
    let (status, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    assert_eq!(status, 200);
    page.unwrap()
}

/// The table changes while the handshake waits for the page to read its first text, when no
/// reconciliation can find the page yet.
#[tokio::test]
async fn a_token_revoked_during_its_handshake_opens_no_session() {
    for left in [vec![], vec!["t"]] {
        let served = served();
        let mut offer = served.offered(Role::Controller, "").await;
        *served.rig.tokens.table.lock() = table(&["t"]);
        let claim = Claim {
            token: "t".into(),
            role: String::new(),
            slot: None,
            page: Default::default(),
            watches: false,
            origin: ORIGIN.into(),
        };
        offer["ticket"] = served.wt.tickets.issue(claim, Instant::now()).into();
        let mut transport = transport();
        transport.stream_receive_window(8u32.into());
        let quic = served.quic(&offer, served.addr, transport).await;
        let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
        let mut page = page.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(served.rig.service.clients().is_empty(), "listed already");
        let mut changed = table(&left);
        for (_, entry) in changed.iter_mut().flatten() {
            entry.role = "viewer".into();
        }
        *served.rig.tokens.table.lock() = changed;
        served.rig.service.reconcile_clients().await;
        page.say(Kind::Text, b"kd,97").await;
        let code = loop {
            match page.next().await {
                Some((Kind::Close, data)) => break u16::from_be_bytes([data[0], data[1]]),
                Some(_) => {}
                None => break 0,
            }
        };
        assert_eq!(code, 4001);
        assert!(served.rig.input.messages.lock().is_empty(), "its input");
        assert!(served.rig.service.clients().is_empty(), "its session");
    }
}

/// The settings a viewer sends start its own view and nothing else, however often it does.
#[tokio::test]
async fn a_viewers_settings_said_again_reach_nobody_else() {
    let served = served();
    let owner = served.rig.owner("a").await;
    let mut viewer = served.page(Role::Viewer, "").await;
    viewer.text("server_settings").await;
    viewer.say(Kind::Text, b"SETTINGS,{}").await;
    viewer.text("stream_resolution").await;
    viewer.say(Kind::Text, b"_sent,1").await;
    viewer.text("_sent,1").await;
    let capture = served.rig.primary_capture();
    let idrs = capture.count("idr");
    owner.clear().await;
    for _ in 0..50 {
        viewer.say(Kind::Text, b"SETTINGS,{}").await;
    }
    viewer.say(Kind::Text, b"_sent,2").await;
    viewer.text("stream_resolution").await;
    viewer.text("_sent,2").await;
    let told = owner.texts().await;
    let told = told.iter().filter(|t| t.contains("stream_resolution"));
    assert_eq!(told.count(), 0, "the owner is told");
    let asked = capture.count("idr") - idrs;
    assert!(asked <= 1, "{asked} key frames");
}

/// A page's pings are answered from what a datagram's queue holds, and on its stream not at all:
/// no answer waits for it to read.
#[tokio::test]
async fn a_page_that_pings_without_end_leaves_no_answer_waiting() {
    let served = served();
    let mut page = served.page(Role::Viewer, "").await;
    page.text("server_settings").await;
    let mut ping = BytesMut::from(&header(Kind::Ping, 125, 0)[..]);
    ping.put_bytes(7, 125);
    let pings = ping.repeat(500);
    for _ in 0..40 {
        page.control.write_all(&pings).await.unwrap();
        for _ in 0..100 {
            let _ = page.conn.send_datagram(Bytes::from_static(&[0, 0x0B]));
        }
    }
    page.say(Kind::Text, b"_sent,1").await;
    loop {
        let (kind, data) = page.next().await.expect("its session");
        assert_ne!(kind, Kind::Pong, "an answer on the stream");
        if data == "_sent,1" {
            break;
        }
    }
}

/// Whether `client` leaves the pages the server has within `seconds`.
async fn leaves(served: &Served, client: &Arc<crate::ws::client::Client>, seconds: u64) -> bool {
    let gone = async {
        while served
            .rig
            .service
            .clients()
            .iter()
            .any(|c| c.id == client.id)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(Duration::from_secs(seconds), gone).await.is_ok()
}

/// Answers the page asks for and does not read are held to a number, as on a socket.
#[tokio::test]
async fn a_page_that_reads_no_answers_is_dropped() {
    let served = served();
    let mut page = narrow(&served, Role::Viewer, 4096).await;
    page.text("server_settings").await;
    let client = served.client();
    let mut asks = BytesMut::new();
    for _ in 0..100_000 {
        asks.extend_from_slice(&header(Kind::Text, 7, 0));
        asks.extend_from_slice(b"_sent,1");
    }
    let asked = timeout(Duration::from_secs(5), page.control.write_all(&asks));
    let (_, left) = tokio::join!(asked, leaves(&served, &client, 8));
    assert!(left && client.aborted(), "its answers are still kept");
}

/// A page that reads nothing neither holds up the one that takes its place nor keeps one beside it.
#[tokio::test]
async fn a_page_that_reads_nothing_is_taken_over() {
    const SETTINGS: &[u8] =
        br#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#;
    let served = served();
    let mut old = narrow(&served, Role::Controller, 1024).await;
    old.text("server_settings").await;
    let client = served.client();
    old.say(Kind::Text, SETTINGS).await;
    client.fire(Out::text("x".repeat(1 << 20)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    served.rig.service.st.lock().last_connections.clear();
    let mut new = served.page(Role::Controller, "").await;
    new.text("server_settings").await;
    new.say(Kind::Text, SETTINGS).await;
    let shown = timeout(Duration::from_secs(4), new.text("stream_resolution"));
    let (shown, left) = tokio::join!(shown, leaves(&served, &client, 4));
    assert!(shown.is_ok(), "the new page waits for the old one");
    assert!(left, "the old page keeps its place");
    assert_eq!(served.rig.service.clients().len(), 1);
}

/// A close reaches the page, with its code, though frames were on their way, and the server takes
/// the end for the close it asked for: a cut would leave the page's keys down.
#[tokio::test]
async fn a_close_amid_frames_is_read_and_remembered() {
    let served = served();
    let mut page = served.page(Role::Controller, "").await;
    page.text("server_settings").await;
    let client = served.client();
    client.fire(Out::Binary(
        [4u8, 1, 0, 9].into_iter().chain([7; 40_000]).collect(),
    ));
    client.fire(Out::Close {
        code: 4002,
        reason: "revoked".into(),
    });
    let code = loop {
        let (kind, data) = page.next().await.expect("a close");
        if kind == Kind::Close {
            break u16::from_be_bytes([data[0], data[1]]);
        }
    };
    assert_eq!(code, 4002);
    // Past the time after which the lane says that it is quiet.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        page.conn.close_reason().is_none(),
        "ended before the page did"
    );
    page.conn.close(0u32.into(), b"");
    assert_eq!(close_code(&client).await, Some(4002));
}

/// What a page's end says of it: a tab that closes says goodbye, one that means to come back does
/// not, and its keys stay down for it.
#[tokio::test]
async fn a_goodbye_is_told_from_a_cut() {
    for (code, told) in [
        (None, Some(1001)),
        (Some(0), Some(1001)),
        (Some(1), Some(1006)),
    ] {
        let served = served();
        let mut page = served.page(Role::Controller, "").await;
        page.text("server_settings").await;
        let client = served.client();
        match code {
            None => page.conn.close(0u32.into(), b""),
            Some(code) => page.end(code).await,
        }
        assert_eq!(close_code(&client).await, told, "{code:?}");
    }
}

/// The server's settings come with its first answer, so a browser may ask for its session a round
/// trip after it began. A busy machine can be late with a packet, but not hurry one, so the
/// fastest of three counts.
#[tokio::test]
async fn the_settings_come_with_the_first_answer() {
    let served = served();
    let trip = Duration::from_millis(400);
    let mut took = Duration::MAX;
    for _ in 0..3 {
        let offer = served.offered(Role::Viewer, "").await;
        let relay = relay_late(served.addr, usize::MAX, trip / 2).await;
        let began = Instant::now();
        let (_endpoint, conn) = served.quic(&offer, relay.addr, transport()).await;
        let mut theirs = conn.accept_uni().await.unwrap();
        web_transport_proto::Settings::read(&mut theirs)
            .await
            .unwrap();
        took = took.min(began.elapsed());
        if took < trip * 3 / 2 {
            return;
        }
    }
    panic!("{took:?} at a round trip of {trip:?}");
}

/// A page behind a router that gives it another port goes on.
#[tokio::test]
async fn a_session_outlives_a_new_address() {
    let served = served();
    let offer = served.offered(Role::Controller, "").await;
    let relay = relay(served.addr, usize::MAX).await;
    let quic = served.quic(&offer, relay.addr, transport()).await;
    let (status, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    assert_eq!(status, 200);
    let mut page = page.unwrap();
    page.text("server_settings").await;
    relay.moved.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;
    page.say(Kind::Text, b"_sent,9").await;
    assert_eq!(page.text("_sent").await, "_sent,9");
}

/// An outage leaves the server's window full of what was lost in it. The page's first ping after
/// it is answered all the same, not once QUIC's next probe is due, whenever that is.
#[tokio::test]
async fn the_first_ping_after_an_outage_is_answered() {
    for dark in [600, 1300, 1800] {
        let served = served();
        let offer = served.offered(Role::Viewer, "").await;
        let relay = relay(served.addr, usize::MAX).await;
        let quic = served.quic(&offer, relay.addr, transport()).await;
        let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
        let mut page = page.unwrap();
        page.text("server_settings").await;
        let client = served.client();
        // What the page acknowledges late would be a sign of its own.
        tokio::time::sleep(Duration::from_millis(200)).await;
        relay.dark.store(true, Ordering::Relaxed);
        for i in 0..dark / 100 {
            // Of any length, so that packets are too.
            let frame = [4u8, 1, 0, 9]
                .into_iter()
                .chain(vec![7; 60_000 + 317 * i as usize]);
            client.fire(Out::Binary(frame.collect()));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        while let Ok(Ok(_)) = timeout(Duration::from_millis(1), page.conn.read_datagram()).await {}
        relay.dark.store(false, Ordering::Relaxed);
        let ping = Bytes::from_static(&[0, 0x0B]);
        page.conn.send_datagram(ping).unwrap();
        let heard = timeout(Duration::from_millis(150), page.conn.read_datagram()).await;
        assert!(heard.is_ok(), "after {dark} ms");
    }
}

/// A download that starts beside the stream has the hop drop many of its packets at once, which
/// QUIC would take for a path that swallows large ones. No packet is larger than any path has to
/// carry, so what is asked for again always fits one.
#[tokio::test]
async fn what_a_burst_of_losses_took_comes_again() {
    const MESSAGES: usize = 16;
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let relay = relay_late(served.addr, usize::MAX, Duration::from_millis(20)).await;
    let quic = served.quic(&offer, relay.addr, transport()).await;
    let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    let client = served.client();
    let frame: Vec<u8> = [4u8, 1, 0, 9].into_iter().chain([7; 9_000]).collect();
    // Time for the path to show what it carries.
    let mut number = 0u32;
    for _ in 0..12 {
        for _ in 0..6 {
            client.fire(Out::Binary(frame.clone().into()));
            number += 1;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        while let Ok(Ok(_)) = timeout(Duration::from_millis(1), page.conn.read_datagram()).await {}
    }
    let largest = relay.largest.load(Ordering::Relaxed);
    assert!(largest <= 1200, "a packet of {largest}");
    page.say_having(number, Kind::Again, &0u32.to_be_bytes())
        .await;
    relay.holes.store(MESSAGES * 9, Ordering::Relaxed);
    for _ in 0..MESSAGES {
        client.fire(Out::Binary(frame.clone().into()));
    }
    let mut got: Vec<Vec<Bytes>> = vec![Vec::new(); MESSAGES];
    let mut whole = [false; MESSAGES];
    let mut asked = std::time::Instant::now();
    let all = timeout(Duration::from_secs(20), async {
        while whole.contains(&false) {
            let next = timeout(Duration::from_millis(20), page.conn.read_datagram()).await;
            if let Ok(datagram) = next {
                let body = datagram.unwrap().slice(1..);
                let of = u32::from_be_bytes(body[1..5].try_into().unwrap()).checked_sub(number);
                if body[0] == OPCODE_SHARD
                    && let Some(at) = of
                {
                    got[at as usize].push(body);
                    whole[at as usize] |= rebuild(&got[at as usize]).is_some();
                }
            }
            if asked.elapsed() > Duration::from_millis(100) {
                asked = std::time::Instant::now();
                for (at, _) in whole.iter().enumerate().filter(|(_, whole)| !**whole) {
                    let which = (number + at as u32).to_be_bytes();
                    page.say_having(number, Kind::Again, &which).await;
                }
            }
        }
    });
    assert!(all.await.is_ok(), "all of it comes");
}

/// A path that loses one packet in seven at random, both ways, still brings a stream of 8 Mbit/s: its
/// frames come whole, by their parity, about as soon as they do where nothing is lost.
#[tokio::test]
async fn a_path_that_loses_much_at_random_carries_the_picture() {
    const FRAMES: u32 = 480;
    const COUNTED: u32 = 180;
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let relay = relay_late(served.addr, usize::MAX, Duration::from_millis(25)).await;
    let quic = served.quic(&offer, relay.addr, transport()).await;
    let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    relay.stray.store(15, Ordering::Relaxed);
    let client = served.client();
    let frame: Bytes = [4u8, 1, 0, 9].into_iter().chain([7; 16_600]).collect();
    let mut joiner = selkies_wt::join::Joiner::default();
    let mut soon = 0;
    let began = Instant::now();
    let due = |number: u32| began + Duration::from_micros(16_667) * number;
    // A machine that falls behind sends late, which is no delay of the path
    let mut sent = Vec::new();
    for number in 0..FRAMES + 12 {
        if number < FRAMES {
            sent.push(Instant::now());
            client.fire(Out::Binary(frame.clone()));
        }
        let until = due(number + 1).into();
        while let Ok(datagram) = tokio::time::timeout_at(until, page.conn.read_datagram()).await {
            let body = datagram.unwrap().slice(1..);
            let now = Instant::now();
            if body[0] == OPCODE_SHARD
                && let Ok(Some(whole)) = joiner.push(&body, now)
                && whole.number >= COUNTED
                && now < sent[whole.number as usize] + Duration::from_millis(100)
            {
                soon += 1;
            }
        }
    }
    let of = FRAMES - COUNTED;
    assert!(soon * 100 >= of * 95, "{soon} of {of} frames came in time");
}

/// A path that delivers out of order loses nothing by it, so the server pays for no parity, which
/// it adds for the loss it measures.
#[tokio::test]
async fn packets_out_of_order_are_not_taken_for_lost() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let relay = relay_late(served.addr, usize::MAX, Duration::from_millis(100)).await;
    let quic = served.quic(&offer, relay.addr, transport()).await;
    let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    relay.jumbled.store(true, Ordering::Relaxed);
    let client = served.client();
    let frame: Vec<u8> = [4u8, 1, 0, 9].into_iter().chain([7; 20_000]).collect();
    let (mut data, mut parity) = (0u32, 0u32);
    for left in (0..40).rev() {
        client.fire(Out::Binary(frame.clone().into()));
        // After the last frame a round trip and a half, for what of it and of those before it is
        // still on its way.
        let read = Duration::from_millis(if left == 0 { 300 } else { 33 });
        let until = tokio::time::Instant::now() + read;
        while let Ok(datagram) = tokio::time::timeout_at(until, page.conn.read_datagram()).await {
            let body = datagram.unwrap().slice(1..);
            if body[0] == OPCODE_SHARD {
                // The shard's place in its block, and how many of the block's are data.
                let (place, of) = (body[14], body[15]);
                *(if place < of { &mut data } else { &mut parity }) += 1;
            }
        }
    }
    assert!(data > 100, "{data} shards of data came");
    assert_eq!(parity, 0, "shards of parity beside {data} of data");
}

/// Open the line of the session `offer` gave a ticket for, over a real TCP socket: the answer's
/// status and the connection.
async fn line(served: &Served, ticket: &str) -> (u16, tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let router = routes().with_state(served.wt.clone()).into_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET /api/webtransport/line HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Protocol: selkies, selkies.line.{ticket}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        answer.push(stream.read_u8().await.unwrap());
    }
    let answer = String::from_utf8(answer).unwrap();
    (answer[9..12].parse().unwrap(), stream)
}

/// A page that owns the primary display with its keys down, its path through a relay, and its line.
async fn holding(served: &Served) -> (Relay, super::tests::Page, tokio::net::TcpStream) {
    let offer = served.offered(Role::Controller, "").await;
    let relay = relay(served.addr, usize::MAX).await;
    let (status, line) = line(served, offer["ticket"].as_str().unwrap()).await;
    assert_eq!(status, 101);
    let quic = served.quic(&offer, relay.addr, transport()).await;
    let (_, page) = served.ask_for_session(&offer, Some(ORIGIN), quic).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    let settings = r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a","encoder":"h264enc"}"#;
    page.say(Kind::Text, settings.as_bytes()).await;
    page.say(Kind::Text, b"_sent,1").await;
    page.text("_sent,1").await;
    (relay, page, line)
}

fn graced(reconnect_grace_s: f64) -> Served {
    serve(Rig::with_timings(Timings {
        reconnect_grace_s,
        backpressure_check_s: 3600.0,
        ..Timings::default()
    }))
}

/// Nothing comes of a client that was killed but its line's end, and its keys are let go as those of
/// a WebSocket's are: once the time to come back has passed since then.
#[tokio::test]
async fn a_client_that_was_killed_holds_its_keys_no_longer_than_over_a_socket() {
    let served = graced(1.5);
    let (relay, _page, line) = holding(&served).await;
    let client = served.client();
    relay.dark.store(true, Ordering::Relaxed);
    let killed = Instant::now();
    drop(line);
    assert_eq!(close_code(&client).await, Some(1006), "cut");
    let released = || *served.rig.input.released.lock();
    assert_eq!(released(), 0, "it may come back");
    while released() == 0 && killed.elapsed() < Duration::from_secs(8) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let after = killed.elapsed().as_secs_f64();
    assert!((1.4..1.9).contains(&after), "let go after {after} s");
}

/// Neither end alone is the client's: a proxy drops the line, and a path stalls.
#[tokio::test]
async fn a_line_dropped_or_a_path_that_stalls_ends_no_session() {
    let served = graced(0.05);
    let (relay, mut page, line) = holding(&served).await;
    let client = served.client();
    relay.dark.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(3)).await;
    relay.dark.store(false, Ordering::Relaxed);
    page.say(Kind::Text, b"_sent,2").await;
    page.text("_sent,2").await;
    drop(line);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    page.say(Kind::Text, b"_sent,3").await;
    page.text("_sent,3").await;
    assert_eq!(client.close_code(), None);
    assert_eq!(*served.rig.input.released.lock(), 0);
}

/// One ticket opens any number of sockets for as long as its session stands: the session holds two,
/// and is not told of the end of those that went for newer ones.
#[tokio::test]
async fn a_session_holds_no_more_than_two_lines() {
    let served = served();
    let offer = served.offered(Role::Viewer, "").await;
    let ticket = offer["ticket"].as_str().unwrap();
    let (_, page) = served.connect(&offer, Some(ORIGIN)).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    let mut open = std::collections::VecDeque::new();
    for turn in 0..20 {
        let (status, socket) = line(&served, ticket).await;
        assert_eq!(status, 101);
        open.push_back(socket);
        if open.len() > 2 {
            let mut oldest = open.pop_front().unwrap();
            let mut rest = Vec::new();
            let over = tokio::io::AsyncReadExt::read_to_end(&mut oldest, &mut rest);
            let ended = timeout(Duration::from_secs(5), over).await;
            assert!(ended.is_ok(), "turn {turn}: the oldest still stands");
            // Behind the ping a line opens with.
            assert_eq!(rest.get(..3), Some(&[0x89, 0, 0x88][..]), "with a close");
        }
    }
    let session = served.wt.tickets.line(ticket).unwrap().upgrade().unwrap();
    assert_eq!(session.ended(), None, "nothing told the session");
    for socket in &mut open {
        let mut ping = [0; 2];
        let read = tokio::io::AsyncReadExt::read_exact(socket, &mut ping);
        assert_eq!(read.await.unwrap(), 2);
        let read = tokio::io::AsyncReadExt::read(socket, &mut ping);
        let read = timeout(Duration::from_millis(100), read).await;
        assert!(read.is_err(), "the last two stand");
    }
    // Their end still tells, and leaves room again.
    drop(open);
    while session.ended().is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_line_takes_the_ticket_of_a_session() {
    let served = served();
    assert_eq!(line(&served, "made-up").await.0, 403);
    let offer = served.offered(Role::Viewer, "").await;
    let ticket = offer["ticket"].as_str().unwrap();
    assert_eq!(line(&served, ticket).await.0, 101, "ahead of the session");
    let (_, page) = served.connect(&offer, Some(ORIGIN)).await;
    let mut page = page.unwrap();
    page.text("server_settings").await;
    let (status, mut open) = line(&served, ticket).await;
    assert_eq!(status, 101, "and again during it");
    let client = served.client();
    page.end(0).await;
    assert_eq!(close_code(&client).await, Some(1001));
    drop(client);
    let mut rest = Vec::new();
    let over = tokio::io::AsyncReadExt::read_to_end(&mut open, &mut rest);
    let _ = timeout(Duration::from_secs(5), over)
        .await
        .expect("over with it");
    assert_eq!(line(&served, ticket).await.0, 403, "and not after");
}
