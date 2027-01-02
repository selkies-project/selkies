/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! WebTransport: the WebSockets data plane (`ws`) over QUIC, for a page whose browser and
//! network carry it.
//!
//! The messages, roles, displays, and rate control are `ws`'s own. This module gives a page
//! another connection to run them on, where a lost packet holds up one frame instead of
//! everything sent after it. It is a mode of its own, `webtransport`, which nobody is in until
//! the server is started in it or a page chooses it, and the UDP port is open in that mode alone.
//!
//! A page asks `POST /api/webtransport` on its own origin ([`offer`]). The HTTP gate decides who
//! it is, as it does for every route, and the answer holds the UDP port, the hashes of the
//! certificate it will meet (`cert`), and a ticket (`ticket`) that stands for what the gate
//! found. The page then opens a session at `https://<host>:<port>/<ticket>`, and the socket loop
//! runs on it as on a WebSocket ([`crate::ws::handler::run_link`]), the session token looked up
//! again. Everywhere else, and wherever UDP does not get through, the page opens the WebSocket.
//! Beside the session a client keeps a line, by whose end the server learns of one that was killed
//! (`line`).
//!
//! UDP is bound on the addresses of the HTTP listener and, unless `webtransport_port` names
//! another, on its port, so one port number serves both.

pub mod cert;
pub mod congestion;
mod handshakes;
pub mod line;
pub mod link;
pub mod session;
mod threads;
pub mod ticket;

pub use selkies_wt::{frame, repair};

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use log::{debug, info, warn};
use parking_lot::Mutex;
use quinn::crypto::rustls::QuicServerConfig;
use serde_json::json;
use tokio::task::JoinHandle;

use crate::files::RequestAuth;
use crate::http::access::{Access, Routes};
use crate::http::auth::{Principal, fetched_cross_site, query_param};
use crate::http::tls::{TlsError, provider};
use crate::settings::settings;
use crate::ws::WsService;
use crate::ws::handler::{Handshake, page_of, run_link};
use crate::wt::cert::Certificates;
use crate::wt::congestion::{Path, WindowFactory};
use crate::wt::handshakes::{Answer, Handshakes, Place};
use crate::wt::link::AUDIO_WAITING;
use crate::wt::session::{NO_ERROR, Request};
use crate::wt::threads::{EndpointThreads, QuicThreads, Seat};
use crate::wt::ticket::{Claim, Tickets};

/// The ALPN of HTTP/3.
const ALPN: &[u8] = b"h3";
/// How long a connection has to become a session. How many may be short of one is [`Handshakes`]'.
const HANDSHAKE_TIME: Duration = Duration::from_secs(5);
/// The streams a page may have open: beside HTTP/3's three its webcam's, and beside the CONNECT
/// its control stream.
const PAGE_UNI_STREAMS: u32 = 8;
const PAGE_BI_STREAMS: u32 = 2;
/// The bytes a peer may have on the way, all streams together, before its session is open and
/// after, and in datagrams not yet read.
const STRANGER_WINDOW: u32 = 64 * 1024;
const PAGE_WINDOW: u32 = 4 * 1024 * 1024;
const PAGE_DATAGRAMS: usize = 64 * 1024;
/// A peer silent for this long is gone, and how often it is asked. A client that ends without a
/// word and kept no line (`line`) is told of by nothing else. As long as a socket may take nothing
/// (`ws::client::SEND_STALL_SECONDS`).
const IDLE: Duration = Duration::from_secs(10);
const KEEP_ALIVE: Duration = Duration::from_secs(2);
/// How many round trips after it was sent a packet counts as lost once a later one has arrived. The
/// quarter is for paths that deliver out of order, as TCP allows them (RFC 8985).
const LOST_AFTER: f32 = 1.25;
/// How often a port in use is tried again, and after how long each time.
const REBINDS: usize = 20;
const REBIND_AFTER: Duration = Duration::from_millis(100);

/// The WebTransport side of a server.
pub struct WebTransport {
    service: Arc<WsService>,
    allowed_origins: String,
    tickets: Tickets,
    /// Where to serve, empty where the server has no TCP listener.
    addrs: Mutex<Vec<SocketAddr>>,
    /// The certificates and the UDP port, once a socket is bound.
    serving: Mutex<Option<Serving>>,
}

struct Serving {
    certificates: Arc<Certificates>,
    port: u16,
    endpoints: Vec<quinn::Endpoint>,
    tasks: Vec<JoinHandle<()>>,
    _threads: QuicThreads,
}

/// Why WebTransport could not be served.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("the server has no TCP listener to take the addresses of")]
    Nowhere,
    #[error("{0}")]
    Tls(#[from] TlsError),
    #[error("{0}")]
    Config(String),
    #[error("cannot start WebTransport's threads: {0}")]
    Threads(std::io::Error),
    #[error("cannot bind UDP {0}: {1}")]
    Bind(SocketAddr, std::io::Error),
}

/// The route a page asks for a session on, and the one it keeps its line on, for which the ticket
/// stands.
pub fn routes() -> Routes<Arc<WebTransport>> {
    Routes::new()
        .post("/api/webtransport", Access::Viewer, offer)
        .get("/api/webtransport/line", Access::Socket, line::open)
}

/// `POST /api/webtransport`: 204 where no session can be had, which leaves the page its
/// WebSocket, else the port, the certificate hashes, and a ticket for this page. A `POST` since a
/// browser names the page's origin on every one, which the CONNECT has to match, and on a `GET`
/// of the page's own origin on none.
///
/// The ticket is worth what the request is, so another site's page gets none, and the answer is
/// stored nowhere. Its role is read as the WebSocket's handshake reads it: the token's in secure
/// mode, elsewhere what a controller asks for and a viewer's for anyone else.
async fn offer(State(wt): State<Arc<WebTransport>>, parts: Parts) -> Response {
    let answer = |mut response: Response| {
        let no_store = header::HeaderValue::from_static("no-store");
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, no_store);
        response
    };
    let origin = parts.headers.get(header::ORIGIN);
    let origin = origin.and_then(|origin| origin.to_str().ok());
    let Some(origin) = origin.filter(|_| !fetched_cross_site(&parts.headers, &wt.allowed_origins))
    else {
        return answer((StatusCode::FORBIDDEN, "Forbidden origin").into_response());
    };
    let served = |serving: &Serving| Some((serving.port, serving.certificates.hashes()));
    let Some((port, hashes)) = wt.serving.lock().as_ref().and_then(served) else {
        return answer(StatusCode::NO_CONTENT.into_response());
    };
    let hashes = match hashes {
        Ok(hashes) => hashes,
        Err(e) => {
            warn!(target: "server", "WebTransport's certificate was not renewed: {e}");
            return answer(StatusCode::NO_CONTENT.into_response());
        }
    };
    if !wt.service.deps.supervisor.serves_sockets() {
        return answer(StatusCode::NO_CONTENT.into_response());
    }
    let tokens = &wt.service.deps.tokens;
    let token = if tokens.is_secure() {
        let carried = parts.extensions.get::<RequestAuth>();
        let known = carried.and_then(|auth| {
            let mut tokens_carried = auth.session_tokens.iter();
            tokens_carried.find(|token| tokens.lookup(token).is_some())
        });
        // The master token and a Basic login open no session of their own.
        let Some(token) = known else {
            return answer(StatusCode::NO_CONTENT.into_response());
        };
        token.clone()
    } else {
        String::new()
    };
    let controller = Principal::of(&parts.extensions).grant().is_some();
    let asked = |name: &str| query_param(parts.uri.query(), name).filter(|_| controller);
    let (page, watches) = page_of(parts.uri.query());
    let claim = Claim {
        token,
        role: if controller {
            asked("role").unwrap_or_default()
        } else {
            "viewer".into()
        },
        slot: asked("slot"),
        page,
        watches,
        origin: origin.to_string(),
    };
    let ticket = wt.tickets.issue(claim, Instant::now());
    let own_port = settings().webtransport_port() != 0;
    answer(
        axum::Json(json!({
            "port": own_port.then_some(port),
            "hashes": hashes,
            "ticket": ticket,
        }))
        .into_response(),
    )
}

/// What a page may send and how the connection is kept, its window `path`'s.
fn transport(path: Arc<Path>) -> quinn::TransportConfig {
    let mut config = quinn::TransportConfig::default();
    config
        .max_concurrent_uni_streams(PAGE_UNI_STREAMS.into())
        .max_concurrent_bidi_streams(PAGE_BI_STREAMS.into())
        .stream_receive_window(PAGE_WINDOW.into())
        .receive_window(STRANGER_WINDOW.into())
        .datagram_receive_buffer_size(Some(PAGE_DATAGRAMS))
        .datagram_send_buffer_size(AUDIO_WAITING)
        .send_fairness(false)
        // Packets stay at the size every path carries. QUIC takes a full hop's losses for a path
        // that drops large packets and shrinks them, and what the page then asks for again, cut to
        // the larger size, fits none.
        .mtu_discovery_config(None)
        // Time alone tells a lost packet from a late one. By count, three later ones having arrived,
        // each packet of a frame that others of it overtake would be lost: they leave together. The
        // window and the parity would then answer to a loss the path does not have.
        .packet_threshold(u32::MAX)
        .time_threshold(LOST_AFTER)
        // The guess QUIC times a handshake by, its own being 333 ms: a packet lost of it is sent
        // again after three times as long, and a page waits little over a second for its session.
        .initial_rtt(Duration::from_millis(100))
        .keep_alive_interval(Some(KEEP_ALIVE))
        .max_idle_timeout(quinn::IdleTimeout::try_from(IDLE).ok())
        .congestion_controller_factory(Arc::new(WindowFactory(path)));
    config
}

impl WebTransport {
    pub fn new(service: Arc<WsService>, allowed_origins: String) -> Arc<WebTransport> {
        Arc::new(WebTransport {
            service,
            allowed_origins,
            tickets: Tickets::default(),
            addrs: Mutex::default(),
            serving: Mutex::new(None),
        })
    }

    /// Take the addresses to serve on, beside the listener's own.
    pub fn beside(&self, addrs: Vec<SocketAddr>) {
        *self.addrs.lock() = addrs;
    }

    /// Whether there is an address to serve on.
    pub fn has_addrs(&self) -> bool {
        !self.addrs.lock().is_empty()
    }

    /// Bind UDP on those addresses and take sessions there until [`WebTransport::stop`]. A port
    /// just given up is waited for: its last holder lets go of it a moment after it was told to.
    pub async fn open(self: &Arc<Self>) -> Result<(), ServeError> {
        if self.serving.lock().is_some() {
            return Ok(());
        }
        let addrs = self.addrs.lock().clone();
        let mut tries = 0;
        loop {
            match self.serve(&addrs, tries < REBINDS) {
                Err(ServeError::Bind(_, e))
                    if e.kind() == std::io::ErrorKind::AddrInUse && tries < REBINDS =>
                {
                    tries += 1;
                    tokio::time::sleep(REBIND_AFTER).await;
                }
                served => return served,
            }
        }
    }

    /// Serve on `addrs`, and where browsers look for `localhost` ([`localhost_beside`]) if that
    /// can be had. `again` says that the caller tries once more, so that a port of the latter
    /// still held is an error too.
    fn serve(self: &Arc<Self>, addrs: &[SocketAddr], again: bool) -> Result<(), ServeError> {
        let certificates = Arc::new(Certificates::new()?);
        let mut tls = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(TlsError::from)?
            .with_no_client_auth()
            .with_cert_resolver(certificates.resolver.clone());
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let crypto =
            QuicServerConfig::try_from(tls).map_err(|e| ServeError::Config(e.to_string()))?;
        let config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let threads = QuicThreads::start().map_err(ServeError::Threads)?;
        let mut endpoints = Vec::new();
        let mut served = Vec::new();
        let beside = localhost_beside(addrs);
        for addr in addrs.iter().chain(&beside) {
            let socket = match bind(*addr) {
                Err(e)
                    if beside.as_ref() == Some(addr)
                        && !(again && e.kind() == std::io::ErrorKind::AddrInUse) =>
                {
                    debug!(target: "server", "WebTransport goes without UDP {addr}: {e}");
                    continue;
                }
                bound => bound.map_err(|e| ServeError::Bind(*addr, e))?,
            };
            let runtime = threads.runtime();
            let endpoint = quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(config.clone()),
                socket,
                runtime.clone(),
            )
            .map_err(|e| ServeError::Bind(*addr, e))?;
            endpoints.push((endpoint, runtime));
            served.push(addr.to_string());
        }
        let port = addrs.first().ok_or(ServeError::Nowhere)?.port();
        let handshakes = Arc::new(Handshakes::default());
        let tasks = endpoints
            .iter()
            .map(|(endpoint, runtime)| {
                tokio::spawn(accept(
                    self.clone(),
                    endpoint.clone(),
                    config.clone(),
                    handshakes.clone(),
                    runtime.clone(),
                ))
            })
            .collect();
        info!(target: "server", "WebTransport served on UDP {}", served.join(", "));
        *self.serving.lock() = Some(Serving {
            certificates,
            port,
            endpoints: endpoints
                .into_iter()
                .map(|(endpoint, _)| endpoint)
                .collect(),
            tasks,
            _threads: threads,
        });
        Ok(())
    }

    /// End every session and close the sockets.
    pub async fn stop(&self) {
        let Some(serving) = self.serving.lock().take() else {
            return;
        };
        serving.tasks.iter().for_each(JoinHandle::abort);
        for endpoint in &serving.endpoints {
            endpoint.close(NO_ERROR, b"");
            let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
        }
    }

    /// One connection from its handshake to its end.
    async fn connection(
        self: Arc<Self>,
        connecting: quinn::Connecting,
        path: Arc<Path>,
        handshake: Place,
        seat: Seat,
    ) {
        let remote = connecting.remote_address();
        let opened = tokio::time::timeout(HANDSHAKE_TIME, async {
            // The server's side of the connection is there with its first answer, and a browser
            // sends its request only once it has the settings that go with it. Nothing the peer
            // sends is taken before the handshake is done.
            let conn = match connecting.into_0rtt() {
                Ok((conn, _)) => conn,
                Err(connecting) => connecting.await.map_err(session::SessionError::from)?,
            };
            Request::read(conn).await
        })
        .await;
        let request = match opened {
            Ok(Ok(request)) => request,
            Ok(Err(e)) => {
                debug!(target: "ws", "No WebTransport session with {remote}: {e}");
                return;
            }
            Err(_) => return,
        };
        let claim = self
            .tickets
            .take(request.path.trim_start_matches('/'), Instant::now())
            .filter(|(claim, _)| request.origin.as_ref() == Some(&claim.origin));
        let Some((claim, line)) = claim else {
            debug!(target: "ws", "WebTransport session of {remote} refused: no ticket of its page.");
            request
                .refuse(web_transport_proto::http::StatusCode::FORBIDDEN)
                .await;
            return;
        };
        let opening = tokio::time::timeout(HANDSHAKE_TIME, async {
            let session = request.accept().await.ok()?;
            let conn = session.conn.clone();
            let ping = link::ping(&session);
            conn.set_receive_window(PAGE_WINDOW.into());
            let ends = link::open(session, path, line.clone(), seat.handle())
                .await
                .ok()?;
            Some((conn, ping, ends))
        });
        let Ok(Some((conn, ping, (sink, stream, path, tried)))) = opening.await else {
            debug!(target: "ws", "WebTransport session of {remote} opened no control stream.");
            return;
        };
        drop(handshake);
        debug!(target: "ws", "WebTransport session opened with {remote}.");
        crate::settings::encoder_probe::resolved().await;
        let who = Handshake {
            token: claim.token,
            role: claim.role,
            slot: claim.slot,
            page: claim.page,
            watches: claim.watches,
            tried,
        };
        let service = self.service.clone();
        let watched = tokio::spawn(line::watch(conn.clone(), line, ping));
        let dead = run_link(service, sink, stream, Box::new(path), remote, who).await;
        watched.abort();
        link::finish(&conn, dead).await;
    }
}

/// The IPv6 loopback address to serve on beside `addrs`, where they take connections on the IPv4
/// one alone. Browsers hold `localhost` for both, whatever the system's names say, and try IPv6
/// first; a page falls back to the other for TCP, and for a WebTransport session it does not.
fn localhost_beside(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    let on = |loopback: IpAddr, any: IpAddr| {
        let mut ips = addrs.iter().map(|a| (a.ip(), a.port()));
        ips.find(|(ip, _)| *ip == loopback || *ip == any)
    };
    let (four, six) = (Ipv4Addr::LOCALHOST, Ipv6Addr::LOCALHOST);
    let (_, port) = on(four.into(), Ipv4Addr::UNSPECIFIED.into())?;
    let there = on(six.into(), Ipv6Addr::UNSPECIFIED.into()).is_some();
    (!there).then(|| SocketAddr::from((six, port)))
}

/// A UDP socket on `addr`, an IPv6 one for IPv6 alone, as the TCP listener's are.
#[cfg(windows)]
fn bind(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let (kind, protocol) = (socket2::Type::DGRAM, socket2::Protocol::UDP);
    Ok(crate::http::listen::bind_alone(&addr, kind, protocol)?.into())
}

/// A UDP socket on `addr`, an IPv6 one for IPv6 alone, as the TCP listener's are.
#[cfg(target_os = "linux")]
fn bind(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    use nix::sys::socket::{self, AddressFamily, SockFlag, SockType, SockaddrStorage, sockopt};
    use std::os::fd::AsRawFd;
    let family = if addr.is_ipv4() {
        AddressFamily::Inet
    } else {
        AddressFamily::Inet6
    };
    let fd = socket::socket(family, SockType::Datagram, SockFlag::SOCK_CLOEXEC, None)?;
    if addr.is_ipv6() {
        socket::setsockopt(&fd, sockopt::Ipv6V6Only, &true)?;
    }
    socket::bind(fd.as_raw_fd(), &SockaddrStorage::from(addr))?;
    Ok(UdpSocket::from(fd))
}

/// Take connections off `endpoint`, each with a window and a path of its own. One that finds no
/// place among the [`Handshakes`] is dropped unanswered.
async fn accept(
    wt: Arc<WebTransport>,
    endpoint: quinn::Endpoint,
    config: quinn::ServerConfig,
    handshakes: Arc<Handshakes>,
    threads: Arc<EndpointThreads>,
) {
    while let Some(incoming) = endpoint.accept().await {
        let from = incoming.remote_address().ip();
        let place = match handshakes.ask(from, incoming.remote_address_validated()) {
            Answer::Place(place) => place,
            Answer::Prove => {
                let _ = incoming.retry();
                continue;
            }
            Answer::Full => {
                incoming.ignore();
                continue;
            }
        };
        let path = Arc::new(Path::default());
        let mut config = config.clone();
        config.transport_config(Arc::new(transport(path.clone())));
        let seat = threads.seat();
        if let Ok(connecting) = incoming.accept_with(Arc::new(config)) {
            tokio::spawn(wt.clone().connection(connecting, path, place, seat));
        }
    }
}

#[cfg(test)]
mod hostile_tests;
#[cfg(test)]
mod tests;
