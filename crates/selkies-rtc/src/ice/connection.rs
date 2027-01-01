/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The per-peer ICE driver: local points, gathering, authentication, and the agent's clock.
//!
//! An `IceConnection` is the state one peer's task drives. It owns the peer's local points
//! (`LocalPoint`): on each host address a UDP mux attachment or a socket of its own bound
//! inside the port window, a passive TCP attachment where a TCP mux is configured, and a TURN
//! relay where one is configured for a full agent; every point delivers to the one inbound
//! channel the task reads. `gather` builds the candidates: host candidates advertising the public
//! address of their family behind 1:1 NAT (`IceConfig::public_ips`), with unique local preferences
//! per address, then server-reflexive candidates by a STUN query over the host points, and
//! beside the queries a TURN allocation. What a server answers within `SRFLX_OFFER_WAIT` is among
//! the gathered candidates. One that takes longer does not hold the offer back, since a server no
//! packet reaches never answers at all: its candidate is added when it lands (`late_candidate`)
//! and trickled to the peer.
//!
//! Every STUN request is authenticated here before any agent sees it (`stun::authenticate_request`):
//! one that fails is answered 400 and its source stays unlearned, one that passes teaches the
//! mux the peer's address and marks the source as authenticated, which is the gate for every
//! non-STUN datagram handed up to DTLS. A check arriving before the remote credentials are known
//! is answered and kept (`early`), then replayed into the agent at `start`, so a browser that
//! checks before its answer lands is not made to wait. The remote candidate list is bounded
//! (`MAX_REMOTE_CANDIDATES`) and deduplicated, since the signaling that hands candidates over
//! serves every peer; an mDNS candidate is resolved off the task (`IceConfig::mdns_lookup`), its
//! answer coming back on the inbound channel, a name that did not resolve is not looked up
//! again, and end-of-candidates waits for the lookups still out without holding anything.
//!
//! The answer to a request this connection sends is taken only with the peer's
//! MESSAGE-INTEGRITY, which authenticates the source as a request does. Its transaction id is
//! registered on a shared socket as the request leaves, so an answer from an address the mux has
//! not learned yet still finds this connection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use log::{debug, info};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::agent::{AgentEvent, Arrival, IceAgent, IceState, LocalEntry};
use super::candidate::{
    Candidate, CandidateType, TcpType, candidate_foundation, candidate_priority,
    host_local_preference,
};
use super::config::{IceConfig, Servers};
use super::gather::{bind_ports, bind_udp, host_addresses};
use super::lite::LiteTimings;
use super::mux::Attachment;
use super::stun::{self, Class};
use super::turn::{self, TurnRelay};
use super::{
    IceError, Inbound, LOCAL_PWD_LENGTH, LOCAL_UFRAG_LENGTH, MAX_REMOTE_CANDIDATES, Outbound,
    Packet, Protocol,
};

/// How long an answer of the STUN server is waited for in all, its name's lookup included.
const GATHER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the offer waits for it: the round trip to a distant server. A candidate that comes
/// later follows the offer.
const SRFLX_OFFER_WAIT: Duration = Duration::from_millis(300);
/// The retransmission schedule of a server-reflexive query, RTO 0.5 s doubling.
const SRFLX_RTO: Duration = Duration::from_millis(500);
/// Early checks kept for replay at `start`.
const MAX_EARLY_CHECKS: usize = 64;
/// The most source addresses a connection holds as authenticated. A peer reaches it from a
/// few: a host address per interface and family, a reflexive one, a relay, and each NAT
/// rebinding. Past this the address checked least recently, other than the selected path's,
/// is forgotten along with its route on a shared socket and what the agent holds for it, so a
/// peer (or a replayed check from spoofed sources) cannot grow either for the connection's
/// whole life.
pub(super) const MAX_AUTHENTICATED: usize = 64;
/// How long a request's transaction stays registered on a shared socket, past the longest
/// retransmission schedule of a check.
const TRANSACTION_MEMORY: Duration = Duration::from_secs(40);
/// How long after a check its answer counts, as the agent counts it.
const CHECK_ANSWER_WAIT: Duration = Duration::from_secs(4);
/// How a UDP socket of the connection's own reads, as the mux sockets do.
const UDP_CHUNK: usize = 128 * 1024;
const UDP_MAX_DATAGRAM: usize = 65_536;
/// The number the next connection without a label logs under.
static NEXT_UNLABELED: AtomicU64 = AtomicU64::new(1);

/// Work of the gathering that outlives a call, kept between them.
type Pending<T> = Option<Pin<Box<dyn Future<Output = T> + Send>>>;

/// The output of `work` once it lands, never while there is none. Cancel-safe.
async fn landed<T>(work: &mut Pending<T>) -> T {
    let output = match work {
        Some(future) => future.await,
        None => std::future::pending().await,
    };
    *work = None;
    output
}

/// The ICE parameters one side signals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IceParameters {
    pub username_fragment: String,
    pub password: String,
    pub ice_lite: bool,
}

/// What a connection reports to its task.
#[derive(Clone, Debug)]
pub enum ConnectionEvent {
    State(IceState),
    SelectedPair { local: Candidate, remote: Candidate },
}

enum Sender {
    Udp {
        socket: Arc<UdpSocket>,
        reader: JoinHandle<()>,
    },
    Mux(Attachment),
    Relay(TurnRelay),
}

/// One local candidate's socket: where the connection sends from and what it advertises.
pub struct LocalPoint {
    pub candidate: Candidate,
    pub bound: SocketAddr,
    pub protocol: Protocol,
    sender: Sender,
}

impl LocalPoint {
    /// Send `data` to `peer` from this point, without blocking.
    pub fn send(&self, peer: SocketAddr, data: &[u8]) -> io::Result<()> {
        match &self.sender {
            Sender::Udp { socket, .. } => match socket.try_send_to(data, peer) {
                Ok(_) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
                Err(e) => Err(e),
            },
            Sender::Mux(attachment) => attachment.send(peer, data),
            Sender::Relay(relay) => relay.send(peer, data),
        }
    }

    /// The UDP socket it sends from, if that is its own or the mux's.
    fn udp_socket(&self) -> Option<Arc<UdpSocket>> {
        match &self.sender {
            Sender::Udp { socket, .. } => Some(socket.clone()),
            Sender::Mux(attachment) => attachment.udp_socket(),
            Sender::Relay(_) => None,
        }
    }

    fn learn_peer(&self, peer: SocketAddr) {
        if let Sender::Mux(attachment) = &self.sender {
            attachment.learn_peer(peer);
        }
    }

    fn forget_peer(&self, peer: SocketAddr) {
        if let Sender::Mux(attachment) = &self.sender {
            attachment.forget_peer(peer);
        }
    }

    fn expect_response(&self, tid: [u8; 12]) {
        if let Sender::Mux(attachment) = &self.sender {
            attachment.expect_response(tid);
        }
    }

    fn forget_response(&self, tid: &[u8; 12]) {
        if let Sender::Mux(attachment) = &self.sender {
            attachment.forget_response(tid);
        }
    }

    fn is_shared(&self) -> bool {
        matches!(self.sender, Sender::Mux(_))
    }

    fn close(&self) {
        match &self.sender {
            Sender::Udp { reader, .. } => reader.abort(),
            Sender::Mux(attachment) => attachment.detach(),
            Sender::Relay(relay) => relay.close(),
        }
    }
}

/// The pair media rides: the point to send from and the peer to send to. Before one is selected it
/// is the pair the peer's DTLS came in on, where this side's own check of it was answered: a pair
/// may carry data as soon as it is valid (RFC 8445 12.1), and a relayed one waits half a second
/// and up to two to be selected, for a direct one to answer.
#[derive(Clone)]
pub struct SelectedPath {
    pub point: Arc<LocalPoint>,
    pub peer: SocketAddr,
}

/// One peer's ICE: its points, its agent, and the rules between the wire and the agent.
pub struct IceConnection {
    name: String,
    config: IceConfig,
    local_username: String,
    local_password: String,
    agent: IceAgent,
    points: Vec<Arc<LocalPoint>>,
    local_candidates: Vec<Candidate>,
    gathered: bool,
    inbound_tx: mpsc::Sender<Inbound>,
    remote: Option<IceParameters>,
    remote_keys: HashSet<(u16, Protocol, String, u16, CandidateType, Option<TcpType>)>,
    remote_candidates: Vec<Candidate>,
    remote_end: bool,
    remote_ending: bool,
    unresolved: HashSet<String>,
    lookups: Vec<JoinHandle<()>>,
    lookups_out: usize,
    outstanding: VecDeque<(Instant, usize, [u8; 12])>,
    authenticated: HashMap<SocketAddr, Instant>,
    /// The checks sent and not answered yet, until a pair is selected: when, from where, to where.
    checks: HashMap<[u8; 12], (Instant, SocketAddr, Protocol, SocketAddr)>,
    /// The pairs whose checks the peer answered, until one is selected.
    answered: HashSet<(SocketAddr, Protocol, SocketAddr)>,
    /// The pair the peer's DTLS last came in on, until one is selected.
    wanted: Option<(SocketAddr, Protocol, SocketAddr)>,
    early: Vec<Packet>,
    deferred: Vec<Inbound>,
    started: bool,
    selected: Arc<Mutex<Option<SelectedPath>>>,
    events: VecDeque<ConnectionEvent>,
    last_received: Instant,
    state: IceState,
    closed: bool,
    /// What gathering left running (`late_candidate`): a TURN allocation, the lookup of the STUN
    /// server's name, and the queries it has not answered.
    pending_relay: Pending<Result<TurnRelay, IceError>>,
    pending_lookup: Pending<io::Result<Vec<SocketAddr>>>,
    srflx_queries: Vec<SrflxQuery>,
    /// When the STUN server's answers are given up.
    srflx_until: tokio::time::Instant,
    /// Server-reflexive candidates added and not handed out yet.
    late: VecDeque<Candidate>,
}

impl IceConnection {
    /// A connection for one peer; its points deliver to `inbound_tx`.
    ///
    /// # Errors
    /// The configuration is refused (`IceConfig::validate`) or the agent cannot be built.
    pub fn new(
        config: IceConfig,
        inbound_tx: mpsc::Sender<Inbound>,
        timings: LiteTimings,
    ) -> Result<IceConnection, IceError> {
        config.validate()?;
        let local_username = config
            .local_username
            .clone()
            .unwrap_or_else(|| stun::random_string(LOCAL_UFRAG_LENGTH));
        let local_password = config
            .local_password
            .clone()
            .unwrap_or_else(|| stun::random_string(LOCAL_PWD_LENGTH));
        let name = match &config.label {
            Some(label) => format!("Connection({label})"),
            None => format!(
                "Connection({})",
                NEXT_UNLABELED.fetch_add(1, Ordering::Relaxed)
            ),
        };
        let agent = IceAgent::new(
            Instant::now(),
            &name,
            &local_username,
            &local_password,
            config.lite,
            config.controlling && !config.lite,
            timings,
        )
        .map_err(IceError::Config)?;
        Ok(IceConnection {
            name,
            config,
            local_username,
            local_password,
            agent,
            points: Vec::new(),
            local_candidates: Vec::new(),
            gathered: false,
            inbound_tx,
            remote: None,
            remote_keys: HashSet::new(),
            remote_candidates: Vec::new(),
            remote_end: false,
            remote_ending: false,
            unresolved: HashSet::new(),
            lookups: Vec::new(),
            lookups_out: 0,
            outstanding: VecDeque::new(),
            authenticated: HashMap::new(),
            checks: HashMap::new(),
            answered: HashSet::new(),
            wanted: None,
            early: Vec::new(),
            deferred: Vec::new(),
            started: false,
            selected: Arc::new(Mutex::new(None)),
            events: VecDeque::new(),
            last_received: Instant::now(),
            state: IceState::New,
            closed: false,
            pending_relay: None,
            pending_lookup: None,
            srflx_queries: Vec::new(),
            srflx_until: tokio::time::Instant::now(),
            late: VecDeque::new(),
        })
    }

    /// The name this connection logs under.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this is an ICE-lite agent.
    pub fn is_lite(&self) -> bool {
        self.agent.is_lite()
    }

    /// Whether this agent controls nomination.
    pub fn is_controlling(&self) -> bool {
        self.agent.is_controlling()
    }

    /// The local ICE parameters to signal.
    pub fn local_parameters(&self) -> IceParameters {
        IceParameters {
            username_fragment: self.local_username.clone(),
            password: self.local_password.clone(),
            ice_lite: self.agent.is_lite(),
        }
    }

    /// The local candidates gathered so far.
    pub fn local_candidates(&self) -> &[Candidate] {
        &self.local_candidates
    }

    /// The remote candidates taken so far.
    pub fn remote_candidates(&self) -> &[Candidate] {
        &self.remote_candidates
    }

    /// The connection's state.
    pub fn state(&self) -> IceState {
        self.state
    }

    /// When the peer was last heard from: media, DTLS, SCTP, or its checks.
    pub fn last_received(&self) -> Instant {
        self.last_received
    }

    /// The selected path, shared with whoever sends on the caller's task.
    pub fn selected_handle(&self) -> Arc<Mutex<Option<SelectedPath>>> {
        self.selected.clone()
    }

    /// The selected pair's candidates, once nominated.
    pub fn selected_pair(&self) -> Option<(Candidate, Candidate)> {
        self.agent.selected_pair()
    }

    /// The local points gathered.
    pub fn points(&self) -> &[Arc<LocalPoint>] {
        &self.points
    }

    /// Gather the local candidates, reading `inbound` for the answers to the server-reflexive
    /// queries and holding anything else for `take_deferred`.
    ///
    /// Host candidates come first, one per address on the UDP mux or a socket of their own,
    /// and one passive TCP candidate per address on the TCP mux; a STUN or TURN server adds
    /// its candidates within `SRFLX_OFFER_WAIT`. An address that cannot be bound or shared is
    /// logged and skipped, never raised.
    pub async fn gather(
        &mut self,
        inbound: &mut mpsc::Receiver<Inbound>,
    ) -> Result<Vec<Candidate>, IceError> {
        if self.gathered {
            return Ok(self.local_candidates.clone());
        }
        self.gathered = true;
        let addresses = match &self.config.addresses {
            Some(a) => a.clone(),
            None => host_addresses(
                self.config.use_ipv4,
                self.config.use_ipv6,
                &self.config.ignored_interfaces,
            ),
        };
        let component = 1;
        let ports = bind_ports(if self.config.udp_mux.is_some() {
            None
        } else {
            self.config.port_range
        });
        let mut host_points = Vec::new();
        for (index, &address) in addresses.iter().enumerate() {
            let sender = if let Some(mux) = &self.config.udp_mux {
                match mux.attach(address, &self.local_username, self.inbound_tx.clone()) {
                    Ok(attachment) => Sender::Mux(attachment),
                    Err(e) => {
                        info!(target: "ice", "{} Could not share the UDP mux on {address} - {e}", self.name);
                        continue;
                    }
                }
            } else {
                match bind_udp(address, &ports) {
                    Ok(socket) => {
                        let socket = Arc::new(socket);
                        let reader =
                            tokio::spawn(read_udp(socket.clone(), self.inbound_tx.clone()));
                        Sender::Udp { socket, reader }
                    }
                    Err(e) => {
                        info!(target: "ice", "{} Could not bind to {address} - {e}", self.name);
                        continue;
                    }
                }
            };
            let bound = match &sender {
                Sender::Mux(a) => a.local_addr(),
                Sender::Udp { socket, .. } => socket.local_addr()?,
                Sender::Relay(_) => unreachable!("host points are never relays"),
            };
            let candidate = Candidate {
                foundation: candidate_foundation(
                    CandidateType::Host,
                    Protocol::Udp,
                    &bound.ip().to_string(),
                ),
                component,
                transport: Protocol::Udp,
                priority: candidate_priority(
                    component,
                    CandidateType::Host,
                    host_local_preference(index as u32, None),
                ),
                host: self.advertised_host(bound.ip()).to_string(),
                port: bound.port(),
                kind: CandidateType::Host,
                related_address: None,
                related_port: None,
                tcptype: None,
                generation: None,
            };
            let point = Arc::new(LocalPoint {
                candidate,
                bound,
                protocol: Protocol::Udp,
                sender,
            });
            host_points.push(point.clone());
            self.add_point(point);
        }
        if let Some(mux) = self.config.tcp_mux.clone() {
            for (index, &address) in addresses.iter().enumerate() {
                let attachment = match mux
                    .attach(address, &self.local_username, self.inbound_tx.clone())
                    .await
                {
                    Ok(a) => a,
                    Err(e) => {
                        info!(target: "ice", "{} Could not share the TCP mux on {address} - {e}", self.name);
                        continue;
                    }
                };
                let bound = attachment.local_addr();
                let candidate = Candidate {
                    foundation: candidate_foundation(
                        CandidateType::Host,
                        Protocol::Tcp,
                        &bound.ip().to_string(),
                    ),
                    component,
                    transport: Protocol::Tcp,
                    priority: candidate_priority(
                        component,
                        CandidateType::Host,
                        host_local_preference(index as u32, Some(TcpType::Passive)),
                    ),
                    host: self.advertised_host(bound.ip()).to_string(),
                    port: bound.port(),
                    kind: CandidateType::Host,
                    related_address: None,
                    related_port: None,
                    tcptype: Some(TcpType::Passive),
                    generation: None,
                };
                self.add_point(Arc::new(LocalPoint {
                    candidate,
                    bound,
                    protocol: Protocol::Tcp,
                    sender: Sender::Mux(attachment),
                }));
            }
        }
        let servers = Servers::from_ice_servers(&self.config.servers);
        if servers.stun.is_some() || servers.turn.is_some() {
            self.gather_from_servers(servers, inbound).await;
        }
        Ok(self.local_candidates.clone())
    }

    fn add_point(&mut self, point: Arc<LocalPoint>) {
        self.agent.add_local(LocalEntry {
            candidate: point.candidate.clone(),
            bound: point.bound,
            protocol: point.protocol,
        });
        self.local_candidates.push(point.candidate.clone());
        self.points.push(point);
    }

    /// The address a host candidate bound on `bound` advertises: the configured public
    /// address of its family, where there is one, in place of the private one.
    fn advertised_host(&self, bound: IpAddr) -> IpAddr {
        self.config
            .public_ips
            .iter()
            .copied()
            .find(|ip| ip.is_ipv4() == bound.is_ipv4())
            .unwrap_or(bound)
    }

    /// Ask the STUN server for the host points' reflexive addresses and the TURN server for a
    /// relay. What they answer within `SRFLX_OFFER_WAIT` is among the candidates, the relay not
    /// waited for beyond the reflexive ones; the rest is left to `late_candidate`. Datagrams that
    /// are not the answers are kept for later.
    async fn gather_from_servers(
        &mut self,
        servers: Servers,
        inbound: &mut mpsc::Receiver<Inbound>,
    ) {
        let started = tokio::time::Instant::now();
        self.srflx_until = started + GATHER_TIMEOUT;
        if let Some(server) = servers.turn {
            let tx = self.inbound_tx.clone();
            self.pending_relay = Some(Box::pin(turn::allocate(server, tx)));
        }
        if let Some((host, port)) = servers.stun {
            let sockets: Vec<_> = self.points.iter().filter_map(|p| p.udp_socket()).collect();
            let lookup = async move {
                let found = tokio::net::lookup_host((host, port)).await?;
                // A socket just bound takes nothing before the runtime has seen it writable: the
                // query would be dropped, and its answer half a second late.
                for socket in sockets {
                    socket.writable().await?;
                }
                Ok(found.collect())
            };
            // A resolver without an answer takes longer than the gathering may.
            let until = self.srflx_until;
            self.pending_lookup = Some(Box::pin(async move {
                tokio::time::timeout_at(until, lookup).await?
            }));
        }
        let offer_at = started + SRFLX_OFFER_WAIT;
        while self.pending_lookup.is_some() || self.offer_awaits_srflx() {
            tokio::select! {
                message = inbound.recv() => match message {
                    Some(Inbound::Packet(packet)) => {
                        if !self.take_srflx_answer(&packet) {
                            self.deferred.push(Inbound::Packet(packet));
                        }
                    }
                    Some(other) => self.deferred.push(other),
                    None => break,
                },
                _ = self.late_candidate() => {}
                () = tokio::time::sleep_until(offer_at) => break,
            }
        }
        // Those gathered so far are in the offer, and a relay that answered at once is too.
        self.late.clear();
        tokio::select! {
            biased;
            _ = self.late_candidate() => {}
            () = std::future::ready(()) => {}
        }
        self.late.clear();
        if self.gathering() {
            debug!(target: "ice", "{} STUN or TURN server still out; its candidates follow the offer", self.name);
        }
    }

    /// Whether the offer is to wait for the STUN server: for every answer over IPv4, and over IPv6
    /// only while there is none at all. Many a host has an IPv6 address and no way out from it, and
    /// each of its offers would wait for as long as one may; what comes after all follows the offer.
    fn offer_awaits_srflx(&self) -> bool {
        let mut out = self.srflx_queries.iter();
        let answered = |c: &Candidate| c.kind == CandidateType::Srflx;
        out.any(|q| q.server.is_ipv4())
            || !self.srflx_queries.is_empty() && !self.local_candidates.iter().any(answered)
    }

    /// Whether a STUN or TURN server is still to answer, or a candidate it gave still to be
    /// taken from `late_candidate`: candidates yet to follow the offer.
    pub fn gathering(&self) -> bool {
        self.pending_relay.is_some()
            || self.pending_lookup.is_some()
            || !self.srflx_queries.is_empty()
            || !self.late.is_empty()
    }

    /// The next candidate of the servers `gather` left waiting, already added; `None` where the
    /// last of them failed, never resolving while none is out. Cancel-safe: the work is kept
    /// between calls. The STUN server's answers come in through `handle_inbound`.
    pub async fn late_candidate(&mut self) -> Option<Candidate> {
        loop {
            if let Some(candidate) = self.late.pop_front() {
                return Some(candidate);
            }
            let retry_at = self.srflx_queries.iter().map(|q| q.retry_at).min();
            tokio::select! {
                relay = landed(&mut self.pending_relay) => match relay {
                    Ok(relay) => return Some(self.add_relay(relay, 1)),
                    Err(e) => {
                        info!(target: "ice", "{} TURN relay candidate not gathered: {e}", self.name);
                    }
                },
                servers = landed(&mut self.pending_lookup) => match servers {
                    Ok(servers) => self.query_reflexive(&servers),
                    Err(e) => {
                        info!(target: "ice", "{} The STUN server's name does not resolve: {e}", self.name);
                    }
                },
                () = async { match retry_at { Some(at) => tokio::time::sleep_until(at).await, None => std::future::pending().await } } => {
                    self.retry_queries();
                }
            }
            if !self.gathering() {
                return None;
            }
        }
    }

    /// Ask the first STUN server address of each host point's family for its reflexive address.
    fn query_reflexive(&mut self, servers: &[SocketAddr]) {
        for point in &self.points {
            let host =
                point.protocol == Protocol::Udp && point.candidate.kind == CandidateType::Host;
            if !host {
                continue;
            }
            let Some(server) = servers
                .iter()
                .copied()
                .find(|server| server.is_ipv4() == point.bound.is_ipv4())
            else {
                continue;
            };
            let Ok(request) = stun::plain_binding_request() else {
                continue;
            };
            point.expect_response(request.transaction_id.0);
            let _ = point.send(server, &request.raw);
            self.srflx_queries.push(SrflxQuery {
                point: point.clone(),
                tid: request.transaction_id.0,
                raw: request.raw,
                server,
                retry_at: (tokio::time::Instant::now() + SRFLX_RTO).min(self.srflx_until),
                delay: SRFLX_RTO * 2,
            });
        }
    }

    /// Send the queries that are due again, and drop them all once their time is up.
    fn retry_queries(&mut self) {
        let (now, until) = (tokio::time::Instant::now(), self.srflx_until);
        self.srflx_queries.retain_mut(|q| {
            if now >= until {
                q.point.forget_response(&q.tid);
                return false;
            }
            if now >= q.retry_at {
                q.retry_at = (now + q.delay).min(until);
                q.delay *= 2;
                let _ = q.point.send(q.server, &q.raw);
            }
            true
        });
    }

    /// Whether `packet` answers a server-reflexive query, whose candidate is then added.
    fn take_srflx_answer(&mut self, packet: &Packet) -> bool {
        let Some(index) = self.srflx_answer(packet) else {
            return false;
        };
        let query = self.srflx_queries.swap_remove(index);
        query.point.forget_response(&query.tid);
        let mapped = stun::parse(&packet.data).ok();
        let Some(mapped) = mapped.as_ref().and_then(stun::mapped_address) else {
            return true;
        };
        let base = &query.point.candidate;
        let candidate = Candidate {
            foundation: candidate_foundation(CandidateType::Srflx, Protocol::Udp, &base.host),
            component: base.component,
            transport: Protocol::Udp,
            priority: candidate_priority(base.component, CandidateType::Srflx, 65535),
            host: mapped.ip().to_string(),
            port: mapped.port(),
            kind: CandidateType::Srflx,
            related_address: Some(base.host.clone()),
            related_port: Some(base.port),
            tcptype: None,
            generation: None,
        };
        self.agent.add_local(LocalEntry {
            candidate: candidate.clone(),
            bound: query.point.bound,
            protocol: Protocol::Udp,
        });
        self.local_candidates.push(candidate.clone());
        self.late.push_back(candidate);
        true
    }

    /// Add a relay point for an allocation that landed, returning its candidate.
    fn add_relay(&mut self, relay: TurnRelay, component: u16) -> Candidate {
        let candidate = Candidate {
            foundation: candidate_foundation(
                CandidateType::Relay,
                Protocol::Udp,
                &relay.relayed_addr.ip().to_string(),
            ),
            component,
            transport: Protocol::Udp,
            priority: candidate_priority(component, CandidateType::Relay, 65535),
            host: relay.relayed_addr.ip().to_string(),
            port: relay.relayed_addr.port(),
            kind: CandidateType::Relay,
            related_address: Some(relay.related_addr.ip().to_string()),
            related_port: Some(relay.related_addr.port()),
            tcptype: None,
            generation: None,
        };
        let bound = relay.relayed_addr;
        self.add_point(Arc::new(LocalPoint {
            candidate: candidate.clone(),
            bound,
            protocol: Protocol::Udp,
            sender: Sender::Relay(relay),
        }));
        candidate
    }

    fn srflx_answer(&self, packet: &Packet) -> Option<usize> {
        if self.srflx_queries.is_empty() || !stun::is_stun(&packet.data) {
            return None;
        }
        let message = stun::parse(&packet.data).ok()?;
        if stun::class(&message) != Class::Success {
            return None;
        }
        self.srflx_queries
            .iter()
            .position(|q| q.tid == message.transaction_id.0 && q.point.bound == packet.local)
    }

    /// Datagrams that arrived during gathering and were not its answers, to feed through
    /// `handle_inbound` now.
    pub fn take_deferred(&mut self) -> Vec<Inbound> {
        std::mem::take(&mut self.deferred)
    }

    /// Take the remote ICE parameters.
    pub fn set_remote_parameters(&mut self, parameters: IceParameters) {
        self.remote = Some(parameters);
    }

    /// Add a remote candidate, or `None` for end-of-candidates.
    ///
    /// A candidate the peer repeats is taken once, `MAX_REMOTE_CANDIDATES` in all; one with a
    /// type this agent does not pair with or an address that does not parse is logged and
    /// dropped; an mDNS name is resolved off the caller's task, and end-of-candidates then
    /// lands once the lookups still out have settled.
    pub fn add_remote_candidate(&mut self, now: Instant, candidate: Option<Candidate>) {
        let Some(candidate) = candidate else {
            if self.lookups_out > 0 {
                self.remote_ending = true;
            } else {
                self.remote_end = true;
            }
            return;
        };
        if self.remote_end || self.remote_ending {
            return;
        }
        let key = candidate.dedupe_key();
        if self.remote_keys.contains(&key) {
            return;
        }
        if self.remote_keys.len() >= MAX_REMOTE_CANDIDATES {
            info!(
                target: "ice",
                "{} Remote candidate \"{}\" dropped: {MAX_REMOTE_CANDIDATES} remote candidates taken",
                self.name,
                candidate.host
            );
            return;
        }
        self.remote_keys.insert(key);
        if candidate.is_mdns() {
            if !self.unresolved.contains(&candidate.host) {
                self.lookups_out += 1;
                let lookup = self.config.mdns_lookup.clone();
                let tx = self.inbound_tx.clone();
                self.lookups.push(tokio::spawn(async move {
                    let address = lookup(candidate.host.clone()).await;
                    let _ = tx.send(Inbound::Resolved { candidate, address }).await;
                }));
            }
            return;
        }
        self.take_remote_candidate(now, candidate);
    }

    /// Validate a resolved remote candidate and hand it to the agent.
    fn take_remote_candidate(&mut self, now: Instant, candidate: Candidate) {
        if !matches!(
            candidate.kind,
            CandidateType::Host | CandidateType::Relay | CandidateType::Srflx
        ) {
            info!(
                target: "ice",
                "{} Remote candidate \"{}\" is not valid: unexpected candidate type \"{}\"",
                self.name,
                candidate.host,
                candidate.kind.as_str()
            );
            return;
        }
        if candidate.addr().is_none() {
            info!(target: "ice", "{} Remote candidate \"{}\" is not valid: not an IP address", self.name, candidate.host);
            return;
        }
        self.agent.add_remote(now, &candidate);
        self.remote_candidates.push(candidate);
    }

    /// Whether end-of-candidates landed: signaled, with every mDNS lookup settled.
    pub fn remote_candidates_ended(&self) -> bool {
        self.remote_end
    }

    /// Begin connectivity: the agent checks, or waits for the peer's checks, and every early
    /// check is replayed into it.
    ///
    /// # Errors
    /// Gathering was not performed, or the remote parameters are not set.
    pub fn start(&mut self, now: Instant) -> Result<(), IceError> {
        if !self.gathered {
            return Err(IceError::Failed(
                "Local candidates gathering was not performed".into(),
            ));
        }
        let remote = self
            .remote
            .clone()
            .ok_or_else(|| IceError::Failed("Remote username or password is missing".into()))?;
        if self.started {
            return Ok(());
        }
        self.started = true;
        self.agent.start(
            now,
            &remote.username_fragment,
            &remote.password,
            remote.ice_lite,
        );
        let early = std::mem::take(&mut self.early);
        for packet in early {
            self.replay(packet);
        }
        self.drain();
        Ok(())
    }

    /// Hand an early check to the agent, unless its source was forgotten since it came: the
    /// agent learns only the sources this connection holds.
    fn replay(&mut self, packet: Packet) {
        if !self.authenticated.contains_key(&packet.peer) {
            return;
        }
        let Some(local_index) = self.point_index(packet.local, packet.protocol) else {
            return;
        };
        let Ok(message) = stun::parse(&packet.data) else {
            return;
        };
        let at = Arrival {
            index: local_index,
            local: packet.local,
            protocol: packet.protocol,
        };
        self.agent
            .handle_request(packet.now, at, packet.peer, &message, &packet.data);
    }

    fn point_index(&self, local: SocketAddr, protocol: Protocol) -> Option<usize> {
        self.points
            .iter()
            .position(|p| p.bound == local && p.protocol == protocol)
    }

    /// Feed one inbound message; a non-STUN datagram from an authenticated peer is returned for
    /// the layers above.
    pub fn handle_inbound(&mut self, inbound: Inbound) -> Option<Packet> {
        if self.closed {
            return None;
        }
        let packet = match inbound {
            Inbound::TcpStreamLost { local, peer } => {
                // A UDP pair can hold the same address and port.
                match self.agent.selected_pair() {
                    Some((local, _)) if local.transport == Protocol::Tcp => {
                        self.agent.peer_stream_lost(Instant::now(), peer);
                        self.drain();
                    }
                    Some(_) => {}
                    None => self.leave_lost_stream(local, peer),
                }
                return None;
            }
            Inbound::MuxClosed { local } => {
                info!(target: "ice", "{} The shared socket at {local} closed, connection over", self.name);
                self.agent.fail();
                self.drain();
                return None;
            }
            Inbound::Resolved {
                mut candidate,
                address,
            } => {
                self.lookups_out = self.lookups_out.saturating_sub(1);
                match address {
                    Some(address) => {
                        info!(target: "ice", "{} Remote candidate \"{}\" resolved to {address}", self.name, candidate.host);
                        candidate.host = address.to_string();
                        self.take_remote_candidate(Instant::now(), candidate);
                    }
                    None => {
                        info!(target: "ice", "{} Remote candidate \"{}\" could not be resolved", self.name, candidate.host);
                        self.unresolved.insert(candidate.host);
                    }
                }
                if self.remote_ending && self.lookups_out == 0 {
                    self.remote_ending = false;
                    self.remote_end = true;
                }
                self.drain();
                return None;
            }
            Inbound::Packet(packet) => packet,
        };
        if self.take_srflx_answer(&packet) {
            return None;
        }
        let Some(local_index) = self.point_index(packet.local, packet.protocol) else {
            debug!(target: "ice.agent", "{} datagram on unknown point {}", self.name, packet.local);
            return None;
        };
        if !stun::is_stun(&packet.data) {
            if !self.authenticated.contains_key(&packet.peer) {
                debug!(target: "ice.agent", "{} dropped {} bytes from unauthenticated {}", self.name, packet.data.len(), packet.peer);
                return None;
            }
            self.last_received = packet.now;
            self.agent
                .note_received(packet.now, packet.local, packet.peer, packet.protocol);
            if matches!(packet.data.first(), Some(20..=63)) {
                self.wanted = Some((packet.local, packet.protocol, packet.peer));
                self.ride_before_selection();
            }
            return Some(packet);
        }
        let mut message = match stun::parse(&packet.data) {
            Ok(m) => m,
            Err(e) => {
                debug!(target: "ice.agent", "{} malformed STUN from {}: {e}", self.name, packet.peer);
                return None;
            }
        };
        match stun::class(&message) {
            Class::Request => {
                let point = self.points[local_index].clone();
                if !stun::is_binding(&message) {
                    self.answer_error(&point, packet.peer, &message, stun::BAD_REQUEST, None);
                    return None;
                }
                let remote_ufrag = self.remote.as_ref().map(|r| r.username_fragment.as_str());
                if let Err(e) = stun::authenticate_request(
                    &mut message,
                    &self.local_username,
                    &self.local_password,
                    remote_ufrag,
                ) {
                    debug!(target: "ice.agent", "{} check from {} refused: {e:?}", self.name, packet.peer);
                    self.answer_error(&point, packet.peer, &message, stun::BAD_REQUEST, None);
                    return None;
                }
                self.last_received = packet.now;
                self.authenticate(packet.peer, packet.now);
                point.learn_peer(packet.peer);
                if !self.started {
                    if self.agent.is_lite() && stun::has(&message, stun::attrs::ATTR_ICE_CONTROLLED)
                    {
                        let password = Some(self.local_password.as_str());
                        self.answer_error(
                            &point,
                            packet.peer,
                            &message,
                            stun::ROLE_CONFLICT,
                            password,
                        );
                        return None;
                    }
                    match stun::binding_success(&message, packet.peer, &self.local_password) {
                        Ok(data) => {
                            let _ = point.send(packet.peer, &data);
                        }
                        Err(e) => {
                            debug!(target: "ice.agent", "{} cannot answer early check: {e}", self.name)
                        }
                    }
                    if self.early.len() < MAX_EARLY_CHECKS {
                        self.early.push(packet);
                    }
                    return None;
                }
                let at = Arrival {
                    index: local_index,
                    local: packet.local,
                    protocol: packet.protocol,
                };
                self.agent
                    .handle_request(packet.now, at, packet.peer, &message, &packet.data);
            }
            Class::Success | Class::Error => {
                let Some(remote) = &self.remote else {
                    return None;
                };
                if !stun::has(&message, rtc_stun::attributes::ATTR_MESSAGE_INTEGRITY)
                    || !stun::verify_integrity(&mut message, &remote.password)
                {
                    debug!(target: "ice.agent", "{} answer from {} fails integrity", self.name, packet.peer);
                    return None;
                }
                self.points[local_index].forget_response(&message.transaction_id.0);
                self.last_received = packet.now;
                self.authenticate(packet.peer, packet.now);
                self.points[local_index].learn_peer(packet.peer);
                // Only the answer to a check, from where it went, says the peer wants data there.
                if let Some((at, local, protocol, peer)) =
                    self.checks.remove(&message.transaction_id.0)
                    && stun::class(&message) == Class::Success
                    && packet.now.saturating_duration_since(at) < CHECK_ANSWER_WAIT
                    && (local, protocol, peer) == (packet.local, packet.protocol, packet.peer)
                {
                    self.answered.insert((local, protocol, peer));
                    self.ride_before_selection();
                }
                let at = Arrival {
                    index: local_index,
                    local: packet.local,
                    protocol: packet.protocol,
                };
                self.agent
                    .handle_response(packet.now, at, packet.peer, &message, &packet.data);
            }
            Class::Indication => {}
        }
        self.drain();
        None
    }

    /// Take the pair the peer's DTLS came in on as the path until one is selected, where the peer
    /// answered this side's check of it, before the DTLS or after, and no other is taken.
    fn ride_before_selection(&self) {
        let Some(pair) = self.wanted.filter(|pair| self.answered.contains(pair)) else {
            return;
        };
        let (local, protocol, peer) = pair;
        let mut selected = self.selected.lock().unwrap();
        if selected.is_none()
            && let Some(index) = self.point_index(local, protocol)
        {
            debug!(target: "ice", "{} rides the pair to {peer} until one is selected", self.name);
            *selected = Some(SelectedPath {
                point: self.points[index].clone(),
                peer,
            });
        }
    }

    /// Before a pair is selected, give up the one over the stream from `peer` to `local` that
    /// closed, which would swallow what is sent on it.
    fn leave_lost_stream(&mut self, local: SocketAddr, peer: SocketAddr) {
        self.answered.remove(&(local, Protocol::Tcp, peer));
        let mut selected = self.selected.lock().unwrap();
        if selected.as_ref().is_some_and(|path| {
            (path.point.bound, path.point.protocol, path.peer) == (local, Protocol::Tcp, peer)
        }) {
            *selected = None;
        }
    }

    fn answer_error(
        &self,
        point: &LocalPoint,
        peer: SocketAddr,
        request: &rtc_stun::message::Message,
        error: (u16, &str),
        password: Option<&str>,
    ) {
        if let Ok(data) = stun::binding_error(request, error.0, error.1, password) {
            let _ = point.send(peer, &data);
        }
    }

    /// How many source addresses are held as authenticated, and whether `peer` is one.
    #[cfg(test)]
    pub(crate) fn authenticated_sources(&self, peer: SocketAddr) -> (usize, bool) {
        (
            self.authenticated.len(),
            self.authenticated.contains_key(&peer),
        )
    }

    /// Hold `peer` as authenticated, checked at `now`, forgetting the address checked least
    /// recently past `MAX_AUTHENTICATED`, in the agent too; the selected path's is never the one
    /// forgotten.
    fn authenticate(&mut self, peer: SocketAddr, now: Instant) {
        if self.authenticated.insert(peer, now).is_some()
            || self.authenticated.len() <= MAX_AUTHENTICATED
        {
            return;
        }
        let selected = self.selected.lock().unwrap().as_ref().map(|path| path.peer);
        let stale = self
            .authenticated
            .iter()
            .filter(|(addr, _)| **addr != peer && Some(**addr) != selected)
            .min_by_key(|(_, at)| **at)
            .map(|(addr, _)| *addr);
        if let Some(stale) = stale {
            self.authenticated.remove(&stale);
            self.answered.retain(|&(_, _, peer)| peer != stale);
            for point in &self.points {
                point.forget_peer(stale);
            }
            self.agent.forget_peer(stale);
        }
    }

    /// How many per-source entries the agent holds.
    #[cfg(test)]
    pub(crate) fn agent_peer_state(&self) -> usize {
        self.agent.peer_state()
    }

    /// How many remote candidates the full agent's core holds; `None` for ICE-lite.
    #[cfg(test)]
    pub(crate) fn agent_core_remote_candidates(&self) -> Option<usize> {
        self.agent.core_remote_candidates()
    }

    /// Advance the agent's clock.
    pub fn handle_timeout(&mut self, now: Instant) {
        if self.closed {
            return;
        }
        self.agent.handle_timeout(now);
        self.drain();
    }

    /// When `handle_timeout` is next due.
    pub fn poll_timeout(&mut self) -> Option<Instant> {
        if self.closed {
            None
        } else {
            self.agent.poll_timeout()
        }
    }

    /// Register a request about to leave a shared socket, so its answer finds this connection
    /// from an address the mux has not learned, and forget those long past answering.
    fn register_transaction(&mut self, index: usize, data: &[u8]) {
        let point = self.points[index].clone();
        if !point.is_shared() || !stun::is_stun(data) {
            return;
        }
        let now = Instant::now();
        while let Some((at, old_index, tid)) = self.outstanding.front().copied() {
            if now.saturating_duration_since(at) < TRANSACTION_MEMORY {
                break;
            }
            self.points[old_index].forget_response(&tid);
            self.outstanding.pop_front();
        }
        if let Ok(message) = stun::parse(data)
            && stun::class(&message) == Class::Request
        {
            point.expect_response(message.transaction_id.0);
            self.outstanding
                .push_back((now, index, message.transaction_id.0));
        }
    }

    /// Keep a check about to leave, so its answer can be told from one nobody asked for, and
    /// forget those long past answering. An ICE-lite agent sends none before a pair is selected.
    fn remember_check(
        &mut self,
        local: SocketAddr,
        protocol: Protocol,
        peer: SocketAddr,
        data: &[u8],
    ) {
        if self.agent.selected_peer().is_some() {
            return;
        }
        if let Ok(message) = stun::parse(data)
            && stun::class(&message) == Class::Request
        {
            let now = Instant::now();
            self.checks
                .retain(|_, (at, ..)| now.saturating_duration_since(*at) < CHECK_ANSWER_WAIT);
            self.checks
                .insert(message.transaction_id.0, (now, local, protocol, peer));
        }
    }

    /// Send the agent's datagrams and translate its events.
    fn drain(&mut self) {
        while let Some(Outbound {
            local,
            peer,
            protocol,
            data,
        }) = self.agent.poll_write()
        {
            match self.point_index(local, protocol) {
                Some(index) => {
                    self.register_transaction(index, &data);
                    self.remember_check(local, protocol, peer, &data);
                    if let Err(e) = self.points[index].send(peer, &data) {
                        debug!(target: "ice.agent", "{} send to {peer} failed: {e}", self.name);
                    }
                }
                None => {
                    debug!(target: "ice.agent", "{} no point bound at {local} for {peer}", self.name)
                }
            }
        }
        while let Some(event) = self.agent.poll_event() {
            match event {
                AgentEvent::State(state) => {
                    self.state = state;
                    if matches!(state, IceState::Failed | IceState::Closed) {
                        *self.selected.lock().unwrap() = None;
                    }
                    self.events.push_back(ConnectionEvent::State(state));
                }
                AgentEvent::SelectedPair {
                    local,
                    remote,
                    bound,
                } => {
                    let point = self.point_index(bound, local.transport);
                    match (point, remote.addr()) {
                        (Some(index), Some(peer)) => {
                            let point = self.points[index].clone();
                            *self.selected.lock().unwrap() = Some(SelectedPath { point, peer });
                            self.checks.clear();
                            self.answered.clear();
                            self.wanted = None;
                            self.events.push_back(ConnectionEvent::SelectedPair {
                                local,
                                remote: *remote,
                            });
                        }
                        _ => {
                            debug!(target: "ice.agent", "{} selected pair names no local point: {local}", self.name)
                        }
                    }
                }
            }
        }
    }

    /// The next event.
    pub fn poll_event(&mut self) -> Option<ConnectionEvent> {
        self.events.pop_front()
    }

    /// Send `data` to the peer on the [`SelectedPath`].
    ///
    /// # Errors
    /// `NotConnected` before there is one; the socket's error otherwise.
    pub fn send(&self, data: &[u8]) -> Result<Instant, IceError> {
        send_on(&self.selected, data)
    }

    /// Close the connection: the agent ends, every point is released.
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        for lookup in self.lookups.drain(..) {
            lookup.abort();
        }
        self.pending_relay = None;
        self.pending_lookup = None;
        self.srflx_queries.clear();
        self.late.clear();
        self.agent.close();
        *self.selected.lock().unwrap() = None;
        for point in self.points.drain(..) {
            point.close();
        }
        self.local_candidates.clear();
        self.state = IceState::Closed;
        self.events
            .push_back(ConnectionEvent::State(IceState::Closed));
    }
}

/// Send `data` on a selected path, as the connection or a handle holding the path does.
pub fn send_on(selected: &Mutex<Option<SelectedPath>>, data: &[u8]) -> Result<Instant, IceError> {
    let path = selected
        .lock()
        .unwrap()
        .clone()
        .ok_or(IceError::NotConnected)?;
    path.point.send(path.peer, data)?;
    Ok(Instant::now())
}

impl Drop for IceConnection {
    fn drop(&mut self) {
        for point in &self.points {
            point.close();
        }
    }
}

struct SrflxQuery {
    point: Arc<LocalPoint>,
    tid: [u8; 12],
    raw: Vec<u8>,
    server: SocketAddr,
    retry_at: tokio::time::Instant,
    delay: Duration,
}

/// Read a socket of the connection's own, delivering every datagram to its task.
async fn read_udp(socket: Arc<UdpSocket>, tx: mpsc::Sender<Inbound>) {
    let Ok(local) = socket.local_addr() else {
        return;
    };
    let mut buf = BytesMut::with_capacity(UDP_CHUNK);
    loop {
        if buf.capacity() < UDP_MAX_DATAGRAM {
            buf = BytesMut::with_capacity(UDP_CHUNK);
        }
        let peer = match socket.recv_buf_from(&mut buf).await {
            Ok((_, peer)) => SocketAddr::new(peer.ip(), peer.port()),
            Err(_) => continue,
        };
        let data = buf.split();
        if data.is_empty() {
            continue;
        }
        let packet = Packet {
            now: Instant::now(),
            local,
            peer,
            protocol: Protocol::Udp,
            data,
        };
        match tx.try_send(Inbound::Packet(packet)) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
}
