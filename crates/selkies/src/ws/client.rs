/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One connected data socket: its identity and permissions, its ping clock, and the one
//! writer every sender on it shares, with the liveness rule that keeps a slow client and
//! drops a dead one.
//!
//! Every frame goes through one writer task per socket, so the relay, the audio fan-out,
//! and the control broadcasts never interleave frames, and a socket's frames leave in the
//! order they were queued. A send waits for its frame to be handed to the kernel, which a
//! far or slow path takes seconds to do for a key frame; the wait is bounded by progress
//! rather than by time (`send_live`): a watch probes every `SEND_PROBE_SECONDS` for the
//! bytes the peer acknowledged (`TCP_INFO`, else the unsent backlog shrinking) and aborts
//! the socket once nothing moved for `SEND_STALL_SECONDS`. Nothing is canceled on the way, so
//! a slow socket stays usable and the drain its other senders share is left alone. A dead
//! socket is aborted, never closed: a close frame would queue behind the very backlog the
//! peer stopped taking.

use std::collections::VecDeque;
use std::net::SocketAddr;
/// The descriptor the kernel socket counters probe; the kernel's own, where it has one.
#[cfg(target_os = "linux")]
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Sink, SinkExt};
use log::{debug, error, warn};
use parking_lot::{Mutex, RwLock};
use serde_json::Value as Json;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_websockets::{CloseCode, Message};

use crate::capture::still::StillTiles;
use crate::core::Role;
use crate::files::pacing::{SessionPing, UplinkClock};
use crate::input::cursor::CursorTurn;
use crate::settings::WS_MESSAGE_SIZE_HARD_CAP;
use crate::ws::audio::{AUDIO_QUIET, RedShed};
use crate::ws::flight::{FLIGHT_LATE_S, Flight, Said, frame_id, key_frame, opens_stream};
use crate::ws::now;
use crate::ws::protocol::{
    OPCODE_PIECE, OPCODE_VIDEO, PIECE_FIRST, PIECE_LAST, PIECE_NARROWED, PIECE_STARVES,
    WS_GZIP_MIN_BYTES, WS_GZIP_OFFLOAD_BYTES, gzip_frame,
};
use crate::ws::steer::CongestionSteer;
use crate::ws::uplink::{Gauge, Uplink};

/// A connection's identity for the server's lifetime, never reused.
pub type ClientId = u64;

/// What a ping written behind a send does with its pong: called with the round trip in seconds.
pub type PongAnswer = Box<dyn FnOnce(f64) + Send>;

/// A socket whose peer takes nothing of what a send waits on for this long is dead and is
/// aborted. Longer than the pauses a live path shows (a Wi-Fi roam, TCP backing its
/// retransmission timer off, a tab the engine froze for a moment).
pub const SEND_STALL_SECONDS: f64 = 10.0;

/// How long an audio frame may wait in a socket's outbox before it is let go unwritten: the
/// player holds tens of milliseconds, so a frame this late would only be played out as a
/// backlog after a congested stretch.
pub const AUDIO_STALE_SECONDS: f64 = 0.2;

/// The most a WebSocket's kernel send buffer holds unsent (`TCP_NOTSENT_LOWAT`): the queue a
/// slow path builds stays in the outbox, where stale audio can be let go, rather than in a
/// buffer the kernel grows to megabytes. Bytes in flight are not bounded by it.
pub const NOTSENT_LOWAT_BYTES: libc::c_int = 64 * 1024;
/// How often the writer looks again at a late path that holds a bulk frame back, between
/// the acks that wake it.
const FLIGHT_HELD_TICK: Duration = Duration::from_millis(10);
/// The longest a video frame may hold a narrowed path's socket in one piece: a quarter of the
/// 80 ms of audio the player keeps at the most, since the audio queued behind a piece arrives
/// in a burst after it, onto what the player holds, and a burst past its ceiling is dropped. A
/// frame that would take longer at the rate a narrowed path delivers (`Client::narrowed_path`),
/// short of the path showing its queue drained (`Client::path_drained`), goes out in `0x09`
/// pieces to a page that joins them (`_frag,1`), each due once what was written before it, the
/// audio between included, has crossed at their pace (`Pieces::pace`).
pub const PIECE_S: f64 = 0.02;
/// The 50 ms of audio the page's player holds where nothing starves it: a frame that takes
/// longer to cross a paced path narrows it for the audio, and its pieces say so
/// (`PIECE_NARROWED`), for the player to give back what it deepened by once they stop.
pub const PIECE_NARROWED_S: f64 = 0.05;
/// Three times that: a frame that takes longer to cross a paced path starves the audio, and
/// its pieces say so (`PIECE_STARVES`), for the player to hold more. Frames a 1.5 Mbit/s path
/// paces cross in about 70 ms and at most 142, where a deeper player only plays later; at
/// 460 kbit/s they take about 345 ms, and the player runs dry without it.
pub const PIECE_STARVES_S: f64 = 0.15;
/// The least piece worth its two bytes of header and its write.
const PIECE_MIN_BYTES: usize = 1200;
/// The longest a frame's pieces take, whatever the path read: a pace read off a path that
/// delivered little while it was paced would otherwise hold the frame, and the picture,
/// behind it for as long as no frame completes to read a new one.
const PIECE_TRAIN_S: f64 = 1.0;
/// How long a steered rate stands with no tick of the steer's to renew it.
const PIECE_STEERED_S: f64 = 2.0;

/// The steer's last word to a socket's writer (`Client::set_steered`).
#[derive(Clone, Copy, Debug)]
struct Steered {
    kbps: Option<f64>,
    at: f64,
    audio: u64,
    audio_rate: f64,
}

/// The longest one bulk frame is held back from a late path: past it the frame goes as the
/// kernel takes it, whatever the path still holds.
pub const FLIGHT_HOLD_MAX_S: f64 = 2.0;
/// A write that took longer than this waited on the socket: the frame went out when the
/// path made room, not when the stream had it.
const FLIGHT_WRITE_WAIT_S: f64 = 0.005;
/// How often a waiting send looks at its socket for that progress.
pub const SEND_PROBE_SECONDS: f64 = 0.5;
/// How long a bounded control send (a kill, a `VIDEO_STOPPED` to a superseded page) waits.
pub const BOUNDED_SEND_SECONDS: f64 = 2.0;
/// The replies a socket may leave unwritten (`Client::reply`): a page that keeps asking while
/// its path takes them slower than it asks is dropped rather than buffered for.
pub const MAX_UNWRITTEN_REPLIES: usize = 512;

/// UTF-8 text that many frames share without copying.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Utf8Bytes(Bytes);

impl Utf8Bytes {
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("built from a String")
    }
}

impl From<String> for Utf8Bytes {
    fn from(text: String) -> Self {
        Utf8Bytes(Bytes::from(text))
    }
}

impl std::ops::Deref for Utf8Bytes {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

/// A close frame of `code` and `reason`: a code the wire cannot carry is left out, and the reason
/// is cut to the 123 bytes a close frame holds.
pub fn close_message(code: u16, reason: &str) -> Message {
    let code = CloseCode::try_from(code).ok().filter(|c| !c.is_reserved());
    let mut end = reason.len().min(123);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    Message::close(code, &reason[..end])
}

/// One frame to write.
#[derive(Clone, Debug)]
pub enum Frame {
    Text(Utf8Bytes),
    Binary(Bytes),
    Ping(Bytes),
    /// Nothing of its own: what the socket has queued, the answers to the page's pings, goes out.
    Flush,
    Close {
        code: u16,
        reason: String,
    },
}

impl Frame {
    /// A text frame.
    pub fn text(text: impl Into<String>) -> Frame {
        Frame::Text(Utf8Bytes::from(text.into()))
    }

    /// The frame's payload length.
    pub fn len(&self) -> usize {
        match self {
            Frame::Text(t) => t.len(),
            Frame::Binary(b) | Frame::Ping(b) => b.len(),
            Frame::Flush => 0,
            Frame::Close { reason, .. } => reason.len() + 2,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The WebSocket message this frame is, none for a flush; a payload goes out as the `Bytes`
    /// it is.
    pub fn into_message(self) -> Option<Message> {
        Some(match self {
            Frame::Text(t) => Message::text(t.0),
            Frame::Binary(b) => Message::binary(b),
            Frame::Ping(b) => Message::ping(b),
            Frame::Flush => return None,
            Frame::Close { code, reason } => close_message(code, &reason),
        })
    }
}

/// Why a send did not reach the socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// The socket is closed or was aborted.
    Closed,
    /// The peer took nothing for `SEND_STALL_SECONDS`; the socket was aborted.
    Stalled,
    /// A bounded send ran out of time; the socket is being closed in the background.
    Timeout,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SendError::Closed => "connection closed",
            SendError::Stalled => "the client took nothing",
            SendError::Timeout => "send timed out",
        })
    }
}

/// What a link that controls its own sending knows of its path, for the display's steer: a socket
/// of the kernel's knows none of it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PathKnown {
    /// The rate of messages, in bits a second, it holds itself to where it found what the path
    /// carries.
    pub holds_to_bps: Option<f64>,
    /// How long a queue of another flow's stands on the path, in ms.
    pub others_ms: f64,
}

/// What the kernel measured of a socket's round trip (`SocketLink::round_trip`), in ms: as it
/// stands, smoothed, and the least it was. No segment that was sent again counts, so what waits
/// behind a lost one does not raise it, and a queue on the path does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoundTrip {
    pub ms: f64,
    pub least_ms: f64,
}

/// The kernel's view of one socket, for the liveness watch and the bulk admission.
pub trait SocketLink: Send + Sync {
    /// Bytes the socket has accepted but not yet sent (`SIOCOUTQNSD`), or `None` where
    /// nothing can say. Not `SIOCOUTQ`: sent-but-unacked bytes scale with the path's
    /// bandwidth-delay product and keep a healthy long link reading as backlogged.
    fn unsent_bytes(&self) -> Option<i64>;

    /// A count that grows while the peer takes what was written: the bytes it acknowledged
    /// (`TCP_INFO.tcpi_bytes_acked`), which the socket's other writers cannot move; `None`
    /// where the kernel reports none.
    fn bytes_acked(&self) -> Option<i64>;

    /// The mode this link is of, as an operator reads it of a session.
    fn mode(&self) -> &'static str {
        "websockets"
    }

    /// Whether messages go apart, so that a lost segment holds up its own alone. Audio passes
    /// bulk frames on the way then: it needs no pieces to go between, and may be lost without
    /// the page counting it (`Flight::wrote`).
    fn sends_apart(&self) -> bool {
        false
    }

    /// Whether the link takes another bulk frame now; the writer holds one back until it does.
    fn takes_bulk(&self) -> bool {
        true
    }

    /// What a link that controls its own sending knows of its path.
    fn path_known(&self) -> PathKnown {
        PathKnown::default()
    }

    /// What the kernel measured of its round trip, or `None` where it tells nothing.
    fn round_trip(&self) -> Option<RoundTrip> {
        None
    }

    /// Resolves as the link may take a bulk frame again, for one that ever does not.
    fn bulk_taken(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }

    /// When a cut peer left (`ws::now`), where the link knew of it only a while after.
    fn cut_at(&self) -> Option<f64> {
        None
    }
}

/// A TCP socket's kernel view, by its descriptor. The descriptor stays valid for as long as
/// the connection it belongs to, which outlives every send that probes it.
/// Linux alone: the socket counters it reads are the kernel's own.
#[cfg(target_os = "linux")]
pub struct TcpLink {
    fd: RawFd,
}

#[cfg(target_os = "linux")]
impl TcpLink {
    pub fn new(fd: RawFd) -> TcpLink {
        TcpLink { fd }
    }

    /// The first `N` bytes of the socket's `struct tcp_info`, or `None` where its kernel's ends
    /// before them.
    fn info<const N: usize>(&self) -> Option<[u8; N]> {
        let mut info = [0u8; N];
        let mut len = N as libc::socklen_t;
        // SAFETY: getsockopt writes at most `len` bytes into the buffer it is given.
        let rc = unsafe {
            libc::getsockopt(
                self.fd,
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                info.as_mut_ptr() as *mut libc::c_void,
                &mut len,
            )
        };
        (rc == 0 && len as usize >= N).then_some(info)
    }
}

/// Offsets in Linux's `struct tcp_info`: the smoothed round trip in microseconds, the bytes
/// acknowledged, and the least round trip in microseconds, all ones before any.
#[cfg(target_os = "linux")]
const TCPI_RTT: usize = 68;
#[cfg(target_os = "linux")]
const TCPI_BYTES_ACKED: usize = 120;
#[cfg(target_os = "linux")]
const TCPI_MIN_RTT: usize = 148;
/// Hold a WebSocket's kernel send buffer to `NOTSENT_LOWAT_BYTES` unsent; a socket that refuses
/// keeps the kernel's default, which only moves where a backlog waits.
#[cfg(target_os = "linux")]
pub fn bound_unsent(fd: RawFd) {
    let lowat = NOTSENT_LOWAT_BYTES;
    // SAFETY: `fd` is the socket's own descriptor for the call, and the option is an int.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            (&lowat as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        debug!(target: "ws", "TCP_NOTSENT_LOWAT refused: {}", std::io::Error::last_os_error());
    }
}

/// Linux `SIOCOUTQNSD`.
#[cfg(target_os = "linux")]
const SIOCOUTQNSD: libc::c_ulong = 0x894B;

#[cfg(target_os = "linux")]
impl SocketLink for TcpLink {
    fn unsent_bytes(&self) -> Option<i64> {
        let mut unsent: libc::c_int = 0;
        // SAFETY: ioctl on a descriptor this connection owns, writing one int it was given.
        let rc = unsafe { libc::ioctl(self.fd, SIOCOUTQNSD as _, &mut unsent as *mut libc::c_int) };
        (rc == 0).then_some(i64::from(unsent))
    }

    fn bytes_acked(&self) -> Option<i64> {
        let info = self.info::<{ TCPI_BYTES_ACKED + 8 }>()?;
        let mut acked = [0u8; 8];
        acked.copy_from_slice(&info[TCPI_BYTES_ACKED..]);
        Some(u64::from_ne_bytes(acked) as i64)
    }

    fn round_trip(&self) -> Option<RoundTrip> {
        let info = self.info::<{ TCPI_MIN_RTT + 4 }>()?;
        let us = |at: usize| {
            let mut field = [0u8; 4];
            field.copy_from_slice(&info[at..at + 4]);
            u32::from_ne_bytes(field)
        };
        let least = us(TCPI_MIN_RTT);
        (least != u32::MAX).then(|| RoundTrip {
            ms: f64::from(us(TCPI_RTT)) / 1_000.0,
            least_ms: f64::from(least) / 1_000.0,
        })
    }
}

/// A socket the kernel says nothing about (a Unix socket, a test).
pub struct NoLink;

impl SocketLink for NoLink {
    fn unsent_bytes(&self) -> Option<i64> {
        None
    }

    fn bytes_acked(&self) -> Option<i64> {
        None
    }
}

/// A queued frame and who waits for it.
pub struct Outgoing {
    pub frame: Frame,
    pub done: Option<oneshot::Sender<Result<(), SendError>>>,
    /// When the frame is worth nothing any more (`ws::now()` seconds): one still queued then
    /// is let go rather than written.
    pub stale_at: Option<f64>,
    /// A bulk frame (video, padding), which waits while a late path delivers what it was
    /// handed (`ws::flight`), with its sender's word on what waits behind it.
    pub bulk: Option<Waiting>,
    /// A ping that reads the path for a sender off this socket (a transfer's gauge): it goes
    /// ahead of a bulk frame held back, whose wait in the writer is not the path's.
    pub path_ping: bool,
    /// A reply of the reader's (`Client::reply`), counted until it leaves the outbox.
    pub reply: bool,
}

/// Whether more bulk frames wait with a sender behind the one it handed the writer, asked
/// each time the writer considers that frame: the sender's backlog grows while its frame is
/// held.
pub type Waiting = Arc<dyn Fn() -> bool + Send + Sync>;

/// What a connection connected as (`client_permissions[websocket]`).
#[derive(Clone, Debug, PartialEq)]
pub struct Perms {
    /// The session token, `None` in legacy mode.
    pub token: Option<String>,
    /// `controller` or `viewer`.
    pub role: String,
    /// The most its credential allowed it as it connected, which its token has to go on allowing.
    pub granted: Role,
    /// `null`, a slot number, or a list of them.
    pub slot: Json,
    /// Eight hex characters naming the session on `/api/sessions`.
    pub id: String,
    /// Unix time the connection was recorded.
    pub connected_at: f64,
}

impl Perms {
    pub fn is_viewer(&self) -> bool {
        self.role == "viewer"
    }
}

/// The liveness bounds a socket's sends run under; the defaults are the module's, the suites
/// shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Liveness {
    pub stall_s: f64,
    pub probe_s: f64,
}

impl Default for Liveness {
    fn default() -> Self {
        Liveness {
            stall_s: SEND_STALL_SECONDS,
            probe_s: SEND_PROBE_SECONDS,
        }
    }
}

/// The word of a socket's writer to the sender of its video (`Client::bulk_pacing`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BulkPacing {
    /// The writer paced the path within the span asked about, or its opening allowance has no
    /// room for the frame.
    pub paced: bool,
    /// Only that allowance has none (`Flight::open`): the path was not read late.
    pub opening: bool,
    /// The path has room for the frame now (`Flight::would_clear`).
    pub room: bool,
    /// How long the frame takes to cross at the rate the path delivers (`Flight::rate`),
    /// `None` where no stamp has given the path a rate.
    pub crossing: Option<f64>,
    /// The writer sends a frame behind what is in flight, not alone once it is all counted:
    /// the newest message in flight is no more than the path holds on time, or no key frame
    /// where no stamp has given the newly paced path a rate (`Flight::takes`).
    pub takes: bool,
    /// The last bulk frame the page's count passed (`Flight::counted_frame`).
    pub counted: Option<u16>,
    /// A key frame is among the bulk frames in flight.
    pub key_out: bool,
    /// No bulk frame is in flight: one written now goes alone.
    pub empty: bool,
}

/// One connected socket.
pub struct Client {
    pub id: ClientId,
    pub remote: SocketAddr,
    perms: RwLock<Perms>,
    pub uplink: Mutex<Uplink>,
    gz: AtomicBool,
    /// Whether the page answers `_ping,<n>` itself (`Client::ping_message`).
    answers_pings: AtomicBool,
    pad: AtomicBool,
    /// The page lays the still screen's exact pixels over its video (`_still,1`).
    still: AtomicBool,
    /// Whether the page sent `_frag,1` and joins `0x09` pieces back together.
    frag: AtomicBool,
    /// Whether this connection receives frame-attached seamless chop masks (`FRAME_CHOP`).
    chop: AtomicBool,
    /// Whether the page may lack the mask it was last sent.
    chop_lost: AtomicBool,
    /// The display's steered video rate in kbit/s, `None` at its ceiling, when the steer said,
    /// and the audio written by then with its rate since the tick before, in bytes a second
    /// (`Client::narrowed_path`).
    steered: Mutex<Option<Steered>>,
    /// The page said it renders the primary display ([`Client::renders_primary`]).
    primary: AtomicBool,
    /// The still screen's tiles waiting for room on the path (`WsService::run_still_tiles`).
    pub still_tiles: StillTiles,
    /// The pointer's images (`WsService::send_cursor_data`).
    pub cursor: CursorTurn,
    /// The answers of the pings written by `ping_behind_answered`, by counter, and when each
    /// went.
    pong_answers: Mutex<Vec<(u64, f64, PongAnswer)>>,
    /// The round trip of the ping the socket opened with, in milliseconds
    /// ([`Client::ping_opening`]).
    opening_rtt_ms: Mutex<Option<f64>>,
    /// The round trip of the last ping that went while the picture stood, in milliseconds
    /// ([`Client::resting_rtt_ms`]).
    resting_rtt_ms: Mutex<Option<f64>>,
    /// Whether that ping went.
    opening_ping: watch::Sender<bool>,
    tx: mpsc::UnboundedSender<Outgoing>,
    queued: AtomicUsize,
    closed: AtomicBool,
    /// Its token lost the role it connected with; see [`Client::revoke`].
    revoked: AtomicBool,
    aborted: AtomicBool,
    abort_tx: watch::Sender<bool>,
    close_code: Mutex<Option<u16>>,
    link: Box<dyn SocketLink>,
    heard_at: AtomicU64,
    liveness: Liveness,
    /// The ping clock the file transfers' uplink gauge reads over this socket.
    transfer_clock: OnceLock<Arc<UplinkClock>>,
    /// Audio frames let go because they went stale in the outbox.
    stale_audio: AtomicU64,
    /// The audio bytes the writer has handed the socket.
    audio_written: AtomicU64,
    /// Whether the page has said it takes raw PCM (`ws::audio`).
    takes_pcm: AtomicBool,
    /// The RED depth this socket's path takes (`ws::audio`).
    pub red: Mutex<RedShed>,
    /// What the path still holds of what the writer handed it, and the writer's wake for
    /// an ack that says more of it arrived.
    flight: Mutex<Flight>,
    flight_wake: Notify,
    /// The replies queued and not yet taken by the writer (`Client::reply`).
    replies: AtomicUsize,
    /// The watch on the oldest reply still unwritten (`Client::reply`).
    reply_watch: Mutex<Option<tokio::task::JoinHandle<()>>>,
    me: Weak<Client>,
}

/// A transfer gauge's ping, written behind everything written so far: the transfer's own
/// bytes go over another connection, and the queue they stand in is the path's, so the ping
/// does not wait with a bulk frame the writer holds back.
struct ClientPing(Weak<Client>);

impl SessionPing for ClientPing {
    fn ping(&self, payload: &[u8]) -> bool {
        let Some(client) = self.0.upgrade().filter(|c| !c.closed()) else {
            return false;
        };
        client.fire_ahead(Frame::Ping(Bytes::copy_from_slice(payload)))
    }

    fn stream_bytes(&self) -> Option<u64> {
        self.0
            .upgrade()
            .map(|client| client.flight.lock().written())
    }

    fn way_back(&self) -> Option<f64> {
        self.0
            .upgrade()
            .and_then(|client| client.flight.lock().way_back_holds(now()))
    }
}

impl Client {
    /// The mode this page's link is of ([`SocketLink::mode`]).
    pub fn mode(&self) -> &'static str {
        self.link.mode()
    }

    /// A client with its outbox and abort signal, which the connection's writer and reader
    /// tasks take.
    pub fn new(
        id: ClientId,
        remote: SocketAddr,
        perms: Perms,
        link: Box<dyn SocketLink>,
        liveness: Liveness,
    ) -> (
        Arc<Client>,
        mpsc::UnboundedReceiver<Outgoing>,
        watch::Receiver<bool>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (abort_tx, abort_rx) = watch::channel(false);
        let client = Arc::new_cyclic(|me| Client {
            id,
            remote,
            perms: RwLock::new(perms),
            uplink: Mutex::new(Uplink::default()),
            gz: AtomicBool::new(false),
            answers_pings: AtomicBool::new(false),
            pad: AtomicBool::new(false),
            still: AtomicBool::new(false),
            frag: AtomicBool::new(false),
            chop: AtomicBool::new(false),
            chop_lost: AtomicBool::new(false),
            steered: Mutex::new(None),
            primary: AtomicBool::new(false),
            still_tiles: StillTiles::default(),
            cursor: CursorTurn::default(),
            pong_answers: Mutex::new(Vec::new()),
            opening_rtt_ms: Mutex::new(None),
            resting_rtt_ms: Mutex::new(None),
            opening_ping: watch::Sender::new(false),
            stale_audio: AtomicU64::new(0),
            audio_written: AtomicU64::new(0),
            takes_pcm: AtomicBool::new(false),
            red: Mutex::new(RedShed::default()),
            flight: Mutex::new(Flight::default()),
            flight_wake: Notify::new(),
            tx,
            queued: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            abort_tx,
            close_code: Mutex::new(None),
            link,
            heard_at: AtomicU64::new(now().to_bits()),
            liveness,
            transfer_clock: OnceLock::new(),
            replies: AtomicUsize::new(0),
            reply_watch: Mutex::new(None),
            me: me.clone(),
        });
        (client, rx, abort_rx)
    }

    pub fn perms(&self) -> Perms {
        self.perms.read().clone()
    }

    pub fn set_perms(&self, perms: Perms) {
        *self.perms.write() = perms;
    }

    pub fn role(&self) -> String {
        self.perms.read().role.clone()
    }

    pub fn is_viewer(&self) -> bool {
        self.perms.read().is_viewer()
    }

    /// Whether the page said it renders the primary display, as its first `SETTINGS` for it does.
    pub fn renders_primary(&self) -> bool {
        self.primary.load(Ordering::Relaxed)
    }

    pub fn set_renders_primary(&self) {
        self.primary.store(true, Ordering::Relaxed);
    }

    pub fn token(&self) -> Option<String> {
        self.perms.read().token.clone()
    }

    /// Whether the client sent `_gz,1` and takes `0x05` frames.
    pub fn gz(&self) -> bool {
        self.gz.load(Ordering::Relaxed)
    }

    pub fn set_gz(&self) {
        self.gz.store(true, Ordering::Relaxed);
    }

    /// Take the page's word that it answers pings itself, which leaves nothing of what another
    /// answered in the ping clock; whether it is the first time it says so.
    pub fn set_answers_pings(&self) -> bool {
        let first = !self.answers_pings.swap(true, Ordering::Relaxed);
        if first {
            self.uplink.lock().answered_anew();
        }
        first
    }

    /// The message a frame leaves as, none for a flush: a clock's ping as the text `_ping,<n>`
    /// where the page answers those. A proxy that ends the WebSocket answers a protocol ping
    /// itself, and the clocks would read the way to that proxy as the page's.
    fn ping_message(&self, frame: Frame) -> Option<Message> {
        if let Frame::Ping(payload) = &frame
            && self.answers_pings.load(Ordering::Relaxed)
            && let Ok(counter) = <[u8; 8]>::try_from(payload.as_ref())
        {
            let ping = format!("_ping,{}", u64::from_be_bytes(counter));
            return Some(Message::text(ping));
        }
        frame.into_message()
    }

    /// Whether the page sent `_pad,1` and drops `0x07` padding unread.
    pub fn pad(&self) -> bool {
        self.pad.load(Ordering::Relaxed)
    }

    pub fn set_pad(&self) {
        self.pad.store(true, Ordering::Relaxed);
    }

    /// Whether the page sent `_frag,1` and joins `0x09` pieces back into their message.
    pub fn frag(&self) -> bool {
        self.frag.load(Ordering::Relaxed)
    }

    pub fn set_frag(&self) {
        self.frag.store(true, Ordering::Relaxed);
    }

    pub fn still(&self) -> bool {
        self.still.load(Ordering::Relaxed)
    }

    /// Mark the page as laying still tiles over its video; whether it was not already.
    pub fn set_still(&self) -> bool {
        !self.still.swap(true, Ordering::Relaxed)
    }

    /// Whether this connection receives frame-attached seamless chop masks. One that is revoked
    /// receives none, however long its close takes.
    pub fn wants_chop(&self) -> bool {
        self.chop.load(Ordering::Relaxed) && !self.revoked()
    }

    /// Has the next frame bring its mask though it is the one last sent, which may have gone with
    /// a frame that was lost.
    pub fn lose_chop(&self) {
        self.chop_lost.store(true, Ordering::Relaxed);
    }

    /// Whether [`Self::lose_chop`] was called since this was last asked.
    pub fn take_chop_lost(&self) -> bool {
        self.chop_lost.swap(false, Ordering::Relaxed)
    }

    /// Enables or disables frame-attached seamless chop masks on this connection.
    pub fn set_chop(&self, on: bool) {
        self.lose_chop();
        self.chop.store(on, Ordering::Relaxed);
    }

    /// The page sent something (pings and pongs are the browser's own).
    pub fn heard(&self) {
        self.heard_at.store(now().to_bits(), Ordering::Relaxed);
    }

    /// When the page last sent anything.
    pub fn heard_at(&self) -> f64 {
        f64::from_bits(self.heard_at.load(Ordering::Relaxed))
    }

    /// Drop everything the page sends from here on. Its close frame waits behind what is queued,
    /// and a page may leave it unanswered; neither keeps the page's access open.
    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }

    /// Whether the page's messages are dropped.
    pub fn revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    /// Whether the socket is closed, closing, or aborted.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed) || self.aborted.load(Ordering::Relaxed)
    }

    /// Whether the socket was aborted for a dead peer.
    pub fn aborted(&self) -> bool {
        self.aborted.load(Ordering::Relaxed)
    }

    /// The reader saw the socket end with `code` (1006 for a cut with no close frame).
    pub fn set_closed(&self, code: Option<u16>) {
        self.closed.store(true, Ordering::Relaxed);
        *self.close_code.lock() = code;
    }

    pub fn close_code(&self) -> Option<u16> {
        *self.close_code.lock()
    }

    /// When a cut peer left: now, or as its link says.
    pub fn cut_at(&self) -> f64 {
        self.link.cut_at().unwrap_or_else(now)
    }

    /// Bytes this socket still owes the network: what waits in the outbox and what the kernel
    /// accepted but has not sent. The outbox alone would read empty while the kernel buffer
    /// absorbs megabytes.
    pub fn write_backlog(&self) -> Option<i64> {
        let queued = self.queued.load(Ordering::Relaxed) as i64;
        Some(queued + self.link.unsent_bytes().unwrap_or(0))
    }

    /// A count that grows while the peer takes what was written: the bytes it acknowledged
    /// where the kernel reports them, else the write backlog negated, so a backlog that
    /// shrinks reads as growth; `None` when nothing can say.
    pub fn peer_progress(&self) -> Option<i64> {
        if let Some(acked) = self.link.bytes_acked() {
            return Some(acked);
        }
        self.write_backlog().map(|b| -b)
    }

    fn enqueue(
        &self,
        frame: Frame,
        done: Option<oneshot::Sender<Result<(), SendError>>>,
    ) -> Result<(), SendError> {
        self.enqueue_until(frame, done, None)
    }

    fn enqueue_until(
        &self,
        frame: Frame,
        done: Option<oneshot::Sender<Result<(), SendError>>>,
        stale_at: Option<f64>,
    ) -> Result<(), SendError> {
        self.enqueue_as(frame, done, stale_at, None)
    }

    fn enqueue_as(
        &self,
        frame: Frame,
        done: Option<oneshot::Sender<Result<(), SendError>>>,
        stale_at: Option<f64>,
        bulk: Option<Waiting>,
    ) -> Result<(), SendError> {
        if self.closed() {
            return Err(SendError::Closed);
        }
        self.queued.fetch_add(frame.len(), Ordering::Relaxed);
        let len = frame.len();
        self.tx
            .send(Outgoing {
                frame,
                done,
                stale_at,
                bulk,
                path_ping: false,
                reply: false,
            })
            .map_err(|_| {
                self.queued.fetch_sub(len, Ordering::Relaxed);
                SendError::Closed
            })
    }

    /// Queue a frame without waiting for it.
    pub fn fire(&self, frame: Frame) {
        let _ = self.enqueue(frame, None);
    }

    /// `fire` for a ping that asks only whether the peer is there, or how long its path
    /// takes right now, and says nothing of what was queued before it: it goes ahead of a
    /// bulk frame the writer holds. Whether it was queued.
    pub fn fire_ahead(&self, frame: Frame) -> bool {
        if self.closed() {
            return false;
        }
        let len = frame.len();
        self.queued.fetch_add(len, Ordering::Relaxed);
        let queued = self.tx.send(Outgoing {
            frame,
            done: None,
            stale_at: None,
            bulk: None,
            path_ping: true,
            reply: false,
        });
        if queued.is_err() {
            self.queued.fetch_sub(len, Ordering::Relaxed);
        }
        queued.is_ok()
    }

    /// Send one frame, waiting as long as the socket keeps draining; a peer that takes nothing
    /// for `SEND_STALL_SECONDS` is dead and the socket is aborted (`what` names the sender in
    /// the log line that drops it).
    pub async fn send_live(&self, frame: Frame, what: &str) -> Result<(), SendError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.enqueue(frame, Some(done_tx))?;
        self.watch_send(done_rx, what).await
    }

    /// `send_live` for a bulk frame (video, padding), `waiting` saying whether more of them
    /// wait behind it with the caller: the writer holds it while the path is late and still
    /// delivering what it was handed (`ws::flight`), so the caller's frames wait with the
    /// caller instead of in the path. A ping is written right behind the frame when
    /// `ping_behind`: its pong says when the whole of that frame reached the peer, which a
    /// ping ahead of it would not.
    pub async fn send_bulk(
        &self,
        frame: Frame,
        what: &str,
        ping_behind: bool,
        waiting: &Waiting,
    ) -> Result<(), SendError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.enqueue_as(frame, Some(done_tx), None, Some(waiting.clone()))?;
        if ping_behind {
            self.ping_behind();
        }
        self.watch_send(done_rx, what).await
    }

    /// Queue one frame now and return the wait for it, watched as `send_live` watches: a
    /// fan-out that enqueues every client's chunk before awaiting any keeps each socket's
    /// chunks in order while a slow socket holds only its own.
    pub fn send_live_later(
        self: &Arc<Self>,
        frame: Frame,
        what: &'static str,
    ) -> Result<impl std::future::Future<Output = Result<(), SendError>> + Send + 'static, SendError>
    {
        let (done_tx, done_rx) = oneshot::channel();
        self.enqueue(frame, Some(done_tx))?;
        let client = self.clone();
        Ok(async move { client.watch_send(done_rx, what).await })
    }

    /// `send_live_later` for an audio frame, which goes stale `AUDIO_STALE_SECONDS` after it
    /// is queued: audio that late is worth less than the gap it would fill, so a socket whose
    /// path backed up skips it and goes on with live audio rather than play a backlog out late.
    pub fn send_audio_later(
        self: &Arc<Self>,
        frame: Frame,
    ) -> Result<impl std::future::Future<Output = Result<(), SendError>> + Send + 'static, SendError>
    {
        let (done_tx, done_rx) = oneshot::channel();
        self.enqueue_until(frame, Some(done_tx), Some(now() + AUDIO_STALE_SECONDS))?;
        let client = self.clone();
        Ok(async move { client.watch_send(done_rx, "Audio").await })
    }

    /// Audio frames this socket let go because they went stale in its outbox.
    pub fn stale_audio(&self) -> u64 {
        self.stale_audio.load(Ordering::Relaxed)
    }

    /// The audio bytes the writer has handed this socket.
    pub fn audio_written(&self) -> u64 {
        self.audio_written.load(Ordering::Relaxed)
    }

    /// Whether the page has said it takes raw PCM.
    pub fn takes_pcm(&self) -> bool {
        self.takes_pcm.load(Ordering::Relaxed)
    }

    /// The page's word on raw PCM.
    pub fn set_takes_pcm(&self, takes: bool) {
        self.takes_pcm.store(takes, Ordering::Relaxed);
    }

    /// The RED depth this socket's audio is re-framed to now, `None` for the capture's own.
    pub fn red_depth(&self) -> Option<usize> {
        self.red.lock().depth_at(now())
    }

    /// Whether the writer paces this socket's bulk frames to what its late path delivers, a
    /// stream that has stopped being paced no more.
    pub fn paced(&self) -> bool {
        self.flight.lock().paced_at(now())
    }

    /// Whether padding waits for the page to count more of what opens its path
    /// (`Flight::opening_holds_padding`).
    pub fn opening_holds_padding(&self) -> bool {
        self.flight.lock().opening_holds_padding(now())
    }

    /// `paced`, or was within `span` seconds: what a check that runs every `span` reads.
    pub fn paced_within(&self, span: f64) -> bool {
        self.flight.lock().paced_within(now(), span)
    }

    /// What the writer's gauge reads its paced path delivering, in bits a second
    /// (`Flight::paced_rate`); `None` on a path that is not paced.
    pub fn paced_bps(&self) -> Option<f64> {
        self.flight.lock().paced_rate(now()).map(|rate| rate * 8.0)
    }

    /// Whether a lost segment holds up its own message alone ([`SocketLink::sends_apart`]).
    pub fn sends_apart(&self) -> bool {
        self.link.sends_apart()
    }

    /// What the link knows of its path ([`SocketLink::path_known`]).
    pub fn path_known(&self) -> PathKnown {
        self.link.path_known()
    }

    /// What the kernel measured of the link's round trip ([`SocketLink::round_trip`]).
    pub fn round_trip(&self) -> Option<RoundTrip> {
        self.link.round_trip()
    }

    /// The steer of the display this page owns holds its video at `kbps`, or at its ceiling
    /// (`None`), as of its tick at `at`.
    pub fn set_steered(&self, kbps: Option<f64>, at: f64) {
        let audio = self.audio_written();
        let mut steered = self.steered.lock();
        let audio_rate = steered
            .filter(|before| at > before.at)
            .map_or(0.0, |before| {
                audio.saturating_sub(before.audio) as f64 / (at - before.at)
            });
        *steered = Some(Steered {
            kbps,
            at,
            audio,
            audio_rate,
        });
    }

    /// The display this page owns is not steered: the gauge's pacing alone narrows its path.
    pub fn clear_steered(&self) {
        *self.steered.lock() = None;
    }

    /// What a narrowed path delivers a second at `now`, in bytes: what the writer's gauge read
    /// it delivering while paced (`Flight::narrow_rate`), else of late (`Flight::rate`), and
    /// no less than the rate the steer holds the video at with the audio written beside it,
    /// which climbs on the steer's own probes as the path widens again where the gauge's
    /// reading of the narrow path lags. `None` once the steer holds the video at its ceiling
    /// (`set_steered`, within `PIECE_STEERED_S`): a path that is not narrowed, whatever the
    /// gauge still paces. With no steer to say, the gauge's pacing alone.
    fn narrowed_path(&self, now: f64) -> Option<f64> {
        let told = self
            .steered
            .lock()
            .filter(|told| now - told.at <= PIECE_STEERED_S);
        let flight = self.flight.lock();
        match told {
            None => flight.narrow_rate(now),
            Some(Steered { kbps: None, .. }) => None,
            Some(Steered {
                kbps: Some(kbps),
                audio_rate,
                ..
            }) => {
                let steered = kbps.max(0.0) * 1000.0 / 8.0 + audio_rate;
                let read = flight.narrow_rate(now).or_else(|| flight.rate(now));
                Some(read.map_or(steered, |read| read.max(steered))).filter(|rate| *rate > 0.0)
            }
        }
    }

    /// Whether a path the gauge paces shows its queue drained (`Flight::queue_standing`): a
    /// narrowed link that widened again, within a round trip of its widening. Its frames go
    /// whole for the gauge and the steer to read what it carries, where pieces at the pace
    /// they were cut for would only show that pace again.
    fn path_drained(&self) -> bool {
        let flight = self.flight.lock();
        flight.paced() && !flight.queue_standing(now())
    }

    /// What the pieces toward a narrowed path are paced from, in bytes a second: its reading
    /// (`narrowed_path`), or the newest rate the paced path delivered at where higher
    /// (`Flight::newest_paced_rate`), so pieces that crossed as fast as they went raise the
    /// next pace by the probe step at once (`Pieces::pace`), with every stamp, and a path that
    /// widens again is found within a few of them.
    fn probed_path(&self, now: f64) -> Option<f64> {
        let narrow = self.narrowed_path(now)?;
        let newest = self.flight.lock().newest_paced_rate(now);
        Some(newest.map_or(narrow, |newest| newest.max(narrow)))
    }

    /// What the writer's gauge reads a path it paces delivering in all, in bits a second
    /// (`Flight::narrow_rate`); `None` while it does not pace.
    pub fn narrow_bps(&self) -> Option<f64> {
        self.flight.lock().narrow_rate(now()).map(|rate| rate * 8.0)
    }

    /// What the sender of this socket's video asks before it hands a frame of `len` bytes
    /// over (`Flight::bulk_pacing`): whether the writer paced the path within `span` seconds,
    /// whether the path has room for the frame now, how long the frame takes to cross at the
    /// rate the path delivers, whether the writer sends a frame behind what is in flight, and
    /// the last frame
    /// the page counted.
    pub fn bulk_pacing(&self, span: f64, len: usize) -> BulkPacing {
        self.flight.lock().bulk_pacing(now(), span, len)
    }

    /// Whether a bulk frame of `len` bytes handed over in `lead` seconds, behind what this socket
    /// still owes and `queued` bytes more, finds room on its path (`Flight::clears_after`).
    pub fn clears_after(&self, len: usize, queued: usize, lead: f64) -> bool {
        let owed = self.write_backlog().unwrap_or(0).max(0) as usize;
        self.flight
            .lock()
            .clears_after(now(), len, queued + owed, lead)
    }

    /// The path paced at `rate` bytes a second.
    #[cfg(test)]
    pub fn pace_for_test(&self, rate: f64) {
        self.flight.lock().pace_at(rate, now());
    }

    /// Wait for a queued frame while the peer keeps taking bytes.
    async fn watch_send(
        &self,
        mut done_rx: oneshot::Receiver<Result<(), SendError>>,
        what: &str,
    ) -> Result<(), SendError> {
        let probe = Duration::from_secs_f64(self.liveness.probe_s);
        let mut mark: Option<i64> = None;
        let mut since: Option<f64> = None;
        loop {
            match tokio::time::timeout(probe, &mut done_rx).await {
                Ok(Ok(result)) => return result,
                Ok(Err(_)) => return Err(SendError::Closed),
                Err(_) => {}
            }
            let progress = self.peer_progress();
            let at = now();
            let moved = match (progress, mark) {
                (Some(p), Some(m)) => p > m,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if since.is_none() || moved {
                mark = progress;
                since = Some(at);
            } else if at - since.unwrap_or(at) >= self.liveness.stall_s {
                warn!(target: "ws", "{what} send stalled past {:.0}s with nothing taken by the client; dropping it.",
                    self.liveness.stall_s);
                self.abort();
                return Err(SendError::Stalled);
            }
        }
    }

    /// Queue a reply to what the peer sent, without waiting for it: the reader that runs
    /// the peer's messages never waits on its own peer reading, so its input and the heartbeat
    /// go on while a frame ahead of the reply stands in the path. The writer takes a reply past
    /// a bulk frame it holds, as it takes a frame a sender awaits. One reply at a time is
    /// watched as `send_live` watches, which aborts a socket the peer stopped reading; a reply
    /// queued while another is watched is covered by that watch, since the stall it detects is
    /// the socket's, not the frame's. A peer that reads, but slower than it asks, would grow the
    /// outbox without end where the awaited reply held its reading back: past
    /// `MAX_UNWRITTEN_REPLIES` the socket is aborted.
    pub fn reply(&self, frame: Frame) {
        if self.closed() {
            return;
        }
        if self.replies.fetch_add(1, Ordering::Relaxed) >= MAX_UNWRITTEN_REPLIES {
            warn!(target: "ws", "Client {} left {MAX_UNWRITTEN_REPLIES} replies unread; dropping it.", self.remote);
            self.abort();
            return;
        }
        let mut watch = self.reply_watch.lock();
        let watched = watch
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished);
        let (done, done_rx) = if watched {
            let (done_tx, done_rx) = oneshot::channel();
            (Some(done_tx), Some(done_rx))
        } else {
            (None, None)
        };
        let len = frame.len();
        self.queued.fetch_add(len, Ordering::Relaxed);
        let queued = self.tx.send(Outgoing {
            frame,
            done,
            stale_at: None,
            bulk: None,
            path_ping: false,
            reply: true,
        });
        if queued.is_err() {
            self.queued.fetch_sub(len, Ordering::Relaxed);
            self.replies.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        if let (Some(done_rx), Some(me)) = (done_rx, self.me.upgrade()) {
            *watch = Some(tokio::spawn(async move {
                let _ = me.watch_send(done_rx, "Reply").await;
            }));
        }
    }

    /// Count the answer to a ping of the page's, which the socket queues by itself, as a reply:
    /// a peer that pings and reads none of the answers would grow that queue without end.
    pub fn answered_ping(&self) {
        self.reply(Frame::Flush);
    }

    /// Send one frame, waiting unbounded for the socket to take it.
    pub async fn send(&self, frame: Frame) -> Result<(), SendError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.enqueue(frame, Some(done_tx))?;
        done_rx.await.unwrap_or(Err(SendError::Closed))
    }

    /// Send one frame within `seconds`; a socket that does not take it by then is closed in
    /// the background rather than waited on (the superseded page most likely frozen).
    pub async fn send_bounded(&self, frame: Frame, seconds: f64) -> Result<(), SendError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.enqueue(frame, Some(done_tx))?;
        match tokio::time::timeout(Duration::from_secs_f64(seconds), done_rx).await {
            Ok(result) => result.unwrap_or(Err(SendError::Closed)),
            Err(_) => {
                self.close_abandoned();
                Err(SendError::Timeout)
            }
        }
    }

    /// Send a text frame, watched or not.
    pub async fn send_text(&self, text: &str, watched: bool) -> Result<(), SendError> {
        if watched {
            self.send_live(Frame::text(text), "Control message").await
        } else {
            self.send(Frame::text(text)).await
        }
    }

    /// Drop a dead socket at once: every send waiting on it fails as a lost connection.
    pub fn abort(&self) {
        if !self.aborted.swap(true, Ordering::Relaxed) {
            let _ = self.abort_tx.send(true);
        }
    }

    /// Close a dropped socket in the background: a close can itself block on the paused
    /// transport that stalled the send, so it never runs inline on a broadcast path.
    pub fn close_abandoned(&self) {
        self.abort();
    }

    /// Ask the socket to close with `code` and `reason`, bounded like every control send;
    /// the reader ends the connection when the peer's close frame comes back or the socket
    /// drops.
    pub async fn close(&self, code: u16, reason: &str) {
        if self.closed() {
            return;
        }
        self.closed.store(true, Ordering::Relaxed);
        *self.close_code.lock() = Some(code);
        let (done_tx, done_rx) = oneshot::channel();
        self.queued.fetch_add(reason.len() + 2, Ordering::Relaxed);
        if self
            .tx
            .send(Outgoing {
                frame: Frame::Close {
                    code,
                    reason: reason.to_string(),
                },
                done: Some(done_tx),
                stale_at: None,
                bulk: None,
                path_ping: false,
                reply: false,
            })
            .is_err()
        {
            return;
        }
        if tokio::time::timeout(Duration::from_secs_f64(BOUNDED_SEND_SECONDS), done_rx)
            .await
            .is_err()
        {
            self.abort();
        }
    }

    /// Ping behind everything written so far; the pong says all of that reached the peer.
    /// The ping's counter, which `ping_outstanding` reads back. Behind a bulk frame the
    /// writer holds too: its pong moves the clock's `answered`, which the link reads as
    /// everything handed to the writer before the ping having arrived (a key frame's
    /// crossing, the gate's held path), and a frame held has not. Its round trip then holds
    /// the hold, which says what it should: what was sent before it is not there yet.
    pub fn ping_behind(&self) -> u64 {
        let sent = now();
        let payload = self.uplink.lock().ping_behind(sent);
        self.write_ping(payload, sent, None)
    }

    /// `ping_behind`, with `answer` called with the round trip of its pong or of the first one
    /// after it: a page that stalled may answer the newest ping alone, and the clock forgets
    /// the oldest of many (`uplink::PENDING_MAX`), while the socket's order says the later pong
    /// all the same.
    pub fn ping_behind_answered(&self, answer: PongAnswer) -> u64 {
        let sent = now();
        let payload = self.uplink.lock().ping_behind(sent);
        self.write_ping(payload, sent, Some(answer))
    }

    /// `ping_behind_answered` with a ping the uplink's clock does not count (`ping_apart`): one
    /// that stands in a queue on the way back tells the relay nothing of the path its frames
    /// take, and must not have it leave them out (`VideoRelay::lag`).
    pub fn ping_apart_answered(&self, answer: PongAnswer) {
        let payload = self.uplink.lock().ping_apart();
        self.write_ping(payload, now(), Some(answer));
    }

    /// The answer stands before the ping goes, which a near page answers at once.
    fn write_ping(&self, payload: Vec<u8>, sent: f64, answer: Option<PongAnswer>) -> u64 {
        let counter = u64::from_be_bytes(payload[..8].try_into().unwrap_or([0; 8]));
        if let Some(answer) = answer {
            self.pong_answers.lock().push((counter, sent, answer));
        }
        self.fire(Frame::Ping(Bytes::from(payload)));
        counter
    }

    /// Ping the page as its handshake starts, whose round trip (`opening_rtt_ms`) is then the
    /// path's own: no video has crossed it yet, where the first acked frames have stood in
    /// whatever queue the stream opened with. `answered` is called as its pong is read.
    pub fn ping_opening(&self, answered: impl FnOnce(&Client) + Send + 'static) {
        let me = self.me.clone();
        let by_page = self.answers_pings.load(Ordering::Relaxed);
        *self.opening_rtt_ms.lock() = None;
        self.ping_behind_answered(Box::new(move |rtt_s| {
            // A socket's own answer is no page's, once the page said it answers itself.
            if let Some(client) = me.upgrade()
                && client.answers_pings.load(Ordering::Relaxed) == by_page
            {
                client.opening_rtt_ms.lock().get_or_insert(rtt_s * 1_000.0);
                answered(&client);
            }
        }));
        self.opening_ping.send_replace(true);
    }

    /// Resolve once the socket's opening ping went.
    pub async fn opening_ping_went(&self) {
        // The sender is this client's own, so the wait ends in the ping alone.
        let _ = self.opening_ping.subscribe().wait_for(|went| *went).await;
    }

    /// The round trip of the socket's opening ping in milliseconds, `None` until its pong.
    pub fn opening_rtt_ms(&self) -> Option<f64> {
        *self.opening_rtt_ms.lock()
    }

    /// The round trip in milliseconds of the ping before, and another ping, for the figures of a
    /// picture that stands: no frame is acked then, and the last ones may have stood in a queue
    /// that is long gone. `None` until the first is answered.
    pub fn resting_rtt_ms(&self) -> Option<f64> {
        let last = *self.resting_rtt_ms.lock();
        let me = self.me.clone();
        self.ping_apart_answered(Box::new(move |rtt_s| {
            if let Some(client) = me.upgrade() {
                *client.resting_rtt_ms.lock() = Some(rtt_s * 1_000.0);
            }
        }));
        last
    }

    /// Forget that round trip: the picture moves, and its frames tell their own.
    pub fn forget_resting(&self) {
        *self.resting_rtt_ms.lock() = None;
    }

    /// The page's own clock, in milliseconds, as it sent the ack just read, and what the ack
    /// says of the stream (`Flight::note_stamp`): how long its way back held that ack, in
    /// seconds.
    pub fn note_stamp(&self, sent_ms: f64, said: Said) -> f64 {
        let (passed, kept_up, back) = {
            let mut flight = self.flight.lock();
            let was = flight.paced();
            (
                flight.note_stamp(sent_ms / 1000.0, said, now()),
                was && !flight.paced(),
                flight.way_back(now()),
            )
        };
        if kept_up {
            debug!(target: "ws", "Path of {} is a longer way round, not narrowed under its stream: its video is paced no more.", self.remote);
        }
        if passed {
            self.flight_wake.notify_one();
        }
        back
    }

    /// The page owns its display from here on, and its acks are read (`Flight::open`).
    pub fn open_flight(&self) {
        self.flight.lock().open();
    }

    /// Ping behind a video frame just written, while the path is being opened and no stamp has
    /// counted any of it: its pong counts what went before it for a page that has not acked yet,
    /// or never does (`Flight::arrived`).
    pub fn ping_opening_frame(&self) {
        let Some(through) = self.flight.lock().uncounted() else {
            return;
        };
        let me = self.me.clone();
        self.ping_apart_answered(Box::new(move |_| {
            if let Some(client) = me.upgrade() {
                client.flight.lock().arrived(through);
                client.flight_wake.notify_one();
            }
        }));
    }

    /// An ack of the page's carried no stamp (`Flight::stamps_nothing`).
    pub fn stamps_nothing(&self) {
        self.flight.lock().stamps_nothing();
        self.flight_wake.notify_one();
    }

    /// The ids of the display's frames start over (`Flight::renumbered`).
    pub fn renumbered(&self) {
        self.flight.lock().renumbered();
    }

    /// Whether an ack that counts `received` bytes names a frame of the numbering before the
    /// last (`Flight::names_an_earlier_frame`).
    pub fn names_an_earlier_frame(&self, received: u64) -> bool {
        self.flight.lock().names_an_earlier_frame(received)
    }

    /// How long its way back holds what the page sends, by its stamps: the least of the last
    /// few (`Flight::held_back`), which one ack read late or delayed on its own does not
    /// move.
    pub fn held_back(&self) -> f64 {
        self.flight.lock().held_back(now())
    }

    /// Resolve a received pong against the ping clocks: each ignores the other's payloads. The
    /// answers of its ping and of those before it are called with their round trips.
    pub fn note_pong(&self, payload: &[u8]) -> bool {
        if let Some(clock) = self.transfer_clock.get() {
            clock.note_pong(payload);
        }
        let at = now();
        let matched = self.uplink.lock().note_pong(payload, at);
        // The transfers' counters lie below every one of these (`uplink::COUNTER_BASE`).
        let counter = <[u8; 8]>::try_from(payload).map_or(0, u64::from_be_bytes);
        let answered: Vec<_> = {
            let mut answers = self.pong_answers.lock();
            answers.extract_if(.., |(c, ..)| *c <= counter).collect()
        };
        for (_, sent, answer) in answered {
            answer(at - sent);
        }
        matched
    }

    /// Keep the transfers' clock on this socket to the path's own floor while no transfer
    /// pings it (`UplinkClock::keep_floor`), on the reader's beat.
    pub fn keep_transfer_floor(&self) {
        self.uplink_clock().keep_floor();
    }

    /// The ping clock a file transfer's uplink gauge reads over this socket.
    pub fn uplink_clock(&self) -> Arc<UplinkClock> {
        self.transfer_clock
            .get_or_init(|| Arc::new(UplinkClock::new(Arc::new(ClientPing(self.me.clone())))))
            .clone()
    }

    /// One gauge sample over this socket's clock, pinging where due. The ping is the same
    /// clock's as `ping_behind`'s and waits behind a held bulk frame as that one does; the
    /// transfer it paces is slowed by the hold, on a path that is late.
    pub fn gauge_sample(&self, gauge: &mut Gauge) -> Option<bool> {
        let (ping, verdict) = {
            let mut uplink = self.uplink.lock();
            gauge.sample(&mut uplink, now())
        };
        if let Some(payload) = ping {
            self.fire(Frame::Ping(Bytes::from(payload)));
        }
        verdict
    }

    /// The round trip the ping clock last measured, in milliseconds.
    pub fn rtt_ms(&self) -> Option<f64> {
        self.uplink.lock().rtt_ms()
    }

    /// Whether a bulk frame may be written now (`Flight::clear`); `waiting` says whether more
    /// of them wait behind it with its sender, asked only of a paced path and between two
    /// lockings of the gauge, so the sender's own lock is never taken under it.
    fn bulk_clear(&self, waiting: &Waiting) -> bool {
        let paced = self.flight.lock().paced();
        let more = paced && waiting();
        let mut flight = self.flight.lock();
        let at = now();
        let was = flight.paced();
        // Behind another flow's queue a frame on its way for longer is not late.
        let late = FLIGHT_LATE_S + self.link.path_known().others_ms / 1_000.0;
        let clear = flight.clear(at, late, more);
        if flight.paced() != was {
            debug!(target: "ws", "Path of {} {}: {} KiB in flight, {:.0} kbit/s delivered, least round trip {:.0} ms, {:.0} ms allowed its unevenness.",
                self.remote,
                if was { "on time again" } else { "late, its video paced to what it delivers" },
                flight.in_flight() / 1024,
                flight.rate(at).map_or(0.0, |rate| rate * 8.0 / 1000.0),
                flight.floor().map_or(0.0, |floor| floor * 1000.0),
                flight.slack() * 1000.0);
        }
        clear
    }

    /// The writer's bookkeeping: a frame left the outbox.
    pub(crate) fn dequeued(&self, out: &Outgoing) {
        let len = out.frame.len();
        self.queued.fetch_sub(
            len.min(self.queued.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
        if out.reply {
            self.replies.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Whether `_gz,1` sockets and a text of this size take a `0x05` frame.
    pub fn takes_gzip(&self, text_len: usize) -> bool {
        self.gz() && text_len >= WS_GZIP_MIN_BYTES
    }
}

/// A video frame going out in `0x09` pieces (`PIECE_S`): what is left of it, the piece size and
/// the rate they are due at. The flight is told of the frame whole as it is cut, its header
/// bytes included, and its sender let go: the gauge, the relay and the steer read it as they
/// would a frame the socket took whole, its crossing included.
struct Pieces {
    data: Bytes,
    frame: Option<u16>,
    sent: usize,
    piece: usize,
    rate: f64,
    due: f64,
    began: f64,
    /// What the frame does to the page's audio, cut while the gauge paced the path: longer
    /// to cross it than `PIECE_NARROWED_S` (`PIECE_NARROWED`), or than `PIECE_STARVES_S`
    /// (`PIECE_STARVES` too). Every piece carries the marks.
    marks: u8,
}

impl Pieces {
    /// `out` cut into pieces, where it is a video frame toward a page that joins them and would
    /// hold a narrowed path past `PIECE_S` in one write; `None` to write it whole.
    fn cut(client: &Client, out: &Outgoing) -> Option<Pieces> {
        if out.bulk.is_none() || !client.frag() || client.link.sends_apart() {
            return None;
        }
        let Frame::Binary(data) = &out.frame else {
            return None;
        };
        if data.first() != Some(&OPCODE_VIDEO) {
            return None;
        }
        if client.path_drained() {
            return None;
        }
        let narrow = client.narrowed_path(now())?;
        let probed = client.probed_path(now()).unwrap_or(narrow);
        let piece = ((narrow * PIECE_S) as usize).max(PIECE_MIN_BYTES);
        // A frame the path, as it showed last, takes within a piece's time goes whole.
        (data.len() > piece && data.len() as f64 > probed * PIECE_S).then(|| {
            let rate = Pieces::pace(Some(probed), data.len());
            debug!(target: "ws", "Pieces to {}: frame {:?} of {} B in {} at {:.0} kB/s (the path {:.0} kB/s)",
                client.remote, frame_id(data), data.len(), data.len().div_ceil(piece), rate / 1000.0, narrow / 1000.0);
            Pieces {
                data: data.clone(),
                frame: frame_id(data),
                sent: 0,
                piece,
                rate,
                due: 0.0,
                began: now(),
                marks: Pieces::marks(client.flight.lock().paced(), data.len() as f64 / narrow),
            }
        })
    }

    /// The marks of a frame that takes `crossing` seconds to cross the narrowed path, the gauge
    /// pacing it (`paced`) or not.
    fn marks(paced: bool, crossing: f64) -> u8 {
        if !paced {
            0
        } else if crossing > PIECE_STARVES_S {
            PIECE_NARROWED | PIECE_STARVES
        } else if crossing > PIECE_NARROWED_S {
            PIECE_NARROWED
        } else {
            0
        }
    }

    /// What the pieces of a frame of `len` bytes go at, the narrowed path delivering `narrow`:
    /// that and the steer's probe step over it (`CongestionSteer::PROBE_STEP`), so a path
    /// that widens shows it delivers more and the reading climbs with it, and never so slow
    /// that the frame takes past `PIECE_TRAIN_S`. A path no longer narrowed takes the rest at
    /// once.
    fn pace(narrow: Option<f64>, len: usize) -> f64 {
        narrow.map_or(f64::INFINITY, |narrow| {
            (narrow * CongestionSteer::PROBE_STEP).max(len as f64 / PIECE_TRAIN_S)
        })
    }

    /// When the next piece is due at the latest: its share of `PIECE_TRAIN_S` from the first,
    /// however much audio went between them, so a frame's pieces end within it when the audio
    /// alone fills the pace.
    fn deadline(&self) -> f64 {
        let next = (self.sent + self.piece).min(self.data.len());
        self.began + PIECE_TRAIN_S * next as f64 / self.data.len() as f64
    }

    /// The bytes the page counts of the frame in pieces: its own and two of header each.
    fn counted(&self) -> usize {
        self.data.len() + 2 * self.data.len().div_ceil(self.piece)
    }

    /// The next piece's message, its length, and whether it completes the frame.
    fn next(&mut self) -> (Message, usize, bool) {
        let end = (self.sent + self.piece).min(self.data.len());
        let last = end == self.data.len();
        let mut piece = Vec::with_capacity(2 + end - self.sent);
        piece.push(OPCODE_PIECE);
        piece.push(
            if self.sent == 0 { PIECE_FIRST } else { 0 }
                | if last { PIECE_LAST } else { 0 }
                | self.marks,
        );
        piece.extend_from_slice(&self.data[self.sent..end]);
        self.sent = end;
        let len = piece.len();
        (Message::binary(Bytes::from(piece)), len, last)
    }
}

/// The frames a writer took off its outbox and has yet to write.
#[derive(Default)]
struct Lanes {
    audio: VecDeque<Outgoing>,
    rest: VecDeque<Outgoing>,
    /// Whether the last audio let go was the end of a sound, which the page is still to be told
    /// (`Lanes::next_audio`): it would take the silence for audio that comes late.
    ended: bool,
    /// The sender of a frame let go while another is being written, answered with that write: its
    /// watch (`Client::watch_send`) sees a peer that takes nothing, though every audio frame
    /// behind the write is let go before the watch runs out.
    watching: Option<oneshot::Sender<Result<(), SendError>>>,
}

impl Lanes {
    fn take(&mut self, out: Outgoing) {
        if out.stale_at.is_some() {
            self.audio.push_back(out);
        } else {
            self.rest.push_back(out);
        }
    }

    /// Let the audio go that went stale, the oldest first. Its senders hear that it is done, but
    /// for one of them `while_writing`.
    fn let_go(&mut self, client: &Client, while_writing: bool) {
        let at = now();
        let stale = |out: &Outgoing| out.stale_at.is_some_and(|stale_at| at > stale_at);
        while self.audio.front().is_some_and(stale)
            && let Some(out) = self.audio.pop_front()
        {
            client.dequeued(&out);
            self.ended = ends_sound(&out.frame);
            let dropped = client.stale_audio.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() {
                debug!(target: "ws", "{dropped} stale audio frames let go for {}", client.remote);
            }
            if while_writing && self.watching.is_none() {
                self.watching = out.done;
            } else if let Some(done) = out.done {
                let _ = done.send(Ok(()));
            }
        }
    }

    /// The audio that goes next: the word that a sound ended, where the audio that said so was
    /// let go, and the frames in their order.
    fn next_audio(&mut self, client: &Client) -> Option<Outgoing> {
        if std::mem::take(&mut self.ended) {
            let frame = Frame::Binary(Bytes::from_static(&[0x01, AUDIO_QUIET]));
            client.queued.fetch_add(frame.len(), Ordering::Relaxed);
            return Some(Outgoing {
                frame,
                done: None,
                stale_at: Some(f64::INFINITY),
                bulk: None,
                path_ping: false,
                reply: false,
            });
        }
        self.audio.pop_front()
    }

    /// Whether audio waits to be written.
    fn has_audio(&self) -> bool {
        self.ended || !self.audio.is_empty()
    }
}

/// Whether an audio frame is the last of its sound.
fn ends_sound(frame: &Frame) -> bool {
    matches!(frame, Frame::Binary(data) if matches!(data[..], [0x01, flags, ..] if flags & AUDIO_QUIET != 0))
}

/// Write one message, or without one what the socket has queued, or fail with the socket's end
/// or the abort. What is queued meanwhile is taken into `lanes`, where audio that goes stale is
/// let go: a peer that takes a long frame slowly, but takes it, leaves the audio behind it no
/// longer than any other.
async fn write_message<S>(
    sink: &mut S,
    abort: &mut watch::Receiver<bool>,
    client: &Client,
    message: Option<Message>,
    rx: &mut mpsc::UnboundedReceiver<Outgoing>,
    lanes: &mut Lanes,
) -> Result<(), SendError>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let write = async {
        match message {
            Some(message) => sink.send(message).await,
            None => sink.flush().await,
        }
    };
    tokio::pin!(write);
    let result = loop {
        tokio::select! {
            sent = &mut write => break sent.map_err(|e| {
                debug!(target: "ws", "Socket write to {} failed: {e}", client.remote);
                SendError::Closed
            }),
            Some(out) = rx.recv() => {
                lanes.take(out);
                lanes.let_go(client, true);
            }
            _ = abort.changed() => break Err(SendError::Closed),
        }
    };
    if let Some(done) = lanes.watching.take() {
        let _ = done.send(result);
    }
    result
}

/// The writer task of one socket: frames leave in outbox order, each sender told when its
/// frame was handed to the kernel, but for audio (the frames that go stale), which leaves
/// ahead of whatever else is waiting, in its own order: a key frame queued behind the path
/// does not hold the audio queued after it, as WebRTC's pacer sends audio ahead of video. Audio
/// that goes stale is let go at once, while a frame is being written too, so that what waits of
/// it is bounded by its time, whatever its coding and however slowly the peer reads.
/// A frame already being written stays whole. A bulk frame (video, padding) waits while a late
/// path delivers what it was handed (`ws::flight`), and what is queued behind it waits with
/// it, as behind a frame the kernel is slow to take; audio goes on meanwhile, and so does a
/// transfer's ping. The wait ends as well with a frame a sender awaits or a reply
/// (`Client::reply`) queued behind it, and after `FLIGHT_HOLD_MAX_S`. On a narrowed path a
/// video frame toward a page that joins pieces goes out in `0x09` pieces of `PIECE_S` (`Pieces`),
/// what is not a bulk frame written between them, and the frames behind it waiting for its
/// last. Ends when the connection is aborted, the sink fails, or the client is dropped.
pub async fn run_writer<S>(
    client: Arc<Client>,
    mut rx: mpsc::UnboundedReceiver<Outgoing>,
    mut abort: watch::Receiver<bool>,
    mut sink: S,
) where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let mut lanes = Lanes::default();
    // Since when the bulk frame at the head of the rest has been held back.
    let mut held_since: Option<f64> = None;
    // The video frame going out in pieces, whose rest waits behind its last.
    let mut pieces: Option<Pieces> = None;
    loop {
        while let Ok(out) = rx.try_recv() {
            lanes.take(out);
        }
        lanes.let_go(&client, false);
        // Audio goes between pieces, and so does what is neither audio nor a bulk frame: a
        // reply, a control message, a send that is waited on.
        if let Some(cut) = pieces.as_mut()
            && !lanes.has_audio()
            && lanes.rest.front().is_none_or(|out| out.bulk.is_some())
        {
            let wait = cut.due - now();
            if wait > 0.0 {
                tokio::select! {
                    out = rx.recv() => match out {
                        Some(out) => lanes.take(out),
                        None => break,
                    },
                    changed = abort.changed() => {
                        if changed.is_err() || *abort.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {}
                }
                continue;
            }
            let (message, len, last) = cut.next();
            if write_message(
                &mut sink,
                &mut abort,
                &client,
                Some(message),
                &mut rx,
                &mut lanes,
            )
            .await
            .is_err()
            {
                break;
            }
            // A path that drained takes the rest at once.
            cut.rate = if client.path_drained() {
                f64::INFINITY
            } else {
                Pieces::pace(client.probed_path(now()), cut.data.len())
            };
            cut.due = (now() + len as f64 / cut.rate).min(cut.deadline());
            if last {
                client.flight.lock().piece_done(now());
                debug!(target: "ws", "Pieces to {}: frame {:?} written in {:.2} s, at {:.0} kB/s last",
                    client.remote, cut.frame, now() - cut.began, cut.rate / 1000.0);
                pieces = None;
            }
            continue;
        }
        // A bulk frame at the head of the rest waits for a late path, and what is queued
        // behind it with it, but never a frame a sender awaits or a reply (a bounded send
        // would run out of time, and a reply answers what the page waits on), and never
        // longer than `FLIGHT_HOLD_MAX_S`.
        let held = lanes
            .rest
            .front()
            .and_then(|out| out.bulk.as_ref())
            .is_some_and(|waiting| !client.bulk_clear(waiting) || !client.link.takes_bulk())
            && !lanes
                .rest
                .iter()
                .skip(1)
                .any(|out| out.bulk.is_none() && (out.done.is_some() || out.reply))
            && now() - *held_since.get_or_insert_with(now) < FLIGHT_HOLD_MAX_S;
        let next = lanes.next_audio(&client).or_else(|| {
            if held {
                // A transfer's ping reads the path, not this wait.
                let ahead = lanes.rest.iter().position(|out| out.path_ping);
                ahead.and_then(|index| lanes.rest.remove(index))
            } else {
                // The frame at the head goes: the next one's wait is its own. (Audio taken
                // ahead of a frame whose wait just ran out leaves that frame its count.)
                held_since = None;
                lanes.rest.pop_front()
            }
        });
        let Some(out) = next else {
            tokio::select! {
                out = rx.recv() => match out {
                    Some(out) => lanes.take(out),
                    None => break,
                },
                changed = abort.changed() => {
                    if changed.is_err() || *abort.borrow() {
                        break;
                    }
                }
                // An ack says more arrived; the tick ends a wait that ran too long.
                _ = client.flight_wake.notified(), if held => {}
                () = client.link.bulk_taken(), if held => {}
                _ = tokio::time::sleep(FLIGHT_HELD_TICK), if held => {}
            }
            continue;
        };
        client.dequeued(&out);
        if pieces.is_none()
            && let Some(cut) = Pieces::cut(&client, &out)
        {
            {
                let mut flight = client.flight.lock();
                if opens_stream(&cut.data) {
                    flight.opened(cut.counted());
                }
                flight.wrote(
                    cut.counted(),
                    now(),
                    true,
                    cut.frame,
                    key_frame(&cut.data),
                    false,
                );
                flight.pieces_begun();
            }
            if let Some(done) = out.done {
                let _ = done.send(Ok(()));
            }
            pieces = Some(cut);
            continue;
        }
        let bulk = out.bulk.is_some();
        // What the page counts of it: the bytes of a binary message, and the frame it will
        // name once it has it.
        let (len, frame, key, opens) = match &out.frame {
            Frame::Binary(data) => (
                data.len(),
                frame_id(data).filter(|_| bulk),
                bulk && key_frame(data),
                bulk && opens_stream(data),
            ),
            _ => (0, None, false, false),
        };
        // Sent apart, what is not a bulk frame may be lost, and the page leaves it uncounted.
        let counted = if bulk || !client.link.sends_apart() {
            len
        } else {
            0
        };
        if pieces.is_some() && counted != 0 {
            client.flight.lock().interleaved(counted);
        }
        let began = now();
        let message = client.ping_message(out.frame);
        let result =
            write_message(&mut sink, &mut abort, &client, message, &mut rx, &mut lanes).await;
        if result.is_ok() {
            if out.stale_at.is_some() {
                client
                    .audio_written
                    .fetch_add(len as u64, Ordering::Relaxed);
            }
            let at = now();
            // What goes between two pieces crosses the path ahead of the next.
            if let Some(cut) = pieces.as_mut() {
                cut.due = (cut.due + counted as f64 / cut.rate)
                    .min(at + PIECE_S)
                    .min(cut.deadline());
            }
            let waited = at - began > FLIGHT_WRITE_WAIT_S;
            let mut flight = client.flight.lock();
            if opens {
                flight.opened(counted);
            }
            flight.wrote(counted, at, bulk, frame, key, waited);
        }
        let failed = result.is_err();
        if let Some(done) = out.done {
            let _ = done.send(result);
        }
        if failed {
            break;
        }
    }
    client.closed.store(true, Ordering::Relaxed);
    rx.close();
    let mut left = lanes.audio;
    left.extend(lanes.rest);
    while let Some(out) = left.pop_front().or_else(|| rx.try_recv().ok()) {
        client.dequeued(&out);
        if let Some(done) = out.done {
            let _ = done.send(Err(SendError::Closed));
        }
    }
    // The close waits for the peer's own, which it may never send.
    let _ = tokio::time::timeout(Duration::from_secs_f64(SEND_STALL_SECONDS), sink.close()).await;
}

/// Send one text to one client: gzipped
/// for a gzip-capable socket at or over `WS_GZIP_MIN_BYTES`, watched or not. `Err` means the
/// client is gone or dead and should leave the registry.
pub async fn send_text_to(client: &Client, text: &str, watched: bool) -> Result<(), SendError> {
    if text.len() > WS_MESSAGE_SIZE_HARD_CAP {
        error!(target: "ws", "Refusing to broadcast a {}-byte WebSocket message (hard cap {} bytes); message dropped.",
            text.len(), WS_MESSAGE_SIZE_HARD_CAP);
        return Ok(());
    }
    if client.closed() {
        return Err(SendError::Closed);
    }
    let frame = if client.takes_gzip(text.len()) {
        Frame::Binary(gzip_text(text).await)
    } else {
        Frame::text(text)
    };
    if watched {
        client.send_live(frame, "Control message").await
    } else {
        client.send(frame).await
    }
}

/// The `0x05` frame of `text`, compressed on a blocking thread from `WS_GZIP_OFFLOAD_BYTES` up.
async fn gzip_text(text: &str) -> Bytes {
    if text.len() >= WS_GZIP_OFFLOAD_BYTES {
        let owned = text.to_string();
        tokio::task::spawn_blocking(move || gzip_frame(owned.as_bytes()))
            .await
            .unwrap_or_else(|_| gzip_frame(text.as_bytes()))
    } else {
        gzip_frame(text.as_bytes())
    }
}

/// Queue one text to each of `clients` now, in its place among what each is sent next, and
/// return the watch on them, which yields the clients dropped for a dead or closed socket for
/// the caller to take out of its registry. Each send is watched as `send_live` watches, so a
/// socket that stopped taking bytes is dropped at its own stall bound while the others go on;
/// nothing waits on a socket before the watch is awaited. The gzip frame for the gzip-capable
/// sockets is computed at most once and shared.
pub async fn broadcast(
    clients: &[Arc<Client>],
    text: &str,
) -> impl std::future::Future<Output = Vec<ClientId>> + Send + 'static {
    let mut sends = Vec::new();
    if text.len() > WS_MESSAGE_SIZE_HARD_CAP {
        error!(target: "ws", "Refusing to broadcast a {}-byte WebSocket message (hard cap {} bytes); message dropped.",
            text.len(), WS_MESSAGE_SIZE_HARD_CAP);
    } else if !clients.is_empty() {
        let gz = if clients.iter().any(|c| c.takes_gzip(text.len())) {
            Some(gzip_text(text).await)
        } else {
            None
        };
        let plain = Utf8Bytes::from(text.to_string());
        for client in clients {
            let frame = match &gz {
                Some(bytes) if client.takes_gzip(text.len()) => Frame::Binary(bytes.clone()),
                _ => Frame::Text(plain.clone()),
            };
            sends.push((client.id, client.send_live_later(frame, "Control message")));
        }
    }
    async move {
        let waits = sends.into_iter().map(|(id, queued)| async move {
            match queued {
                Ok(wait) => wait.await.err().map(|_| id),
                Err(_) => Some(id),
            }
        });
        futures::future::join_all(waits)
            .await
            .into_iter()
            .flatten()
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Stand-in sockets whose far side takes bytes at a set rate (none at all for a dead
    //! one).

    use super::*;
    use std::sync::atomic::AtomicI64;

    /// The kernel's view of a stand-in socket: bytes pending in the "kernel" and acked by
    /// the far side.
    pub struct FakeLink {
        pub pending: AtomicI64,
        pub acked: AtomicI64,
    }

    impl SocketLink for FakeLink {
        fn unsent_bytes(&self) -> Option<i64> {
            Some(self.pending.load(Ordering::Relaxed))
        }

        fn bytes_acked(&self) -> Option<i64> {
            Some(self.acked.load(Ordering::Relaxed))
        }
    }

    /// What a stand-in socket was written: when, the frame's first bytes, and its size.
    pub type Writes = Arc<Mutex<Vec<(f64, Vec<u8>, usize)>>>;

    /// A stand-in socket: a send writes its whole frame into the kernel buffer, then waits
    /// while more than `HIGH` stands unsent until the far side has taken it under `LOW`,
    /// a transport's flow control; the far side takes `rate` bytes a second.
    pub struct FakeSocket {
        pub client: Arc<Client>,
        pub hold_stream_info: Arc<AtomicBool>,
        pub writes: Writes,
        task: tokio::task::JoinHandle<()>,
    }

    pub const HIGH: i64 = 64 * 1024;
    pub const LOW: i64 = 16 * 1024;

    impl FakeSocket {
        pub fn new(id: ClientId, rate: f64, pending: i64, liveness: Liveness) -> FakeSocket {
            let link = Arc::new(FakeLink {
                pending: AtomicI64::new(pending),
                acked: AtomicI64::new(0),
            });
            let perms = Perms {
                token: None,
                role: "controller".into(),
                granted: Role::Controller,
                slot: Json::Null,
                id: format!("{id:08x}"),
                connected_at: 0.0,
            };
            let (client, mut rx, mut abort) = Client::new(
                id,
                "127.0.0.1:1".parse().unwrap(),
                perms,
                Box::new(SharedLink(link.clone())),
                liveness,
            );
            let writes = Arc::new(Mutex::new(Vec::new()));
            let hold_stream_info = Arc::new(AtomicBool::new(false));
            let task_hold_stream_info = hold_stream_info.clone();
            let task_writes = writes.clone();
            let task_link = link;
            let task_client = client.clone();
            let task = tokio::spawn(async move {
                let far_side = {
                    let link = task_link.clone();
                    tokio::spawn(async move {
                        loop {
                            let tick = std::time::Instant::now();
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            let pending = link.pending.load(Ordering::Relaxed);
                            let take = pending.min((rate * tick.elapsed().as_secs_f64()) as i64);
                            link.pending.fetch_sub(take, Ordering::Relaxed);
                            link.acked.fetch_add(take, Ordering::Relaxed);
                        }
                    })
                };
                loop {
                    let out = tokio::select! {
                        out = rx.recv() => match out { Some(out) => out, None => break },
                        _ = abort.changed() => break,
                    };
                    task_client.dequeued(&out);
                    let len = out.frame.len();
                    let head: Vec<u8> = match &out.frame {
                        Frame::Text(t) => t.as_bytes().iter().take(4).copied().collect(),
                        Frame::Binary(b) | Frame::Ping(b) => b.iter().take(4).copied().collect(),
                        Frame::Flush | Frame::Close { .. } => vec![],
                    };
                    task_writes.lock().push((now(), head, len));
                    task_link.pending.fetch_add(len as i64, Ordering::Relaxed);
                    let result = loop {
                        if *abort.borrow() {
                            break Err(SendError::Closed);
                        }
                        if task_link.pending.load(Ordering::Relaxed) <= HIGH {
                            break Ok(());
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                            _ = abort.changed() => {}
                        }
                        if task_link.pending.load(Ordering::Relaxed) <= LOW {
                            break Ok(());
                        }
                    };
                    while matches!(&out.frame, Frame::Text(t) if t.contains("\"stream_info\""))
                        && task_hold_stream_info.load(Ordering::Relaxed)
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    if let Some(done) = out.done {
                        let _ = done.send(result);
                    }
                    if result.is_err() {
                        break;
                    }
                }
                far_side.abort();
                task_client.closed.store(true, Ordering::Relaxed);
                while let Ok(out) = rx.try_recv() {
                    if let Some(done) = out.done {
                        let _ = done.send(Err(SendError::Closed));
                    }
                }
            });
            FakeSocket {
                client,
                hold_stream_info,
                writes,
                task,
            }
        }

        pub fn stop(&self) {
            self.task.abort();
        }
    }

    struct SharedLink(Arc<FakeLink>);

    impl SocketLink for SharedLink {
        fn unsent_bytes(&self) -> Option<i64> {
            self.0.unsent_bytes()
        }

        fn bytes_acked(&self) -> Option<i64> {
            self.0.bytes_acked()
        }
    }

    /// A client with no socket behind it, for the relay and gate suites: what it is sent is
    /// collected, and its kernel view is the test's to set.
    pub struct Page {
        pub client: Arc<Client>,
        pub unsent: Arc<AtomicI64>,
        /// Whether the link's messages go apart (`SocketLink::sends_apart`).
        #[cfg_attr(
            not(target_os = "linux"),
            expect(dead_code, reason = "the relay's tests set it on Linux alone")
        )]
        pub apart: Arc<AtomicBool>,
        pub sent: Arc<Mutex<Vec<Frame>>>,
        task: tokio::task::JoinHandle<()>,
    }

    pub struct PageLink(pub Arc<AtomicI64>, pub Arc<AtomicBool>);

    impl SocketLink for PageLink {
        fn unsent_bytes(&self) -> Option<i64> {
            Some(self.0.load(Ordering::Relaxed))
        }

        fn bytes_acked(&self) -> Option<i64> {
            None
        }

        fn sends_apart(&self) -> bool {
            self.1.load(Ordering::Relaxed)
        }
    }

    impl Page {
        pub fn new(id: ClientId, role: &str) -> Page {
            let unsent = Arc::new(AtomicI64::new(0));
            let apart = Arc::new(AtomicBool::new(false));
            let perms = Perms {
                token: None,
                role: role.into(),
                granted: Role::of(role),
                slot: Json::Null,
                id: format!("{id:08x}"),
                connected_at: 0.0,
            };
            let (client, mut rx, _abort) = Client::new(
                id,
                "127.0.0.1:1".parse().unwrap(),
                perms,
                Box::new(PageLink(unsent.clone(), apart.clone())),
                Liveness::default(),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let task_sent = sent.clone();
            let task_client = client.clone();
            let task = tokio::spawn(async move {
                while let Some(out) = rx.recv().await {
                    task_client.dequeued(&out);
                    task_sent.lock().push(out.frame);
                    if let Some(done) = out.done {
                        let _ = done.send(Ok(()));
                    }
                }
            });
            Page {
                client,
                unsent,
                apart,
                sent,
                task,
            }
        }

        /// A page whose frames go through the socket's own writer (`run_writer`) into what
        /// it was sent, the writer's pings among them: what the writer holds back from a
        /// late path is held from this page too.
        pub fn over_a_writer(id: ClientId, role: &str) -> Page {
            let unsent = Arc::new(AtomicI64::new(0));
            let apart = Arc::new(AtomicBool::new(false));
            let perms = Perms {
                token: None,
                role: role.into(),
                granted: Role::of(role),
                slot: Json::Null,
                id: format!("{id:08x}"),
                connected_at: 0.0,
            };
            let (client, rx, abort) = Client::new(
                id,
                "127.0.0.1:1".parse().unwrap(),
                perms,
                Box::new(PageLink(unsent.clone(), apart.clone())),
                Liveness::default(),
            );
            let sent = Arc::new(Mutex::new(Vec::new()));
            let log = sent.clone();
            let sink = futures::sink::unfold((), move |(), message: Message| {
                let log = log.clone();
                async move {
                    let frame = if message.is_ping() {
                        Frame::Ping(Bytes::copy_from_slice(message.as_payload()))
                    } else if let Some(text) = message.as_text() {
                        Frame::text(text)
                    } else {
                        Frame::Binary(Bytes::copy_from_slice(message.as_payload()))
                    };
                    log.lock().push(frame);
                    Ok::<(), std::io::Error>(())
                }
            });
            let task = tokio::spawn(run_writer(client.clone(), rx, abort, Box::pin(sink)));
            Page {
                client,
                unsent,
                apart,
                sent,
                task,
            }
        }

        /// The texts the page was sent.
        pub fn texts(&self) -> Vec<String> {
            self.sent
                .lock()
                .iter()
                .filter_map(|f| match f {
                    Frame::Text(t) => Some(t.to_string()),
                    _ => None,
                })
                .collect()
        }
    }

    impl Drop for Page {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::ws::flight::FLIGHT_DISTRUST_S;

    /// A WebSocket's link knows nothing of its path, so the steer's tick has no ceiling from it and
    /// no queue to take off.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_link_of_a_websocket_leaves_the_steer_alone() {
        let nothing = PathKnown {
            holds_to_bps: None,
            others_ms: 0.0,
        };
        assert_eq!(TcpLink::new(-1).path_known(), nothing);
        assert_eq!(TcpLink::new(-1).round_trip(), None);
        assert_eq!(NoLink.path_known(), nothing);
    }

    /// Audio queued behind a frame the path takes a second to carry is stale by its turn and
    /// let go unwritten, each sender told it is done; audio queued once the path is clear is
    /// written, so the page goes on from live audio instead of a backlog.
    #[tokio::test]
    async fn stale_audio_is_let_go_and_live_audio_follows() {
        let perms = Perms {
            token: None,
            role: "controller".into(),
            granted: Role::Controller,
            slot: Json::Null,
            id: "00000001".into(),
            connected_at: 0.0,
        };
        let (client, rx, abort) = Client::new(
            1,
            "127.0.0.1:1".parse().unwrap(),
            perms,
            Box::new(NoLink),
            Liveness::default(),
        );
        let written = Arc::new(Mutex::new(Vec::<usize>::new()));
        let log = written.clone();
        let sink = futures::sink::unfold((), move |(), message: Message| {
            let log = log.clone();
            async move {
                let len = message.as_payload().len();
                if len >= 100_000 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                log.lock().push(len);
                Ok::<(), std::io::Error>(())
            }
        });
        let writer = tokio::spawn(run_writer(client.clone(), rx, abort, Box::pin(sink)));
        client.fire(Frame::Binary(Bytes::from(vec![0u8; 100_000])));
        // The key frame is being written before any audio is queued.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut waits = Vec::new();
        for _ in 0..10 {
            waits.push(
                client
                    .send_audio_later(Frame::Binary(Bytes::from(vec![1u8; 100])))
                    .unwrap(),
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for wait in waits {
            assert!(wait.await.is_ok(), "a let-go frame's sender is answered");
        }
        client
            .send_audio_later(Frame::Binary(Bytes::from(vec![1u8; 200])))
            .unwrap()
            .await
            .unwrap();
        assert_eq!(client.stale_audio(), 10);
        assert_eq!(*written.lock(), vec![100_000, 200]);
        writer.abort();
    }

    /// A writer toward a peer that takes a frame of 100 kB or more in `slow` and any other at
    /// once, and what it was written.
    fn slow_peer(slow: Duration, liveness: Liveness) -> (Arc<Client>, Arc<Mutex<Vec<Bytes>>>) {
        let perms = Perms {
            token: None,
            role: "controller".into(),
            granted: Role::Controller,
            slot: Json::Null,
            id: "00000001".into(),
            connected_at: 0.0,
        };
        let remote = "127.0.0.1:1".parse().unwrap();
        let (client, rx, abort) = Client::new(1, remote, perms, Box::new(NoLink), liveness);
        let written = Arc::new(Mutex::new(Vec::new()));
        let log = written.clone();
        let sink = futures::sink::unfold((), move |(), message: Message| {
            let log = log.clone();
            async move {
                let data = Bytes::copy_from_slice(message.as_payload());
                if data.len() >= 100_000 {
                    tokio::time::sleep(slow).await;
                }
                log.lock().push(data);
                Ok::<(), std::io::Error>(())
            }
        });
        tokio::spawn(run_writer(client.clone(), rx, abort, Box::pin(sink)));
        (client, written)
    }

    /// Raw audio, 3 Mbit/s of it, goes on toward a peer that takes a long frame slowly: what
    /// waits of it is let go as it goes stale, not once the frame is through. The page is told
    /// that the sound ended meanwhile, and hears what comes after.
    #[tokio::test]
    async fn raw_audio_behind_a_slow_frame_is_bounded_by_its_time() {
        const PCM: u8 = 0x40;
        let slow = Duration::from_millis(1500);
        let (client, written) = slow_peer(slow, Liveness::default());
        let packet = |flags: u8| {
            let mut data = vec![0u8; 2 + 480 * 2 * 4];
            data[..2].copy_from_slice(&[0x01, PCM | flags]);
            Frame::Binary(Bytes::from(data))
        };
        let size = packet(0).len();
        client.fire(Frame::Binary(Bytes::from(vec![0u8; 100_000])));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let began = now();
        let (mut sent, mut most) = (0u64, 0);
        while now() - began < 1.0 {
            let _wait = client.send_audio_later(packet(0)).unwrap();
            sent += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
            most = most.max(client.queued.load(Ordering::Relaxed));
        }
        // A busy machine sends fewer in the same time, and no more of them in a stale time.
        let room = (AUDIO_STALE_SECONDS / 0.010) as usize + 5;
        assert!(sent > 2 * room as u64, "{sent} packets");
        assert!(most <= room * size, "{} packets waited", most / size);
        let _wait = client.send_audio_later(packet(AUDIO_QUIET)).unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        let live = client.send_audio_later(packet(0)).unwrap();
        live.await.unwrap();
        assert_eq!(client.stale_audio(), sent + 1);
        let heads: Vec<(usize, u8)> = written.lock().iter().map(|d| (d.len(), d[1])).collect();
        assert_eq!(heads, [(100_000, 0), (2, AUDIO_QUIET), (size, PCM)]);
        assert_eq!(client.queued.load(Ordering::Relaxed), 0);
    }

    /// A peer that takes nothing of a frame nobody waits on is found by the audio behind it,
    /// though all of that is let go before the watch runs out.
    #[tokio::test]
    async fn a_dead_peer_is_found_by_audio_that_is_let_go() {
        let liveness = Liveness {
            stall_s: 1.0,
            probe_s: 0.05,
        };
        let (client, _written) = slow_peer(Duration::from_secs(60), liveness);
        client.fire(Frame::Binary(Bytes::from(vec![0u8; 100_000])));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let began = now();
        while !client.aborted() && now() - began < 5.0 {
            if let Ok(wait) = client.send_audio_later(Frame::Binary(Bytes::from(vec![1u8; 100]))) {
                tokio::spawn(wait);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let took = now() - began;
        assert!(client.aborted() && took < 3.0, "after {took:.1} s");
    }

    /// Audio queued behind two key frames leaves as soon as the one being written is done,
    /// ahead of the second, which leaves after it in its own order.
    #[tokio::test]
    async fn audio_leaves_ahead_of_queued_video() {
        let perms = Perms {
            token: None,
            role: "controller".into(),
            granted: Role::Controller,
            slot: Json::Null,
            id: "00000002".into(),
            connected_at: 0.0,
        };
        let (client, rx, abort) = Client::new(
            2,
            "127.0.0.1:1".parse().unwrap(),
            perms,
            Box::new(NoLink),
            Liveness::default(),
        );
        let written = Arc::new(Mutex::new(Vec::<usize>::new()));
        let log = written.clone();
        let sink = futures::sink::unfold((), move |(), message: Message| {
            let log = log.clone();
            async move {
                let len = message.as_payload().len();
                if len >= 100_000 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                log.lock().push(len);
                Ok::<(), std::io::Error>(())
            }
        });
        let writer = tokio::spawn(run_writer(client.clone(), rx, abort, Box::pin(sink)));
        client.fire(Frame::Binary(Bytes::from(vec![0u8; 100_000])));
        // The first key frame is being written when the second and the audio are queued.
        tokio::time::sleep(Duration::from_millis(20)).await;
        client.fire(Frame::Binary(Bytes::from(vec![0u8; 100_001])));
        client
            .send_audio_later(Frame::Binary(Bytes::from(vec![1u8; 100])))
            .unwrap()
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(*written.lock(), vec![100_000, 100, 100_001]);
        assert_eq!(client.stale_audio(), 0);
        writer.abort();
    }

    /// A socket's client, the sizes of what it was written, the pings it was written, and
    /// its writer.
    type Logged = (
        Arc<Client>,
        Arc<Mutex<Vec<usize>>>,
        Arc<Mutex<Vec<Vec<u8>>>>,
        tokio::task::JoinHandle<()>,
    );

    /// A socket whose writes are logged by size, the pings among them kept apart.
    fn logged_socket(id: ClientId) -> Logged {
        let perms = Perms {
            token: None,
            role: "controller".into(),
            granted: Role::Controller,
            slot: Json::Null,
            id: format!("{id:08x}"),
            connected_at: 0.0,
        };
        let (client, rx, abort) = Client::new(
            id,
            "127.0.0.1:1".parse().unwrap(),
            perms,
            Box::new(NoLink),
            Liveness::default(),
        );
        let written = Arc::new(Mutex::new(Vec::<usize>::new()));
        let pings = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let (log, asked) = (written.clone(), pings.clone());
        let sink = futures::sink::unfold((), move |(), message: Message| {
            let (log, asked) = (log.clone(), asked.clone());
            async move {
                if message.is_ping() {
                    asked.lock().push(message.as_payload().to_vec());
                } else {
                    log.lock().push(message.as_payload().len());
                }
                Ok::<(), std::io::Error>(())
            }
        });
        let writer = tokio::spawn(run_writer(client.clone(), rx, abort, Box::pin(sink)));
        (client, written, pings, writer)
    }

    /// A video frame of `len` bytes that carries `id`, as the page reads it.
    fn video(id: u16, len: usize) -> Frame {
        let mut data = vec![0u8; len];
        data[0] = 0x04;
        data[2..4].copy_from_slice(&id.to_be_bytes());
        Frame::Binary(Bytes::from(data))
    }

    /// An ack of the page's that left it now and took no time back, its clock an hour from
    /// this one: it has counted `received` bytes, frame `frame` the last it got, just now.
    fn stamp(client: &Client, received: u64, frame: u16) {
        let said = Said {
            received,
            frame,
            held: 0.0,
        };
        client.note_stamp((now() + 3600.0) * 1000.0, said);
    }

    /// The gate reads what the way back holds off the page's last few stamps: one ack read
    /// late on its own moves it no further than the least of them, and a hold every one of
    /// them shows moves it in full.
    #[tokio::test]
    async fn one_late_ack_does_not_widen_the_gate() {
        let page = Page::new(7, "controller");
        let said = Said {
            received: 0,
            frame: 0,
            held: 0.0,
        };
        // A stamp that left the page `late` seconds before it would have on time.
        let stamp = |late: f64| {
            page.client
                .note_stamp((now() + 3600.0 - late) * 1000.0, said)
        };
        for _ in 0..3 {
            stamp(0.0);
        }
        assert!(stamp(0.4) > 0.35, "the late ack's own hold");
        assert!(
            page.client.held_back() < 0.01,
            "{}",
            page.client.held_back()
        );
        for _ in 0..4 {
            stamp(0.4);
        }
        assert!(
            page.client.held_back() > 0.35,
            "{}",
            page.client.held_back()
        );
    }

    /// A video frame is written at once while the page counts what it is sent; once a frame
    /// has stood out past the bound the next one waits in the writer, audio queued meanwhile
    /// goes out ahead of it, and the ack that says the path took what it held lets it go.
    #[tokio::test]
    async fn video_waits_for_a_late_path_while_audio_goes_on() {
        let (client, written, _pings, writer) = logged_socket(3);
        let (alone, more): (Waiting, Waiting) = (Arc::new(|| false), Arc::new(|| true));
        stamp(&client, 0, 0);
        client
            .send_bulk(video(1, 1000), "Video", false, &alone)
            .await
            .unwrap();
        stamp(&client, 1000, 1);
        client
            .send_bulk(video(2, 2000), "Video", false, &alone)
            .await
            .unwrap();
        assert!(!client.paced());
        tokio::time::sleep(Duration::from_secs_f64(1.5 * FLIGHT_LATE_S)).await;
        // The page had not counted it by now, its ack says.
        stamp(&client, 1000, 1);
        let held = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_bulk(video(3, 3000), "Video", false, &more)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(client.paced());
        client
            .send_audio_later(Frame::Binary(Bytes::from(vec![1u8; 100])))
            .unwrap()
            .await
            .unwrap();
        assert_eq!(*written.lock(), vec![1000, 2000, 100]);
        assert!(!held.is_finished(), "the frame waits for the path");
        // The path takes several times as long over the second frame as its sender took to
        // write it: it is narrowed under the stream, not merely a longer way round.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!held.is_finished());
        stamp(&client, 3100, 2);
        held.await.unwrap().unwrap();
        assert_eq!(*written.lock(), vec![1000, 2000, 100, 3000]);
        assert!(client.paced(), "more waits behind it: the pacing goes on");
        writer.abort();
    }

    /// The pieces of a frame that narrows or starves the audio say so, every one of them,
    /// beside their first and last marks; those of one that does neither, do not.
    #[test]
    fn pieces_of_a_frame_that_starves_the_audio_are_marked() {
        for marks in [0, PIECE_NARROWED, PIECE_NARROWED | PIECE_STARVES] {
            let mut cut = Pieces {
                data: Bytes::from(vec![OPCODE_VIDEO; 3_000]),
                frame: None,
                sent: 0,
                piece: 1_200,
                rate: f64::INFINITY,
                due: 0.0,
                began: 0.0,
                marks,
            };
            let mut flags = Vec::new();
            loop {
                let (message, _, last) = cut.next();
                flags.push(message.as_payload()[1]);
                if last {
                    break;
                }
            }
            assert_eq!(
                flags,
                vec![PIECE_FIRST | marks, marks, PIECE_LAST | marks],
                "marks {marks}"
            );
        }
    }

    /// A video frame that would hold a paced path past `PIECE_S` goes to a page that joins
    /// pieces as `0x09` pieces at the rate the path delivers, its sender let go at once, and
    /// the audio and the replies queued meanwhile go between them; the pieces' bytes are the
    /// frame's, and the flight counts them with their headers.
    #[tokio::test]
    async fn a_frame_too_long_for_a_paced_path_goes_in_pieces_with_audio_between() {
        let (client, written, _pings, writer) = logged_socket(12);
        client.set_frag();
        stamp(&client, 0, 0);
        client.flight.lock().pace_at(100_000.0, now());
        let alone: Waiting = Arc::new(|| false);
        client
            .send_bulk(video(1, 5000), "Video", false, &alone)
            .await
            .unwrap();
        let piece = ((100_000.0 * PIECE_S) as usize).max(PIECE_MIN_BYTES);
        let count = 5000_usize.div_ceil(piece);
        assert_eq!(client.flight.lock().in_flight(), (5000 + 2 * count) as u64);
        client
            .send_audio_later(Frame::Binary(Bytes::from(vec![1u8; 100])))
            .unwrap()
            .await
            .unwrap();
        // The page counts the audio before the last piece, whose end it moves.
        let end = (5000 + 2 * count) as u64;
        stamp(&client, end, 0);
        assert_ne!(client.flight.lock().counted_frame(), Some(1));
        client.reply(Frame::text("1234567"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let lens = written.lock().clone();
        assert_eq!(lens[0], 2 + piece, "{lens:?}");
        assert_eq!(
            &lens[1..3],
            &[100, 7],
            "audio and a reply go after the first piece: {lens:?}"
        );
        let pieces: usize = lens
            .iter()
            .filter(|len| **len > 100)
            .map(|len| len - 2)
            .sum();
        assert_eq!(pieces, 5000, "{lens:?}");
        assert_eq!(lens.len(), 2 + count, "{lens:?}");
        stamp(&client, end + 100, 1);
        assert_eq!(client.flight.lock().counted_frame(), Some(1));
        writer.abort();
    }

    /// Pieces go a probe step over what the paced path delivers, so a path that widens reads
    /// wider, never so slow that a frame takes past `PIECE_TRAIN_S`, and all at once once the
    /// path is no longer narrowed.
    #[test]
    fn pieces_probe_over_the_path_and_never_hold_a_frame_long() {
        assert_eq!(
            Pieces::pace(Some(100_000.0), 5_000),
            100_000.0 * CongestionSteer::PROBE_STEP
        );
        assert_eq!(
            Pieces::pace(Some(2_000.0), 20_000),
            20_000.0 / PIECE_TRAIN_S
        );
        assert_eq!(Pieces::pace(None, 20_000), f64::INFINITY);
    }

    /// A page that never sent `_frag,1` gets the frame whole.
    #[tokio::test]
    async fn a_page_that_joins_no_pieces_gets_the_frame_whole() {
        let (client, written, _pings, writer) = logged_socket(13);
        client.flight.lock().pace_at(15_000.0, now());
        let alone: Waiting = Arc::new(|| false);
        client
            .send_bulk(video(1, 5000), "Video", false, &alone)
            .await
            .unwrap();
        assert_eq!(*written.lock(), vec![5000]);
        writer.abort();
    }

    /// A path whose steer holds the video under its ceiling is narrowed though the gauge paces
    /// nothing (a floor the settle raised ends the pacing): its frames go in pieces at the
    /// steered rate's pace. Once the steer holds the video at its ceiling, they go whole.
    #[tokio::test]
    async fn a_steered_path_has_its_frames_cut_without_pacing() {
        let (client, written, _pings, writer) = logged_socket(14);
        client.set_frag();
        client.set_steered(Some(400.0), now());
        let alone: Waiting = Arc::new(|| false);
        client
            .send_bulk(video(1, 5000), "Video", false, &alone)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(*written.lock(), vec![1202, 1202, 1202, 1202, 202]);
        client.flight.lock().pace_at(15_000.0, now());
        client.set_steered(None, now());
        client
            .send_bulk(video(2, 5000), "Video", false, &alone)
            .await
            .unwrap();
        assert_eq!(written.lock().last(), Some(&5000));
        writer.abort();
    }

    /// Audio that alone fills the pace (here 30 kB/s of it against 12.5 kB/s steered) still
    /// leaves the frame's pieces their share of `PIECE_TRAIN_S` each: the frame ends within it
    /// rather than waiting behind the audio for as long as the audio flows.
    #[tokio::test]
    async fn audio_that_fills_the_pace_never_holds_a_frame_past_its_train() {
        let (client, written, _pings, writer) = logged_socket(15);
        client.set_frag();
        client.set_steered(Some(100.0), now());
        let alone: Waiting = Arc::new(|| false);
        let audio = {
            let client = client.clone();
            tokio::spawn(async move {
                for _ in 0..150 {
                    let _ = client.send_audio_later(Frame::Binary(Bytes::from(vec![1u8; 300])));
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };
        client
            .send_bulk(video(1, 12_000), "Video", false, &alone)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs_f64(PIECE_TRAIN_S + 0.3)).await;
        let pieces: usize = written
            .lock()
            .iter()
            .filter(|len| **len != 300)
            .map(|len| len - 2)
            .sum();
        assert_eq!(pieces, 12_000);
        audio.abort();
        writer.abort();
    }

    /// A paced path whose newest rates climb over its median is paced from the newest, by
    /// the probe step over it, while its pieces keep the median's size; a frame it carries
    /// within a piece's time goes whole. One reading alone moves no pace.
    #[tokio::test]
    async fn pieces_pace_from_the_newest_rate_of_a_widening_path() {
        let (client, _, _, writer) = logged_socket(16);
        let at = now();
        for _ in 0..5 {
            client.flight.lock().pace_at(100_000.0, at);
        }
        client.flight.lock().pace_at(300_000.0, at);
        assert_eq!(
            client.probed_path(at),
            Some(100_000.0),
            "one reading over the rest"
        );
        client.flight.lock().pace_at(300_000.0, at);
        assert_eq!(client.narrowed_path(at), Some(100_000.0));
        assert_eq!(client.probed_path(at), Some(300_000.0));
        client.set_frag();
        let alone: Waiting = Arc::new(|| false);
        let cut = |len: usize| {
            let out = Outgoing {
                frame: video(1, len),
                done: None,
                stale_at: None,
                bulk: Some(alone.clone()),
                path_ping: false,
                reply: false,
            };
            Pieces::cut(&client, &out)
        };
        assert!(
            cut(5_000).is_none(),
            "crosses within a piece's time at the newest rate"
        );
        let pieces = cut(20_000).unwrap();
        assert_eq!(pieces.piece, 2_000);
        assert_eq!(pieces.rate, 300_000.0 * CongestionSteer::PROBE_STEP);
        // 200 ms to cross at the narrowed rate: past `PIECE_STARVES_S`.
        assert_eq!(pieces.marks, PIECE_NARROWED | PIECE_STARVES);
        writer.abort();
    }

    /// A frame a paced path takes longer than `PIECE_STARVES_S` to carry starves the audio,
    /// and one past `PIECE_NARROWED_S` narrows it, and its pieces say so; one cut that crosses
    /// within that does neither, and nor does any once the path is no longer paced.
    #[tokio::test]
    async fn pieces_say_whether_their_frame_starves_the_audio() {
        let (client, _, _, writer) = logged_socket(18);
        let at = now();
        client.flight.lock().pace_at(100_000.0, at);
        client.flight.lock().pace_at(100_000.0, at);
        client.set_frag();
        let alone: Waiting = Arc::new(|| false);
        let cut = |len: usize| {
            let out = Outgoing {
                frame: video(1, len),
                done: None,
                stale_at: None,
                bulk: Some(alone.clone()),
                path_ping: false,
                reply: false,
            };
            Pieces::cut(&client, &out)
        };
        let marks = |len: usize| cut(len).map(|pieces| pieces.marks);
        // 200 ms to cross at 100 kB/s.
        assert_eq!(marks(20_000), Some(PIECE_NARROWED | PIECE_STARVES));
        // 120 ms.
        assert_eq!(marks(12_000), Some(PIECE_NARROWED));
        // 45 ms: in pieces, as it would hold the path past a piece's time at the probe.
        assert_eq!(marks(4_500), Some(0));
        client.flight.lock().unpace_at(at);
        assert!(
            marks(20_000).is_none_or(|marks| marks == 0),
            "a path not paced"
        );
        writer.abort();
    }

    /// A frame on a path the gauge paces goes whole once its queue drained, the newest two
    /// frames the page named having reached it within `FLIGHT_STANDING_S` of the least any
    /// took. Short of that, or on a path not paced, it goes in pieces as the steer narrowed it.
    #[tokio::test]
    async fn a_frame_goes_whole_once_a_paced_paths_queue_drained() {
        let (client, _, _, writer) = logged_socket(17);
        let at = now();
        for _ in 0..5 {
            client.flight.lock().pace_at(100_000.0, at);
        }
        client.set_frag();
        let alone: Waiting = Arc::new(|| false);
        let cut = || {
            let out = Outgoing {
                frame: video(1, 20_000),
                done: None,
                stale_at: None,
                bulk: Some(alone.clone()),
                path_ping: false,
                reply: false,
            };
            Pieces::cut(&client, &out).is_some()
        };
        assert!(cut(), "none named: a queue is taken to stand");
        client.flight.lock().named_at(now(), 0.03, 0.03);
        client.flight.lock().named_at(now(), 0.3, 0.03);
        assert!(cut(), "the newest named behind a queue");
        client.flight.lock().named_at(now(), 0.03, 0.03);
        assert!(
            cut(),
            "one named on time behind one that stood behind a queue"
        );
        client.flight.lock().named_at(now(), 0.03, 0.03);
        assert!(!cut(), "the newest two on time");
        client.set_steered(Some(1_000.0), now());
        client.flight.lock().unpace_at(now());
        assert!(cut(), "a path not paced, the steer under its ceiling");
        writer.abort();
    }

    /// A socket whose second frame is still out, by the page's own word, past the bound.
    async fn late_socket(id: ClientId) -> Logged {
        let (client, written, pings, writer) = logged_socket(id);
        let alone: Waiting = Arc::new(|| false);
        stamp(&client, 0, 0);
        client
            .send_bulk(video(1, 1000), "Video", false, &alone)
            .await
            .unwrap();
        stamp(&client, 1000, 1);
        client
            .send_bulk(video(2, 2000), "Video", false, &alone)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs_f64(1.5 * FLIGHT_LATE_S)).await;
        stamp(&client, 1000, 1);
        (client, written, pings, writer)
    }

    #[tokio::test]
    async fn only_a_page_that_stamps_has_video_held() {
        // An older page, or one that is not its display's own: its socket carries what it
        // carried before there was a gauge, nothing more and nothing of the gauge's, and
        // nothing of its video ever waits.
        let (client, written, pings, writer) = logged_socket(10);
        let more: Waiting = Arc::new(|| true);
        for k in 0..8u16 {
            client
                .send_bulk(video(k, 1000), "Video", false, &more)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(written.lock().len(), 8);
        assert!(!client.paced());
        // From its first stamp on its frames are told apart: one it counted, and the next
        // standing out past the bound, hold the one after.
        stamp(&client, 8000, 7);
        client
            .send_bulk(video(8, 2000), "Video", false, &more)
            .await
            .unwrap();
        stamp(&client, 10_000, 8);
        client
            .send_bulk(video(9, 2000), "Video", false, &more)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs_f64(1.5 * FLIGHT_LATE_S)).await;
        stamp(&client, 10_000, 8);
        let held = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_bulk(video(10, 2000), "Video", false, &more)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(client.paced() && !held.is_finished());
        assert!(
            pings.lock().is_empty(),
            "the gauge writes nothing of its own"
        );
        writer.abort();
    }

    #[tokio::test]
    async fn video_never_waits_on_a_stamp_that_left_before_it_was_written() {
        // The second frame stands out past the bound, and the page's last stamp left before
        // that frame was written: it says nothing of it, and nothing is paced.
        let (client, written, _pings, writer) = logged_socket(8);
        let more: Waiting = Arc::new(|| true);
        stamp(&client, 0, 0);
        client
            .send_bulk(video(1, 1000), "Video", false, &more)
            .await
            .unwrap();
        stamp(&client, 1000, 1);
        client
            .send_bulk(video(2, 2000), "Video", false, &more)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs_f64(1.5 * FLIGHT_LATE_S)).await;
        client
            .send_bulk(video(3, 3000), "Video", false, &more)
            .await
            .unwrap();
        assert_eq!(*written.lock(), vec![1000, 2000, 3000]);
        assert!(!client.paced());
        // The page's word that it had not counted the second by now paces the next one.
        stamp(&client, 1000, 1);
        let held = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_bulk(video(4, 4000), "Video", false, &more)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(client.paced());
        assert!(!held.is_finished());
        writer.abort();
    }

    /// A frame a sender awaits never waits behind a held video frame: the video frame goes
    /// ahead of it as the kernel takes it, in the order the two were queued. A frame nobody
    /// awaits (a ping of the round-trip clock) waits with the video.
    #[tokio::test]
    async fn an_awaited_frame_ends_the_wait_of_the_video_ahead_of_it() {
        let (client, written, _pings, writer) = late_socket(5).await;
        let more: Waiting = Arc::new(|| true);
        let held = {
            let client = client.clone();
            tokio::spawn(
                async move { client.send_bulk(video(3, 3000), "Video", true, &more).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!held.is_finished(), "held, its own ping behind it");
        assert_eq!(*written.lock(), vec![1000, 2000]);
        client.send(Frame::text("VIDEO_STOPPED")).await.unwrap();
        held.await.unwrap().unwrap();
        assert_eq!(
            *written.lock(),
            vec![1000, 2000, 3000, "VIDEO_STOPPED".len()]
        );
        writer.abort();
    }

    /// A transfer's ping goes out while a video frame is held, a ping of the round-trip
    /// clock waits behind the frame it was written behind.
    #[tokio::test]
    async fn a_ping_that_only_measures_does_not_wait_with_the_video_held() {
        let (client, written, pings, writer) = late_socket(7).await;
        let more: Waiting = Arc::new(|| true);
        let held = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_bulk(video(3, 3000), "Video", false, &more)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        let behind = client.ping_behind().to_be_bytes().to_vec();
        assert!(ClientPing(Arc::downgrade(&client)).ping(b"transfer"));
        // The reader's heartbeat asks only whether the peer is there.
        assert!(client.fire_ahead(Frame::Ping(Bytes::new())));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!held.is_finished());
        assert_eq!(*written.lock(), vec![1000, 2000]);
        let asked = pings.lock().clone();
        assert!(
            asked.iter().any(|p| p == b"transfer") && asked.iter().any(|p| p.is_empty()),
            "ahead of the held frame"
        );
        // The clock's own ping says everything queued before it arrived, the held frame
        // among it: it waits.
        assert!(!asked.contains(&behind), "behind it");
        assert_eq!(asked.len(), 2, "and the gauge writes none of its own");
        stamp(&client, 3000, 2);
        held.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(pings.lock().contains(&behind));
        writer.abort();
    }

    /// A page that stalled answers the newest of many pings, or all once the clock forgot the
    /// oldest: what waits on one of those is answered with it, not left to its own timeout.
    #[tokio::test]
    async fn a_pong_answers_the_pings_before_it_the_clock_forgot() {
        let (client, _written, _pings, writer) = late_socket(7).await;
        let answered = Arc::new(Mutex::new(Vec::new()));
        let mut asked = Vec::new();
        for n in 0..3 {
            let answered = answered.clone();
            asked.push(
                client.ping_behind_answered(Box::new(move |rtt| answered.lock().push((n, rtt)))),
            );
        }
        for _ in 0..crate::ws::uplink::PENDING_MAX {
            client.ping_behind();
        }
        assert!(!client.note_pong(&7u64.to_be_bytes()), "a transfer's");
        assert!(answered.lock().is_empty());
        // Forgotten by the clock, which measures nothing on it.
        assert!(!client.note_pong(&asked[0].to_be_bytes()));
        assert_eq!(answered.lock().iter().map(|a| a.0).collect::<Vec<_>>(), [0]);
        let newest = client.ping_behind();
        assert!(client.note_pong(&newest.to_be_bytes()));
        let answered = answered.lock();
        assert_eq!(answered.iter().map(|a| a.0).collect::<Vec<_>>(), [0, 1, 2]);
        assert!(answered.iter().all(|a| a.1 >= 0.0));
        writer.abort();
    }

    /// No frame waits in the writer longer than `FLIGHT_HOLD_MAX_S`, whatever the gauge says.
    #[tokio::test]
    async fn a_frame_is_held_no_longer_than_the_cap_while_its_page_stamps_on() {
        // The path stays late by the word of a page that stamps its acks on and counts
        // nothing more: nothing in the gauge lets the frame go, its own patience being
        // seconds longer, so the writer's cap does, at the two seconds no frame is held
        // past, and the path stays paced for the frames behind. Audio goes on meanwhile, as
        // it does in a session, a frame every 10 ms ahead of the video held: the cap counts
        // the frame's wait, not the time since the writer last looked.
        let (client, written, _pings, writer) = late_socket(9).await;
        let more: Waiting = Arc::new(|| true);
        let stamping = {
            let client = client.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    stamp(&client, 1000, 1);
                }
            })
        };
        let sounding = {
            let client = client.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let _ = client.send_audio_later(Frame::Binary(Bytes::from(vec![1u8; 100])));
                }
            })
        };
        let start = now();
        let sent = tokio::time::timeout(
            Duration::from_secs(3),
            client.send_bulk(video(3, 3000), "Video", false, &more),
        )
        .await;
        let waited = now() - start;
        stamping.abort();
        sounding.abort();
        assert!(
            sent.is_ok_and(|sent| sent.is_ok()),
            "still held after {waited:.2} s"
        );
        assert!((1.9..2.5).contains(&waited), "{waited}");
        let written = written.lock().clone();
        let audio = written.iter().filter(|len| **len == 100).count();
        assert!(audio > 100, "{audio} audio frames went ahead meanwhile");
        let video: Vec<usize> = written.into_iter().filter(|len| *len != 100).collect();
        assert_eq!(video, vec![1000, 2000, 3000]);
        assert!(client.paced(), "the path is late still");
        writer.abort();
    }

    /// A page that stops stamping holds a video frame back no longer than its last stamp
    /// says anything.
    #[tokio::test]
    async fn a_held_frame_goes_once_its_page_has_stamped_nothing_for_too_long() {
        // The page's last stamp is half a second old when the frame asks to go: the frame
        // waits for as long as that stamp still says anything, short of the writer's cap,
        // and then the path is judged no more.
        let (client, written, _pings, writer) = late_socket(6).await;
        let more: Waiting = Arc::new(|| true);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let start = now();
        client
            .send_bulk(video(3, 3000), "Video", false, &more)
            .await
            .unwrap();
        let waited = now() - start;
        assert!(
            (FLIGHT_DISTRUST_S - 0.7..FLIGHT_DISTRUST_S - 0.2).contains(&waited),
            "{waited}"
        );
        assert_eq!(*written.lock(), vec![1000, 2000, 3000]);
        assert!(!client.paced());
        writer.abort();
    }

    /// A page whose count never passes a frame is written to as the kernel takes it:
    /// nothing waits.
    #[tokio::test]
    async fn video_never_waits_for_a_page_whose_count_never_moved() {
        let (client, written, _pings, writer) = logged_socket(4);
        let more: Waiting = Arc::new(|| true);
        for k in 0..8u16 {
            stamp(&client, 0, 0);
            client
                .send_bulk(video(k, 1000), "Video", false, &more)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(written.lock().len(), 8);
        assert!(!client.paced());
        writer.abort();
    }

    #[tokio::test]
    async fn a_control_send_behind_a_slow_drain_keeps_its_client() {
        let socket = FakeSocket::new(1, 150.0 * 1024.0, 600 * 1024, Liveness::default());
        let start = now();
        let dropped = broadcast(
            std::slice::from_ref(&socket.client),
            &format!("cursor,{}", "x".repeat(200)),
        )
        .await
        .await;
        assert!(dropped.is_empty());
        assert!(!socket.client.aborted());
        assert!(
            now() - start > 2.0,
            "waited for the 600 KB backlog to drain"
        );
        socket.stop();
    }

    #[tokio::test]
    async fn a_dead_socket_is_dropped_and_only_it() {
        let short = Liveness {
            stall_s: 1.5,
            probe_s: 0.1,
        };
        let dead = FakeSocket::new(1, 0.0, 600 * 1024, short);
        let fast = FakeSocket::new(2, 10.0 * 1024.0 * 1024.0, 0, short);
        let start = now();
        let dropped = broadcast(
            &[dead.client.clone(), fast.client.clone()],
            &format!("cursor,{}", "x".repeat(200)),
        )
        .await
        .await;
        assert_eq!(dropped, vec![1]);
        assert!(dead.client.aborted() && !fast.client.aborted());
        assert!(now() - start < 3.0, "dropped after {:.1} s", now() - start);
        dead.stop();
        fast.stop();
    }

    #[tokio::test]
    async fn a_gzip_capable_client_takes_large_text_compressed() {
        let page = Page::new(3, "controller");
        page.client.set_gz();
        let text = format!("cursor,{}", "y".repeat(2000));
        assert!(send_text_to(&page.client, &text, true).await.is_ok());
        send_text_to(&page.client, "MODE websockets", true)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let frames = page.sent.lock();
        assert!(matches!(&frames[0], Frame::Binary(b) if b[0] == 0x05));
        assert!(matches!(&frames[1], Frame::Text(t) if t.as_str() == "MODE websockets"));
    }
}
