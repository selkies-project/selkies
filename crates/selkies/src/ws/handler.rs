/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One data socket from upgrade to cleanup: `GET /api/websockets`, the handshake pushes, the
//! message dispatch, and the teardown behind the reconnect grace.
//!
//! A plain `GET` is the client's reconnect probe and is answered 204, that the transport is
//! up, rather than with an error status every browser logs as a failed load; 409 says another
//! transport is active, and 401 that secure mode wants a token. The socket runs uncompressed
//! (the frames are already H.264, JPEG, or Opus), selects the `selkies` subprotocol, and takes
//! messages up to `WS_MAX_MESSAGE_BYTES`. Protocol pings go out every 30 s, and a socket
//! unanswered 15 s later is cut as a cut peer would be (1006). tokio-websockets answers an
//! incoming ping inside its read, so the loop needs no pong of its own; a pong reaches the loop,
//! which feeds it to the uplink clock.
//!
//! `_sent,<n>` is echoed as it is: when the echo reaches the page, everything the page sent
//! before it has left the browser, which lets the page discount what the browser's
//! `bufferedAmount` still counts of it (Firefox keeps a message counted after it went out when
//! a pong left during it). It is also a page's round trip (the web core's `lib/page-ping.ts`).
//!
//! A page that says `_ping,1` answers the server's `_ping,<n>` with `_pong,<n>`: the clocks'
//! pings go to it that way (`Client::ping_message`), past any proxy that would answer a
//! protocol ping on its own.
//!
//! The loop never waits on its own page reading a reply: a reply is queued and watched off
//! the loop (`Client::reply`), so input, the heartbeat and the abort keep running while a frame
//! ahead of it stands in a stalled path. Only the handshake waits on its own sends, watched,
//! and a `KILL` ahead of a close waits `BOUNDED_SEND_SECONDS` at most. A broadcast a message
//! causes (the stream resolution, a display's settings) is queued to every page it goes to
//! and watched off the loop (`WsService::tell`), so a page that stops reading holds up no
//! other page's loop and is still dropped at its own stall bound.
//!
//! A page says what audio it takes beside plain Opus with `_audio,` and any of `red` and `pcm`,
//! a shared viewer too, which sends no `SETTINGS`. Its first word stands for the connection, since
//! each change may restart the capture every page hears.
//!
//! Dispatch order: `_gz,1`, `_ping,1`, `_pong,`, `_pad,1`, `_frag,1`, `_stillparts,1`, `_still,1`, `_still,lost`,
//! `_audio,` and `_sent,`; the viewer gate; `SETTINGS,`; `_stats,`;
//! `CLIENT_FRAME_ACK`; `START_VIDEO`; `PAGE_HIDDEN`/`PAGE_SHOWN`; `STOP_VIDEO`; `DECODE_PACE `;
//! `LOST_FRAME `; `REQUEST_KEYFRAME`; `START_AUDIO`; `STOP_AUDIO`;
//! `SET_NATIVE_CURSOR_RENDERING,`; then the gamepad slot gate, the secure-input gate, the
//! beside-owner `r,`/`s,` drop, and the input stack. Held keys and buttons are one global
//! desktop state, so a departing socket releases them only if it could drive input and its
//! state is now unowned: the primary's owner always qualifies, anything else only as the last
//! input-capable client.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::os::fd::RawFd;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::{Sink, Stream, StreamExt};
use log::{debug, error, info, warn};
use selkies_rtc::signaling::valid_display_id;
use serde_json::{Map, Value as Json, json};
use tokio::task::JoinHandle;
use tokio_websockets::Message;

use crate::audio::{AudioDecodes, MicWrite};
use crate::core::{PRIMARY_DISPLAY, Role};
use crate::http::access::{Access, Routes};
use crate::http::auth::{Principal, handshake_session_token, query_param};
use crate::http::listen::ConnInfo;
use crate::input::authority::{Admission, may_feed_microphone, page_put_to_use};
use crate::places::{NO_CONTROLLER_PLACE, Page, Seat, page_id};
use crate::settings::{WS_MAX_MESSAGE_BYTES, settings};
use crate::stats::stats_request;
use crate::ws::client::{
    BOUNDED_SEND_SECONDS, Client, ClientId, Frame, NoLink, Perms, SocketLink, run_writer,
};
#[cfg(target_os = "linux")]
use crate::ws::client::{TcpLink, bound_unsent};
use crate::ws::flight::Said;
use crate::ws::host::MicUplink;
use crate::ws::link::MAX_UINT16_FRAME_ID;
use crate::ws::now;
use crate::ws::protocol::{
    ClientSettings, OPCODE_GZIP, OPCODE_MIC, OPCODE_WEBCAM, WEBCAM_HEADER_LEN, inflate_gz_bounded,
};
use crate::ws::server::{
    MAX_RECENT_CLIENTS, RECONNECT_DEBOUNCE_MS, VIEWER_RESUME_MIN_INTERVAL_S, WsService,
    session_time,
};
use crate::ws::state::{DisplayState, json_f64, sanitize, settings_changed_by};
use crate::ws::upgrade::{UpgradeRejection, WebSocket, WebSocketUpgrade};

/// How often a protocol ping goes out, and how long it may go unanswered after.
const HEARTBEAT_S: f64 = 30.0;
const HEARTBEAT_ANSWER_S: f64 = 15.0;
/// A display's reconnect wait extends this far while a newer connection is mid-handshake.
const GRACE_EXTENDED_S: f64 = 15.0;
/// The interval between a shared client's `START_VIDEO` requests.
const VIEWER_START_THROTTLE_S: f64 = 5.0;
/// The subprotocol the server selects.
const SESSION_TOKEN_PROTOCOL: &str = "selkies";

/// What a `CLIENT_FRAME_ACK` says: the frame, how long it waited for the page's tick in ms,
/// and the page's clock as the ack left with the bytes it had counted, where both are said.
type Acked = (u16, f64, Option<(f64, u64)>);

/// The accepted socket's descriptor, as a request extension the listener adds: what the
/// liveness watch and the frame count ask the kernel about. Without it a socket is judged by
/// what stands in this process's own queue and by its pings.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
pub struct PeerSocket(pub RawFd);

/// Who a connection is, as the HTTP layer knows it.
#[derive(Clone, Copy, Debug)]
pub struct PeerInfo {
    pub remote: Option<SocketAddr>,
    #[cfg(target_os = "linux")]
    pub fd: Option<RawFd>,
}

impl PeerInfo {
    /// What the request's extensions say: the listener's `ConnInfo`, or axum's connect info.
    fn of(parts: &Parts) -> PeerInfo {
        let remote = parts
            .extensions
            .get::<ConnInfo>()
            .and_then(|c| c.remote)
            .or_else(|| {
                parts
                    .extensions
                    .get::<ConnectInfo<SocketAddr>>()
                    .map(|c| c.0)
            });
        PeerInfo {
            remote,
            #[cfg(target_os = "linux")]
            fd: parts
                .extensions
                .get::<PeerSocket>()
                .map(|p| p.0)
                .or_else(|| parts.extensions.get::<ConnInfo>().and_then(|c| c.fd)),
        }
    }
}

/// The routes the HTTP router merges: `GET /api/websockets`, with its optional trailing slash.
pub fn routes() -> Routes<Arc<WsService>> {
    Routes::new()
        .get("/api/websockets", Access::Socket, websocket_handler)
        .get("/api/websockets/", Access::Socket, websocket_handler)
}

/// `GET /api/websockets`: refuse when this transport is not the active mode, answer the
/// reconnect probe, and upgrade once the encoder menu holds the host's answer
/// ([`crate::settings::encoder_probe`]). Secure mode lets the token govern; elsewhere only a
/// controller's credential picks its role by the query, and any other is a viewer.
pub async fn websocket_handler(
    State(service): State<Arc<WsService>>,
    parts: Parts,
    upgrade: Result<WebSocketUpgrade, UpgradeRejection>,
) -> Response {
    if !service.deps.supervisor.serves_sockets() {
        return (StatusCode::CONFLICT, "WebSocket mode is inactive").into_response();
    }
    let wants_upgrade = parts
        .headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if !wants_upgrade {
        return StatusCode::NO_CONTENT.into_response();
    }
    let mut token = String::new();
    if service.deps.tokens.is_secure() {
        match handshake_session_token(&parts.headers, parts.uri.query()) {
            Ok(Some(presented)) => token = presented,
            Ok(None) => {
                return (StatusCode::UNAUTHORIZED, "Token missing in secure mode").into_response();
            }
            Err(e) => return (StatusCode::BAD_REQUEST, e.0).into_response(),
        }
    }
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    let viewer_ceiling = Principal::of(&parts.extensions).grant().is_none();
    let (query_role, query_slot) = if viewer_ceiling {
        ("viewer".to_string(), None)
    } else {
        (
            query_param(parts.uri.query(), "role").unwrap_or_default(),
            query_param(parts.uri.query(), "slot"),
        )
    };
    let (page, watches) = page_of(parts.uri.query());
    let peer = PeerInfo::of(&parts);
    crate::settings::encoder_probe::resolved().await;
    upgrade
        .protocols([SESSION_TOKEN_PROTOCOL])
        .max_message_size(WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let who = Handshake {
                token,
                role: query_role,
                slot: query_slot,
                page,
                watches,
                tried: false,
            };
            run_socket(service, socket, peer, who).await;
        })
}

/// Which page asks for a connection, by the `tab`, `browser`, and `display` of its query, and by
/// `watch=1` whether it asks for no more than to watch, whatever its credential allows: one that
/// was told there is no place for it to control the session stays a viewer as it reconnects.
pub fn page_of(query: Option<&str>) -> (Page, bool) {
    let display = query_param(query, "display").filter(|id| valid_display_id(id));
    let page = Page {
        tab: page_id(query_param(query, "tab").as_deref()),
        browser: page_id(query_param(query, "browser").as_deref()),
        token: None,
        display: display.unwrap_or_else(|| PRIMARY_DISPLAY.to_string()),
    };
    let watches = query_param(query, "watch").is_some_and(|v| v == "1");
    (page, watches)
}

/// Who a page says it is as it connects: its session token, empty outside secure mode, and the
/// role and player slot it asks for there.
#[derive(Clone, Default)]
pub struct Handshake {
    pub token: String,
    pub role: String,
    pub slot: Option<String>,
    /// Which page it is, and whether it asks to watch alone ([`page_of`]).
    pub page: Page,
    pub watches: bool,
    /// Whether the page tried the session's path before it took it, as one that comes back to
    /// WebTransport does. It is the page's own word.
    pub tried: bool,
}

/// One upgraded socket.
async fn run_socket(service: Arc<WsService>, socket: WebSocket, peer: PeerInfo, who: Handshake) {
    #[cfg(target_os = "linux")]
    let link: Box<dyn SocketLink> = match peer.fd {
        Some(fd) => {
            bound_unsent(fd);
            Box::new(TcpLink::new(fd))
        }
        None => Box::new(NoLink),
    };
    // Windows tells no count of what waits in a socket.
    #[cfg(windows)]
    let link: Box<dyn SocketLink> = Box::new(NoLink);
    let remote = peer
        .remote
        .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)));
    let (sink, stream) = socket.split();
    run_link(service, sink, stream, link, remote, who).await;
}

/// One page's connection, whatever carries its messages: the writer task and the read loop around
/// the handler's connection. Returns once it ended, whether its peer was dropped for dead.
pub async fn run_link<S, R, E>(
    service: Arc<WsService>,
    sink: S,
    mut stream: R,
    link: Box<dyn SocketLink>,
    remote: SocketAddr,
    who: Handshake,
) -> bool
where
    S: Sink<Message> + Send + Unpin + 'static,
    S::Error: std::fmt::Display + Send,
    R: Stream<Item = Result<Message, E>> + Unpin,
    E: std::fmt::Display,
{
    let perms = Perms {
        token: None,
        role: "controller".into(),
        granted: Role::Controller,
        slot: Json::Null,
        id: format!("{:08x}", rand::random::<u32>()),
        connected_at: session_time(),
    };
    let (client, outbox, abort) = Client::new(
        service.next_client_id(),
        remote,
        perms,
        link,
        service.timings.liveness,
    );
    let writer = tokio::spawn(run_writer(client.clone(), outbox, abort.clone(), sink));

    let mut conn = Connection::new(service.clone(), client.clone());
    let mut early = Early::new();
    let handshake = conn.handshake(who);
    if read_beside(&client, &mut stream, &mut early, handshake).await {
        let mut abort = abort;
        let mut last_heard = now();
        let mut ping_out: Option<f64> = None;
        let mut beat = tokio::time::interval(Duration::from_secs_f64(1.0));
        let mut revoked_at: Option<f64> = None;
        loop {
            let message = tokio::select! {
                message = async {
                    match early.pop_front() {
                        Some(message) => message,
                        None => stream.next().await,
                    }
                } => message,
                changed = abort.changed() => {
                    if changed.is_err() || *abort.borrow() {
                        client.set_closed(Some(1006));
                        break;
                    }
                    continue;
                }
                _ = beat.tick() => {
                    client.keep_transfer_floor();
                    let at = now();
                    // Time for its close frame to arrive; one that leaves it unanswered would
                    // keep its display and slots.
                    if client.revoked()
                        && at - *revoked_at.get_or_insert(at) >= BOUNDED_SEND_SECONDS
                    {
                        client.abort();
                        break;
                    }
                    if ping_out.is_some_and(|sent| at - sent >= HEARTBEAT_ANSWER_S && last_heard < sent) {
                        client.set_closed(Some(1006));
                        client.abort();
                        break;
                    }
                    if ping_out.is_none_or(|sent| at - sent >= HEARTBEAT_S) && at - last_heard >= HEARTBEAT_S {
                        ping_out = Some(at);
                        client.fire_ahead(Frame::Ping(Bytes::new()));
                    }
                    continue;
                }
            };
            last_heard = now();
            let message = match message {
                Some(Ok(message)) => message,
                Some(Err(e)) => {
                    debug!(target: "ws", "Client {} read ended: {e}", client.remote);
                    client.set_closed(Some(1006));
                    break;
                }
                None => {
                    client.set_closed(Some(1006));
                    break;
                }
            };
            if message.is_pong() {
                client.note_pong(message.as_payload());
            } else if message.is_ping() {
                client.answered_ping();
            } else if let Some((code, _)) = message.as_close() {
                client.set_closed(Some(code.into()));
                break;
            } else if let Some(text) = message.as_text() {
                // A pong is the socket's answer, not the page's.
                if !text.starts_with(PAGE_PONG) {
                    client.heard();
                }
                let handling = conn.handle_text(text);
                if read_beside(&client, &mut stream, &mut early, handling)
                    .await
                    .is_break()
                {
                    break;
                }
            } else if message.is_binary() {
                client.heard();
                if conn
                    .handle_binary(Bytes::from(message.into_payload()))
                    .await
                    .is_break()
                {
                    break;
                }
            }
        }
        conn.teardown().await;
    }
    let dead = client.aborted();
    client.abort();
    let _ = writer.await;
    service.report_presence();
    dead
}

/// What the page may send ahead of the opening ping's pong and have read, in bytes: its first
/// messages are short texts.
const EARLY_BYTES: usize = 64 * 1024;

/// What was read off a socket beside its handling, for the read loop to take in order.
type Early<E> = VecDeque<Option<Result<Message, E>>>;

/// Run `handling`, the handshake or a message's, and read the socket beside it until the opening
/// ping is answered, so the pong is timed and answered (`WsService::seed_floor`) as it arrives.
/// Behind the handling it would take the waits there for the path's round trip: seconds where no
/// sound server answers a handshake, a capture's start with the first `SETTINGS`. What the page
/// sent ahead of the pong goes to `early`. Nothing is read before that ping went: until then the
/// handshake may still wait to know who the peer is.
pub(crate) async fn read_beside<T, E>(
    client: &Client,
    stream: &mut (impl Stream<Item = Result<Message, E>> + Unpin),
    early: &mut Early<E>,
    handling: impl Future<Output = T>,
) -> T {
    tokio::pin!(handling);
    let size = |m: &Message| m.as_payload().len().max(64);
    let mut held: usize = early.iter().flatten().flatten().map(size).sum();
    tokio::select! {
        biased;
        handled = &mut handling => return handled,
        () = client.opening_ping_went() => {}
    }
    loop {
        let open = early
            .back()
            .is_none_or(|last| matches!(last, Some(Ok(m)) if !m.is_close()));
        let reading = open && held < EARLY_BYTES && client.opening_rtt_ms().is_none();
        let message = tokio::select! {
            biased;
            handled = &mut handling => return handled,
            message = stream.next(), if reading => message,
        };
        if let Some(Ok(message)) = &message {
            if message.is_pong() {
                client.note_pong(message.as_payload());
                continue;
            }
            if message.as_text().is_some_and(|t| note_page_pong(client, t)) {
                continue;
            }
            held += size(message);
        }
        early.push_back(message);
    }
}

/// What a page's own answer to `_ping,<n>` starts with, `<n>` behind it.
const PAGE_PONG: &str = "_pong,";

/// Take a page's own `_pong,<n>` for the ping `n`; whether `text` was one.
fn note_page_pong(client: &Client, text: &str) -> bool {
    let Some(n) = text.strip_prefix(PAGE_PONG) else {
        return false;
    };
    if let Ok(n) = n.parse::<u64>() {
        client.note_pong(&n.to_be_bytes());
    }
    true
}

/// One text the handshake goes on from only once it went, watched as `send_live` watches: a
/// peer that takes nothing ends the handshake rather than holding it.
async fn handshake_says(client: &Client, text: impl Into<String>) -> bool {
    client
        .send_live(Frame::text(text), "Handshake")
        .await
        .is_ok()
}

/// What a message handler tells the read loop.
pub(crate) type Flow = std::ops::ControlFlow<()>;

/// One connection's state in the read loop.
pub(crate) struct Connection {
    pub(crate) service: Arc<WsService>,
    /// The client's id, by which the camera knows the page.
    page: String,
    pub(crate) client: Arc<Client>,
    pub(crate) display_id: Option<String>,
    tab_id: Option<String>,
    initial_settings_processed: bool,
    /// Whether the page has said what audio it takes (`say_audio`).
    audio_said: bool,
    visibility_asked: bool,
    mic: Option<Box<dyn MicUplink>>,
    mic_disabled_sent: bool,
    webcam_disabled_sent: bool,
    start_audio_task: Option<JoinHandle<()>>,
    initial_audio_task: Option<JoinHandle<()>>,
    registered: bool,
}

impl Connection {
    /// Ping the page ahead of any video, its answer the round trip floor of the display it takes
    /// (`WsService::seed_floor`).
    fn ping_opening(&self) {
        let answered = Arc::downgrade(&self.service);
        self.client.ping_opening(move |client| {
            if let Some(service) = answered.upgrade() {
                service.seed_floor(client);
            }
        });
    }

    pub(crate) fn new(service: Arc<WsService>, client: Arc<Client>) -> Connection {
        Connection {
            service,
            page: client.id.to_string(),
            client,
            display_id: None,
            tab_id: None,
            initial_settings_processed: false,
            audio_said: false,
            visibility_asked: false,
            mic: None,
            mic_disabled_sent: false,
            webcam_disabled_sent: false,
            start_audio_task: None,
            initial_audio_task: None,
            registered: false,
        }
    }

    /// Auth, the page's place in the session, the reconnect debounce, and the handshake pushes, in
    /// the order the client reads them; false when the connection ends here.
    ///
    /// A page is told its role by `AUTH_SUCCESS`: in secure mode always, and elsewhere, where its
    /// address names the role, when it watches for want of a place (`limited`).
    pub(crate) async fn handshake(&mut self, who: Handshake) -> bool {
        let seated = self.introduced(who).await;
        if !seated {
            // Nobody took the place it may have had: its page may try again.
            self.service.deps.places.leave(&self.page);
        }
        seated
    }

    async fn introduced(&mut self, who: Handshake) -> bool {
        let Handshake {
            token,
            role: query_role,
            slot: query_slot,
            mut page,
            watches,
            tried,
        } = who;
        let token = token.as_str();
        let limited;
        let service = self.service.clone();
        let secure = service.deps.tokens.is_secure();
        let mut perms = self.client.perms();
        if secure {
            service.deps.tokens.wait_config_gate().await;
            let Some(entry) = service.deps.tokens.lookup(token) else {
                warn!(target: "ws", "Rejecting connection from {}: Missing or invalid token.", self.client.remote);
                self.client
                    .close(4001, "Invalid authentication token")
                    .await;
                return false;
            };
            perms.token = Some(token.to_string());
            perms.granted = Role::of(&entry.role);
            perms.slot = entry.slot;
            page.token.clone_from(&perms.token);
            let asked = if watches { Role::Viewer } else { perms.granted };
            let Some(seat) = self.seated(page, asked, perms.granted).await else {
                return false;
            };
            perms.role = seat.role.as_str().into();
            limited = seat.limited;
            self.client.set_perms(perms.clone());
            if !self.say_role(&perms, limited).await {
                return false;
            }
        } else {
            let role = if query_role == "viewer" || watches {
                "viewer"
            } else {
                "controller"
            };
            let slot = query_slot
                .as_deref()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .filter(|s| (2..=4).contains(s));
            let refusal = {
                let s = settings();
                if role == "viewer" && slot.is_none() && !s.enable_shared().on {
                    Some("Strict shared clients are not enabled.".to_string())
                } else if let Some(slot) = slot {
                    let enabled = match slot {
                        2 => s.enable_player2().on,
                        3 => s.enable_player3().on,
                        _ => s.enable_player4().on,
                    };
                    (!enabled).then(|| format!("Player slot {slot} is not enabled."))
                } else {
                    None
                }
            };
            if let Some(refusal) = refusal {
                self.refuse(&refusal).await;
                return false;
            }
            perms.granted = Role::of(role);
            let Some(seat) = self.seated(page, perms.granted, perms.granted).await else {
                return false;
            };
            perms.role = seat.role.as_str().into();
            limited = seat.limited;
            let slot = slot.filter(|_| !limited);
            perms.slot = slot.map(Json::from).unwrap_or(Json::Null);
            self.client.set_perms(perms.clone());
            if limited && !self.say_role(&perms, true).await {
                return false;
            }
        }

        let at = now();
        let ip = self.client.remote.ip();
        // Of each kind of link its own, or a page that goes from one to the other would wait.
        let from = format!("{} {ip}", self.client.mode());
        // A peer with no address (a Unix socket) is every local page: the debounce says nothing.
        let debounced = !self.client.remote.ip().is_unspecified()
            && {
                let pages = service.reg.lock().connected_from(ip);
                let mut st = service.st.lock();
                // Asked first, as it counts the return off.
                let awaited = st.comes_back(ip, at);
                let last = st
                    .last_connections
                    .iter()
                    .find(|(a, _)| *a == from && !awaited)
                    .map(|(_, t)| *t);
                match last {
                    Some(last)
                        if (at - last) * 1000.0 < RECONNECT_DEBOUNCE_MS
                            && !(tried && st.takes_return(ip, at, pages)) =>
                    {
                        warn!(target: "ws", "Client {ip} reconnecting too quickly ({:.1}ms). Rejecting connection.", (at - last) * 1000.0);
                        true
                    }
                    _ => {
                        st.last_connections.retain(|(a, _)| *a != from);
                        st.last_connections.push_back((from, at));
                        while st.last_connections.len() > MAX_RECENT_CLIENTS {
                            st.last_connections.pop_front();
                        }
                        false
                    }
                }
            };
        if debounced {
            self.client
                .close(4029, "Rate limited: reconnecting too quickly")
                .await;
            return false;
        }

        // Under the lock the shutdown reads its pages with: either it closes this one, or it began
        // before and is seen here.
        let stopping = {
            let mut reg = service.reg.lock();
            let stopping = service.stopping();
            if !stopping {
                reg.clients.insert(self.client.id, self.client.clone());
            }
            stopping
        };
        if stopping {
            self.client.close(4000, "server shutting down").await;
            return false;
        }
        // A change of the table since the lookup above reconciled the sockets listed by then,
        // which this one was not.
        if secure && !service.holds_role(token, perms.granted) {
            service.reg.lock().clients.remove(&self.client.id);
            warn!(target: "ws", "Rejecting connection from {}: its token was revoked as it connected.", self.client.remote);
            self.client
                .close(4001, "Invalid authentication token")
                .await;
            return false;
        }
        self.registered = true;
        info!(target: "ws", "Client {} connected ({}, role {}, slot {}).", self.client.remote,
            if secure { "token" } else { "legacy" }, perms.role, perms.slot);
        audit(
            "session.connect",
            json!({"transport": self.client.mode(), "role": perms.role, "slot": perms.slot}),
        );
        service.report_presence();
        service.deps.audio.client_joined(self.client.id);
        service.start_singletons();

        if !handshake_says(&self.client, "MODE websockets").await {
            return self.handshake_failed().await;
        }
        // Behind MODE, which stays the first a page is told, and ahead of all that waits: a page
        // sends its first SETTINGS as its socket opens, and the rate it kept waits for this
        // ping's pong (`seat`), read beside this (`read_beside`).
        self.ping_opening();
        if secure || limited {
            // After MODE, which makes the page build the input context this verdict applies to.
            let granted = service.mk_access_verdict(&self.client);
            self.client.reply(Frame::text(if granted {
                "MK_ACCESS,1"
            } else {
                "MK_ACCESS,0"
            }));
        }
        // A page joining after a secondary attached must learn the roster now.
        self.client.reply(Frame::text(format!(
            "DISPLAY_CONFIG_UPDATE,{}",
            service.display_config_payload()
        )));
        service.send_current_cursor(&self.client).await;
        service.send_current_caret(&self.client);
        // Which display this socket renders is only known from its first SETTINGS; the primary's
        // live encoder is what a viewer renders and a later display seeds from.
        service.refresh_second_screen_capacity().await;
        let settings_message = json!({"type": "server_settings", "settings": service.settings_payload_for_display(PRIMARY_DISPLAY)});
        if !handshake_says(&self.client, settings_message.to_string()).await {
            return self.handshake_failed().await;
        }
        service.deps.webcam.demand_sync(service.clone()).await;

        // The bounded connect keeps a missing sound server from stalling the handshake before
        // the client can claim its display.
        let mut mic = service
            .deps
            .audio
            .mic_uplink(&self.client.remote.to_string());
        mic.open().await;
        self.mic = Some(mic);
        true
    }

    /// The page's place in the session, as `asked` or as a viewer; `None` where there is none, which
    /// it has been told.
    async fn seated(&mut self, page: Page, asked: Role, granted: Role) -> Option<Seat> {
        let places = &self.service.deps.places;
        match places.take(&self.page, page, asked, granted) {
            Ok(seat) => {
                if seat.limited {
                    info!(target: "ws", "Client {} watches: every place to control the session is taken.", self.client.remote);
                }
                Some(seat)
            }
            Err(reason) => {
                self.refuse(reason).await;
                None
            }
        }
    }

    /// Tell the page its role; whether it took it.
    async fn say_role(&mut self, perms: &Perms, limited: bool) -> bool {
        let mut verdict = json!({"role": perms.role, "slot": perms.slot});
        if limited {
            verdict["limited"] = json!(true);
        }
        handshake_says(&self.client, format!("AUTH_SUCCESS,{verdict}")).await
    }

    /// Turn the page away for good, with what it shows its user.
    async fn refuse(&mut self, reason: &str) {
        warn!(target: "ws", "Refusing client {}: {reason}", self.client.remote);
        let kill = Frame::text(format!("KILL {reason}"));
        let told = self.client.send_bounded(kill, BOUNDED_SEND_SECONDS).await;
        if told.is_ok() {
            self.client.close(1008, reason).await;
        }
    }

    /// Undo what the handshake registered of a page gone within it, which has no teardown.
    async fn handshake_failed(&mut self) -> bool {
        let service = &self.service;
        service.reg.lock().clients.remove(&self.client.id);
        self.registered = false;
        service.deps.audio.client_left(self.client.id, false).await;
        session_end(self.client.mode(), &self.client.perms());
        false
    }

    /// One binary frame, typed by its first byte. A `0x05` is gzip-wrapped control text inflated
    /// into a text message, so the dispatch, permission checks included, sees it as such.
    pub(crate) async fn handle_binary(&mut self, data: Bytes) -> Flow {
        if self.client.revoked() {
            return Flow::Continue(());
        }
        let Some(opcode) = data.first().copied() else {
            return Flow::Continue(());
        };
        match opcode {
            OPCODE_GZIP => match inflate_gz_bounded(&data[1..]) {
                Ok(text) => return self.handle_text(&text).await,
                Err(e) => warn!(target: "ws", "Dropping client gzip frame: {e}"),
            },
            OPCODE_MIC => self.handle_mic(&data[1..]).await,
            OPCODE_WEBCAM => self.handle_webcam(data).await,
            _ => {}
        }
        Flow::Continue(())
    }

    /// `0x02`: one Opus microphone packet, gated as text input is, collab escape hatch included,
    /// so both transports gate the mixer alike.
    async fn handle_mic(&mut self, payload: &[u8]) {
        let sender = self.service.input_sender(&self.client);
        if !may_feed_microphone(&sender, settings().enable_collab().on) {
            if !self.mic_disabled_sent {
                self.mic_disabled_sent = true;
                info!(target: "ws", "Dropping microphone data from view-only client {}.", self.client.remote);
                self.client.reply(Frame::text("MICROPHONE_DISABLED"));
            }
            return;
        }
        let Some(mic) = self.mic.as_mut() else {
            return;
        };
        if mic.write(payload).await == MicWrite::Refused && !self.mic_disabled_sent {
            self.mic_disabled_sent = true;
            info!(target: "ws", "Microphone is disabled/errored. Sending MICROPHONE_DISABLED to client.");
            self.client.reply(Frame::text("MICROPHONE_DISABLED"));
        }
    }

    /// `0x06`: one encoded webcam frame, gated like the microphone; the whole message goes to
    /// pixelflux with its payload sliced in place, never copied.
    async fn handle_webcam(&mut self, data: Bytes) {
        let perms = self.client.perms();
        let collaborator = self.service.is_collaborator(&self.client);
        if !self
            .service
            .deps
            .webcam
            .uplink_allowed(perms.is_viewer(), collaborator)
        {
            if !self.webcam_disabled_sent {
                self.webcam_disabled_sent = true;
                self.client.reply(Frame::text("WEBCAM_DISABLED"));
            }
            return;
        }
        if data.len() <= WEBCAM_HEADER_LEN {
            return;
        }
        if self.service.deps.webcam.push(&self.page, data).await == Some(true) {
            self.client.reply(Frame::text("WEBCAM_KEYFRAME"));
        }
    }

    /// One text message, in the dispatch order the module docs give.
    pub(crate) async fn handle_text(&mut self, message: &str) -> Flow {
        if self.client.revoked() {
            return Flow::Continue(());
        }
        if message == "_gz,1" {
            // Echoed so the client gzips its own large sends too.
            self.client.set_gz();
            self.client.reply(Frame::text("_gz,1"));
            return Flow::Continue(());
        }
        if message == "_ping,1" {
            // The opening ping may have been a proxy's to answer: the page's own answer replaces
            // it, still ahead of the first `SETTINGS` and so of any video. Once a socket, since
            // each ping keeps its answer's callback until a pong comes.
            if self.client.set_answers_pings() {
                self.ping_opening();
            }
            return Flow::Continue(());
        }
        if note_page_pong(&self.client, message) {
            return Flow::Continue(());
        }
        if message == "_pad,1" {
            // The page drops `0x07` padding unread: its stream may be padded.
            self.client.set_pad();
            return Flow::Continue(());
        }
        if message == "_frag,1" {
            // The page joins `0x09` pieces back into the message they cut.
            self.client.set_frag();
            return Flow::Continue(());
        }
        if message == "_stillparts,1" {
            // The page joins the parts of a still tile's message.
            self.client.still_tiles.set_parts();
            return Flow::Continue(());
        }
        if message == "_still,1" {
            // The page lays `0x08` still tiles over its video.
            if self.client.set_still() {
                tokio::spawn(self.service.clone().run_still_tiles(self.client.clone()));
            }
            return Flow::Continue(());
        }
        if message == "_still,lost" {
            self.service
                .send_still_again(&self.client, &self.shown_display());
            return Flow::Continue(());
        }
        if let Some(takes) = message.strip_prefix("_audio,") {
            let says = |what: &str| takes.split(',').any(|t| t == what);
            self.say_audio(AudioDecodes {
                red: says("red"),
                pcm: says("pcm"),
            });
            return Flow::Continue(());
        }
        if let Some(n) = message.strip_prefix("_sent,") {
            if let Ok(n) = n.parse::<u64>() {
                self.client.reply(Frame::text(format!("_sent,{n}")));
            }
            return Flow::Continue(());
        }
        if let Some(id) = message
            .strip_prefix("LOST_FRAME ")
            .and_then(|id| id.trim().parse::<i64>().ok())
        {
            // A viewer's report moves no encoder, which it has no say over, but its own relay knows
            // by it that the page lacks the frame (`WsService::page_goes_on`).
            self.service
                .note_page_lost(&self.client, &self.shown_display(), id);
        }
        let admission = self.service.admit_input(message, &self.client);
        if admission != Admission::Allowed {
            admission.log_refusal("ws", &self.client.remote.to_string(), message);
            return Flow::Continue(());
        }
        if let Some(payload) = message.strip_prefix("SETTINGS,") {
            return self.handle_settings(payload).await;
        }
        if let Some(on) = stats_request(message) {
            let display = self.display_id.clone();
            self.service
                .set_stats_subscription(self.client.id, on, display.as_deref())
                .await;
            return Flow::Continue(());
        }
        if message.starts_with("CLIENT_FRAME_ACK") {
            self.handle_ack(message).await;
            return Flow::Continue(());
        }
        match message {
            "START_VIDEO" => {
                self.handle_start_video().await;
                return Flow::Continue(());
            }
            "PAGE_HIDDEN" | "PAGE_SHOWN" => {
                {
                    let mut st = self.service.st.lock();
                    let id = self.client.id;
                    if message == "PAGE_SHOWN" {
                        st.page_hidden_at.insert(id, None);
                        st.page_shown_at.insert(id, now());
                    } else if !matches!(st.page_hidden_at.get(&id), Some(Some(_))) {
                        st.page_hidden_at.insert(id, Some(now()));
                    }
                }
                self.service.settle_display_owner().await;
                return Flow::Continue(());
            }
            "STOP_VIDEO" => {
                self.handle_stop_video().await;
                return Flow::Continue(());
            }
            "REQUEST_KEYFRAME" => {
                self.service
                    .request_keyframe(&self.client, Some(&self.shown_display()));
                return Flow::Continue(());
            }
            "START_AUDIO" => {
                self.handle_start_audio();
                return Flow::Continue(());
            }
            "STOP_AUDIO" => {
                self.handle_stop_audio();
                return Flow::Continue(());
            }
            _ => {}
        }
        if let Some(rest) = message.strip_prefix("DECODE_PACE ") {
            self.handle_decode_pace(rest);
            return Flow::Continue(());
        }
        if let Some(rest) = message.strip_prefix("LOST_FRAME ") {
            if let Ok(frame_id) = rest.trim().parse::<i64>() {
                let target = self.shown_display();
                self.service.lost_frame(self.client.id, &target, frame_id);
            }
            return Flow::Continue(());
        }
        if let Some(rest) = message.strip_prefix("SET_NATIVE_CURSOR_RENDERING,") {
            let value = rest.split(',').next().unwrap_or("").trim().to_lowercase();
            let enabled = value == "1" || value == "true";
            info!(target: "ws", "Received SET_NATIVE_CURSOR_RENDERING: {}", if enabled { "True" } else { "False" });
            self.service
                .set_native_cursor_rendering(self.client.id, enabled)
                .await;
            return Flow::Continue(());
        }
        self.handle_input(message).await;
        Flow::Continue(())
    }

    /// `CLIENT_FRAME_ACK <id> [<held_ms> [<sent_ms> <received>]]`: only the display's
    /// registered client acks the frames its relay stamped; a viewer's ack would throttle the
    /// controller against a stream it never got. The -1 sentinel is server-internal: accepted
    /// from the wire it would disable the gate. `sent_ms` is the page's own clock as it sent
    /// the ack and `received` the bytes of the binary messages its socket had handed it by
    /// then, which tell that client's writer what its path still holds (`ws::flight`). They
    /// are taken from the display's registered client alone too: the frames a writer holds
    /// back wait with a relay only that client's gate counts.
    async fn handle_ack(&mut self, message: &str) {
        let Some(display_id) = self.display_id.clone() else {
            return;
        };
        let mut parts = message.split(' ').skip(1);
        let parsed = (|| -> Option<Acked> {
            let id: i64 = parts.next()?.parse().ok()?;
            let held = match parts.next() {
                Some(h) => h.parse::<f64>().ok()?.max(0.0),
                None => 0.0,
            };
            // The page's clock and its count say something together or not at all.
            let sent = parts.next().and_then(|s| s.parse::<f64>().ok());
            let received = parts.next().and_then(|s| s.parse::<u64>().ok());
            (0..=MAX_UINT16_FRAME_ID)
                .contains(&id)
                .then_some((id as u16, held, sent.zip(received)))
        })();
        let Some((frame_id, held_ms, stamp)) = parsed else {
            warn!(target: "ws", "Malformed CLIENT_FRAME_ACK from {}: {message}", self.client.remote);
            return;
        };
        let link = {
            let reg = self.service.reg.lock();
            reg.owns(self.client.id, &display_id)
                .then(|| reg.links.get(&display_id).cloned())
                .flatten()
        };
        if let Some(link) = link {
            if stamp.is_none() {
                self.client.stamps_nothing();
            }
            let back_ms = stamp.map_or(0.0, |(sent_ms, received)| {
                let said = Said {
                    received,
                    frame: frame_id,
                    held: held_ms / 1000.0,
                };
                self.client.note_stamp(sent_ms, said) * 1000.0
            });
            let earlier =
                stamp.is_some_and(|(_, received)| self.client.names_an_earlier_frame(received));
            let (land, kept, owed) = {
                let round_trip = self.client.round_trip();
                let mut state = link.lock();
                state.note_kernel_rtt(round_trip, now());
                if earlier {
                    state.note_earlier_ack(frame_id);
                } else {
                    state.note_ack_held_back(frame_id, held_ms, back_ms, now());
                }
                let owed = state.answer_owed(now()).is_some();
                (state.sounding.land_due, state.take_kept(), owed)
            };
            if let Some(kbps) = kept {
                self.service.start_at_kept(&display_id, kbps);
            }
            if owed {
                self.service.retarget_capture(&display_id);
            }
            if land {
                self.service.land_sounding(&display_id, &link).await;
            }
        }
    }

    /// `DECODE_PACE <fps>`: the rate this client's decoder keeps up with, 0 for any; the display
    /// it owns captures no faster. A viewer's is its own gate's to answer, since the capture is
    /// everyone's.
    fn handle_decode_pace(&mut self, rest: &str) {
        let Ok(pace) = rest.trim().parse::<f64>() else {
            return;
        };
        let target = self
            .display_id
            .clone()
            .unwrap_or_else(|| PRIMARY_DISPLAY.to_string());
        if !self.service.reg.lock().owns(self.client.id, &target) {
            return;
        }
        let pace = if pace > 0.0 {
            sanitize("framerate", Some(&json!(pace)))
                .as_ref()
                .and_then(json_f64)
        } else {
            None
        };
        self.service.apply_decode_pace(&target, pace);
    }

    /// The display this page is shown: its own, or the one a viewer was given.
    fn shown_display(&self) -> Cow<'_, str> {
        match &self.display_id {
            Some(own) => Cow::Borrowed(own),
            None => {
                let reg = self.service.reg.lock();
                Cow::Owned(reg.shown_to(self.client.id).to_string())
            }
        }
    }

    /// Take a page's first word on the audio it takes beside plain Opus; a later one changes
    /// nothing.
    fn say_audio(&mut self, decodes: AudioDecodes) {
        if !std::mem::replace(&mut self.audio_said, true) {
            self.client.set_takes_pcm(decodes.pcm);
            self.service
                .deps
                .audio
                .client_decodes(self.client.id, decodes);
        }
    }

    /// `SETTINGS,{json}`: a viewer's joins the stream, that of the display it asks for while a
    /// controller streams that one ([`crate::ws::state::Registry::seat_viewer`]); a controller's
    /// seats it on its display, or beside the display's owner, and applies what it changed.
    async fn handle_settings(&mut self, payload: &str) -> Flow {
        let parsed = match ClientSettings::parse(payload) {
            Ok(parsed) => parsed,
            Err(e) => {
                error!(target: "ws", "{e}");
                return Flow::Continue(());
            }
        };
        debug!(target: "ws", "Parsed client settings for '{}'", parsed.display_id);
        let service = self.service.clone();
        let id = self.client.id;
        // For a page that said nothing of its audio before.
        self.say_audio(AudioDecodes {
            red: parsed.audio_redundancy.unwrap_or(false),
            pcm: false,
        });
        if self.client.is_viewer() {
            // Said again, they concern this page alone, and its key frame is everyone's.
            let joins = !std::mem::replace(&mut self.initial_settings_processed, true);
            let page = vec![self.client.clone()];
            if !joins && !service.repair_taken(id, &self.shown_display(), "settings") {
                service.tell_stream_resolution(page).await;
                return Flow::Continue(());
            }
            let display_id = service.reg.lock().seat_viewer(id, &parsed.display_id);
            if joins {
                info!(target: "ws", "Viewer {} joins the '{display_id}' stream.", self.client.remote);
            }
            if !service.reg.lock().running.contains(&display_id) {
                service.ensure_viewer_capture().await;
            }
            if joins {
                service.broadcast_stream_resolution().await;
            } else {
                service.tell_stream_resolution(page).await;
            }
            // Only the joining viewer is reset; the IDR opens its key frame gate now, since an
            // infinite GOP schedules none.
            self.client
                .reply(Frame::text(format!("PIPELINE_RESETTING {display_id}")));
            service.schedule_idr_for_page(self.client.id, &display_id);
            return Flow::Continue(());
        }
        let display_id = parsed.display_id.clone();
        let tab = parsed.tab_id.as_deref();
        if self.display_id.is_none() && service.has_newer_page(id, &display_id, tab) {
            info!(target: "ws", "Client {} speaks for '{display_id}' after a newer page of its tab. Closing it.", self.client.remote);
            supersede(&self.client, "a newer page of this tab is connected").await;
            return Flow::Break(());
        }
        if !service.deps.places.go_to(&self.page, &display_id) {
            self.refuse(NO_CONTROLLER_PLACE).await;
            return Flow::Break(());
        }
        // Held until the page is seated, which is by the end of this call.
        let mut _place = None;
        if display_id != PRIMARY_DISPLAY {
            // The published setting can lag a host-side change; re-read first.
            service.refresh_second_screen_capacity().await;
            let (available, reason) = service.second_screen_availability();
            let admitted = if available {
                service.admit(id, &display_id)
            } else {
                Err(reason)
            };
            let refusal = match admitted {
                Ok(place) => {
                    _place = Some(place);
                    None
                }
                Err(reason) => Some(reason),
            };
            if let Some(reason) = refusal {
                warn!(target: "ws", "Client from {} attempted to connect as secondary display ('{display_id}'), but it is unavailable: {reason} Rejecting connection.", self.client.remote);
                if self
                    .client
                    .send_bounded(Frame::text(format!("KILL {reason}")), BOUNDED_SEND_SECONDS)
                    .await
                    .is_ok()
                {
                    self.client
                        .close(1008, crate::ws::server::SECOND_SCREEN_UNAVAILABLE)
                        .await;
                }
                return Flow::Break(());
            }
        }
        // A page of the host's monitors goes on to another on the same socket, where these are its
        // first settings.
        let left = self
            .display_id
            .take()
            .filter(|left| *left != display_id && service.deps.display.host_monitors());
        if let Some(left) = &left {
            service.leave_display(left, id);
            service.promote_co_controller(left).await;
            self.initial_settings_processed = false;
        }
        self.display_id = Some(display_id.clone());
        self.tab_id.clone_from(&parsed.tab_id);
        if display_id == PRIMARY_DISPLAY && !self.visibility_asked {
            // Its tab hidden may hand the display to a page beside it; an older page ignores it.
            self.visibility_asked = true;
            self.client.reply(Frame::text("PAGE_VISIBILITY"));
            // Its display was not known until now, and what waits is the primary's alone, as what
            // is announced from here on is (`WsService::announce`).
            self.client.set_renders_primary();
            for (kind, payload) in service.deps.supervisor.pending_announcements() {
                let message = super::server::announcement(&kind, payload);
                self.client.reply(Frame::text(message));
            }
        }
        if display_id == PRIMARY_DISPLAY && service.joins_beside_owner(id, self.tab_id.as_deref()) {
            self.join_beside_owner(&parsed).await;
            return Flow::Continue(());
        }
        if display_id == PRIMARY_DISPLAY
            && let Some(tab) = &self.tab_id
            && !service.reg.lock().owns(id, PRIMARY_DISPLAY)
        {
            // The page that takes the primary is in use.
            service.st.lock().tab_used_at.insert(tab.clone(), now());
        }
        self.kill_superseded(&display_id).await;
        self.seat(&display_id, &parsed).await;
        if display_id == PRIMARY_DISPLAY {
            let told = {
                let mut reg = service.reg.lock();
                // Owning the display, its own audio is the session's now.
                let own = reg.beside_audio.remove(&id);
                own.filter(|own| reg.session_audio.replace(*own) != Some(*own))
                    .map(|own| {
                        let others = reg.clients.values();
                        let others = others.filter(|c| c.id != id && !reg.is_beside(c.id));
                        (own, others.cloned().collect::<Vec<_>>())
                    })
            };
            if let Some((own, others)) = told {
                let word = if own {
                    "AUDIO_STARTED"
                } else {
                    "AUDIO_STOPPED"
                };
                service.tell(&others, word).await;
            }
        }
        let initial = !self.initial_settings_processed;
        let applied = {
            let mut st = service.st.lock();
            let applied = if initial {
                parsed.clone()
            } else {
                settings_changed_by(st.page_settings.get(&id), &parsed)
            };
            st.page_settings.insert(id, parsed);
            applied
        };
        service
            .apply_client_settings(&self.client, applied, initial)
            .await;
        let beside: Vec<ClientId> = service
            .reg
            .lock()
            .co_controllers
            .iter()
            .map(|(c, _)| *c)
            .collect();
        if display_id == PRIMARY_DISPLAY {
            service.tell_display_settings(&display_id, &beside).await;
        }
        if let Some(left) = left {
            info!(target: "ws", "Client {} went from display '{left}' to '{display_id}'.", self.client.remote);
            service.schedule_idr_for_page(id, &display_id);
            let settings = json!({"type": "server_settings", "displayId": display_id,
                "settings": service.settings_payload_for_display(&display_id)});
            self.client.reply(Frame::text(settings.to_string()));
            self.client
                .reply(Frame::text(format!("DISPLAY_SWITCHED {display_id}")));
        }
        if initial {
            self.first_settings_applied(&display_id).await;
        }
        Flow::Continue(())
    }

    /// Streamed as a viewer is, with its input taken as a controller's; the owner keeps the
    /// display, and the page starts on what it streams with.
    async fn join_beside_owner(&mut self, parsed: &ClientSettings) {
        let service = self.service.clone();
        let id = self.client.id;
        let tab = self.tab_id.clone();
        let (fresh, left) = {
            let mut reg = service.reg.lock();
            if reg.is_beside(id) {
                (false, None)
            } else {
                let left = reg
                    .co_controllers
                    .iter()
                    .find(|(_, of)| tab.is_some() && *of == tab)
                    .and_then(|(c, _)| reg.clients.get(c).cloned());
                reg.co_controllers.push((id, tab.clone()));
                (true, left)
            }
        };
        if let Some(left) = left.filter(|c| !c.closed()) {
            info!(target: "ws", "Controller {} takes the place of its own tab's page at {}.",
                self.client.remote, left.remote);
            supersede(&left, "a new page of this tab connected").await;
        }
        if !fresh {
            service.take_pick_beside_owner(&self.client, parsed).await;
            return;
        }
        let owner_tab = service
            .st
            .lock()
            .displays
            .get(PRIMARY_DISPLAY)
            .and_then(|d| d.tab_id.clone());
        let short = |t: &Option<String>| {
            t.as_deref()
                .unwrap_or("none")
                .chars()
                .take(8)
                .collect::<String>()
        };
        info!(target: "ws", "Controller {} joins 'primary' beside its owner (tab {}, the owner's {}).",
            self.client.remote, short(&tab), short(&owner_tab));
        if !service.reg.lock().running.contains(PRIMARY_DISPLAY) {
            service.capture_for_page_beside(self.client.clone());
        }
        service.broadcast_stream_resolution().await;
        self.client.reply(Frame::text("PIPELINE_RESETTING primary"));
        service.schedule_idr_for_page(id, PRIMARY_DISPLAY);
        service.tell_display_settings(PRIMARY_DISPLAY, &[id]).await;
    }

    /// A second controller of the same tab, or of none, takes an owned display over: the old
    /// socket is killed (`supersede`). The entry is
    /// repointed before the close yields, so the superseded handler's teardown finds nothing it
    /// owns and does not stop the capture being taken over.
    async fn kill_superseded(&mut self, display_id: &str) {
        let service = self.service.clone();
        let id = self.client.id;
        let old = {
            let mut reg = service.reg.lock();
            let old = reg
                .owners
                .get(display_id)
                .copied()
                .filter(|o| *o != id)
                .and_then(|o| reg.clients.get(&o).cloned());
            let old = old.filter(|o| !o.closed());
            if old.is_some() {
                reg.owners.insert(display_id.to_string(), id);
            }
            old
        };
        let Some(old) = old else {
            return;
        };
        let reason = format!("a new {display_id} client connected connection killed");
        let old_tab = service
            .st
            .lock()
            .displays
            .get(display_id)
            .and_then(|d| d.tab_id.clone());
        let short = |t: &Option<String>| {
            t.as_deref()
                .unwrap_or("none")
                .chars()
                .take(8)
                .collect::<String>()
        };
        warn!(target: "ws", "Killing old client for '{display_id}' at {}. Reason: {reason} (tab {}, the new page's {})",
            old.remote, short(&old_tab), short(&self.tab_id));
        service.apply_decode_pace(display_id, None);
        if let Some(input) = service.input() {
            input.withdraw_windows(old.id);
        }
        service.deps.places.give_up(&old.id.to_string());
        supersede(&old, &reason).await;
    }

    /// Register a new display entry, or take over an existing one: a warm takeover keeps the
    /// capture, so its reset and IDR go here, where no reconfigure may run.
    async fn seat(&mut self, display_id: &str, parsed: &ClientSettings) {
        let service = self.service.clone();
        let id = self.client.id;
        let exists = service.st.lock().displays.contains_key(display_id);
        if exists {
            if self.initial_settings_processed && service.reg.lock().owns(id, display_id) {
                return;
            }
            debug!(target: "ws", "Client is taking over existing display '{display_id}'. Updating state for new connection.");
            service.seat_display_page(display_id, id, self.tab_id.clone());
            // Only a page's first SETTINGS reactivates video; a later one must not resurrect a
            // stream stopped with STOP_VIDEO.
            if !self.initial_settings_processed {
                let active = service.video_start_state(id, display_id);
                if let Some(d) = service.st.lock().displays.get_mut(display_id) {
                    d.video_active = active;
                }
                if !active {
                    // No pass may follow to stop what the last page left running.
                    service.stop_capture_for_display(display_id).await;
                }
                if let Some(link) = service.link(display_id) {
                    link.lock().forget_path();
                }
                self.client.open_flight();
                service.seed_floor(&self.client);
            }
            self.client
                .reply(Frame::text(format!("PIPELINE_RESETTING {display_id}")));
            service.schedule_idr_for_page(id, display_id);
            return;
        }
        debug!(target: "ws", "Registering new client for display: {display_id}");
        let video_active = service.video_start_state(id, display_id);
        let dpi = service
            .deps
            .display
            .applied_dpi()
            .map(|d| d.to_string())
            .unwrap_or_else(|| settings().scaling_dpi().to_string());
        let mut link = crate::ws::link::DisplayLink::new();
        link.expect_key_frame(now());
        {
            let mut st = service.st.lock();
            let seeds = st.seeds.clone();
            let entry = DisplayState::new(&seeds, self.tab_id.clone(), video_active, Some(dpi));
            // A steered display starts at the rate its path last carried for this page, else
            // climbs to its ceiling from `START_KBPS`. The rate is the path's of another day, so
            // it is taken only with the floor that shows the first tick its queue: here, or as the
            // pong comes, unless the steer has begun by then (`WsService::seed_floor`); and behind
            // a frame already sent only as far as the acks show that the path carries it.
            if settings().congestion_control().on {
                let (lo, hi) = settings().video_bitrate();
                let ceiling = entry.rate_ceiling(true, hi.as_f64());
                let kept = parsed.cc_start_kbps.as_ref();
                let remembered = kept.filter(|_| self.client.opening_rtt_ms().is_some());
                if remembered.is_none() && crate::ws::steer::remembered_kbps(kept).is_some() {
                    link.kept_kbps = Some(crate::ws::steer::start_kbps(kept, lo.as_f64(), ceiling));
                }
                let seeded = crate::ws::steer::start_kbps(remembered, lo.as_f64(), hi.as_f64());
                if seeded < ceiling {
                    link.link_kbps = Some(seeded);
                    let from = if crate::ws::steer::remembered_kbps(remembered).is_some() {
                        "from the rate its page last held"
                    } else {
                        "climbing to its target"
                    };
                    info!(target: "ws", "Congestion control[{display_id}]: starting at {seeded:.0} kbps, {from}");
                }
            }
            st.displays.insert(display_id.to_string(), entry);
        }
        {
            let mut reg = service.reg.lock();
            reg.owners.insert(display_id.to_string(), id);
            reg.links.insert(
                display_id.to_string(),
                Arc::new(parking_lot::Mutex::new(link)),
            );
        }
        self.client.open_flight();
        service.seed_floor(&self.client);
        // The page stops being a capture candidate with its socket still open.
        service.deps.webcam.demand_sync(service.clone()).await;
        if WsService::is_wayland() {
            // The ladder runs from the configured DPI before any client sync, so the first
            // capture starts at the intended scale.
            let dpi = settings().scaling_dpi().to_string();
            let scale = service
                .deps
                .display
                .realize_wayland_dpi(&dpi, display_id, None)
                .await;
            if let Some(d) = service.st.lock().displays.get_mut(display_id) {
                d.scale = scale;
            }
        }
    }

    /// What closes a page's first `SETTINGS`: the summary line, a settled description, and the
    /// audio start policy on its own task, since the start asks the sound server for the capture
    /// sink and one that never answers would hold every input frame this loop has yet to read.
    async fn first_settings_applied(&mut self, display_id: &str) {
        self.initial_settings_processed = true;
        let service = self.service.clone();
        info!(target: "ws", "{}", service.settings_applied_summary(&self.client.remote.to_string(), display_id));
        let settled = service
            .reg
            .lock()
            .watches
            .get(display_id)
            .and_then(|w| w.info());
        if let Some(info) = settled {
            service.publish_stream_info(display_id, info).await;
        }
        let wanted = service
            .st
            .lock()
            .displays
            .get(display_id)
            .is_some_and(|d| d.video_active);
        if wanted && !service.reg.lock().running.contains(display_id) {
            error!(target: "ws", "FATAL: Initial reconfiguration completed, but video pipeline did not start.");
        }
        let task_service = service.clone();
        let did = display_id.to_string();
        let id = self.client.id;
        self.initial_audio_task = Some(tokio::spawn(async move {
            let others = !task_service.reg.lock().audio_listeners(Some(id)).is_empty();
            task_service
                .deps
                .audio
                .apply_initial_policy(&did, false, others)
                .await;
        }));
    }

    /// `START_VIDEO`: a shared client or a page beside the owner is throttled, a resume held to
    /// its IDR floor and deferred if too soon; the owner's restarts its display's capture, and a
    /// shared client needs a decode entry point, not a pipeline rebuild, unless nothing runs.
    async fn handle_start_video(&mut self) {
        let service = self.service.clone();
        let id = self.client.id;
        let (was_paused, beside) = {
            let reg = service.reg.lock();
            (reg.video_paused.contains(&id), reg.is_beside(id))
        };
        // The first on a socket is a page joining, and one after a STOP_VIDEO a page coming back:
        // either starts its decoders on a key frame.
        let mut again = false;
        if beside || self.client.is_viewer() {
            let at = now();
            let last = service
                .st
                .lock()
                .last_start_video
                .get(&id)
                .copied()
                .unwrap_or(f64::NEG_INFINITY);
            if was_paused {
                if at - last < VIEWER_RESUME_MIN_INTERVAL_S {
                    warn!(target: "ws", "Throttled rapid resume from viewer {}; deferring its rejoin.", self.client.remote);
                    service.schedule_deferred_viewer_rejoin(
                        &self.client,
                        VIEWER_RESUME_MIN_INTERVAL_S - (at - last),
                    );
                    return;
                }
            } else if at - last < VIEWER_START_THROTTLE_S {
                warn!(target: "ws", "Throttled START_VIDEO request from viewer {}. Ignoring.", self.client.remote);
                return;
            }
            service.st.lock().last_start_video.insert(id, at);
            again = !was_paused && last.is_finite();
        }
        if was_paused {
            service.reg.lock().video_paused.remove(&id);
            info!(target: "ws", "START_VIDEO from resuming client ({}): rejoining its video feed.", self.client.remote);
        }
        if service.app_managed_primary()
            && self.display_id.is_none()
            && !self.client.is_viewer()
            && !beside
        {
            self.claim_app_primary().await;
        }
        let entry = self
            .display_id
            .clone()
            .filter(|d| !beside && service.st.lock().displays.contains_key(d));
        let Some(display_id) = entry else {
            self.start_shared_video(again).await;
            return;
        };
        if !service.reg.lock().owns(id, &display_id) {
            // A superseded connection (reload overlap) must not drive its successor's stream.
            debug!(target: "ws", "Ignoring START_VIDEO for '{display_id}' from a superseded connection.");
            return;
        }
        info!(target: "ws", "Received START_VIDEO for '{display_id}'. Starting its stream.");
        let resumed = service.reg.lock().running.contains(&display_id);
        let layout = {
            let mut st = service.st.lock();
            if let Some(d) = st.displays.get_mut(&display_id) {
                d.video_active = true;
            }
            st.layouts.get(&display_id).copied()
        };
        if let Some(layout) = layout {
            if !service.start_capture_for_display(&display_id, layout).await {
                // A full reconfigure instead of a false VIDEO_STARTED.
                warn!(target: "ws", "Capture start failed for '{display_id}'; reconfiguring.");
                service.reconfigure_displays().await;
                return;
            }
            service.start_backpressure_task(&display_id);
            if resumed {
                self.client
                    .reply(Frame::text(format!("PIPELINE_RESETTING {display_id}")));
            }
            self.client.reply(Frame::text("VIDEO_STARTED"));
            service.settle_viewers().await;
            // The client clears its cursor canvas on tab hide.
            service.send_current_cursor(&self.client).await;
            return;
        }
        warn!(target: "ws", "No layout found for '{display_id}' on START_VIDEO. Performing full reconfiguration.");
        service.reconfigure_displays().await;
        let live = service.reg.lock().running.contains(&display_id)
            && service
                .capture_of(&display_id)
                .is_some_and(|c| c.is_capturing());
        if live {
            self.client.reply(Frame::text("VIDEO_STARTED"));
            service.send_current_cursor(&self.client).await;
        } else {
            warn!(target: "ws", "Reconfigure did not start a live capture for '{display_id}'; not acking VIDEO_STARTED.");
        }
    }

    /// Seat a `SETTINGS`-less controller as the `primary` display owner when
    /// [`WsService::set_app_managed_primary`] is enabled and `primary` has no live owner.
    ///
    /// Re-checks ownership atomically after querying the root size so concurrent controllers
    /// racing on `START_VIDEO` cannot overwrite each other. When a warm `primary` entry is still
    /// present during reconnect grace, takes it over in place rather than replacing its
    /// `DisplayState` or `DisplayLink`; otherwise seeds both from the application's current
    /// settings so congestion steering, RTT floor tracking, backpressure gating, and `START_AUDIO`
    /// all run for embedded app clients.
    async fn claim_app_primary(&mut self) {
        let service = self.service.clone();
        let id = self.client.id;
        let has_live_owner = |reg: &crate::ws::state::Registry| {
            reg.owners
                .get(PRIMARY_DISPLAY)
                .is_some_and(|owner| *owner != id && reg.clients.contains_key(owner))
        };
        if has_live_owner(&service.reg.lock()) {
            return;
        }
        let root_size = service.deps.display.current_root_size().await;
        if self.client.closed() {
            return;
        }
        let warm_link = {
            let mut reg = service.reg.lock();
            if has_live_owner(&reg) {
                return;
            }
            reg.owners.insert(PRIMARY_DISPLAY.to_string(), id);
            reg.links.get(PRIMARY_DISPLAY).cloned()
        };
        let warm_display = {
            let mut st = service.st.lock();
            if let Some(entry) = st.displays.get_mut(PRIMARY_DISPLAY) {
                entry.tab_id.clone_from(&self.tab_id);
                entry.video_active = true;
                let (w, h) = (entry.width.max(2), entry.height.max(2));
                st.layouts
                    .entry(PRIMARY_DISPLAY.to_string())
                    .or_insert_with(|| crate::display::Layout::new(0, 0, w, h));
                true
            } else {
                false
            }
        };
        if let (true, Some(link)) = (warm_display, warm_link) {
            service.apply_decode_pace(PRIMARY_DISPLAY, None);
            {
                let mut link = link.lock();
                link.seat(now());
                link.forget_path();
            }
        } else {
            let mut link = crate::ws::link::DisplayLink::new();
            link.expect_key_frame(now());
            {
                let mut st = service.st.lock();
                let seeds = st.seeds.clone();
                let (w, h) = root_size.unwrap_or((seeds.display_width, seeds.display_height));
                let mut entry = DisplayState::new(&seeds, self.tab_id.clone(), true, None);
                entry.width = w.max(2);
                entry.height = h.max(2);
                if settings().congestion_control().on {
                    let (lo, hi) = settings().video_bitrate();
                    let ceiling = entry.rate_ceiling(true, hi.as_f64());
                    let seeded = crate::ws::steer::start_kbps(None, lo.as_f64(), hi.as_f64());
                    if seeded < ceiling {
                        link.link_kbps = Some(seeded);
                        info!(
                            target: "ws",
                            "Congestion control[primary]: starting at {seeded:.0} kbps, climbing to its target"
                        );
                    }
                }
                st.displays.insert(PRIMARY_DISPLAY.to_string(), entry);
                st.layouts.insert(
                    PRIMARY_DISPLAY.to_string(),
                    crate::display::Layout::new(0, 0, w.max(2), h.max(2)),
                );
            }
            service.reg.lock().links.insert(
                PRIMARY_DISPLAY.to_string(),
                Arc::new(parking_lot::Mutex::new(link)),
            );
        }
        self.display_id = Some(PRIMARY_DISPLAY.to_string());
        self.client.open_flight();
        service.seed_floor(&self.client);
        service.mark_settings_received();
    }

    /// A shared client's `START_VIDEO`. A page sends it `again` where it has heard no frame for
    /// seconds, which a still screen sends none of (`WsService::page_goes_on`).
    async fn start_shared_video(&mut self, again: bool) {
        let service = self.service.clone();
        let display_id = service.reg.lock().shown_to(self.client.id).to_string();
        let running = service.reg.lock().running.contains(&display_id);
        if again && running && service.page_goes_on(self.client.id, &display_id) {
            debug!(target: "ws", "START_VIDEO from shared client ({}), which holds the stream as it is; no key frame.", self.client.remote);
            return;
        }
        if service.reg.lock().running.contains(&display_id) {
            debug!(target: "ws", "START_VIDEO from shared client ({}): sending reset + IDR.", self.client.remote);
        } else {
            info!(target: "ws", "START_VIDEO from shared client ({}) with no active capture. Starting primary capture.", self.client.remote);
            if !service.ensure_viewer_capture().await {
                // A no-op with zero display clients.
                service.reconfigure_displays().await;
                return;
            }
        }
        self.client
            .reply(Frame::text(format!("PIPELINE_RESETTING {display_id}")));
        service.schedule_idr_for_page(self.client.id, &display_id);
        service.send_current_cursor(&self.client).await;
    }

    /// `STOP_VIDEO`: the controller hiding its tab must not stop an encoder shared viewers still
    /// consume; only its own socket pauses then. Always answered `VIDEO_STOPPED`.
    async fn handle_stop_video(&mut self) {
        let service = self.service.clone();
        let id = self.client.id;
        let beside = service.reg.lock().is_beside(id);
        let entry = self
            .display_id
            .clone()
            .filter(|d| !beside && service.st.lock().displays.contains_key(d));
        match entry {
            Some(display_id) if !service.reg.lock().owns(id, &display_id) => {
                // A dying page's tab-hide can arrive after the reloaded page owns the display.
                debug!(target: "ws", "Ignoring STOP_VIDEO for '{display_id}' from a superseded connection.");
            }
            Some(display_id) => {
                service.cancel_deferred_rejoin(id);
                let remaining = if display_id == PRIMARY_DISPLAY {
                    service.reg.lock().active_primary_consumers(Some(id)).len()
                } else {
                    0
                };
                if remaining > 0 {
                    info!(target: "ws", "STOP_VIDEO for 'primary' with {remaining} shared viewer(s) attached: pausing the controller, keeping the capture.");
                    service.reg.lock().video_paused.insert(id);
                } else {
                    info!(target: "ws", "Received STOP_VIDEO for '{display_id}'. Stopping stream.");
                    if let Some(d) = service.st.lock().displays.get_mut(&display_id) {
                        d.video_active = false;
                    }
                    service.stop_capture_for_display(&display_id).await;
                    service.settle_viewers().await;
                }
            }
            None => {
                service.cancel_deferred_rejoin(id);
                service.reg.lock().video_paused.insert(id);
                info!(target: "ws", "STOP_VIDEO from shared client ({}): pausing its video feed.", self.client.remote);
                service
                    .stop_primary_if_unconsumed("Last unpaused consumer of 'primary' hid its tab.")
                    .await;
            }
        }
        self.client.reply(Frame::text("VIDEO_STOPPED"));
    }

    /// `START_AUDIO`, its own task after the first controller's settings: a start the sound
    /// server is slow to answer holds up the audio alone. A page beside the owner starts its own
    /// audio, and so does one that asks before its `SETTINGS` seat it; the owner's starts its own
    /// and the viewers'. A re-request supersedes a pending one.
    fn handle_start_audio(&mut self) {
        if let Some(task) = self.start_audio_task.take() {
            task.abort();
        }
        let service = self.service.clone();
        let client = self.client.clone();
        self.start_audio_task = Some(tokio::spawn(async move {
            service.wait_settings_received().await;
            if !settings().audio_enabled().on {
                debug!(target: "ws", "START_AUDIO: Audio is disabled by server settings. Sending AUDIO_DISABLED.");
                client.reply(Frame::text("AUDIO_DISABLED"));
                return;
            }
            if !service.deps.audio.is_capturing() && !service.deps.audio.start().await {
                return;
            }
            let told = {
                let mut reg = service.reg.lock();
                if reg.keeps_own_audio(&client) {
                    reg.beside_audio.insert(client.id, true);
                    vec![client.clone()]
                } else {
                    reg.session_audio = Some(true);
                    reg.clients
                        .values()
                        .filter(|c| !reg.is_beside(c.id))
                        .cloned()
                        .collect()
                }
            };
            service.tell(&told, "AUDIO_STARTED").await;
        }));
    }

    /// `STOP_AUDIO`: off the loop like `START_AUDIO`, taken in order behind that start and left
    /// to finish on disconnect.
    fn handle_stop_audio(&mut self) {
        let service = self.service.clone();
        let client = self.client.clone();
        tokio::spawn(async move {
            let told = {
                let mut reg = service.reg.lock();
                if reg.keeps_own_audio(&client) {
                    reg.beside_audio.insert(client.id, false);
                    vec![client.clone()]
                } else {
                    reg.session_audio = Some(false);
                    reg.clients
                        .values()
                        .filter(|c| !reg.is_beside(c.id))
                        .cloned()
                        .collect()
                }
            };
            if service.deps.audio.is_capturing() && !service.audio_wanted() {
                service.deps.audio.stop().await;
            }
            service.tell(&told, "AUDIO_STOPPED").await;
        });
    }

    /// The input dialect's gates, then the input stack: the gamepad slot (read live from the
    /// token table, so a re-slotted token lands on its next message), the secure-input check on
    /// the first comma-separated token, and a page beside the owner's `r,`/`s,`, which are the
    /// owner's. A page on no display has nothing to resize; a collaborator, which is on none, acts
    /// on the display it is shown.
    async fn handle_input(&mut self, message: &str) {
        let service = self.service.clone();
        let sizing = message.starts_with("r,") || message.starts_with("s,");
        if sizing && self.display_id.is_none() {
            return;
        }
        if let Some(input) = service.input() {
            let display = self.shown_display();
            input.on_message(message, &display, self.client.id).await;
        }
        if self.display_id.as_deref() == Some(PRIMARY_DISPLAY) && page_put_to_use(message) {
            // After the input, which lands on the layout its page shows.
            if let Some(tab) = &self.tab_id {
                service.st.lock().tab_used_at.insert(tab.clone(), now());
            }
            if service.reg.lock().is_beside(self.client.id) {
                service.take_display_in_use(&self.client).await;
            }
        }
    }

    /// The connection's cleanup: it leaves every table, its gamepads and held input are released
    /// by the rule in the module docs, and a display it owned waits out the reconnect grace.
    pub(crate) async fn teardown(&mut self) {
        let service = self.service.clone();
        let id = self.client.id;
        let perms = self.client.perms();
        debug!(target: "ws", "Cleaning up Data WS handler for {} (Display ID: {:?})...", self.client.remote, self.display_id);
        service.cancel_deferred_rejoin(id);
        let (relays, had_own_audio, owned_display, late) = {
            let mut reg = service.reg.lock();
            let listed = reg.clients.remove(&id).is_some();
            reg.viewers.remove(&id);
            reg.repair_times.remove(&(id, "keyframe"));
            reg.repair_times.remove(&(id, "lost"));
            reg.repair_times.remove(&(id, "settings"));
            reg.video_paused.remove(&id);
            reg.stats_subscribers.remove(&id);
            reg.bulk.remove(&id);
            reg.co_controllers.retain(|(c, _)| *c != id);
            let relays: Vec<_> = reg
                .relays
                .values_mut()
                .filter_map(|g| g.remove(&id))
                .collect();
            let had_own_audio = reg.beside_audio.remove(&id).unwrap_or(false);
            let owned = reg
                .owners
                .iter()
                .find(|(_, o)| **o == id)
                .map(|(d, _)| d.clone());
            // The shutdown is over, and what is held by now is held in the other mode.
            let late = !listed && service.stopping();
            (relays, had_own_audio, owned, late)
        };
        session_end(self.client.mode(), &perms);
        {
            let mut st = service.st.lock();
            st.last_start_video.remove(&id);
            st.page_settings.remove(&id);
            st.page_hidden_at.remove(&id);
            st.page_shown_at.remove(&id);
            let stale = now() - 3600.0;
            st.tab_used_at.retain(|_, at| *at >= stale);
        }
        // A page left under a pointer lock, or driven by a finger, sent no `p,0`, and the next one
        // says nothing of a cursor it draws itself.
        service.set_native_cursor_rendering(id, false).await;
        service.deps.webcam.page_left(&self.page);
        service.deps.webcam.demand_sync(service.clone()).await;
        let input = service.input();
        if let Some(input) = &input {
            // A tab that dies mid-press never sends `js,d`.
            input.release_gamepads_for_conn(id).await;
        }
        // The release rule is in the module docs: primary owner, or last input-capable client.
        let is_primary_owner = service.reg.lock().owns(id, PRIMARY_DISPLAY);
        let others_hold = service.clients().iter().any(|c| service.holds_input(c));
        let departing_authority =
            service.holds_input(&self.client) && (is_primary_owner || !others_hold) && !late;
        // Not before: who may type with a shared token follows from who is there.
        service.deps.places.leave(&self.page);
        // A cut (no close frame: an ingress retiring, the network) leaves the page to reconnect
        // in place, still holding what it held: its keys and buttons stay down through the grace
        // and are let go only if it does not come back. So they are for one that closes its
        // connection (1005, or 1000) to go over to the link the server switched to.
        let close_code = self.client.close_code();
        let comes_back = match close_code {
            Some(1006) => true,
            Some(1000 | 1005) => {
                let ip = self.client.remote.ip();
                service.st.lock().moves(ip, now())
            }
            _ => false,
        };
        let hold_input = departing_authority && comes_back && owned_display.is_some();
        if departing_authority
            && !hold_input
            && let Some(input) = &input
        {
            input.release_held_input().await;
        }
        // Now rather than at the next fan-out: an idle capture sends no chunk to prune a relay.
        for relay in relays {
            relay.stop();
        }
        // A departing plain-only page may let the rest enable RED; a page beside the owner that
        // kept the capture running for itself ends it.
        service
            .deps
            .audio
            .client_left(id, had_own_audio && !service.audio_wanted())
            .await;

        if let Some(display_id) = owned_display {
            // Deferred: a reloading page takes the entry over with its capture warm. The code
            // says who ended it: 1000/1001 the page, 1006 a cut with no close frame, 4xxx this
            // server.
            let code = close_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "None".into());
            info!(target: "ws", "Client for '{display_id}' disconnected (code {code}). Deferring display teardown by {:.0}s for a possible reconnect.",
                service.timings.reconnect_grace_s);
            let left_at = if close_code == Some(1006) {
                self.client.cut_at()
            } else {
                now()
            };
            tokio::spawn(teardown_if_unclaimed(
                service.clone(),
                display_id,
                id,
                left_at,
                hold_input,
            ));
        } else {
            debug!(target: "ws", "Unregistered client at {} disconnected. No display reconfiguration needed.", self.client.remote);
            // Nothing else stops the primary capture for a socket owning no display.
            service
                .stop_primary_if_unconsumed("Last unpaused consumer of 'primary' disconnected.")
                .await;
        }
        for task in [self.start_audio_task.take(), self.initial_audio_task.take()]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
        if let Some(mut mic) = self.mic.take() {
            mic.close().await;
        }
        // A display still owned by a socket that left waits out its grace, which ends all of this
        // where nobody comes back, whichever page went last.
        let nobody = {
            let reg = service.reg.lock();
            reg.clients.is_empty() && reg.owners.is_empty()
        };
        if nobody {
            info!(target: "ws", "Last client ({}) gone; stopping the capture pipelines.", self.client.remote);
            service.stop_for_nobody().await;
        }
        debug!(target: "ws", "Data WS handler for {} finished all cleanup.", self.client.remote);
    }
}

/// The reconnect grace of a display whose socket left at `left_at`: claimed by a new connection, nothing
/// happens; a connection newer than the disconnect still in its handshake extends the wait;
/// then the oldest page beside it is promoted, and only with nobody left does the entry go.
pub(crate) async fn teardown_if_unclaimed(
    service: Arc<WsService>,
    display_id: String,
    dead: ClientId,
    left_at: f64,
    held: bool,
) {
    let mut disconnect_ts = left_at;
    let mut wait = service.timings.reconnect_grace_s - (now() - left_at);
    let mut deadline = disconnect_ts + GRACE_EXTENDED_S;
    let claimed = |service: &WsService| !service.reg.lock().owns(dead, &display_id);
    loop {
        tokio::time::sleep(Duration::from_secs_f64(wait.max(0.0))).await;
        wait = service.timings.reconnect_grace_s;
        if claimed(&service) {
            info!(target: "ws", "Display '{display_id}' was claimed by a new connection during the grace period; teardown skipped.");
            return;
        }
        let latest = service
            .st
            .lock()
            .last_connections
            .iter()
            .map(|(_, t)| *t)
            .fold(0.0, f64::max);
        if latest > disconnect_ts && now() < deadline {
            continue;
        }
        if service.promote_co_controller(&display_id).await {
            // Its SETTINGS claims the entry; waited for as a reconnect is.
            disconnect_ts = now();
            deadline = disconnect_ts + GRACE_EXTENDED_S;
            continue;
        }
        break;
    }
    // Ahead of the last look, behind which nothing is awaited: a page seated meanwhile keeps the
    // display. What is held as the service goes down ends with the input stack.
    if held
        && !service.stopping()
        && !claimed(&service)
        && let Some(input) = service.input()
    {
        input.release_held_input().await;
    }
    if claimed(&service) {
        info!(target: "ws", "Display '{display_id}' was claimed by a new connection during the grace period; teardown skipped.");
        return;
    }
    {
        let mut st = service.st.lock();
        let left = st.displays.remove(&display_id);
        if let Some(left) = left.filter(|_| display_id == PRIMARY_DISPLAY) {
            st.primary_left = Some(left.scale);
        }
    }
    {
        let mut reg = service.reg.lock();
        reg.owners.remove(&display_id);
        reg.links.remove(&display_id);
    }
    if service.stopping() {
        // Seated as the service went down: the next run finds nothing of it.
        return service.stop_for_nobody().await;
    }
    service.drop_left_displays();
    service.deps.webcam.demand_sync(service.clone()).await;
    info!(target: "ws", "Client for '{display_id}' did not return within the grace period. Removing and triggering full display reconfiguration.");
    service.reconfigure_displays().await;
    // A viewer-started capture has no owning display client, so the reconfigure never stops it.
    service
        .stop_primary_if_unconsumed(
            "No unpaused consumer of 'primary' left after the grace period.",
        )
        .await;
    if service.reg.lock().clients.is_empty() {
        info!(target: "ws", "Last client gone after the grace period. Tearing down singleton collectors and pipelines.");
        service.stop_for_nobody().await;
    }
}

/// Close a page another takes the place of, each step bounded: it is the one most likely frozen.
async fn supersede(old: &Client, reason: &str) {
    let kill = Frame::text(format!("KILL {reason}"));
    if old.send_bounded(kill, BOUNDED_SEND_SECONDS).await.is_ok() {
        old.close(1000, "Superseded by new client").await;
    }
}

/// One audit record with its fields.
fn audit(event: &str, fields: Json) {
    if let Json::Object(fields) = fields {
        crate::http::audit::emit(event, fields);
    }
}

/// Record the end of a page's connection.
fn session_end(mode: &str, perms: &Perms) {
    let mut fields = Map::new();
    fields.insert("transport".into(), json!(mode));
    fields.insert("role".into(), json!(perms.role));
    fields.insert("slot".into(), perms.slot.clone());
    fields.insert(
        "duration_s".into(),
        json!(((session_time() - perms.connected_at) * 1000.0).round() / 1000.0),
    );
    crate::http::audit::emit("session.disconnect", fields);
}
