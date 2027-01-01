//! The ICE suites on this layer: ICE-lite, the UDP and TCP muxes, the port window, the
//! remote candidate bounds, consent freshness, and the topology, all on loopback with real
//! sockets and a hand-rolled peer where the browser's side has to be scripted.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot};

use super::candidate::{Candidate, CandidateType, TcpType, candidate_priority};
use super::config::{IceConfig, IceMuxes, IceServer, IceTopology, open_muxes};
use super::connection::{ConnectionEvent, IceConnection, IceParameters, MAX_AUTHENTICATED};
use super::gather::{bind_udp, host_addresses};
use super::lite::LiteTimings;
use super::mux::{MAX_STREAMS, MAX_UNCLAIMED, TcpMux, UdpMux, inbound_channel};
use super::stun::{self, Class, Role};
use super::{IceState, Inbound, Packet, Protocol};

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LOOPBACK_V6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

/// Held around spawning coturn, and shared by the tests that rebind a port they just closed:
/// a forked child holds a copy of every socket until it execs, keeping a closed port bound.
static FORK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Held by each test that opens a crowd of sockets: all the crowds at once, beside the other tests,
/// are more than the 1024 files a process may usually have open.
static CROWD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind((LOOPBACK, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind((LOOPBACK, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn loopback_config(controlling: bool, lite: bool) -> IceConfig {
    IceConfig {
        controlling,
        lite,
        use_ipv6: false,
        addresses: Some(vec![LOOPBACK]),
        ..IceConfig::default()
    }
}

/// One connection driven to completion in a test: its inbound channel, the data it received,
/// and the STUN requests the peer sent it.
struct Harness {
    conn: IceConnection,
    rx: mpsc::Receiver<Inbound>,
    data: Vec<BytesMut>,
    requests_seen: usize,
    events: Vec<ConnectionEvent>,
    /// Drop what arrives, as a cut path does.
    deaf: bool,
}

impl Harness {
    async fn new(config: IceConfig) -> Harness {
        Self::with_timings(config, LiteTimings::default()).await
    }

    async fn with_timings(config: IceConfig, timings: LiteTimings) -> Harness {
        let (tx, mut rx) = inbound_channel();
        let mut conn = IceConnection::new(config, tx, timings).unwrap();
        conn.gather(&mut rx).await.unwrap();
        Harness {
            conn,
            rx,
            data: Vec::new(),
            requests_seen: 0,
            events: Vec::new(),
            deaf: false,
        }
    }

    fn completed(&self) -> bool {
        matches!(self.conn.state(), IceState::Connected | IceState::Completed)
            && self.conn.selected_pair().is_some()
    }

    fn host_candidates(&self) -> Vec<Candidate> {
        self.conn
            .local_candidates()
            .iter()
            .filter(|c| c.kind == CandidateType::Host)
            .cloned()
            .collect()
    }

    /// One step: the next inbound message or the agent's next deadline, whichever comes first,
    /// and never later than `until`.
    async fn step(&mut self, until: tokio::time::Instant) {
        let deadline = self
            .conn
            .poll_timeout()
            .map(tokio::time::Instant::from_std)
            .unwrap_or(until)
            .min(until);
        tokio::select! {
            message = self.rx.recv() => {
                if let Some(message) = message.filter(|_| !self.deaf) {
                    if let Inbound::Packet(p) = &message
                        && stun::is_stun(&p.data)
                        && stun::parse(&p.data).map(|m| stun::class(&m) == Class::Request).unwrap_or(false)
                    {
                        self.requests_seen += 1;
                    }
                    if let Some(packet) = self.conn.handle_inbound(message) {
                        self.data.push(packet.data);
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                self.conn.handle_timeout(Instant::now());
            }
        }
        while let Some(event) = self.conn.poll_event() {
            self.events.push(event);
        }
    }

    async fn run_for(&mut self, duration: Duration) {
        let until = tokio::time::Instant::now() + duration;
        while tokio::time::Instant::now() < until {
            self.step(until).await;
        }
    }

    async fn run_until(&mut self, done: impl Fn(&Harness) -> bool, timeout: Duration) -> bool {
        let until = tokio::time::Instant::now() + timeout;
        while !done(self) && tokio::time::Instant::now() < until {
            self.step(until).await;
        }
        done(self)
    }

    async fn recv(&mut self, timeout: Duration) -> Option<Vec<u8>> {
        if self.run_until(|h| !h.data.is_empty(), timeout).await {
            Some(self.data.remove(0).to_vec())
        } else {
            None
        }
    }

    fn start(&mut self) {
        self.conn.start(Instant::now()).unwrap();
        while let Some(event) = self.conn.poll_event() {
            self.events.push(event);
        }
    }
}

fn pair_up(a: &mut Harness, b: &mut Harness) {
    let now = Instant::now();
    for c in b.conn.local_candidates().to_vec() {
        a.conn.add_remote_candidate(now, Some(c));
    }
    a.conn.add_remote_candidate(now, None);
    for c in a.conn.local_candidates().to_vec() {
        b.conn.add_remote_candidate(now, Some(c));
    }
    b.conn.add_remote_candidate(now, None);
    a.conn.set_remote_parameters(b.conn.local_parameters());
    b.conn.set_remote_parameters(a.conn.local_parameters());
}

async fn both_complete(a: &mut Harness, b: &mut Harness, timeout: Duration) -> bool {
    let (x, y) = tokio::join!(
        a.run_until(Harness::completed, timeout),
        b.run_until(Harness::completed, timeout)
    );
    x && y
}

type Waiters = Arc<Mutex<HashMap<[u8; 12], oneshot::Sender<rtc_stun::message::Message>>>>;

/// The browser's side of a check over UDP, scripted: it checks the server, answers the
/// server's requests after a delay or never, and keeps what else arrives.
struct FakePeer {
    socket: Arc<UdpSocket>,
    ufrag: String,
    pwd: String,
    server_ufrag: String,
    server_pwd: String,
    requests_seen: Arc<AtomicUsize>,
    answer_delay: Arc<Mutex<Option<Duration>>>,
    waiters: Waiters,
}

impl FakePeer {
    async fn new(server: &IceConnection) -> FakePeer {
        let socket = Arc::new(UdpSocket::bind((LOOPBACK, 0)).await.unwrap());
        let pwd = "clientpasswordclientpassword".to_string();
        let requests_seen = Arc::new(AtomicUsize::new(0));
        let answer_delay = Arc::new(Mutex::new(Some(Duration::ZERO)));
        let waiters: Waiters = Arc::new(Mutex::new(HashMap::new()));
        let params = server.local_parameters();
        let reader = socket.clone();
        let (seen, delay, w, p) = (
            requests_seen.clone(),
            answer_delay.clone(),
            waiters.clone(),
            pwd.clone(),
        );
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                let Ok((n, from)) = reader.recv_from(&mut buf).await else {
                    return;
                };
                let datagram = buf[..n].to_vec();
                if stun::is_stun(&datagram) {
                    let Ok(message) = stun::parse(&datagram) else {
                        continue;
                    };
                    match stun::class(&message) {
                        Class::Request => {
                            seen.fetch_add(1, Ordering::SeqCst);
                            let delay = *delay.lock().unwrap();
                            if let Some(delay) = delay {
                                let answer = stun::binding_success(&message, from, &p).unwrap();
                                let s = reader.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(delay).await;
                                    let _ = s.send_to(&answer, from).await;
                                });
                            }
                        }
                        _ => {
                            if let Some(waiter) =
                                w.lock().unwrap().remove(&message.transaction_id.0)
                            {
                                let _ = waiter.send(message);
                            }
                        }
                    }
                }
            }
        });
        FakePeer {
            socket,
            ufrag: "clientfrag".into(),
            pwd,
            server_ufrag: params.username_fragment,
            server_pwd: params.password,
            requests_seen,
            answer_delay,
            waiters,
        }
    }

    fn parameters(&self) -> IceParameters {
        IceParameters {
            username_fragment: self.ufrag.clone(),
            password: self.pwd.clone(),
            ice_lite: false,
        }
    }

    fn candidate(&self) -> Candidate {
        let addr = self.socket.local_addr().unwrap();
        Candidate::from_sdp(&format!(
            "1 1 udp 2113937151 {} {} typ host",
            addr.ip(),
            addr.port()
        ))
        .unwrap()
    }

    async fn check(
        &self,
        server: SocketAddr,
        nominate: bool,
        controlling: bool,
    ) -> Option<rtc_stun::message::Message> {
        let role = if controlling {
            Role::Controlling(12345)
        } else {
            Role::Controlled(12345)
        };
        let request = stun::binding_request(
            &self.server_ufrag,
            &self.ufrag,
            candidate_priority(1, CandidateType::Prflx, 65535),
            role,
            nominate,
            &self.server_pwd,
        )
        .unwrap();
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap()
            .insert(request.transaction_id.0, tx);
        self.socket.send_to(&request.raw, server).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .ok()
            .and_then(|r| r.ok())
    }
}

fn server_addr(h: &Harness) -> SocketAddr {
    h.host_candidates()
        .iter()
        .find(|c| c.transport == Protocol::Udp)
        .unwrap()
        .addr()
        .unwrap()
}

// --- ICE-lite ----------------------------------------------------------------------------

#[test]
fn lite_construction() {
    let (tx, _rx) = inbound_channel();
    let conn = IceConnection::new(loopback_config(true, true), tx, LiteTimings::default()).unwrap();
    assert!(
        !conn.is_controlling(),
        "an ICE-lite agent is controlled however it was asked"
    );
    assert!(conn.local_parameters().ice_lite);
    for url in ["stun:127.0.0.1:3478", "turn:127.0.0.1:3478"] {
        let config = IceConfig {
            servers: vec![IceServer::new(url)],
            ..loopback_config(false, true)
        };
        let (tx, _rx) = inbound_channel();
        assert!(
            IceConnection::new(config, tx, LiteTimings::default()).is_err(),
            "ICE-lite refuses {url}"
        );
    }
}

async fn lite_against_full(peer_first: bool) {
    let mut server = Harness::new(loopback_config(true, true)).await;
    let mut client = Harness::new(loopback_config(true, false)).await;
    pair_up(&mut server, &mut client);
    let mut remote = server.conn.local_parameters();
    remote.ice_lite = true;
    client.conn.set_remote_parameters(remote);
    if peer_first {
        client.start();
        client.run_for(Duration::from_millis(300)).await;
        server.start();
    } else {
        server.start();
        server.run_for(Duration::from_millis(300)).await;
        client.start();
    }
    assert!(
        both_complete(&mut server, &mut client, Duration::from_secs(10)).await,
        "both complete"
    );
    assert_eq!(client.requests_seen, 0, "the ICE-lite agent sent no check");
    assert!(
        !server.conn.is_controlling() && client.conn.is_controlling(),
        "roles are controlled and controlling"
    );
    server.conn.send(b"lite-to-full").unwrap();
    client.conn.send(b"full-to-lite").unwrap();
    assert_eq!(
        client.recv(Duration::from_secs(3)).await.as_deref(),
        Some(&b"lite-to-full"[..])
    );
    assert_eq!(
        server.recv(Duration::from_secs(3)).await.as_deref(),
        Some(&b"full-to-lite"[..])
    );
    assert!(
        server
            .events
            .iter()
            .any(|e| matches!(e, ConnectionEvent::SelectedPair { .. }))
    );
}

#[tokio::test]
async fn lite_against_full_server_waits_first() {
    lite_against_full(false).await;
}

#[tokio::test]
async fn lite_against_full_peer_checks_first() {
    lite_against_full(true).await;
}

#[tokio::test]
async fn lite_role_conflict_and_inbound_timeout() {
    let timings = LiteTimings {
        inbound_check_timeout: Duration::from_secs(1),
        ..LiteTimings::default()
    };
    let mut server = Harness::with_timings(loopback_config(false, true), timings).await;
    let peer = FakePeer::new(&server.conn).await;
    server.conn.set_remote_parameters(peer.parameters());
    let addr = server_addr(&server);
    let (answer, _) = tokio::join!(
        peer.check(addr, false, false),
        server.run_for(Duration::from_millis(500))
    );
    let answer = answer.expect("answered");
    assert_eq!(stun::class(&answer), Class::Error);
    assert_eq!(
        stun::error_code(&answer),
        Some(487),
        "a peer claiming the controlled role is answered 487"
    );

    let other =
        Candidate::from_sdp(&format!("1 1 udp 1 127.0.0.1 {} typ host", addr.port() + 1)).unwrap();
    server
        .conn
        .add_remote_candidate(Instant::now(), Some(other));
    server.conn.add_remote_candidate(Instant::now(), None);
    let started = Instant::now();
    server.start();
    assert!(
        server
            .run_until(
                |h| h.conn.state() == IceState::Failed,
                Duration::from_secs(5)
            )
            .await,
        "ends in failure"
    );
    let elapsed = started.elapsed().as_secs_f64();
    assert!(
        (0.8..=3.0).contains(&elapsed),
        "within the bound: {elapsed:.1}s"
    );
}

// --- consent freshness -------------------------------------------------------------------

async fn lite_with_fake_peer(timings: LiteTimings) -> (Harness, FakePeer) {
    let mut server = Harness::with_timings(loopback_config(false, true), timings).await;
    let peer = FakePeer::new(&server.conn).await;
    server.conn.set_remote_parameters(peer.parameters());
    server
        .conn
        .add_remote_candidate(Instant::now(), Some(peer.candidate()));
    server.conn.add_remote_candidate(Instant::now(), None);
    server.start();
    let addr = server_addr(&server);
    let (answer, _) = tokio::join!(
        peer.check(addr, true, true),
        server.run_for(Duration::from_millis(300))
    );
    assert_eq!(stun::class(&answer.expect("answered")), Class::Success);
    assert!(server.completed());
    (server, peer)
}

/// Checks from more source addresses than a connection holds leave it holding its bound, the
/// selected path's address among them.
#[tokio::test]
async fn authenticated_sources_are_bounded_and_keep_the_selected_path() {
    let _crowd = CROWD.lock().await;
    let (mut server, peer) = lite_with_fake_peer(LiteTimings::default()).await;
    let addr = server_addr(&server);
    let selected = peer.socket.local_addr().unwrap();
    let mut sources = Vec::new();
    for _ in 0..70 {
        let socket = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let request = stun::binding_request(
            &peer.server_ufrag,
            &peer.ufrag,
            candidate_priority(1, CandidateType::Prflx, 65535),
            Role::Controlling(12345),
            false,
            &peer.server_pwd,
        )
        .unwrap();
        socket.send_to(&request.raw, addr).await.unwrap();
        sources.push(socket);
    }
    server.run_for(Duration::from_millis(500)).await;
    let (held, keeps_selected) = server.conn.authenticated_sources(selected);
    assert_eq!(held, 64, "the connection holds its bound of sources");
    assert!(
        keeps_selected,
        "the selected path's address is never the one forgotten"
    );
    let newest = sources.last().unwrap().local_addr().unwrap();
    assert!(
        server.conn.authenticated_sources(newest).1,
        "the newest source is held"
    );
}

/// Distinct source addresses a flood sends signed checks from: many times what a connection
/// holds as authenticated.
const FLOOD: usize = 8 * MAX_AUTHENTICATED;

/// The `i`th source address of a flood, on a loopback address nothing listens on.
fn flood_source(i: usize) -> SocketAddr {
    let [high, low] = u16::try_from(i).unwrap().to_be_bytes();
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 77, high, low)), 9)
}

/// Signed checks handed straight to `conn` as if from `sources`, on its point at `local`;
/// `to` is the credentials of the connection checked and `from` those of the peer checking,
/// which claims `role`.
fn flood(
    conn: &mut IceConnection,
    local: SocketAddr,
    (to, from): (&IceParameters, &IceParameters),
    sources: std::ops::Range<usize>,
    role: Role,
    nominate: bool,
) {
    for i in sources {
        let request = stun::binding_request(
            &to.username_fragment,
            &from.username_fragment,
            candidate_priority(1, CandidateType::Prflx, 65535),
            role,
            nominate,
            &to.password,
        )
        .unwrap();
        conn.handle_inbound(Inbound::Packet(Packet {
            now: Instant::now(),
            local,
            peer: flood_source(i),
            protocol: Protocol::Udp,
            data: BytesMut::from(&request.raw[..]),
        }));
    }
}

fn selected_remote(h: &Harness) -> Option<SocketAddr> {
    h.conn.selected_pair().and_then(|(_, remote)| remote.addr())
}

/// Signed checks from many more source addresses than a connection holds, plain or
/// nominating, leave the ICE-lite agent holding a bounded number of candidates and pairs; the
/// selected pair, learned among them, keeps its consent, and a source forgotten is learned
/// again and followed when it nominates.
#[tokio::test]
async fn checks_from_many_sources_leave_the_lite_agent_bounded() {
    let (mut server, peer) = lite_with_fake_peer(consent_timings()).await;
    let addr = server_addr(&server);
    let (to, from) = (server.conn.local_parameters(), peer.parameters());
    let bound = 2 * (MAX_AUTHENTICATED + 1);

    flood(
        &mut server.conn,
        addr,
        (&to, &from),
        0..8,
        Role::Controlling(12345),
        false,
    );
    let moved = FakePeer::new(&server.conn).await;
    let (answer, _) = tokio::join!(
        moved.check(addr, true, true),
        server.run_for(Duration::from_millis(300))
    );
    assert_eq!(stun::class(&answer.expect("answered")), Class::Success);
    let moved_addr = moved.socket.local_addr().unwrap();
    assert_eq!(selected_remote(&server), Some(moved_addr), "the peer moved");

    flood(
        &mut server.conn,
        addr,
        (&to, &from),
        8..FLOOD,
        Role::Controlling(12345),
        false,
    );
    let held = server.conn.agent_peer_state();
    assert!(
        held <= bound,
        "{held} entries past {FLOOD} sources, bound {bound}"
    );
    assert_eq!(
        selected_remote(&server),
        Some(moved_addr),
        "the selected pair is kept"
    );
    let seen = moved.requests_seen.load(Ordering::SeqCst);
    server.run_for(3 * CONSENT_INTERVAL).await;
    assert!(
        moved.requests_seen.load(Ordering::SeqCst) > seen,
        "consent checks still go to the selected pair"
    );
    assert_eq!(server.conn.state(), IceState::Completed);

    flood(
        &mut server.conn,
        addr,
        (&to, &from),
        0..1,
        Role::Controlling(12345),
        true,
    );
    assert_eq!(
        selected_remote(&server),
        Some(flood_source(0)),
        "a forgotten source is learned again and followed"
    );

    flood(
        &mut server.conn,
        addr,
        (&to, &from),
        FLOOD..2 * FLOOD,
        Role::Controlling(12345),
        true,
    );
    let held = server.conn.agent_peer_state();
    assert!(
        held <= bound,
        "{held} entries past nominating sources, bound {bound}"
    );
    assert_eq!(selected_remote(&server), Some(flood_source(2 * FLOOD - 1)));
}

/// Signed checks from many more source addresses than a connection holds leave the full
/// agent's arrival map bounded, the controlling and the controlled agent alike, and the
/// connected pair keeps carrying data.
#[tokio::test]
async fn checks_from_many_sources_leave_the_full_agent_bounded() {
    let mut a = Harness::new(loopback_config(true, false)).await;
    let mut b = Harness::new(loopback_config(false, false)).await;
    pair_up(&mut a, &mut b);
    a.start();
    b.start();
    assert!(both_complete(&mut a, &mut b, Duration::from_secs(10)).await);
    let (pa, pb) = (a.conn.local_parameters(), b.conn.local_parameters());
    let (addr_a, addr_b) = (server_addr(&a), server_addr(&b));
    let selected = selected_remote(&a);

    flood(
        &mut a.conn,
        addr_a,
        (&pa, &pb),
        0..FLOOD,
        Role::Controlled(12345),
        false,
    );
    flood(
        &mut b.conn,
        addr_b,
        (&pb, &pa),
        0..FLOOD,
        Role::Controlling(12345),
        true,
    );
    for (h, name) in [(&a, "controlling"), (&b, "controlled")] {
        let held = h.conn.agent_peer_state();
        assert!(
            held <= MAX_AUTHENTICATED + 1,
            "{name}: {held} entries past {FLOOD} sources"
        );
    }
    assert_eq!(selected_remote(&a), selected, "the selected pair is kept");
    tokio::join!(
        a.run_for(Duration::from_secs(1)),
        b.run_for(Duration::from_secs(1))
    );
    assert!(
        a.completed() && b.completed(),
        "the pair still reads connected"
    );
    a.conn.send(b"after-flood").unwrap();
    let (got, _) = tokio::join!(
        b.recv(Duration::from_secs(2)),
        a.run_for(Duration::from_millis(500))
    );
    assert_eq!(got.as_deref(), Some(&b"after-flood"[..]));
}

/// A full controlling agent whose peer shows itself only by checking, from an address it
/// learns as peer-reflexive, after signed checks from `flooded` other source addresses, sent
/// before the agent starts or after; whether it selected the peer's pair.
async fn full_after_flood(flooded: usize, before_start: bool) -> (Harness, FakePeer, bool) {
    let mut server = Harness::new(loopback_config(true, false)).await;
    let peer = FakePeer::new(&server.conn).await;
    server.conn.set_remote_parameters(peer.parameters());
    server.conn.add_remote_candidate(Instant::now(), None);
    let addr = server_addr(&server);
    let (to, from) = (server.conn.local_parameters(), peer.parameters());
    let sources = (0..flooded, Role::Controlled(12345));
    if before_start {
        flood(
            &mut server.conn,
            addr,
            (&to, &from),
            sources.0.clone(),
            sources.1,
            false,
        );
    }
    server.start();
    if !before_start {
        flood(
            &mut server.conn,
            addr,
            (&to, &from),
            sources.0,
            sources.1,
            false,
        );
    }
    let checks = async {
        for _ in 0..16 {
            let check = peer.check(addr, false, false);
            let _ = tokio::time::timeout(Duration::from_millis(500), check).await;
        }
    };
    let (_, completed) = tokio::join!(
        checks,
        server.run_until(Harness::completed, Duration::from_secs(8))
    );
    let selected = completed && selected_remote(&server) == peer.socket.local_addr().ok();
    (server, peer, selected)
}

/// That the full agent's core holds no more remote candidates than `server` holds sources.
fn assert_core_within_sources(server: &Harness, after: &str) {
    let held = server.conn.agent_core_remote_candidates().unwrap();
    let (sources, _) = server.conn.authenticated_sources(server_addr(server));
    assert!(
        held <= sources,
        "{held} remote candidates for {sources} sources held after {after}"
    );
}

/// A full agent checked from more source addresses than it holds candidates for, before or
/// after it starts or selects a pair, still learns a peer that shows itself only by checking:
/// forgotten sources give up their peer-reflexive candidates rather than shutting the next one
/// out, so the agent holds no more of them than the connection holds sources.
#[tokio::test]
async fn a_full_agent_learns_its_peer_after_checks_from_many_sources() {
    let cases = [
        (0, false),
        (200, false),
        (300, false),
        (512, false),
        (512, true),
    ];
    for (flooded, before_start) in cases {
        let (server, _, selected) = full_after_flood(flooded, before_start).await;
        let when = if before_start { "before" } else { "after" };
        assert!(
            selected,
            "the peer's pair selected after {flooded} other sources {when} start"
        );
        assert_core_within_sources(&server, &format!("{flooded} sources {when} start"));
    }

    let (mut server, peer, selected) = full_after_flood(0, false).await;
    assert!(selected);
    let addr = server_addr(&server);
    let (to, from) = (server.conn.local_parameters(), peer.parameters());
    let flood_role = Role::Controlled(12345);
    flood(
        &mut server.conn,
        addr,
        (&to, &from),
        0..FLOOD,
        flood_role,
        false,
    );
    assert_core_within_sources(&server, &format!("{FLOOD} sources after selection"));
    let moved = FakePeer::new(&server.conn).await;
    let (answer, _) = tokio::join!(
        moved.check(addr, false, false),
        server.run_for(Duration::from_millis(500))
    );
    assert_eq!(
        stun::class(&answer.expect("a new source is answered after the flood")),
        Class::Success
    );
    assert!(server.completed());
    assert_eq!(
        selected_remote(&server),
        peer.socket.local_addr().ok(),
        "the selected pair is kept"
    );
}

const CONSENT_INTERVAL: Duration = Duration::from_millis(200);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(2);

fn consent_timings() -> LiteTimings {
    LiteTimings {
        consent_interval: CONSENT_INTERVAL,
        consent_timeout: CONSENT_TIMEOUT,
        ..LiteTimings::default()
    }
}

#[tokio::test]
async fn consent_survives_answers_past_the_first_rto() {
    let (mut server, peer) = lite_with_fake_peer(consent_timings()).await;
    *peer.answer_delay.lock().unwrap() = Some(Duration::from_millis(800));
    server.run_for(CONSENT_TIMEOUT.mul_f64(2.5)).await;
    assert!(
        server.completed(),
        "answers past the first RTO keep consent"
    );
    assert!(
        peer.requests_seen.load(Ordering::SeqCst) >= 2,
        "consent checks were sent"
    );
}

#[tokio::test]
async fn consent_lapses_without_answers() {
    let (mut server, peer) = lite_with_fake_peer(consent_timings()).await;
    *peer.answer_delay.lock().unwrap() = None;
    let started = Instant::now();
    // One unanswered check: the RTO doubling from 0.5 s over its retransmissions.
    let check_s = 0.5 + 1.0 + 2.0;
    let bound =
        CONSENT_TIMEOUT.as_secs_f64() + check_s + 1.2 * CONSENT_INTERVAL.as_secs_f64() + 1.0;
    let lost = server
        .run_until(
            |h| h.conn.state() == IceState::Failed,
            Duration::from_secs_f64(bound),
        )
        .await;
    let elapsed = started.elapsed().as_secs_f64();
    assert!(
        lost && elapsed >= CONSENT_TIMEOUT.as_secs_f64() && elapsed <= bound,
        "lost within the timeout and one check: {elapsed:.1}s"
    );
}

/// A full agent whose path is cut both ways reads it `Disconnected`, and once the path heals reads
/// it `Connected` within a few checks, not a consent interval later: a peer that heals in place is
/// sent to again at once.
#[tokio::test]
async fn a_disconnected_path_reads_connected_within_checks_of_healing() {
    let mut a = Harness::new(loopback_config(true, false)).await;
    let mut b = Harness::new(loopback_config(false, false)).await;
    pair_up(&mut a, &mut b);
    a.start();
    b.start();
    assert!(both_complete(&mut a, &mut b, Duration::from_secs(10)).await);
    (a.deaf, b.deaf) = (true, true);
    // Past the disconnected timeout and the keepalive tick that reads it.
    tokio::join!(
        a.run_for(Duration::from_secs(11)),
        b.run_for(Duration::from_secs(11))
    );
    assert_eq!(
        a.conn.state(),
        IceState::Disconnected,
        "the path reads disconnected while it is cut"
    );
    (a.deaf, b.deaf) = (false, false);
    let healed = Instant::now();
    let (back, _) = tokio::join!(
        async {
            let back = a
                .run_until(Harness::completed, Duration::from_secs(6))
                .await;
            back.then(|| healed.elapsed())
        },
        b.run_for(Duration::from_secs(6))
    );
    let back = back.expect("the path reads connected again");
    assert!(
        back < Duration::from_millis(1000),
        "within checks of healing: {back:?}"
    );
}

// --- remote candidates -------------------------------------------------------------------

#[tokio::test]
async fn remote_candidates_are_deduplicated_and_bounded() {
    let mut conn = Harness::new(loopback_config(true, false)).await;
    let candidate = |host: &str, port: u16| {
        Candidate::from_sdp(&format!("1 1 udp 2113664127 {host} {port} typ host")).unwrap()
    };
    let start = Instant::now();
    let now = Instant::now();
    for _ in 0..2000 {
        conn.conn
            .add_remote_candidate(now, Some(candidate("127.0.0.1", 30000)));
    }
    assert_eq!(
        conn.conn.remote_candidates().len(),
        1,
        "a candidate repeated 2000 times is taken once"
    );
    for port in 31000..31500 {
        conn.conn
            .add_remote_candidate(now, Some(candidate("127.0.0.1", port)));
    }
    assert_eq!(
        conn.conn.remote_candidates().len(),
        super::MAX_REMOTE_CANDIDATES,
        "64 distinct ones in all"
    );
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "2500 offers cost well under a second: {:?}",
        start.elapsed()
    );
}

/// An mDNS resolver that answers after a while, and only for `known`, noting what it was asked.
fn slow_resolver(known: &[(&str, IpAddr)]) -> (super::mdns::MdnsLookup, Arc<Mutex<Vec<String>>>) {
    let known: HashMap<String, IpAddr> = known.iter().map(|(n, a)| (n.to_string(), *a)).collect();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let noted = asked.clone();
    let lookup: super::mdns::MdnsLookup = Arc::new(move |name: String| {
        noted.lock().unwrap().push(name.clone());
        let answer = known.get(&name).copied();
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            answer
        })
    });
    (lookup, asked)
}

#[tokio::test]
async fn mdns_candidates_resolve_off_the_callers_task() {
    let candidate = |host: &str, port: u16| {
        Candidate::from_sdp(&format!("1 1 udp 2113664127 {host} {port} typ host")).unwrap()
    };
    let (lookup, asked) = slow_resolver(&[("b.local", LOOPBACK)]);
    let config = IceConfig {
        mdns_lookup: lookup,
        ..loopback_config(true, false)
    };
    let mut conn = Harness::new(config).await;
    let start = Instant::now();
    let now = Instant::now();
    conn.conn
        .add_remote_candidate(now, Some(candidate("a.local", 40000)));
    conn.conn
        .add_remote_candidate(now, Some(candidate("b.local", 40001)));
    conn.conn.add_remote_candidate(now, None);
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "mDNS candidates and end-of-candidates return without the lookups"
    );
    assert!(
        !conn.conn.remote_candidates_ended(),
        "and end-of-candidates waits for them"
    );
    conn.run_for(Duration::from_millis(500)).await;
    let hosts: Vec<&str> = conn
        .conn
        .remote_candidates()
        .iter()
        .map(|c| c.host.as_str())
        .collect();
    assert_eq!(hosts, vec!["127.0.0.1"], "the name that resolves is taken");
    assert!(
        conn.conn.remote_candidates_ended(),
        "end-of-candidates lands once the lookups settle"
    );
    conn.conn.close();

    let (lookup, asked_again) = slow_resolver(&[]);
    let config = IceConfig {
        mdns_lookup: lookup,
        ..loopback_config(true, false)
    };
    let mut conn = Harness::new(config).await;
    conn.conn
        .add_remote_candidate(Instant::now(), Some(candidate("a.local", 40000)));
    conn.run_for(Duration::from_millis(500)).await;
    asked_again.lock().unwrap().clear();
    conn.conn
        .add_remote_candidate(Instant::now(), Some(candidate("a.local", 40002)));
    conn.run_for(Duration::from_millis(500)).await;
    assert!(
        asked_again.lock().unwrap().is_empty(),
        "a name that did not resolve is not looked up again"
    );
    assert_eq!(asked.lock().unwrap().len(), 2);
}

// --- the UDP mux -------------------------------------------------------------------------

fn mux_config(mux: &Arc<UdpMux>, controlling: bool) -> IceConfig {
    IceConfig {
        udp_mux: Some(mux.clone()),
        ..loopback_config(controlling, false)
    }
}

#[tokio::test]
async fn two_sessions_one_udp_port() {
    let _no_fork = FORK.read().await;
    let port = free_udp_port();
    let mux = Arc::new(UdpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    assert_eq!(
        mux.listen_addresses(),
        vec![SocketAddr::new(LOOPBACK, port)],
        "open binds the port on the address"
    );
    let mut servers = [
        Harness::new(mux_config(&mux, false)).await,
        Harness::new(mux_config(&mux, false)).await,
    ];
    let mut clients = [
        Harness::new(loopback_config(true, false)).await,
        Harness::new(loopback_config(true, false)).await,
    ];
    for s in &servers {
        let hosts = s.host_candidates();
        assert!(
            hosts.len() == 1 && hosts[0].port == port && hosts[0].transport == Protocol::Udp,
            "one host candidate on the mux port"
        );
        assert!(
            s.conn.local_parameters().username_fragment.len() >= 8,
            "fragments long enough to key a shared socket"
        );
    }
    assert_eq!(
        mux.attached(Some(LOOPBACK)),
        2,
        "both sessions are attached"
    );
    for (s, c) in servers.iter_mut().zip(clients.iter_mut()) {
        pair_up(s, c);
        s.start();
        c.start();
    }
    let (a, b) = {
        let ([s0, s1], [c0, c1]) = (&mut servers[..], &mut clients[..]) else {
            unreachable!("two of each");
        };
        tokio::join!(
            both_complete(s0, c0, Duration::from_secs(15)),
            both_complete(s1, c1, Duration::from_secs(15))
        )
    };
    assert!(
        a && b,
        "both sessions connect through the one socket at once"
    );
    for (i, (s, c)) in servers.iter_mut().zip(clients.iter_mut()).enumerate() {
        s.conn.send(format!("server-{i}").as_bytes()).unwrap();
        c.conn.send(format!("client-{i}").as_bytes()).unwrap();
    }
    for (i, (s, c)) in servers.iter_mut().zip(clients.iter_mut()).enumerate() {
        assert_eq!(
            c.recv(Duration::from_secs(3)).await,
            Some(format!("server-{i}").into_bytes()),
            "each client receives its own server's datagram"
        );
        assert_eq!(
            s.recv(Duration::from_secs(3)).await,
            Some(format!("client-{i}").into_bytes()),
            "each server receives its own client's datagram"
        );
    }
    assert!(
        servers[0].recv(Duration::from_millis(400)).await.is_none()
            && clients[1].recv(Duration::from_millis(400)).await.is_none(),
        "nothing crosses"
    );

    let stranger = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
    stranger
        .send_to(b"\x16\x00garbage", (LOOPBACK, port))
        .await
        .unwrap();
    let request = stun::binding_request(
        "nobodyhere",
        &clients[0].conn.local_parameters().username_fragment,
        1,
        Role::Controlling(1),
        false,
        "wrongpassword",
    )
    .unwrap();
    stranger
        .send_to(&request.raw, (LOOPBACK, port))
        .await
        .unwrap();
    let mut buf = [0u8; 1500];
    let answered = tokio::time::timeout(Duration::from_millis(500), stranger.recv_from(&mut buf))
        .await
        .is_ok();
    assert!(!answered, "a stranger's datagrams are dropped unanswered");
    servers[0].conn.send(b"still-there").unwrap();
    assert_eq!(
        clients[0].recv(Duration::from_secs(3)).await.as_deref(),
        Some(&b"still-there"[..]),
        "the sessions are undisturbed"
    );

    servers[0].conn.close();
    clients[0].conn.close();
    assert_eq!(
        mux.attached(Some(LOOPBACK)),
        1,
        "closing one session detaches it alone"
    );
    servers[1].conn.send(b"after-close").unwrap();
    clients[1].conn.send(b"after-close-back").unwrap();
    assert_eq!(
        clients[1].recv(Duration::from_secs(3)).await.as_deref(),
        Some(&b"after-close"[..])
    );
    assert_eq!(
        servers[1].recv(Duration::from_secs(3)).await.as_deref(),
        Some(&b"after-close-back"[..]),
        "the remaining session keeps its socket"
    );
    mux.close().await;
    assert!(
        mux.attached(None) == 0 && mux.listen_addresses().is_empty(),
        "closing the mux detaches everything"
    );
    let rebound = UdpMux::new(port);
    rebound
        .open(&[LOOPBACK])
        .await
        .expect("the port is free on return, whoever still holds the point");
    rebound.close().await;
    assert!(
        servers[1]
            .run_until(
                |h| h.conn.state() == IceState::Failed,
                Duration::from_secs(3)
            )
            .await,
        "closing the mux ends the session that rode it"
    );
}

#[tokio::test]
async fn checks_need_credentials() {
    let port = free_udp_port();
    let mux = Arc::new(UdpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    let mut server = Harness::new(mux_config(&mux, false)).await;
    let params = server.conn.local_parameters();
    let stranger = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
    let stranger_addr = stranger.local_addr().unwrap();
    let check_with = |key: Option<&str>| {
        let request = match key {
            Some(key) => stun::binding_request(
                &params.username_fragment,
                "peerfragment",
                1,
                Role::Controlling(1),
                false,
                key,
            )
            .unwrap(),
            None => {
                let mut m = rtc_stun::message::Message::new();
                m.build(&[
                    Box::new(rtc_stun::message::BINDING_REQUEST),
                    Box::new(rtc_stun::message::TransactionId::new()),
                    Box::new(rtc_stun::textattrs::TextAttribute::new(
                        rtc_stun::attributes::ATTR_USERNAME,
                        format!("{}:peerfragment", params.username_fragment),
                    )),
                    Box::new(rtc_ice::attributes::priority::PriorityAttr(1)),
                ])
                .unwrap();
                m
            }
        };
        request.raw
    };
    for (label, key) in [
        ("without MESSAGE-INTEGRITY", None),
        ("with the wrong key", Some("not-the-password")),
    ] {
        let raw = check_with(key);
        stranger.send_to(&raw, (LOOPBACK, port)).await.unwrap();
        let mut buf = [0u8; 1500];
        let (answer, _) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), stranger.recv_from(&mut buf)),
            server.run_for(Duration::from_millis(300))
        );
        let (n, _) = answer.expect("answered").unwrap();
        let message = stun::parse(&buf[..n]).unwrap();
        assert!(
            stun::class(&message) == Class::Error && stun::error_code(&message) == Some(400),
            "a check {label} is refused with 400"
        );
        assert!(
            !message.contains(rtc_stun::attributes::ATTR_MESSAGE_INTEGRITY),
            "by an answer not signed as the session's"
        );
        assert!(
            !mux.learned_peers(LOOPBACK).contains(&stranger_addr),
            "and not learned"
        );
    }
    let raw = check_with(Some(&params.password));
    stranger.send_to(&raw, (LOOPBACK, port)).await.unwrap();
    let mut buf = [0u8; 1500];
    let (answer, _) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(2), stranger.recv_from(&mut buf)),
        server.run_for(Duration::from_millis(300))
    );
    let (n, _) = answer.expect("answered").unwrap();
    let message = stun::parse(&buf[..n]).unwrap();
    assert_eq!(
        stun::class(&message),
        Class::Success,
        "a check with the session's credentials is answered"
    );
    assert!(
        mux.learned_peers(LOOPBACK).contains(&stranger_addr),
        "and learned"
    );
    server.conn.close();
    mux.close().await;
}

/// An answer that names a check in flight and does not authenticate teaches the mux nothing,
/// however many addresses send one.
#[tokio::test]
async fn an_unauthenticated_answer_names_no_peer() {
    let _crowd = CROWD.lock().await;
    let mux = Arc::new(UdpMux::new(free_udp_port()));
    mux.open(&[LOOPBACK]).await.unwrap();
    let mut server = Harness::new(mux_config(&mux, true)).await;
    let addr = server_addr(&server);
    let client = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
    let client_addr = client.local_addr().unwrap();
    server.conn.set_remote_parameters(IceParameters {
        username_fragment: "clientfrag".into(),
        password: "clientpasswordclientpassword".into(),
        ice_lite: false,
    });
    server.conn.add_remote_candidate(
        Instant::now(),
        Some(
            Candidate::from_sdp(&format!(
                "1 1 udp 2113937151 {LOOPBACK} {} typ host",
                client_addr.port()
            ))
            .unwrap(),
        ),
    );
    server.start();
    let mut buf = [0u8; 1500];
    let (checked, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buf)),
        server.run_for(Duration::from_millis(500))
    );
    let (n, _) = checked.expect("the server checks").unwrap();
    let check = stun::parse(&buf[..n]).unwrap();
    let forged = stun::binding_success(&check, client_addr, "not-the-password").unwrap();
    let mut strangers = Vec::new();
    for _ in 0..100 {
        let stranger = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        stranger.send_to(&forged, addr).await.unwrap();
        strangers.push(stranger);
    }
    server.run_for(Duration::from_millis(300)).await;
    assert_eq!(mux.learned_peers(LOOPBACK), Vec::<SocketAddr>::new());
    let answer =
        stun::binding_success(&check, client_addr, "clientpasswordclientpassword").unwrap();
    client.send_to(&answer, addr).await.unwrap();
    server.run_for(Duration::from_millis(300)).await;
    assert_eq!(mux.learned_peers(LOOPBACK), vec![client_addr]);
    server.conn.close();
    mux.close().await;
}

/// A NAT hands one peer's address to another while the first's session is still held: the
/// second's checks reach the session they name.
#[tokio::test]
async fn a_check_from_another_session_s_address_reaches_the_one_it_names() {
    let mux = Arc::new(UdpMux::new(free_udp_port()));
    mux.open(&[LOOPBACK]).await.unwrap();
    let mut first = Harness::new(mux_config(&mux, false)).await;
    let mut second = Harness::new(mux_config(&mux, false)).await;
    let addr = server_addr(&first);
    let mut peer = FakePeer::new(&first.conn).await;
    let (answer, ()) = tokio::join!(
        peer.check(addr, false, true),
        first.run_for(Duration::from_millis(300))
    );
    assert_eq!(stun::class(&answer.expect("answered")), Class::Success);
    let params = second.conn.local_parameters();
    peer.server_ufrag = params.username_fragment;
    peer.server_pwd = params.password;
    let (answer, (), ()) = tokio::join!(
        peer.check(addr, false, true),
        first.run_for(Duration::from_millis(300)),
        second.run_for(Duration::from_millis(300))
    );
    assert_eq!(stun::class(&answer.expect("answered")), Class::Success);
    first.conn.close();
    second.conn.close();
    mux.close().await;
}

/// Answer every STUN Binding request on `responder`, counting the requests received.
fn answer_stun_requests(responder: Arc<UdpSocket>) -> Arc<AtomicUsize> {
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = requests.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = responder.recv_from(&mut buf).await {
            let Ok(message) = stun::parse(&buf[..n]) else {
                continue;
            };
            if stun::class(&message) != Class::Request {
                continue;
            }
            counted.fetch_add(1, Ordering::SeqCst);
            let mut answer = rtc_stun::message::Message::new();
            answer
                .build(&[
                    Box::new(message.transaction_id),
                    Box::new(rtc_stun::message::BINDING_SUCCESS),
                    Box::new(rtc_stun::xoraddr::XorMappedAddress {
                        ip: from.ip(),
                        port: from.port(),
                    }),
                ])
                .unwrap();
            let _ = responder.send_to(&answer.raw, from).await;
        }
    });
    requests
}

#[tokio::test]
async fn srflx_through_the_mux() {
    let responder = Arc::new(UdpSocket::bind((LOOPBACK, 0)).await.unwrap());
    let stun_port = responder.local_addr().unwrap().port();
    let requests = answer_stun_requests(responder);
    let port = free_udp_port();
    let mux = Arc::new(UdpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    let config = IceConfig {
        servers: vec![IceServer::new(&format!("stun:127.0.0.1:{stun_port}"))],
        ..mux_config(&mux, false)
    };
    let started = Instant::now();
    let server = Harness::new(config).await;
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "the first query leaves, though the socket is new: {:?}",
        started.elapsed()
    );
    let srflx: Vec<_> = server
        .conn
        .local_candidates()
        .iter()
        .filter(|c| c.kind == CandidateType::Srflx)
        .collect();
    assert!(
        requests.load(Ordering::SeqCst) == 1
            && srflx.len() == 1
            && srflx[0].port == port
            && srflx[0].related_port == Some(port),
        "the server-reflexive query rides the mux socket: {:?}",
        server.conn.local_candidates()
    );
    assert!(
        !mux.learned_peers(LOOPBACK)
            .contains(&SocketAddr::new(LOOPBACK, stun_port)),
        "the STUN server is not learned as a peer"
    );
    drop(server);
    mux.close().await;
}

#[tokio::test]
async fn srflx_through_the_mux_over_ipv6() {
    let responder = Arc::new(UdpSocket::bind((LOOPBACK_V6, 0)).await.unwrap());
    let stun_port = responder.local_addr().unwrap().port();
    let requests = answer_stun_requests(responder);
    let port = std::net::UdpSocket::bind((LOOPBACK_V6, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mux = Arc::new(UdpMux::new(port));
    mux.open(&[LOOPBACK_V6]).await.unwrap();
    let config = IceConfig {
        servers: vec![IceServer::new(&format!("stun:[::1]:{stun_port}"))],
        addresses: Some(vec![LOOPBACK_V6]),
        ..mux_config(&mux, false)
    };
    let server = Harness::new(config).await;
    let srflx: Vec<_> = server
        .conn
        .local_candidates()
        .iter()
        .filter(|c| c.kind == CandidateType::Srflx)
        .collect();
    assert!(
        requests.load(Ordering::SeqCst) == 1
            && srflx.len() == 1
            && srflx[0].host == "::1"
            && srflx[0].port == port
            && srflx[0].related_address.as_deref() == Some("::1")
            && srflx[0].related_port == Some(port),
        "the IPv6 server-reflexive query rides the mux socket: {:?}",
        server.conn.local_candidates()
    );
    assert!(
        !mux.learned_peers(LOOPBACK_V6)
            .contains(&SocketAddr::new(LOOPBACK_V6, stun_port)),
        "the STUN server is not learned as a peer"
    );
    drop(server);
    mux.close().await;
}

/// The two families' sockets at one port, for a STUN server that has both addresses.
fn both_families() -> (Arc<UdpSocket>, Arc<UdpSocket>, u16) {
    let bound = |_| {
        let socket_v6 = std::net::UdpSocket::bind((LOOPBACK_V6, 0)).ok()?;
        let port = socket_v6.local_addr().ok()?.port();
        let socket_v4 = std::net::UdpSocket::bind((LOOPBACK, port)).ok()?;
        socket_v4.set_nonblocking(true).ok()?;
        socket_v6.set_nonblocking(true).ok()?;
        Some((
            Arc::new(UdpSocket::from_std(socket_v4).ok()?),
            Arc::new(UdpSocket::from_std(socket_v6).ok()?),
            port,
        ))
    };
    (0..32).find_map(bound).unwrap()
}

/// An address that nothing answers over IPv6, as one without a way out, holds no offer up.
#[tokio::test]
async fn an_offer_with_an_ipv4_answer_waits_for_none_over_ipv6() {
    let (responder_v4, _silent, stun_port) = both_families();
    answer_stun_requests(responder_v4);
    let mut quickest = Duration::MAX;
    for _ in 0..5 {
        let config = IceConfig {
            servers: vec![IceServer::new(&format!("stun:localhost:{stun_port}"))],
            addresses: Some(vec![LOOPBACK, LOOPBACK_V6]),
            ..loopback_config(true, false)
        };
        let began = std::time::Instant::now();
        let server = Harness::new(config).await;
        quickest = quickest.min(began.elapsed());
        let candidates = server.conn.local_candidates();
        assert!(candidates.iter().any(|c| c.kind == CandidateType::Srflx));
        assert!(server.conn.gathering(), "the other may still come");
    }
    assert!(quickest < Duration::from_millis(200), "{quickest:?}");
}

#[tokio::test]
async fn srflx_gathering_uses_both_address_families() {
    let (responder_v4, responder_v6, stun_port) = both_families();
    let requests_v4 = answer_stun_requests(responder_v4);
    let requests_v6 = answer_stun_requests(responder_v6);
    let config = IceConfig {
        servers: vec![IceServer::new(&format!("stun:localhost:{stun_port}"))],
        addresses: Some(vec![LOOPBACK, LOOPBACK_V6]),
        ..loopback_config(true, false)
    };
    let mut server = Harness::new(config).await;
    // The answer over IPv6 may follow the offer.
    let until = tokio::time::Instant::now() + Duration::from_secs(4);
    while server.conn.gathering() && tokio::time::Instant::now() < until {
        server.step(until).await;
    }
    let srflx: Vec<_> = server
        .conn
        .local_candidates()
        .iter()
        .filter(|c| c.kind == CandidateType::Srflx)
        .collect();
    let gathered = |address: &str| {
        srflx
            .iter()
            .any(|c| c.host == address && c.related_address.as_deref() == Some(address))
    };
    assert!(
        requests_v4.load(Ordering::SeqCst) == 1
            && requests_v6.load(Ordering::SeqCst) == 1
            && srflx.len() == 2
            && gathered("127.0.0.1")
            && gathered("::1"),
        "the A and AAAA answers each serve their local family: {:?}",
        server.conn.local_candidates()
    );
}

#[tokio::test]
async fn a_truncated_attribute_is_dropped_by_the_mux() {
    let port = free_udp_port();
    let mux = Arc::new(UdpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    let mut datagram = vec![0x00, 0x01, 0x00, 0x08];
    datagram.extend_from_slice(&0x2112A442u32.to_be_bytes());
    datagram.extend_from_slice(&[9u8; 12]);
    datagram.extend_from_slice(&[0x00, 0x24, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00]);
    let sender = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
    sender.send_to(&datagram, (LOOPBACK, port)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        mux.listen_addresses().len(),
        1,
        "the socket is still being read"
    );
    mux.close().await;
}

#[tokio::test]
async fn a_udp_port_in_use_fails_open() {
    let blocker = std::net::UdpSocket::bind((LOOPBACK, 0)).unwrap();
    let mux = UdpMux::new(blocker.local_addr().unwrap().port());
    let err = mux
        .open(&[LOOPBACK])
        .await
        .expect_err("a port in use fails open");
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::AddrInUse,
        "with the kernel's reason"
    );
    assert!(
        mux.listen_addresses().is_empty(),
        "and leaves nothing bound"
    );
}

#[tokio::test]
async fn late_address_nat1to1_and_port_range() {
    let port = free_udp_port();
    let mux = Arc::new(UdpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    let second: IpAddr = "127.0.0.2".parse().unwrap();
    let config = IceConfig {
        public_ips: vec!["203.0.113.5".parse().unwrap()],
        port_range: Some((port + 1, port + 1)),
        addresses: Some(vec![LOOPBACK, second]),
        ..mux_config(&mux, false)
    };
    let server = Harness::new(config).await;
    let mut listening = mux.listen_addresses();
    listening.sort();
    assert_eq!(
        listening,
        vec![
            SocketAddr::new(LOOPBACK, port),
            SocketAddr::new(second, port)
        ],
        "an address the mux was not opened on is bound on first use"
    );
    let candidates = server.host_candidates();
    assert_eq!(
        candidates.iter().map(|c| c.port).collect::<Vec<_>>(),
        vec![port, port],
        "every host candidate sits on the mux port"
    );
    assert!(
        candidates.iter().all(|c| c.host == "203.0.113.5"),
        "NAT1TO1 rewrites the muxed candidates' address"
    );
    let priorities: std::collections::HashSet<u32> =
        candidates.iter().map(|c| c.priority).collect();
    assert_eq!(
        priorities.len(),
        2,
        "local preferences are unique per address"
    );
    drop(server);
    mux.close().await;
}

/// Two host addresses behind one public address on one mux port, as a VPN's interface beside the
/// one a 1:1 NAT forwards to: what the server sends leaves from the address the peer's checks
/// reach, wherever that one stands among the gathered.
#[tokio::test]
async fn media_leaves_from_the_address_the_peer_s_checks_reach() {
    let _no_fork = FORK.read().await;
    let other: IpAddr = "127.0.0.2".parse().unwrap();
    for (addresses, order) in [
        ([LOOPBACK, other], "the reached address gathered first"),
        ([other, LOOPBACK], "the reached address gathered last"),
    ] {
        for lite in [false, true] {
            let port = free_udp_port();
            let mux = Arc::new(UdpMux::new(port));
            mux.open(&addresses).await.unwrap();
            let mut server = Harness::new(IceConfig {
                lite,
                public_ips: vec![LOOPBACK],
                addresses: Some(addresses.to_vec()),
                ..mux_config(&mux, !lite)
            })
            .await;
            let mut client = Harness::new(loopback_config(lite, false)).await;
            pair_up(&mut server, &mut client);
            server.start();
            client.start();
            assert!(
                both_complete(&mut server, &mut client, Duration::from_secs(10)).await,
                "{order}, lite {lite}: ICE completes"
            );
            server.conn.send(b"media").unwrap();
            assert_eq!(
                client.recv(Duration::from_secs(3)).await.as_deref(),
                Some(&b"media"[..]),
                "{order}, lite {lite}: the peer hears the address it checked"
            );
            drop(server);
            mux.close().await;
        }
    }
}

#[tokio::test]
async fn a_peer_s_entry_is_the_public_address_its_host_candidates_advertise() {
    let mut config = IceConfig {
        public_ips: vec![
            "203.0.113.5".parse().unwrap(),
            "198.51.100.7".parse().unwrap(),
        ],
        ..loopback_config(false, false)
    };
    let stock = Harness::new(config.clone()).await;
    assert!(config.prefer_public_ip("198.51.100.7".parse().unwrap()));
    let entered = Harness::new(config).await;
    for (server, advertised, why) in [
        (
            &stock,
            "203.0.113.5",
            "the first address of the family by default",
        ),
        (&entered, "198.51.100.7", "the peer's entry once preferred"),
    ] {
        let candidates = server.host_candidates();
        assert!(
            !candidates.is_empty() && candidates.iter().all(|c| c.host == advertised),
            "{why}: {candidates:?}"
        );
    }
}

// --- the TCP mux -------------------------------------------------------------------------

/// The browser's side of ICE-TCP: one stream to the passive candidate, RFC 4571 frames.
struct ActivePeer {
    writer: Arc<tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>>,
    reader: tokio::task::JoinHandle<()>,
    local_addr: SocketAddr,
    ufrag: String,
    pwd: String,
    server_ufrag: String,
    server_pwd: String,
    requests_seen: Arc<AtomicUsize>,
    waiters: Waiters,
    data: mpsc::Receiver<Vec<u8>>,
}

impl Drop for ActivePeer {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn write_frame(writer: &tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>, data: &[u8]) {
    let mut frame = Vec::with_capacity(2 + data.len());
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(data);
    let _ = writer.lock().await.write_all(&frame).await;
}

impl ActivePeer {
    async fn open(server: &IceConnection, port: u16) -> ActivePeer {
        let stream = TcpStream::connect((LOOPBACK, port)).await.unwrap();
        let local_addr = stream.local_addr().unwrap();
        let (mut reader, writer) = stream.into_split();
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let params = server.local_parameters();
        let pwd = "clientpasswordclientpassword".to_string();
        let requests_seen = Arc::new(AtomicUsize::new(0));
        let waiters: Waiters = Arc::new(Mutex::new(HashMap::new()));
        let (data_tx, data) = mpsc::channel(64);
        let (seen, w, p) = (requests_seen.clone(), waiters.clone(), pwd.clone());
        let answers = writer.clone();
        let reader = tokio::spawn(async move {
            loop {
                let mut header = [0u8; 2];
                if reader.read_exact(&mut header).await.is_err() {
                    break;
                }
                let len = u16::from_be_bytes(header) as usize;
                let mut frame = vec![0u8; len];
                if reader.read_exact(&mut frame).await.is_err() {
                    break;
                }
                if stun::is_stun(&frame) {
                    let Ok(message) = stun::parse(&frame) else {
                        continue;
                    };
                    if stun::class(&message) == Class::Request {
                        seen.fetch_add(1, Ordering::SeqCst);
                        let answer = stun::binding_success(&message, local_addr, &p).unwrap();
                        write_frame(&answers, &answer).await;
                    } else if let Some(waiter) = w.lock().unwrap().remove(&message.transaction_id.0)
                    {
                        let _ = waiter.send(message);
                    }
                } else {
                    let _ = data_tx.send(frame).await;
                }
            }
        });
        ActivePeer {
            writer,
            reader,
            local_addr,
            ufrag: "clientfrag".into(),
            pwd,
            server_ufrag: params.username_fragment,
            server_pwd: params.password,
            requests_seen,
            waiters,
            data,
        }
    }

    async fn send_frame(&mut self, data: &[u8]) {
        write_frame(&self.writer, data).await;
    }

    async fn check(
        &mut self,
        nominate: bool,
        controlling: bool,
    ) -> Option<rtc_stun::message::Message> {
        let role = if controlling {
            Role::Controlling(12345)
        } else {
            Role::Controlled(12345)
        };
        let request = stun::binding_request(
            &self.server_ufrag,
            &self.ufrag,
            candidate_priority(1, CandidateType::Prflx, 65535),
            role,
            nominate,
            &self.server_pwd,
        )
        .unwrap();
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap()
            .insert(request.transaction_id.0, tx);
        self.send_frame(&request.raw).await;
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .ok()
            .and_then(|r| r.ok())
    }

    fn parameters(&self) -> IceParameters {
        IceParameters {
            username_fragment: self.ufrag.clone(),
            password: self.pwd.clone(),
            ice_lite: false,
        }
    }
}

/// The active TCP candidate a browser offers: port 9, never connected to.
fn active_candidate() -> Candidate {
    Candidate::from_sdp(&format!(
        "1 1 tcp {} 127.0.0.1 9 typ host tcptype active",
        candidate_priority(1, CandidateType::Host, 24575)
    ))
    .unwrap()
}

fn tcp_config(mux: &Arc<TcpMux>, controlling: bool, lite: bool) -> IceConfig {
    IceConfig {
        tcp_mux: Some(mux.clone()),
        ..loopback_config(controlling, lite)
    }
}

/// Bring `server` and a fresh active peer to a nominated pair over the mux port.
async fn connected_over_tcp(server: &mut Harness, port: u16, label: &str) -> ActivePeer {
    server
        .conn
        .add_remote_candidate(Instant::now(), Some(active_candidate()));
    server.conn.add_remote_candidate(Instant::now(), None);
    let mut peer = ActivePeer::open(&server.conn, port).await;
    server.conn.set_remote_parameters(peer.parameters());
    server.start();
    server.run_for(Duration::from_millis(200)).await;
    assert!(
        !server.completed(),
        "{label}: the passive side waits, it never dials the active candidate"
    );
    let (answer, _) = tokio::join!(
        peer.check(true, true),
        server.run_until(Harness::completed, Duration::from_secs(5))
    );
    let answer = answer.expect("answered");
    assert!(
        stun::class(&answer) == Class::Success
            && stun::mapped_address(&answer) == Some(peer.local_addr),
        "{label}: the check over the stream is answered with the peer's address"
    );
    assert!(
        server
            .run_until(Harness::completed, Duration::from_secs(10))
            .await,
        "{label}: ICE completes on the stream"
    );
    peer
}

async fn peer_data(
    peer: &mut ActivePeer,
    server: &mut Harness,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let until = tokio::time::Instant::now() + timeout;
    loop {
        tokio::select! {
            d = peer.data.recv() => return d,
            _ = server.step(tokio::time::Instant::now() + Duration::from_millis(20)) => {}
            _ = tokio::time::sleep_until(until) => return None,
        }
    }
}

/// Streams that name one connection without a word of its password are held up to a bound.
#[tokio::test]
async fn the_streams_of_one_connection_are_bounded() {
    let _crowd = CROWD.lock().await;
    let port = free_tcp_port();
    let mux = Arc::new(TcpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    let server = Harness::new(tcp_config(&mux, false, false)).await;
    let request = stun::binding_request(
        &server.conn.local_parameters().username_fragment,
        "peerfragment",
        1,
        Role::Controlling(1),
        false,
        "wrongpassword",
    )
    .unwrap();
    let mut frame = u16::try_from(request.raw.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    frame.extend_from_slice(&request.raw);
    let mut streams = Vec::new();
    for _ in 0..2 * MAX_STREAMS {
        let mut stream = TcpStream::connect((LOOPBACK, port)).await.unwrap();
        stream.write_all(&frame).await.unwrap();
        streams.push(stream);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut held = 0;
    for stream in &mut streams {
        let mut byte = [0u8; 1];
        held += usize::from(
            tokio::time::timeout(Duration::from_millis(5), stream.read(&mut byte))
                .await
                .is_err(),
        );
    }
    assert_eq!(held, MAX_STREAMS);
    drop(server);
    mux.close().await;
}

/// A TCP stream from the address and port of a peer connected over UDP ends without it.
#[tokio::test]
async fn a_closed_stream_leaves_a_udp_pair_of_its_address() {
    let _no_fork = FORK.read().await;
    let port = free_tcp_port();
    let mux = Arc::new(TcpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    let mut server = Harness::new(tcp_config(&mux, false, true)).await;
    // Windows keeps ranges of ports from TCP that it gives to UDP.
    let peer = loop {
        let peer = FakePeer::new(&server.conn).await;
        if std::net::TcpListener::bind(peer.socket.local_addr().unwrap()).is_ok() {
            break peer;
        }
    };
    server.conn.set_remote_parameters(peer.parameters());
    server
        .conn
        .add_remote_candidate(Instant::now(), Some(peer.candidate()));
    server.conn.add_remote_candidate(Instant::now(), None);
    server.start();
    let addr = server_addr(&server);
    let (answer, ()) = tokio::join!(
        peer.check(addr, true, true),
        server.run_for(Duration::from_millis(300))
    );
    assert_eq!(stun::class(&answer.expect("answered")), Class::Success);
    assert!(server.completed());
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind(peer.socket.local_addr().unwrap()).unwrap();
    let mut stream = socket
        .connect(SocketAddr::new(LOOPBACK, port))
        .await
        .unwrap();
    let request = stun::binding_request(
        &peer.server_ufrag,
        &peer.ufrag,
        1,
        Role::Controlling(12345),
        false,
        &peer.server_pwd,
    )
    .unwrap();
    let mut frame = u16::try_from(request.raw.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    frame.extend_from_slice(&request.raw);
    stream.write_all(&frame).await.unwrap();
    server.run_for(Duration::from_millis(300)).await;
    drop(stream);
    server.run_for(Duration::from_millis(300)).await;
    assert!(server.completed(), "{:?}", server.conn.state());
    drop(server);
    mux.close().await;
}

/// Streams that never say what they are for keep no peer out, however many are open.
#[tokio::test]
async fn idle_streams_keep_no_peer_out() {
    let _crowd = CROWD.lock().await;
    let port = free_tcp_port();
    let mux = Arc::new(TcpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    let mut server = Harness::new(tcp_config(&mux, false, true)).await;
    let mut idle = Vec::new();
    for _ in 0..MAX_UNCLAIMED + 64 {
        idle.push(TcpStream::connect((LOOPBACK, port)).await.unwrap());
    }
    let peer = connected_over_tcp(&mut server, port, "among idle streams").await;
    let mut held = 0;
    for stream in &mut idle {
        let mut byte = [0u8; 1];
        held += usize::from(
            tokio::time::timeout(Duration::from_millis(2), stream.read(&mut byte))
                .await
                .is_err(),
        );
    }
    assert!(held <= MAX_UNCLAIMED, "{held} held");
    drop((peer, server));
    mux.close().await;
}

#[tokio::test]
async fn tcp_mux_full_lite_strangers_and_port_in_use() {
    let port = free_tcp_port();
    let mux = Arc::new(TcpMux::new(port).with_first_frame_timeout(Duration::from_millis(500)));
    mux.open(&[LOOPBACK]).await.unwrap();
    assert_eq!(
        mux.listen_addresses(),
        vec![SocketAddr::new(LOOPBACK, port)],
        "open listens on the address"
    );

    // A full agent over TCP.
    {
        let mut server = Harness::new(tcp_config(&mux, false, false)).await;
        let candidates = server.host_candidates();
        let tcp: Vec<_> = candidates
            .iter()
            .filter(|c| c.transport == Protocol::Tcp)
            .collect();
        let udp: Vec<_> = candidates
            .iter()
            .filter(|c| c.transport == Protocol::Udp)
            .collect();
        assert!(
            tcp.len() == 1 && tcp[0].port == port && tcp[0].tcptype == Some(TcpType::Passive),
            "a passive TCP host candidate is offered on the mux port"
        );
        assert!(
            !udp.is_empty() && tcp[0].priority < udp[0].priority,
            "it ranks below the UDP host candidate"
        );
        assert!(
            tcp[0].to_sdp().contains("tcptype passive"),
            "the SDP form names the direction"
        );
        let mut peer = connected_over_tcp(&mut server, port, "full agent").await;
        server.run_for(Duration::from_millis(300)).await;
        assert!(
            peer.requests_seen.load(Ordering::SeqCst) >= 1,
            "the full agent checked back over the stream"
        );
        server.conn.send(b"from-server").unwrap();
        assert_eq!(
            peer_data(&mut peer, &mut server, Duration::from_secs(3))
                .await
                .as_deref(),
            Some(&b"from-server"[..]),
            "data reaches the peer as one frame"
        );
        peer.send_frame(b"from-peer").await;
        assert_eq!(
            server.recv(Duration::from_secs(3)).await.as_deref(),
            Some(&b"from-peer"[..]),
            "a frame from the peer is received"
        );
        let big: Vec<u8> = (0..=255u8).cycle().take(1280).collect();
        server.conn.send(&big).unwrap();
        assert_eq!(
            peer_data(&mut peer, &mut server, Duration::from_secs(3)).await,
            Some(big),
            "a frame larger than one TCP segment arrives whole"
        );
        drop(peer);
        assert!(
            server
                .run_until(
                    |h| h.conn.state() == IceState::Failed,
                    Duration::from_secs(3)
                )
                .await,
            "losing the nominated stream ends the connection at once"
        );
        server.conn.close();
    }
    assert_eq!(mux.attached(None), 0, "closing the session detaches it");

    // An ICE-lite agent over TCP.
    {
        let mut server = Harness::new(tcp_config(&mux, false, true)).await;
        let mut peer = connected_over_tcp(&mut server, port, "ICE-lite").await;
        server.run_for(Duration::from_millis(500)).await;
        assert_eq!(
            peer.requests_seen.load(Ordering::SeqCst),
            0,
            "the ICE-lite agent sent no check of its own"
        );
        server.conn.send(b"lite-data").unwrap();
        assert_eq!(
            peer_data(&mut peer, &mut server, Duration::from_secs(3))
                .await
                .as_deref(),
            Some(&b"lite-data"[..]),
            "data flows over the peer-nominated stream"
        );
        server.conn.close();
    }

    // UDP keeps the session when the same peer's TCP stream succeeds later.
    {
        let mut server = Harness::new(tcp_config(&mux, true, false)).await;
        let mut client = Harness::new(loopback_config(false, false)).await;
        let now = Instant::now();
        for c in client.conn.local_candidates().to_vec() {
            server.conn.add_remote_candidate(now, Some(c));
        }
        server
            .conn
            .add_remote_candidate(now, Some(active_candidate()));
        server.conn.add_remote_candidate(now, None);
        for c in server.conn.local_candidates().to_vec() {
            if c.transport == Protocol::Udp {
                client.conn.add_remote_candidate(now, Some(c));
            }
        }
        client.conn.add_remote_candidate(now, None);
        server
            .conn
            .set_remote_parameters(client.conn.local_parameters());
        client
            .conn
            .set_remote_parameters(server.conn.local_parameters());
        server.start();
        client.start();
        assert!(both_complete(&mut server, &mut client, Duration::from_secs(10)).await);
        assert_eq!(
            server.conn.selected_pair().unwrap().0.transport,
            Protocol::Udp,
            "the UDP pair is selected first"
        );
        let mut peer = ActivePeer::open(&server.conn, port).await;
        let params = client.conn.local_parameters();
        peer.ufrag = params.username_fragment;
        peer.pwd = params.password;
        let (answer, _) = tokio::join!(
            peer.check(false, false),
            server.run_for(Duration::from_millis(300))
        );
        assert_eq!(stun::class(&answer.expect("answered")), Class::Success);
        server.run_for(Duration::from_secs(1)).await;
        assert_eq!(
            server.conn.selected_pair().unwrap().0.transport,
            Protocol::Udp,
            "the session stays on UDP"
        );
        server.conn.send(b"still-udp").unwrap();
        assert_eq!(
            client.recv(Duration::from_secs(3)).await.as_deref(),
            Some(&b"still-udp"[..]),
            "data still takes the UDP pair"
        );
        server.conn.close();
        client.conn.close();
    }

    // Strangers are closed.
    {
        let mut server = Harness::new(tcp_config(&mux, false, false)).await;
        async fn first_frame_closes(port: u16, payload: &[u8]) -> bool {
            let mut stream = TcpStream::connect((LOOPBACK, port)).await.unwrap();
            let mut frame = (payload.len() as u16).to_be_bytes().to_vec();
            frame.extend_from_slice(payload);
            stream.write_all(&frame).await.unwrap();
            let mut byte = [0u8; 1];
            matches!(
                tokio::time::timeout(Duration::from_secs(3), stream.read(&mut byte)).await,
                Ok(Ok(0))
            )
        }
        let (closed, _) = tokio::join!(
            first_frame_closes(port, b"\x16\x03\x01hello"),
            server.run_for(Duration::from_millis(200))
        );
        assert!(
            closed,
            "a first frame that is not STUN gets the stream closed"
        );
        let request = stun::binding_request(
            "nobody",
            "clientfrag",
            1,
            Role::Controlling(1),
            false,
            "whatever",
        )
        .unwrap();
        let (closed, _) = tokio::join!(
            first_frame_closes(port, &request.raw),
            server.run_for(Duration::from_millis(200))
        );
        assert!(closed, "a check naming no session gets the stream closed");
        let mut silent = TcpStream::connect((LOOPBACK, port)).await.unwrap();
        let mut byte = [0u8; 1];
        let (read, _) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(3), silent.read(&mut byte)),
            server.run_for(Duration::from_millis(700))
        );
        assert!(
            matches!(read, Ok(Ok(0))),
            "a silent stream is closed at the first-frame deadline"
        );
        server.conn.close();
    }
    mux.close().await;

    let blocker = std::net::TcpListener::bind((LOOPBACK, 0)).unwrap();
    let taken = TcpMux::new(blocker.local_addr().unwrap().port());
    assert!(
        taken.open(&[LOOPBACK]).await.is_err(),
        "a port in use fails open"
    );
}

// --- the port window ---------------------------------------------------------------------

#[test]
fn port_range_bounds_are_rejected_rather_than_clamped() {
    for bad in [(1023, 2000), (2000, 1000), (5000, 70000), (0, 0)] {
        assert!(
            super::config::validate_port_range(bad.0, bad.1).is_err(),
            "rejects {bad:?}"
        );
        let config = IceConfig {
            port_range: Some((bad.0.min(65535) as u16, bad.1.min(65535) as u16)),
            ..loopback_config(true, false)
        };
        if bad != (5000, 70000) {
            let (tx, _rx) = inbound_channel();
            assert!(
                IceConnection::new(config, tx, LiteTimings::default()).is_err(),
                "a connection rejects {bad:?}"
            );
        }
    }
    assert!(
        IceConfig::default().port_range.is_none(),
        "default stays ephemeral"
    );
}

/// A window whose `taken` lowest ports are held, with its highest free. It lies below the ports a
/// system gives to sockets that name none: those of the tests beside this one would take the free
/// port, which Windows hands out in turn.
fn occupied_window(taken: u16) -> ((u16, u16), Vec<std::net::UdpSocket>, u16) {
    for _ in 0..20 {
        let base = rand::random_range(20_000..32_000);
        let mut held = Vec::new();
        let mut ok = true;
        for offset in 0..=taken {
            match std::net::UdpSocket::bind((LOOPBACK, base + offset)) {
                Ok(s) => held.push(s),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        held.pop();
        return ((base, base + taken), held, base + taken);
    }
    panic!("no window of consecutive free UDP ports on 127.0.0.1");
}

#[tokio::test]
async fn host_candidates_bind_inside_the_window() {
    let base = free_udp_port().min(65535 - 24);
    let window = (base, base + 24);
    let config = IceConfig {
        port_range: Some(window),
        ..loopback_config(true, false)
    };
    let server = Harness::new(config).await;
    let ports: Vec<u16> = server.host_candidates().iter().map(|c| c.port).collect();
    assert!(
        ports.len() == 1 && (window.0..=window.1).contains(&ports[0]),
        "binds inside the window {window:?}: {ports:?}"
    );
}

#[tokio::test]
async fn held_ports_are_retried_past_in_every_order() {
    let _no_fork = FORK.read().await;
    let (window, held, free) = occupied_window(3);
    let ordered: Vec<u16> = (window.0..=window.1).collect();
    let socket = bind_udp(LOOPBACK, &ordered).unwrap();
    assert_eq!(
        socket.local_addr().unwrap().port(),
        free,
        "the held ports of a window are retried past, in order"
    );
    drop(socket);
    let mut landed = Vec::new();
    for _ in 0..6 {
        let config = IceConfig {
            port_range: Some(window),
            ..loopback_config(true, false)
        };
        let server = Harness::new(config).await;
        landed.extend(server.host_candidates().iter().map(|c| c.port));
        drop(server);
        // The socket closes as its reader task ends, which takes a turn of the runtime and on
        // Windows some more.
        let released = async {
            while std::net::UdpSocket::bind((LOOPBACK, free)).is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), released)
            .await
            .expect("a dropped connection gives its port back");
    }
    assert_eq!(
        landed,
        vec![free; 6],
        "every draw of the window's order finds the free port"
    );
    drop(held);
}

#[tokio::test]
async fn an_exhausted_window_skips_the_address() {
    let blocker = std::net::UdpSocket::bind((LOOPBACK, 0)).unwrap();
    let port = blocker.local_addr().unwrap().port();
    let config = IceConfig {
        port_range: Some((port, port)),
        ..loopback_config(true, false)
    };
    let server = Harness::new(config).await;
    assert!(
        server.host_candidates().is_empty(),
        "exhausted window skips the address without raising"
    );
    let unreachable: IpAddr = "203.0.113.1".parse().unwrap();
    let free = free_udp_port();
    assert_eq!(
        bind_udp(unreachable, &[free]).unwrap_err().kind(),
        std::io::ErrorKind::AddrNotAvailable,
        "an address that is gone is the kernel's reason, not a port to move past"
    );
}

// --- the topology ------------------------------------------------------------------------

#[tokio::test]
async fn the_topology_binds_every_host_address_once_and_hands_it_to_every_peer() {
    let _no_fork = FORK.read().await;
    let addresses = host_addresses(true, true, &[]);
    assert!(
        !addresses.is_empty(),
        "the sandbox has a non-loopback interface"
    );
    let defaults = open_muxes(&IceTopology::default()).await.unwrap();
    assert!(
        defaults.udp.is_none() && defaults.tcp.is_none(),
        "defaults: no mux"
    );
    let topology = IceTopology {
        lite: true,
        servers: vec![IceServer::new("stun:stun.example.test:3478")],
        ..IceTopology::default()
    };
    let config = topology.peer_config(&IceMuxes::default());
    assert!(
        config.lite && config.servers.is_empty(),
        "ice lite leaves STUN and TURN out of the server's configuration"
    );

    let udp = free_udp_port();
    let tcp = free_tcp_port();
    let topology = IceTopology {
        udp_mux_port: udp,
        tcp_mux_port: tcp,
        lite: true,
        port_range: Some((50000, 50100)),
        ..IceTopology::default()
    };
    let mut muxes = open_muxes(&topology).await.unwrap();
    let mut udp_listening = muxes.udp.as_ref().unwrap().listen_addresses();
    let mut tcp_listening = muxes.tcp.as_ref().unwrap().listen_addresses();
    udp_listening.sort();
    tcp_listening.sort();
    let mut expected_udp: Vec<SocketAddr> =
        addresses.iter().map(|a| SocketAddr::new(*a, udp)).collect();
    let mut expected_tcp: Vec<SocketAddr> =
        addresses.iter().map(|a| SocketAddr::new(*a, tcp)).collect();
    expected_udp.sort();
    expected_tcp.sort();
    assert_eq!(
        udp_listening, expected_udp,
        "the UDP mux binds every host address on its port"
    );
    assert_eq!(
        tcp_listening, expected_tcp,
        "the TCP mux binds every host address on its port"
    );
    let config = topology.peer_config(&muxes);
    assert!(
        config.udp_mux.is_some() && config.tcp_mux.is_some() && config.lite,
        "every new peer's configuration carries the muxes"
    );

    let (tx, mut rx) = inbound_channel();
    let mut peer = IceConnection::new(config, tx, LiteTimings::default()).unwrap();
    let candidates = peer.gather(&mut rx).await.unwrap();
    let udp_hosts: Vec<_> = candidates
        .iter()
        .filter(|c| c.transport == Protocol::Udp && c.kind == CandidateType::Host)
        .collect();
    let tcp_hosts: Vec<_> = candidates
        .iter()
        .filter(|c| c.transport == Protocol::Tcp)
        .collect();
    assert!(
        !udp_hosts.is_empty() && udp_hosts.iter().all(|c| c.port == udp),
        "the UDP host candidates all sit on the UDP mux port"
    );
    assert!(
        tcp_hosts.len() == addresses.len()
            && tcp_hosts
                .iter()
                .all(|c| c.port == tcp && c.tcptype == Some(TcpType::Passive)),
        "one passive TCP candidate per address on the TCP mux port"
    );
    assert!(
        peer.local_parameters().ice_lite,
        "the lite peer says ice-lite"
    );
    assert!(
        peer.local_parameters().username_fragment.len() >= 8,
        "the username fragment is long enough to key the shared sockets"
    );
    peer.close();
    assert!(
        muxes.udp.as_ref().unwrap().attached(None) == 0
            && muxes.tcp.as_ref().unwrap().attached(None) == 0,
        "closing the peer detached it from the muxes"
    );

    muxes.close().await;
    let again = UdpMux::new(udp);
    again
        .open(&addresses)
        .await
        .expect("a later bind of the UDP port succeeds");
    again.close().await;

    let blocker = std::net::UdpSocket::bind((addresses[0], 0)).unwrap();
    let taken = IceTopology {
        udp_mux_port: blocker.local_addr().unwrap().port(),
        ..IceTopology::default()
    };
    assert!(
        open_muxes(&taken).await.is_err(),
        "a UDP mux port in use fails startup"
    );
    drop(blocker);
    let blocker = std::net::TcpListener::bind((addresses[0], 0)).unwrap();
    let taken = IceTopology {
        udp_mux_port: udp,
        tcp_mux_port: blocker.local_addr().unwrap().port(),
        ..IceTopology::default()
    };
    assert!(
        open_muxes(&taken).await.is_err(),
        "a TCP mux port in use fails startup"
    );
    let released = UdpMux::new(udp);
    released
        .open(&addresses)
        .await
        .expect("and releases the UDP mux");
    released.close().await;
}

/// An interface the topology ignores offers nothing: the mux binds none of its addresses, and a
/// peer gathers no host candidate on them, on the mux or on sockets of its own.
#[tokio::test]
async fn an_ignored_interface_gets_no_mux_socket_and_no_host_candidate() {
    let _no_fork = FORK.read().await;
    let every = host_addresses(true, true, &[]);
    let interfaces = super::gather::interfaces();
    let (name, _) = interfaces
        .iter()
        .find(|(_, addr)| every.first() == Some(&addr.ip()))
        .expect("the sandbox has a non-loopback interface");
    let left_out: Vec<IpAddr> = interfaces
        .iter()
        .filter(|(listed, _)| listed == name)
        .map(|(_, addr)| addr.ip())
        .collect();
    let topology = IceTopology {
        udp_mux_port: free_udp_port(),
        lite: true,
        ignored_interfaces: vec![name.clone()],
        ..IceTopology::default()
    };
    let mut muxes = open_muxes(&topology).await.unwrap();
    assert!(
        muxes
            .udp
            .as_ref()
            .unwrap()
            .listen_addresses()
            .iter()
            .all(|a| !left_out.contains(&a.ip())),
        "the UDP mux binds nothing on {name}"
    );
    for shared in [muxes.clone(), IceMuxes::default()] {
        let (tx, mut rx) = inbound_channel();
        let mut peer =
            IceConnection::new(topology.peer_config(&shared), tx, LiteTimings::default()).unwrap();
        let candidates = peer.gather(&mut rx).await.unwrap();
        assert!(
            candidates
                .iter()
                .filter(|c| c.kind == CandidateType::Host)
                .all(|c| !left_out.contains(&c.host.parse().unwrap())),
            "no host candidate sits on {name}, mux shared: {}",
            shared.udp.is_some()
        );
        peer.close();
    }
    muxes.close().await;
}

/// A STUN server on loopback that answers the requests `answers` says yes to.
pub(crate) fn stun_server(answers: impl Fn(SocketAddr) -> bool + Send + 'static) -> u16 {
    let socket = std::net::UdpSocket::bind((LOOPBACK, 0)).unwrap();
    socket.set_nonblocking(true).unwrap();
    let port = socket.local_addr().unwrap().port();
    let socket = UdpSocket::from_std(socket).unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            let Ok(request) = stun::parse(&buf[..n]) else {
                continue;
            };
            if !answers(from) {
                continue;
            }
            let mut answer = rtc_stun::message::Message::new();
            answer
                .build(&[
                    Box::new(request.transaction_id),
                    Box::new(rtc_stun::message::BINDING_SUCCESS),
                    Box::new(rtc_stun::xoraddr::XorMappedAddress {
                        ip: from.ip(),
                        port: from.port(),
                    }),
                ])
                .unwrap();
            let _ = socket.send_to(&answer.raw, from).await;
        }
    });
    port
}

/// An address the STUN server cannot answer, as an isolated network's or a host-only bridge's
/// is, holds the gathering no longer than the offer waits for any answer.
#[tokio::test]
async fn an_address_without_an_answer_does_not_hold_the_gathering() {
    let bridge: IpAddr = "127.0.0.2".parse().unwrap();
    let port = stun_server(move |from| from.ip() != bridge);
    let config = IceConfig {
        servers: vec![IceServer::new(&format!("stun:127.0.0.1:{port}"))],
        addresses: Some(vec![bridge, LOOPBACK]),
        ..loopback_config(true, false)
    };
    let started = Instant::now();
    let harness = Harness::new(config).await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "gathered in {:?}",
        started.elapsed()
    );
    let reflexive = harness.conn.local_candidates().iter();
    assert_eq!(
        reflexive.filter(|c| c.kind == CandidateType::Srflx).count(),
        1,
        "with the address that was answered"
    );
}

/// A STUN server no packet reaches holds the gathering for the offer's wait alone, and is given
/// up in the end.
#[tokio::test]
async fn a_silent_stun_server_does_not_hold_the_gathering() {
    let port = stun_server(|_| false);
    let config = IceConfig {
        servers: vec![IceServer::new(&format!("stun:127.0.0.1:{port}"))],
        ..loopback_config(true, false)
    };
    let started = Instant::now();
    let mut harness = Harness::new(config).await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "gathered in {:?}",
        started.elapsed()
    );
    assert!(harness.conn.gathering() && harness.host_candidates().len() == 1);
    let given_up = tokio::time::timeout(Duration::from_secs(7), harness.conn.late_candidate());
    assert_eq!(given_up.await.expect("the queries end"), None);
    assert!(!harness.conn.gathering());
}

/// A TURN server that answers nothing does not hold the gathering: the host candidates come
/// back at once and the allocation is left running.
#[tokio::test]
async fn a_silent_turn_server_does_not_hold_the_gathering() {
    let silent = std::net::UdpSocket::bind((LOOPBACK, 0)).unwrap();
    let port = silent.local_addr().unwrap().port();
    let config = IceConfig {
        servers: vec![IceServer {
            urls: vec![format!("turn:127.0.0.1:{port}?transport=udp")],
            username: Some("user".into()),
            credential: Some("secret".into()),
        }],
        ..loopback_config(true, false)
    };
    let started = Instant::now();
    let harness = Harness::new(config).await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "gathered in {:?}",
        started.elapsed()
    );
    assert!(!harness.host_candidates().is_empty());
    assert!(harness.conn.gathering());
}

// --- a real TURN server ---------------------------------------------------------------------

/// A coturn of this test's own on loopback, ended with the test.
struct Coturn {
    child: tokio::process::Child,
    port: u16,
    tls_port: u16,
    certificate: rcgen::CertifiedKey<rcgen::KeyPair>,
    _dir: tempfile::TempDir,
}

impl Coturn {
    async fn start() -> Coturn {
        let dir = tempfile::Builder::new()
            .prefix("selkies-coturn-")
            .tempdir()
            .unwrap();
        let certificate =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        std::fs::write(dir.path().join("cert.pem"), certificate.cert.pem()).unwrap();
        std::fs::write(
            dir.path().join("key.pem"),
            certificate.signing_key.serialize_pem(),
        )
        .unwrap();
        let (port, tls_port) = (free_tcp_port(), free_tcp_port());
        let fork = FORK.write().await;
        let child = tokio::process::Command::new("turnserver")
            .args([
                "-n",
                "--no-cli",
                "--no-dtls",
                "--simple-log",
                "--log-file=stdout",
            ])
            .args([
                "--listening-ip=127.0.0.1",
                "--relay-ip=127.0.0.1",
                "--allow-loopback-peers",
            ])
            .arg(format!("--listening-port={port}"))
            .arg(format!("--tls-listening-port={tls_port}"))
            .args(["--min-port=49160", "--max-port=49300"])
            .args([
                "--lt-cred-mech",
                "--user=selkies:turnpass",
                "--realm=selkies.test",
            ])
            .arg(format!("--cert={}", dir.path().join("cert.pem").display()))
            .arg(format!("--pkey={}", dir.path().join("key.pem").display()))
            .arg(format!(
                "--pidfile={}",
                dir.path().join("turn.pid").display()
            ))
            .arg(format!("--userdb={}", dir.path().join("turndb").display()))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("turnserver on PATH");
        drop(fork);
        for _ in 0..100 {
            if TcpStream::connect((LOOPBACK, port)).await.is_ok()
                && TcpStream::connect((LOOPBACK, tls_port)).await.is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Coturn {
            child,
            port,
            tls_port,
            certificate,
            _dir: dir,
        }
    }

    /// End the server and reap it, which `kill_on_drop` alone leaves to a runtime that is gone.
    async fn stop(mut self) {
        let _ = self.child.kill().await;
    }

    fn server(&self, transport: Protocol, tls: bool) -> super::config::TurnServer {
        super::config::TurnServer {
            host: "localhost".into(),
            port: if tls { self.tls_port } else { self.port },
            tls,
            transport,
            username: Some("selkies".into()),
            password: Some("turnpass".into()),
        }
    }
}

/// A datagram leaves through the allocation to a plain peer, whose answer comes back through it.
async fn relay_round_trip(
    server: super::config::TurnServer,
    roots: Option<rustls::RootCertStore>,
    label: &str,
) {
    let (tx, mut rx) = inbound_channel();
    let relay = super::turn::allocate_trusting(server, tx, roots)
        .await
        .unwrap_or_else(|e| panic!("{label}: {e}"));
    let peer = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
    let peer_addr = peer.local_addr().unwrap();
    relay.send(peer_addr, b"out-through-the-relay").unwrap();
    let mut buf = [0u8; 1500];
    let (n, from) = tokio::time::timeout(Duration::from_secs(5), peer.recv_from(&mut buf))
        .await
        .expect(label)
        .unwrap();
    assert_eq!(&buf[..n], b"out-through-the-relay", "{label}");
    assert_eq!(
        from, relay.relayed_addr,
        "{label}: the peer sees the relayed address"
    );
    peer.send_to(b"back-through-the-relay", from).await.unwrap();
    let inbound = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect(label);
    let Some(Inbound::Packet(packet)) = inbound else {
        panic!("{label}: no packet")
    };
    assert_eq!(&packet.data[..], b"back-through-the-relay", "{label}");
    assert_eq!(
        (packet.local, packet.peer),
        (relay.relayed_addr, peer_addr),
        "{label}"
    );
    relay.close();
}

#[tokio::test]
#[ignore = "needs coturn's turnserver on PATH"]
async fn turn_relays_over_udp_tcp_and_tls() {
    let coturn = Coturn::start().await;
    relay_round_trip(coturn.server(Protocol::Udp, false), None, "udp").await;
    relay_round_trip(coturn.server(Protocol::Tcp, false), None, "tcp").await;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(coturn.certificate.cert.der().clone()).unwrap();
    relay_round_trip(coturn.server(Protocol::Tcp, true), Some(roots), "tls").await;

    let mut wrong = rustls::RootCertStore::empty();
    let other = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    wrong.add(other.cert.der().clone()).unwrap();
    let (tx, _rx) = inbound_channel();
    assert!(
        super::turn::allocate_trusting(coturn.server(Protocol::Tcp, true), tx, Some(wrong))
            .await
            .is_err(),
        "a server certificate outside the roots is refused"
    );
    let mut denied = coturn.server(Protocol::Udp, false);
    denied.password = Some("wrong".into());
    let (tx, _rx) = inbound_channel();
    assert!(
        super::turn::allocate(denied, tx).await.is_err(),
        "wrong credentials are refused"
    );
    coturn.stop().await;
}

/// A `turns:` connection settles on the hybrid X25519MLKEM768 with a server that has it, even
/// one that ranks it below the classical groups, so what the relay carries is sealed against a
/// quantum computer too, and still completes with a server that has a classical group alone.
#[tokio::test]
async fn a_turns_connection_settles_on_the_hybrid_group_and_takes_a_classical_server() {
    use rustls::NamedGroup;
    use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
    use rustls::pki_types::{PrivateKeyDer, ServerName};

    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate.cert.der().clone()).unwrap();
    let client = Arc::new(super::turn::tls_config(roots).unwrap());
    let classical = [kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1];
    for (server_groups, expected) in [
        (
            [&classical[..], &[kx_group::X25519MLKEM768]].concat(),
            NamedGroup::X25519MLKEM768,
        ),
        (vec![kx_group::X25519MLKEM768], NamedGroup::X25519MLKEM768),
        (vec![kx_group::X25519], NamedGroup::X25519),
        (vec![kx_group::SECP256R1], NamedGroup::secp256r1),
    ] {
        let provider = rustls::crypto::CryptoProvider {
            kx_groups: server_groups,
            ..default_provider()
        };
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.cert.der().clone()],
                PrivateKeyDer::Pkcs8(certificate.signing_key.serialize_der().into()),
            )
            .unwrap();
        let listener = tokio::net::TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let accepted = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            acceptor.accept(stream).await.map(drop)
        });
        let stream = TcpStream::connect(addr).await.unwrap();
        let tls = tokio_rustls::TlsConnector::from(client.clone())
            .connect(ServerName::try_from("localhost").unwrap(), stream)
            .await
            .unwrap_or_else(|e| panic!("{expected:?}: {e}"));
        accepted.await.unwrap().unwrap();
        let (_, connection) = tls.get_ref();
        assert_eq!(
            connection
                .negotiated_key_exchange_group()
                .map(|group| group.name()),
            Some(expected)
        );
        assert_eq!(
            connection.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
    }
}

/// A page behind a router is taken at once at the address its candidate names, and a relayed one
/// after the wait that leaves a direct pair time to answer.
#[tokio::test]
async fn a_page_behind_a_router_is_not_kept_waiting() {
    let mut took = Vec::new();
    for kind in [CandidateType::Srflx, CandidateType::Relay] {
        let mut server = Harness::new(loopback_config(true, false)).await;
        let mut client = Harness::new(loopback_config(false, false)).await;
        let now = Instant::now();
        for c in client.host_candidates() {
            let seen = Candidate {
                kind,
                related_address: Some("0.0.0.0".into()),
                related_port: Some(0),
                ..c
            };
            server.conn.add_remote_candidate(now, Some(seen));
        }
        server.conn.add_remote_candidate(now, None);
        for c in server.host_candidates() {
            client.conn.add_remote_candidate(now, Some(c));
        }
        client.conn.add_remote_candidate(now, None);
        server
            .conn
            .set_remote_parameters(client.conn.local_parameters());
        client
            .conn
            .set_remote_parameters(server.conn.local_parameters());
        let started = Instant::now();
        server.start();
        client.start();
        assert!(
            both_complete(&mut server, &mut client, Duration::from_secs(15)).await,
            "{kind:?}: no pair"
        );
        took.push(started.elapsed());
        assert_eq!(server.conn.selected_pair().unwrap().1.kind, kind);
        server.conn.close();
        client.conn.close();
    }
    let (router, relay) = (took[0], took[1]);
    assert!(relay >= Duration::from_millis(500), "relay after {relay:?}");
    assert!(relay < Duration::from_millis(1900), "relay after {relay:?}");
    assert!(
        router < Duration::from_millis(450),
        "router after {router:?}"
    );
}

/// The DTLS of a page behind a relay is answered over its pair while that still waits to be
/// selected, and only where the page answered the server's own check of the pair.
#[tokio::test]
async fn a_relayed_pair_carries_data_before_it_is_selected() {
    for answers in [true, false] {
        let mut server = Harness::new(loopback_config(true, false)).await;
        let peer = FakePeer::new(&server.conn).await;
        if !answers {
            *peer.answer_delay.lock().unwrap() = None;
        }
        server.conn.set_remote_parameters(peer.parameters());
        let relayed = Candidate {
            kind: CandidateType::Relay,
            related_address: Some("0.0.0.0".into()),
            related_port: Some(0),
            ..peer.candidate()
        };
        server
            .conn
            .add_remote_candidate(Instant::now(), Some(relayed));
        server.conn.add_remote_candidate(Instant::now(), None);
        server.start();
        let addr = server_addr(&server);
        let (answer, _) = tokio::join!(
            peer.check(addr, false, false),
            server.run_for(Duration::from_millis(200))
        );
        assert!(answer.is_some() && peer.requests_seen.load(Ordering::SeqCst) > 0);
        assert!(server.conn.send(b"early").is_err(), "no data came yet");
        // An answer to a check never sent counts for nothing, rightly signed or not.
        let unasked = stun::binding_request(
            &peer.server_ufrag,
            &peer.ufrag,
            1,
            Role::Controlled(1),
            false,
            &peer.pwd,
        )
        .unwrap();
        let forged = stun::binding_success(&unasked, addr, &peer.pwd).unwrap();
        peer.socket.send_to(&forged, addr).await.unwrap();
        peer.socket.send_to(&[22, 1], addr).await.unwrap();
        assert!(server.recv(Duration::from_secs(3)).await.is_some());
        assert!(server.conn.selected_pair().is_none(), "still waiting");
        assert_eq!(server.conn.send(b"early").is_ok(), answers);
        if answers {
            assert!(
                server
                    .run_until(Harness::completed, Duration::from_secs(3))
                    .await,
                "the pair is selected after its wait"
            );
            server.conn.send(b"late").unwrap();
        }
        server.conn.close();
    }
}

/// The peer's DTLS can overtake its answer to the check of the pair: the answer then opens it.
#[tokio::test]
async fn a_pair_carries_data_once_the_answer_follows_the_dtls() {
    let mut server = Harness::new(loopback_config(true, false)).await;
    let peer = FakePeer::new(&server.conn).await;
    *peer.answer_delay.lock().unwrap() = Some(Duration::from_millis(300));
    server.conn.set_remote_parameters(peer.parameters());
    let relayed = Candidate {
        kind: CandidateType::Relay,
        related_address: Some("0.0.0.0".into()),
        related_port: Some(0),
        ..peer.candidate()
    };
    server
        .conn
        .add_remote_candidate(Instant::now(), Some(relayed));
    server.conn.add_remote_candidate(Instant::now(), None);
    server.start();
    let addr = server_addr(&server);
    let (answer, _) = tokio::join!(
        peer.check(addr, false, false),
        server.run_for(Duration::from_millis(100))
    );
    assert!(answer.is_some());
    peer.socket.send_to(&[22, 1], addr).await.unwrap();
    assert!(server.recv(Duration::from_secs(3)).await.is_some());
    assert!(server.conn.send(b"early").is_err(), "no check is answered");
    let handle = server.conn.selected_handle();
    assert!(
        server
            .run_until(
                |_| handle.lock().unwrap().is_some(),
                Duration::from_millis(350)
            )
            .await,
        "the answer opens the pair"
    );
    assert!(server.conn.selected_pair().is_none(), "still waiting");
    server.conn.close();
}

/// A pair over a stream that closed before ICE selected it would swallow what is sent on it.
#[tokio::test]
async fn a_closed_stream_ends_the_pair_that_carried_data_before_selection() {
    let _no_fork = FORK.read().await;
    let port = free_tcp_port();
    let mux = Arc::new(TcpMux::new(port));
    mux.open(&[LOOPBACK]).await.unwrap();
    let mut server = Harness::new(tcp_config(&mux, false, false)).await;
    server
        .conn
        .add_remote_candidate(Instant::now(), Some(active_candidate()));
    let mut peer = ActivePeer::open(&server.conn, port).await;
    server.conn.set_remote_parameters(peer.parameters());
    server.start();
    let (answer, _) = tokio::join!(
        peer.check(false, true),
        server.run_for(Duration::from_millis(300))
    );
    assert!(answer.is_some() && peer.requests_seen.load(Ordering::SeqCst) > 0);
    peer.send_frame(&[22, 1]).await;
    assert!(server.recv(Duration::from_secs(3)).await.is_some());
    assert!(server.conn.selected_pair().is_none(), "nothing nominated");
    server.conn.send(b"early").unwrap();
    drop(peer);
    let handle = server.conn.selected_handle();
    assert!(
        server
            .run_until(|_| handle.lock().unwrap().is_none(), Duration::from_secs(3))
            .await,
        "the closed stream is no path"
    );
    server.conn.close();
}

/// A relay that lands after the checks began joins them: the server's host candidate and the
/// client's are kept apart, so only the trickled relay can carry the pair, which the client
/// learns as a candidate after the server's end of gathering.
#[tokio::test]
#[ignore = "needs coturn's turnserver on PATH"]
async fn a_relay_trickled_after_the_checks_began_carries_the_pair() {
    let coturn = Coturn::start().await;
    let config = IceConfig {
        servers: vec![IceServer {
            urls: vec![format!("turn:127.0.0.1:{}?transport=udp", coturn.port)],
            username: Some("selkies".into()),
            credential: Some("turnpass".into()),
        }],
        addresses: Some(Vec::new()),
        ..loopback_config(true, false)
    };
    let mut server = Harness::new(config).await;
    assert!(
        server.conn.gathering(),
        "the allocation outlasts the gathering"
    );
    assert!(server.conn.local_candidates().is_empty());
    let mut client = Harness::new(loopback_config(false, false)).await;
    let now = Instant::now();
    for c in client.conn.local_candidates().to_vec() {
        server.conn.add_remote_candidate(now, Some(c));
    }
    server.conn.add_remote_candidate(now, None);
    server
        .conn
        .set_remote_parameters(client.conn.local_parameters());
    client
        .conn
        .set_remote_parameters(server.conn.local_parameters());
    server.start();
    client.start();
    let relay = server.conn.late_candidate().await.expect("the relay lands");
    assert_eq!(relay.kind, CandidateType::Relay);
    client
        .conn
        .add_remote_candidate(Instant::now(), Some(relay));
    client.conn.add_remote_candidate(Instant::now(), None);
    assert!(
        both_complete(&mut server, &mut client, Duration::from_secs(15)).await,
        "both complete"
    );
    assert_eq!(
        server.conn.selected_pair().unwrap().0.kind,
        CandidateType::Relay
    );
    server.conn.close();
    client.conn.close();
    coturn.stop().await;
}

/// ICE over nothing but the relay: the server's one candidate is `relay`, a full client reaches
/// it, and data flows on the pair it nominates.
#[tokio::test]
#[ignore = "needs coturn's turnserver on PATH"]
async fn ice_completes_over_a_relay_candidate() {
    let coturn = Coturn::start().await;
    for (url, label) in [
        (
            format!("turn:127.0.0.1:{}?transport=udp", coturn.port),
            "udp",
        ),
        (
            format!("turn:127.0.0.1:{}?transport=tcp", coturn.port),
            "tcp",
        ),
    ] {
        let config = IceConfig {
            servers: vec![IceServer {
                urls: vec![url],
                username: Some("selkies".into()),
                credential: Some("turnpass".into()),
            }],
            addresses: Some(Vec::new()),
            ..loopback_config(true, false)
        };
        let mut server = Harness::new(config).await;
        if server.conn.gathering() {
            assert!(
                server.conn.late_candidate().await.is_some(),
                "{label}: the relay lands"
            );
        }
        let relay = server.conn.local_candidates().to_vec();
        assert!(
            relay.len() == 1 && relay[0].kind == CandidateType::Relay,
            "{label}: {relay:?}"
        );
        assert_eq!(relay[0].transport, Protocol::Udp, "{label}");
        let mut client = Harness::new(loopback_config(false, false)).await;
        pair_up(&mut server, &mut client);
        server.start();
        client.start();
        assert!(
            both_complete(&mut server, &mut client, Duration::from_secs(15)).await,
            "{label}: both complete"
        );
        assert_eq!(
            server.conn.selected_pair().unwrap().0.kind,
            CandidateType::Relay,
            "{label}"
        );
        server.conn.send(b"via-relay").unwrap();
        client.conn.send(b"via-relay-back").unwrap();
        assert_eq!(
            client.recv(Duration::from_secs(5)).await.as_deref(),
            Some(&b"via-relay"[..]),
            "{label}"
        );
        assert_eq!(
            server.recv(Duration::from_secs(5)).await.as_deref(),
            Some(&b"via-relay-back"[..]),
            "{label}"
        );
        server.conn.close();
        client.conn.close();
    }
    coturn.stop().await;
}
