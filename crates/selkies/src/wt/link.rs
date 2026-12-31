/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A WebTransport session as the connection the data plane runs on: the sink its writer writes
//! messages to, the stream its reader reads them from, and what the path says of itself.
//!
//! The writer (`ws::client::run_writer`) hands over one message at a time and this module gives
//! each the carrier its kind calls for (`wt::frame` has the framing):
//!
//! - text, still tiles, pings, and the close go on the control stream, which the page opened, and
//!   no shard is queued until they have gone, so only audio is ahead of them. A message is marked
//!   with the bulk messages sent before it, and the page keeps that order, as a WebSocket would,
//!   but for the verbs of [`stands_alone`], which say nothing of the stream: they would only wait
//!   for a lost frame, and a frame for a lost packet of theirs;
//! - bulk messages go in datagrams, cut into shards with parity (`wt::repair`), so that most lost
//!   packets cost no round trip, and the page asks for what the parity does not cover. Where the
//!   path's datagrams are too small for shards, a message has a stream to itself. Nothing lost
//!   holds up the control stream or the audio;
//! - audio goes in datagrams of its own, behind few shards and never sent again.
//!
//! One bulk message is written at a time, and is done once QUIC holds all of it: it takes
//! [`shards_waiting`] of shards past what the path may have in flight, and [`UNSENT`] of a
//! stream (`Connection::set_send_window`). A few more wait here ([`HELD`], [`WAITS`]), as a
//! WebSocket's do in its socket: the page's acks then tell of a path the stream outruns, on which
//! the display's rate and the relay's choice of frames depend. Past that the link has no room
//! ([`SocketLink::takes_bulk`]), and frames wait with their sender, where they can still be left
//! out. The writer goes on with the rest meanwhile.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures::future::BoxFuture;
use futures::{Sink, Stream};
use log::debug;
use parking_lot::Mutex;
use quinn::{Connection, RecvStream, SendStream};
use tokio::runtime::Handle;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_websockets::Message;

use crate::settings::WS_MAX_MESSAGE_BYTES;
use crate::ws::client::{NOTSENT_LOWAT_BYTES, PathKnown, SocketLink, close_message};
use crate::ws::flight::FLIGHT_LATE_S;
use crate::ws::protocol::{
    OPCODE_AUDIO, OPCODE_JPEG, OPCODE_MIC, OPCODE_PADDING, OPCODE_VIDEO, OPCODE_WEBCAM,
};
use crate::wt::congestion::Path;
use crate::wt::frame::{
    FrameError, Framed, Kind, LANE_BULK, LANE_LOOSE, Reader, again, header, lane_header,
};
use crate::wt::line::Line;
use crate::wt::repair::{Head, PLACE_AT, SHARD_HEADER, Spare, shards};
use crate::wt::session::{NO_ERROR, Prefixes, Session, datagram, is_session_bi, is_session_uni};

/// The stream bytes QUIC may hold unsent past what may be in flight: enough to fill the window as
/// acknowledgments open it, and little for the next frame to wait behind.
const UNSENT: u64 = 16 * 1024;
/// The bulk bytes that may wait here whatever the path, what a WebSocket's socket holds unsent,
/// and how long the first of more may have: past the wait that shows a path late
/// ([`FLIGHT_LATE_S`]), so that it does.
const HELD: u64 = NOTSENT_LOWAT_BYTES as u64;
const WAITS: Duration = Duration::from_millis((2.0 * FLIGHT_LATE_S * 1000.0) as u64);
/// The messages read ahead of the data plane, and their bytes: a longer one waits for the rest to
/// be taken, as a WebSocket's next message waits in its socket.
const READ_AHEAD: usize = 32;
const READ_AHEAD_BYTES: usize = 256 * 1024;
/// The datagram bytes QUIC may hold before the oldest is let go.
pub const AUDIO_WAITING: usize = 64 * 1024;
/// How many of them may be shards of video ([`shards_waiting`]): on any path, on one that takes
/// them in no time, where they fill two of the kernel's sends, and what such a time is.
const SHARDS_WAITING: usize = 6 * 1024;
const SHARDS_WAITING_MOST: usize = 24 * 1024;
const NO_TIME: Duration = Duration::from_millis(2);
/// How late a timer may be.
const TICK: Duration = Duration::from_millis(1);
/// What a receiver's socket is sure to hold until it reads, and the bytes a second it reads at
/// least: Linux gives a socket room for some 90 packets, and a frame of 60 Mbit/s has 110.
const SOCKET_HOLDS: usize = 64 * 1024;
const SOCKET_READS: u64 = 80_000_000;
/// How often a full queue is looked at though QUIC neither sent nor heard anything.
const FULL_LOOK: Duration = Duration::from_millis(20);
/// How long the lane sends nothing before the page is told what it sent last: more than a frame's
/// interval, so a moving picture never is.
const QUIET: Duration = Duration::from_millis(40);
/// Datagrams that carry less than this of a message are not worth their headers.
const SHARD_LEAST: usize = 256;
/// How long a message a page has not handed over is kept for it to ask for again, and the most
/// that is kept, its parity too.
const SENT_KEPT: Duration = Duration::from_secs(10);
const SENT_MAX: usize = 32 * 1024 * 1024;
/// The audio messages too large for a datagram that may wait for a stream; past it they are let go.
const LOOSE_MAX: usize = 8;
/// The most bulk bytes that may wait here: a page that takes none, though it goes on otherwise,
/// is let go.
const LANE_MAX: usize = 16 * 1024 * 1024;
/// A page's ping and the answer to it, a datagram of this byte: the path carries both ways. On a
/// stream either would wait behind what the data plane or the page has yet to read.
const OPCODE_HERE: u8 = 0x0B;
/// The code a page ends its session with that means to come back: a cut, not a goodbye.
const CODE_CUT: u32 = 1;
/// The most of a stream one packet carries: no packet is larger, its head and seal included.
const STREAM_FRAME_MAX: u64 = 1200;
/// The streams of HTTP/3's own that are held open: its control stream and two of QPACK's, and one
/// that says nothing, which browsers open now and then.
const OWN_STREAMS: usize = 4;
/// How long a page that ended its control stream has to say how it ends the session.
const SAYS_HOW: Duration = Duration::from_millis(200);
/// The requests a page may have waiting.
const REQUESTS_MAX: usize = 64;

/// Why the link ended.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("write: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("read: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("{0}")]
    Frame(#[from] FrameError),
    #[error("text that is not UTF-8")]
    Text,
    #[error("the bulk lane ended")]
    Lane,
    #[error("the page takes no frames")]
    Stalled,
    #[error("the page still waits for frame {0}, which is kept no longer")]
    Gone(u32),
    #[error("the page opened no control stream")]
    NoControl,
}

/// The sink and the stream of a link.
pub type Out = Pin<Box<dyn Sink<Message, Error = LinkError> + Send>>;
pub type In = Pin<Box<dyn Stream<Item = Result<Message, LinkError>> + Send>>;

/// What the bulk lane holds that QUIC has not taken, and the wake for when it has.
#[derive(Default)]
struct Lane {
    pending: AtomicUsize,
    /// When the message being sent was handed over.
    front: Mutex<Option<Instant>>,
    done: Notify,
    /// The bulk messages the page says it handed over.
    taken: AtomicU32,
    /// The bytes QUIC took of all the writer gave but audio.
    moved: AtomicU64,
    /// The bytes of the last few messages sent in shards, and those of their shards, parity too.
    messages: AtomicU64,
    shards: AtomicU64,
}

impl Lane {
    /// Count a message of `len` bytes, `sent` in shards.
    fn count(&self, len: usize, sent: usize) {
        let add = |sum: &AtomicU64, bytes: usize| {
            let sum_now = sum.load(Ordering::Relaxed);
            sum.store(sum_now - sum_now / 16 + bytes as u64, Ordering::Relaxed);
        };
        add(&self.messages, len);
        add(&self.shards, sent);
    }

    /// The share of what the shards take of the path that is the messages'.
    fn useful(&self) -> f64 {
        let shards = self.shards.load(Ordering::Relaxed).max(1);
        self.messages.load(Ordering::Relaxed) as f64 / shards as f64
    }
}

/// The path as the data plane asks about it.
pub struct PathLink {
    lane: Arc<Lane>,
    path: Arc<Path>,
    line: Arc<Line>,
}

impl SocketLink for PathLink {
    fn unsent_bytes(&self) -> Option<i64> {
        i64::try_from(self.lane.pending.load(Ordering::Relaxed)).ok()
    }

    /// What QUIC took, which it does as the peer acknowledges what it had: the peer acknowledges
    /// its pings too, though it takes nothing of its streams.
    fn bytes_acked(&self) -> Option<i64> {
        i64::try_from(self.lane.moved.load(Ordering::Relaxed)).ok()
    }

    fn mode(&self) -> &'static str {
        "webtransport"
    }

    fn sends_apart(&self) -> bool {
        true
    }

    fn path_known(&self) -> PathKnown {
        PathKnown {
            holds_to_bps: (self.path.carries()).map(|pace| pace as f64 * 8.0 * self.lane.useful()),
            others_ms: self.path.others().as_secs_f64() * 1000.0,
        }
    }

    fn takes_bulk(&self) -> bool {
        let few = (self.lane.pending.load(Ordering::Acquire) as u64) < HELD;
        few || self.lane.front.lock().is_none_or(|at| at.elapsed() < WAITS)
    }

    fn bulk_taken(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.lane.done.notified())
    }

    fn cut_at(&self) -> Option<f64> {
        self.line.cut_at()
    }
}

/// Whether a control text says nothing of the stream it is sent among, so the page takes it
/// without waiting for the frames sent before it, and those after it without waiting for it: the
/// cursor, and the echo a page times its round trip by.
fn stands_alone(text: &[u8]) -> bool {
    text.starts_with(b"cursor,") || text.starts_with(b"_sent,")
}

/// A bulk message on its way.
#[derive(Clone)]
struct Bulk {
    number: u32,
    controls: u32,
    data: Bytes,
    /// When the writer handed it over.
    at: Instant,
}

/// A message sent in shards, for what the page asks for again.
struct Sent {
    bulk: Bulk,
    shards: Vec<Bytes>,
    /// What it and its shards hold together.
    size: usize,
    at: Instant,
    /// When any of them was last sent again.
    again: Option<Instant>,
}

/// What a page asks for again, and when it came.
struct Request {
    number: u32,
    places: Vec<[u8; 2]>,
    at: Instant,
}

/// Whether count `a` stands before count `b`, both of which wrap.
fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// Where message `number` is among those kept, oldest first: `None` for one that is not there
/// because it went another way or is still being sent, an error for one let go.
fn kept(sent: &VecDeque<Sent>, number: u32) -> Result<Option<usize>, LinkError> {
    if let Some(at) = sent.iter().rposition(|sent| sent.bulk.number == number) {
        return Ok(Some(at));
    }
    match sent.front() {
        Some(oldest) if before(number, oldest.bulk.number) => Err(LinkError::Gone(number)),
        _ => Ok(None),
    }
}

/// Write `parts` to `send`, `over` unsent bytes past what the path may have in flight at most, so
/// that what is not on its way yet waits with its sender, as in a WebSocket's. `moved` counts
/// what QUIC took.
async fn write(
    conn: &Connection,
    path: &Path,
    send: &mut SendStream,
    mut parts: [Bytes; 2],
    over: u64,
    moved: &AtomicU64,
) -> Result<(), LinkError> {
    loop {
        let room = path.room.notified();
        conn.set_send_window(path.window() + over);
        let left = parts.iter().position(|part| !part.is_empty());
        let Some(left) = left else { return Ok(()) };
        tokio::select! {
            written = send.write_chunks(&mut parts[left..]) => {
                moved.fetch_add(written?.bytes as u64, Ordering::Relaxed);
            }
            _ = room => {}
        }
    }
}

/// The bytes of shards that may wait in QUIC on a path of `window` and `round_trip`. Audio waits
/// behind them, so they are few; but each time QUIC runs out of them costs the lane a turn, QUIC
/// another, and the kernel a send, so they are as many as leave within [`NO_TIME`].
fn shards_waiting(window: u64, round_trip: Duration) -> usize {
    let leave = window as f64 * NO_TIME.as_secs_f64() / round_trip.as_secs_f64().max(1e-6);
    (leave as usize).clamp(SHARDS_WAITING, SHARDS_WAITING_MOST)
}

/// When a shard of `len` bytes goes at `pace` bytes a second, `next` the time the one after may.
/// What was left unused of `saved` is made up for, or one shard's time where that is longer.
fn after(next: &mut Instant, now: Instant, len: usize, pace: u64, saved: Duration) -> Instant {
    let takes = Duration::from_secs_f64(len as f64 / pace as f64);
    let earliest = now.checked_sub(takes.max(saved)).unwrap_or(now);
    let at = (*next).max(earliest);
    *next = at + takes;
    at
}

/// The bulk lane's end: writes one message after the other until the connection ends.
struct LaneWriter {
    conn: Connection,
    path: Arc<Path>,
    lane: Arc<Lane>,
    prefixes: Prefixes,
    sent: VecDeque<Sent>,
    sent_bytes: usize,
    requests: mpsc::Receiver<Request>,
    spare: Spare,
    /// When the next shard may go on a path that wants them evenly.
    even_at: Instant,
    /// Whether the path ever lost anything: from then on no more leaves at once than any
    /// receiver's socket holds ([`SOCKET_HOLDS`]).
    lost: bool,
    /// [`shards_waiting`] as the last message began.
    waiting: usize,
    control: Control,
}

impl LaneWriter {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Bulk>) -> Result<(), LinkError> {
        // The number after the last one sent in shards, until the page is told the lane is quiet.
        let mut untold = None;
        loop {
            let bulk = tokio::select! {
                bulk = rx.recv() => bulk,
                _ = tokio::time::sleep(QUIET), if untold.is_some() => {
                    let mark = untold.take().unwrap_or(0);
                    match self.control.write(Kind::Quiet, mark, Bytes::new()).await {
                        // The session's close went before it: the page has still to read that.
                        Err(LinkError::Write(quinn::WriteError::ClosedStream)) => return Ok(()),
                        told => told?,
                    }
                    continue;
                }
                Some(request) = self.requests.recv() => {
                    self.again(request).await?;
                    continue;
                }
                _ = tokio::time::sleep(SENT_KEPT), if !self.sent.is_empty() => {
                    self.let_go();
                    continue;
                }
            };
            let Some(bulk) = bulk else { return Ok(()) };
            let len = bulk.data.len();
            untold = Some(bulk.number.wrapping_add(1));
            *self.lane.front.lock() = Some(bulk.at);
            self.in_shards(bulk).await?;
            *self.lane.front.lock() = None;
            self.lane.pending.fetch_sub(len, Ordering::Release);
            self.lane.done.notify_waiters();
        }
    }

    /// Write a message to a stream of its own.
    async fn on_a_stream(&self, bulk: Bulk) -> Result<(), LinkError> {
        let mut send = self.conn.open_uni().await?;
        // The earlier message first; what a stream's end leaves of its number is no matter.
        let _ = send.set_priority(-i32::try_from(bulk.number & 0x3fff_ffff).unwrap_or(0));
        let mut head = BytesMut::from(self.prefixes.uni.as_ref());
        head.extend_from_slice(&lane_header(LANE_BULK, bulk.number, bulk.controls));
        let parts = [head.freeze(), bulk.data];
        write(
            &self.conn,
            &self.path,
            &mut send,
            parts,
            UNSENT,
            &self.lane.moved,
        )
        .await?;
        let _ = send.finish();
        Ok(())
    }

    async fn in_shards(&mut self, bulk: Bulk) -> Result<(), LinkError> {
        let around = self.prefixes.datagram.len() + SHARD_HEADER;
        let room = self.conn.max_datagram_size().unwrap_or(0);
        let Some(room) = room.checked_sub(around).filter(|room| *room >= SHARD_LEAST) else {
            return self.on_a_stream(bulk).await;
        };
        let round_trip = self.conn.rtt();
        self.waiting = shards_waiting(self.path.window(), round_trip);
        self.lost |= self.path.loss() > 0.0;
        let shards = shards(
            &self.prefixes.datagram,
            Head {
                number: bulk.number,
                controls: bulk.controls,
                round_trip,
            },
            &bulk.data,
            room,
            self.path.loss(),
            self.spare.shards(Instant::now()),
        );
        let sent = shards.iter().map(Bytes::len).sum::<usize>();
        self.lane.count(bulk.data.len(), sent);
        // Kept before it goes: a page on a narrow path misses a shard while the rest still follow.
        let size = bulk.data.len() + sent;
        self.sent_bytes += size;
        self.sent.push_back(Sent {
            bulk,
            shards: shards.clone(),
            size,
            at: Instant::now(),
            again: None,
        });
        self.let_go();
        for shard in shards {
            let len = shard.len() as u64;
            self.shard(shard).await?;
            self.lane.moved.fetch_add(len, Ordering::Relaxed);
            while let Ok(request) = self.requests.try_recv() {
                self.again(request).await?;
            }
        }
        Ok(())
    }

    /// Let go what the page has handed over, and what is kept too long or past the most.
    fn let_go(&mut self) {
        let taken = self.lane.taken.load(Ordering::Relaxed);
        while let Some(oldest) = self.sent.front()
            && (before(oldest.bulk.number, taken)
                || self.sent_bytes > SENT_MAX
                || oldest.at.elapsed() > SENT_KEPT)
        {
            self.sent_bytes -= oldest.size;
            self.sent.pop_front();
        }
    }

    /// Wait until a shard of `len` bytes may go on a path that wants them evenly ([`Path::pace`]).
    /// QUIC's own pacing lets ten packets go at once, which such a path drops most of. A timer is a
    /// tick late at times, so two of them are made up for.
    ///
    /// On any other that lost something, a large frame leaves in portions a receiver's socket holds.
    /// A network of a gigabit a second or less spreads it as much by itself, and a quicker one does
    /// not: there the socket is full before the receiver runs, and what it drops looks like the
    /// path's loss, is made up for with parity, and makes the next frame larger still.
    async fn evenly(&mut self, len: usize) {
        let now = Instant::now();
        let at = match self.path.pace() {
            Some(pace) => after(&mut self.even_at, now, len, pace, 2 * TICK),
            None if self.lost => {
                let held = Duration::from_secs_f64(SOCKET_HOLDS as f64 / SOCKET_READS as f64);
                after(&mut self.even_at, now, len, SOCKET_READS, held)
            }
            None => return,
        };
        if at > now {
            self.path.hold(true);
            tokio::time::sleep_until(at.into()).await;
            self.path.hold(false);
        }
    }

    /// Queue one shard, once few enough wait in QUIC for the audio behind them to go soon, and
    /// once what the control stream was given has gone: QUIC sends datagrams ahead of any stream,
    /// so on a full path the shards would keep it back, and the frames after it wait for it.
    async fn shard(&mut self, shard: Bytes) -> Result<(), LinkError> {
        self.evenly(shard.len()).await;
        let waiting = self.waiting;
        loop {
            // QUIC tells of both from its own turn, which on a path with room comes next, on this
            // thread. Yielding to it instead would cost a look at every socket and mostly a wake of
            // another thread.
            let (sent, room) = (self.path.sent.notified(), self.path.room.notified());
            if self.conn.datagram_send_buffer_space() + waiting >= AUDIO_WAITING
                && self.control.gone()
            {
                return match self.conn.send_datagram(shard) {
                    Ok(()) => Ok(()),
                    Err(quinn::SendDatagramError::ConnectionLost(e)) => Err(e.into()),
                    Err(_) => Err(LinkError::Lane),
                };
            }
            if let Some(reason) = self.conn.close_reason() {
                return Err(reason.into());
            }
            tokio::select! {
                _ = sent => {}
                _ = room => {}
                _ = tokio::time::sleep(FULL_LOOK) => {}
            }
        }
    }

    /// Send again what the page asks for, shards of a message or all of them. They go where new
    /// ones do, ahead of the messages after theirs: QUIC sends datagrams before any stream, so on
    /// a full path those would pass a stream and wait for it at the page.
    ///
    /// A request that came within a round trip of the last answer was sent before the page could
    /// have it, and is left: answered each time, a path that loses much carries the same shards
    /// over and over and nothing whole.
    async fn again(&mut self, request: Request) -> Result<(), LinkError> {
        // It had what it asked for by the time its request was read.
        if before(request.number, self.lane.taken.load(Ordering::Relaxed)) {
            return Ok(());
        }
        let Some(at) = kept(&self.sent, request.number)? else {
            return Ok(());
        };
        let sent = &self.sent[at];
        if sent
            .again
            .is_some_and(|at| request.at < at + self.conn.rtt())
        {
            return Ok(());
        }
        let mut places = request.places;
        places.sort_unstable();
        places.dedup();
        let shards: Vec<Bytes> = if places.is_empty() {
            sent.shards.clone()
        } else {
            self.spare.asked(places.len(), Instant::now());
            // The shards stand in the order of their block and place.
            let at = self.prefixes.datagram.len() + PLACE_AT;
            let found = |place| {
                let shards = &sent.shards;
                shards.binary_search_by(|shard| shard[at..at + 2].cmp(place))
            };
            let known = places
                .iter()
                .filter_map(|place: &[u8; 2]| found(place).ok());
            known.map(|i| sent.shards[i].clone()).collect()
        };
        for shard in shards {
            self.shard(shard).await?;
        }
        self.sent[at].again = Some(Instant::now());
        Ok(())
    }
}

/// The control stream, which the writer and the bulk lane both write whole messages to.
#[derive(Clone)]
struct Control {
    conn: Connection,
    path: Arc<Path>,
    stream: Arc<tokio::sync::Mutex<SendStream>>,
    lane: Arc<Lane>,
    /// The stream frames the connection has sent once all written here has gone, at the least;
    /// 0 for nothing written that has not.
    due: Arc<AtomicU64>,
}

impl Control {
    async fn write(&self, kind: Kind, mark: u32, payload: Bytes) -> Result<(), LinkError> {
        let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        let head = Bytes::copy_from_slice(&header(kind, len, mark));
        let mut stream = self.stream.lock().await;
        // Messages written close to one another share frames, so one more is all a short one adds.
        let next = self.conn.stats().frame_tx.stream + 1;
        let due = self.due.load(Ordering::Relaxed).max(next) + u64::from(len) / STREAM_FRAME_MAX;
        self.due.store(due, Ordering::Relaxed);
        // Past a bulk message on a stream, which it so never waits for.
        write(
            &self.conn,
            &self.path,
            &mut stream,
            [head, payload],
            UNSENT + HELD,
            &self.lane.moved,
        )
        .await
    }

    /// Whether what was written has left the queue.
    fn gone(&self) -> bool {
        let due = self.due.load(Ordering::Relaxed);
        if due == 0 || self.conn.stats().frame_tx.stream < due {
            return due == 0;
        }
        let _ = self
            .due
            .compare_exchange(due, 0, Ordering::Relaxed, Ordering::Relaxed);
        true
    }

    async fn finish(&self) {
        let _ = self.stream.lock().await.finish();
    }
}

/// The writer's side of a session.
struct Writer {
    conn: Connection,
    control: Control,
    prefixes: Prefixes,
    lane: Arc<Lane>,
    /// Bounded by [`SocketLink::takes_bulk`], so that a frame waiting never holds up the rest.
    lane_tx: mpsc::UnboundedSender<Bulk>,
    /// The audio messages that may still wait for a stream ([`LOOSE_MAX`]).
    loose: Arc<Semaphore>,
    /// The code of the close written, once one was.
    closing: Arc<OnceLock<u16>>,
    /// The bulk and the control messages sent.
    bulks: u32,
    controls: u32,
    /// The control messages sent up to the last that does not stand alone: those a bulk message
    /// waits for at the page. A lost packet of the cursor's would hold up a frame that came whole.
    ordered: u32,
}

impl Writer {
    async fn send(&mut self, message: Message) -> Result<(), LinkError> {
        let kind = if message.is_ping() {
            Kind::Ping
        } else if message.is_pong() {
            Kind::Pong
        } else if message.is_close() {
            Kind::Close
        } else if message.is_text() {
            Kind::Text
        } else {
            Kind::Binary
        };
        let data = Bytes::from(message.into_payload());
        match kind {
            Kind::Binary => match data.first() {
                Some(&OPCODE_AUDIO) => {
                    self.audio(&data);
                    return Ok(());
                }
                Some(&(OPCODE_VIDEO | OPCODE_JPEG | OPCODE_PADDING)) => {
                    return self.bulk(data);
                }
                _ => {}
            },
            Kind::Close => {
                let _ = self.closing.set(close_code(&data));
                self.control.write(kind, self.bulks, data).await?;
                self.control.finish().await;
                return Ok(());
            }
            _ => {}
        }
        let alone = kind == Kind::Text && stands_alone(&data);
        let mark = if alone { 0 } else { self.bulks };
        if matches!(kind, Kind::Text | Kind::Binary) {
            self.controls = self.controls.wrapping_add(1);
            if !alone {
                self.ordered = self.controls;
            }
        }
        self.control.write(kind, mark, data).await
    }

    fn bulk(&mut self, data: Bytes) -> Result<(), LinkError> {
        let bulk = Bulk {
            number: self.bulks,
            controls: self.ordered,
            data,
            at: Instant::now(),
        };
        self.bulks = self.bulks.wrapping_add(1);
        let len = bulk.data.len();
        if self.lane.pending.fetch_add(len, Ordering::AcqRel) + len > LANE_MAX {
            return Err(LinkError::Stalled);
        }
        self.lane_tx.send(bulk).map_err(|_| LinkError::Lane)
    }

    /// One audio message: a datagram, or a stream of its own where the path's datagrams are too
    /// small for it.
    fn audio(&self, data: &Bytes) {
        let framed = datagram(&self.prefixes.datagram, data);
        if let Err(quinn::SendDatagramError::TooLarge) = self.conn.send_datagram(framed) {
            let Ok(waiting) = self.loose.clone().try_acquire_owned() else {
                return;
            };
            let mut head = BytesMut::from(self.prefixes.uni.as_ref());
            head.extend_from_slice(&lane_header(LANE_LOOSE, 0, 0));
            let (conn, data) = (self.conn.clone(), data.clone());
            tokio::spawn(async move {
                let _waiting = waiting;
                let Ok(mut send) = conn.open_uni().await else {
                    return;
                };
                let _ = send.set_priority(i32::MAX);
                if send
                    .write_all_chunks(&mut [head.freeze(), data])
                    .await
                    .is_ok()
                {
                    let _ = send.finish();
                }
            });
        }
    }
}

/// The code a close's payload names.
fn close_code(data: &[u8]) -> u16 {
    data.first_chunk::<2>()
        .map_or(1005, |code| u16::from_be_bytes(*code))
}

/// One message of a page's as the data plane reads it; `None` for one it has no use for.
fn message(kind: Kind, data: Bytes) -> Result<Option<Message>, LinkError> {
    Ok(match kind {
        Kind::Text => {
            std::str::from_utf8(&data).map_err(|_| LinkError::Text)?;
            Some(Message::text(data))
        }
        Kind::Binary => Some(Message::binary(data)),
        Kind::Pong => Some(Message::pong(data)),
        Kind::Ping | Kind::Again | Kind::Quiet => None,
        Kind::Close => {
            let reason = data.get(2..).unwrap_or_default();
            Some(close_message(
                close_code(&data),
                &String::from_utf8_lossy(reason),
            ))
        }
    })
}

/// A message on its way to the data plane, with its share of what may be read ahead.
type Incoming = (Result<Message, LinkError>, Option<OwnedSemaphorePermit>);

/// Where the page's messages go: to the data plane, [`READ_AHEAD_BYTES`] ahead of it.
#[derive(Clone)]
struct Inbox {
    tx: mpsc::Sender<Incoming>,
    room: Arc<Semaphore>,
}

impl Inbox {
    fn share(message: &Message) -> u32 {
        message.as_payload().len().min(READ_AHEAD_BYTES) as u32
    }

    /// Whether the data plane still reads.
    async fn put(&self, message: Message) -> bool {
        let share = Self::share(&message);
        let Ok(share) = self.room.clone().acquire_many_owned(share).await else {
            return false;
        };
        self.tx.send((Ok(message), Some(share))).await.is_ok()
    }

    /// Put a message that is as good as lost if it had to wait.
    fn put_now(&self, message: Message) {
        let share = Self::share(&message);
        if let Ok(share) = self.room.clone().try_acquire_many_owned(share) {
            let _ = self.tx.try_send((Ok(message), Some(share)));
        }
    }
}

/// Read framed messages off a stream until it ends, `wanted` picking those it may carry.
async fn read_stream(
    mut recv: RecvStream,
    inbox: &Inbox,
    wanted: impl Fn(&Framed) -> bool,
) -> Result<(), LinkError> {
    let mut reader = Reader::new(WS_MAX_MESSAGE_BYTES);
    while let Some(chunk) = recv.read_chunk(64 * 1024, true).await? {
        reader.push(&chunk.bytes);
        // What the data plane never sees costs no wait, and may come without end.
        tokio::task::coop::consume_budget().await;
        while let Some(framed) = reader.message()? {
            if wanted(&framed)
                && let Some(message) = message(framed.kind, framed.data)?
                && !inbox.put(message).await
            {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Read everything the page sends: its control stream, whose end is the link's, its webcam
/// frames on a stream of their own, and its microphone's datagrams.
///
/// The end is told as a WebSocket's is: the code of a close this side wrote, as the peer echoes
/// it there; 1001 where the page or its browser ended the session, as a tab that closes does; and
/// nothing for one that means to come back or was only cut, by this side too.
async fn run_reader(
    mut session: Session,
    control: RecvStream,
    inbox: Inbox,
    lane: Arc<Lane>,
    requests: mpsc::Sender<Request>,
    closing: Arc<OnceLock<u16>>,
    path: Arc<Path>,
) {
    let conn = session.conn.clone();
    let here = ping(&session);
    let mut streams = tokio::task::JoinSet::new();
    // HTTP/3's own streams, which have to stay open for as long as the connection does.
    let mut own = Vec::new();
    // One stream of the page's is read at a time: a webcam has one.
    let turn = Arc::new(Semaphore::new(1));
    let ended = {
        let reading = read_stream(control, &inbox, |framed| {
            lane.taken.store(framed.mark, Ordering::Relaxed);
            match framed.kind {
                // A page asks for no more than it is sent; past a full queue it asks again.
                Kind::Again => {
                    if let Some((number, places)) = again(&framed.data) {
                        let places = places.to_vec();
                        let at = Instant::now();
                        let _ = requests.try_send(Request { number, places, at });
                    }
                    false
                }
                _ => true,
            }
        });
        let gone = session.ended();
        tokio::pin!(reading, gone);
        loop {
            tokio::select! {
                // First what the page still said before it went.
                biased;
                read = &mut reading => {
                    let ended = read.map(|()| 0);
                    // A browser that ends the session resets its streams, and may do so ahead of
                    // the word that says why.
                    if matches!(ended, Ok(_) | Err(LinkError::Read(_)))
                        && let Ok(code) = tokio::time::timeout(SAYS_HOW, &mut gone).await
                    {
                        break Ok(code);
                    }
                    break ended;
                }
                code = &mut gone => break Ok(code),
                stream = conn.accept_uni() => {
                    let Ok(mut recv) = stream else { break Ok(0) };
                    let (inbox, turn) = (inbox.clone(), turn.clone());
                    streams.spawn(async move {
                        if !is_session_uni(&mut recv).await {
                            return Some(recv);
                        }
                        let _turn = turn.acquire().await;
                        let webcam = |framed: &Framed| {
                            framed.kind == Kind::Binary
                                && framed.data.first() == Some(&OPCODE_WEBCAM)
                        };
                        let _ = read_stream(recv, &inbox, webcam).await;
                        None
                    });
                }
                Some(done) = streams.join_next() => {
                    own.extend(done.ok().flatten().filter(|_| own.len() < OWN_STREAMS));
                }
                got = conn.read_datagram() => {
                    let Ok(mut got) = got else { break Ok(0) };
                    // They may come without end, and other pages' turns are on this thread.
                    tokio::task::coop::consume_budget().await;
                    // Behind the session's quarter stream id, one connection having one session.
                    let id = got.first().map_or(1, |b| 1usize << (b >> 6));
                    match got.get(id) {
                        // A packet the data plane is not ready for is as late as a lost one.
                        Some(&OPCODE_MIC) => inbox.put_now(Message::binary(got.split_off(id))),
                        Some(&OPCODE_HERE) => {
                            path.speak();
                            let _ = conn.send_datagram(here.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
    };
    let by_page = !matches!(
        conn.close_reason(),
        Some(
            quinn::ConnectionError::TimedOut
                | quinn::ConnectionError::Reset
                | quinn::ConnectionError::LocallyClosed
                | quinn::ConnectionError::TransportError(_)
        )
    );
    // Read once: the data plane answers what it is told below with a close of its own.
    let closed = closing.get().copied();
    let last = match (closed, ended) {
        (Some(code), _) => Some(Ok(close_message(code, ""))),
        (None, Ok(CODE_CUT)) => None,
        (None, Ok(_) | Err(LinkError::Connection(_) | LinkError::Read(_))) if by_page => {
            Some(Ok(close_message(1001, "")))
        }
        (None, Ok(_)) => None,
        (None, Err(e)) => Some(Err(e)),
    };
    if let Some(last) = last {
        let _ = inbox.tx.send((last, None)).await;
    }
    // The data plane sees the end once nothing holds its inbox, a webcam's stream neither.
    drop(inbox);
    drop(streams);
    if closed.is_none() {
        conn.close(NO_ERROR, b"");
    }
    // Held until the page has read a close and ends: the session's streams close with it.
    conn.closed().await;
}

/// A ping of the path of `session`, and the answer to one.
pub fn ping(session: &Session) -> Bytes {
    datagram(&session.prefixes().datagram, &[OPCODE_HERE])
}

/// The data plane's ends of `session`, once the page opened its control stream, and whether it
/// tried the path before that. The lane and the reader run on `thread`, where QUIC's side is.
pub async fn open(
    session: Session,
    path: Arc<Path>,
    line: Arc<Line>,
    thread: &Handle,
) -> Result<(Out, In, PathLink, bool), LinkError> {
    let conn = session.conn.clone();
    let here = ping(&session);
    // A page may try the path before it takes the session: its pings are answered, and nothing
    // else is known of it until its control stream comes.
    let mut tried = false;
    let (control, mut recv) = loop {
        tokio::select! {
            stream = conn.accept_bi() => break stream?,
            got = conn.read_datagram() => {
                if got?.ends_with(&[OPCODE_HERE]) {
                    tried = true;
                    let _ = conn.send_datagram(here.clone());
                }
            }
        }
    };
    if !is_session_bi(&mut recv).await {
        return Err(LinkError::NoControl);
    }
    let _ = control.set_priority(i32::MAX);
    let lane = Arc::new(Lane::default());
    let control = Control {
        conn: conn.clone(),
        path: path.clone(),
        due: Arc::default(),
        lane: lane.clone(),
        stream: Arc::new(tokio::sync::Mutex::new(control)),
    };
    let (lane_tx, lane_rx) = mpsc::unbounded_channel();
    let (requests, asked) = mpsc::channel(REQUESTS_MAX);
    let writer = LaneWriter {
        conn: conn.clone(),
        path: path.clone(),
        lane: lane.clone(),
        prefixes: session.prefixes(),
        sent: VecDeque::new(),
        sent_bytes: 0,
        requests: asked,
        spare: Spare::new(Instant::now()),
        even_at: Instant::now(),
        lost: false,
        waiting: SHARDS_WAITING,
        control: control.clone(),
    };
    let lane_conn = conn.clone();
    thread.spawn(async move {
        // Without the lane the session shows nothing more, and the page opens another.
        if let Err(e) = writer.run(lane_rx).await {
            debug!(target: "ws", "WebTransport session of {} ends: {e}", lane_conn.remote_address());
            cut(&lane_conn);
        }
    });
    let closing = Arc::new(OnceLock::new());
    let writer = Writer {
        prefixes: session.prefixes(),
        conn,
        control,
        lane: lane.clone(),
        lane_tx,
        loose: Arc::new(Semaphore::new(LOOSE_MAX)),
        closing: closing.clone(),
        bulks: 0,
        controls: 0,
        ordered: 0,
    };
    let out = futures::sink::unfold(writer, |mut writer, message| async move {
        let sent = writer.send(message).await;
        // What comes after a close fails too, and the page has still to read that.
        if sent.is_err() && writer.closing.get().is_none() {
            cut(&writer.conn);
        }
        sent.map(|()| writer)
    });
    let (tx, mut rx) = mpsc::channel(READ_AHEAD);
    let inbox = Inbox {
        tx,
        room: Arc::new(Semaphore::new(READ_AHEAD_BYTES)),
    };
    let reader = run_reader(
        session,
        recv,
        inbox,
        lane.clone(),
        requests,
        closing,
        path.clone(),
    );
    thread.spawn(reader);
    let messages = futures::stream::poll_fn(move |cx| {
        rx.poll_recv(cx).map(|got| got.map(|(message, _)| message))
    });
    Ok((
        Box::pin(out),
        Box::pin(messages),
        PathLink { lane, path, line },
        tried,
    ))
}

/// End the connection, unless it ended already: what ended it first says whether the page left.
fn cut(conn: &Connection) {
    if conn.close_reason().is_none() {
        conn.close(NO_ERROR, b"");
    }
}

/// End the connection: at once for a dead peer, else once the page has read what was written and
/// ends it. It is given the time a lossy path may take to bring the close, since a page that missed
/// it takes the end for a cut and comes back.
pub async fn finish(conn: &Connection, dead: bool) {
    if !dead {
        let wait = Duration::from_secs(5);
        let _ = tokio::time::timeout(wait, conn.closed()).await;
    }
    conn.close(NO_ERROR, b"");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_let_go_is_told_from_one_not_sent_yet() {
        let now = Instant::now();
        let sent: VecDeque<Sent> = [u32::MAX, 0, 2]
            .map(|number| Sent {
                bulk: Bulk {
                    number,
                    controls: 0,
                    data: Bytes::new(),
                    at: now,
                },
                shards: Vec::new(),
                size: 0,
                at: now,
                again: None,
            })
            .into();
        assert_eq!(kept(&sent, 0).unwrap(), Some(1), "over the count's wrap");
        assert_eq!(kept(&sent, 1).unwrap(), None, "went on a stream");
        assert_eq!(kept(&sent, 3).unwrap(), None, "is on its way");
        assert!(matches!(kept(&sent, u32::MAX - 1), Err(LinkError::Gone(_))));
        assert_eq!(kept(&VecDeque::new(), 7).unwrap(), None);
    }

    /// What a page sends ahead of what the data plane reads is held to one message or a little.
    #[tokio::test]
    async fn what_is_read_ahead_is_bounded_by_its_bytes() {
        let (tx, mut rx) = mpsc::channel(READ_AHEAD);
        let inbox = Inbox {
            tx,
            room: Arc::new(Semaphore::new(READ_AHEAD_BYTES)),
        };
        let long = || Message::binary(vec![0; WS_MAX_MESSAGE_BYTES]);
        assert!(inbox.put(long()).await);
        let second = inbox.put(long());
        tokio::pin!(second);
        let waits = tokio::time::timeout(Duration::from_millis(50), &mut second);
        assert!(waits.await.is_err(), "a second message is held");
        inbox.put_now(Message::binary(vec![OPCODE_MIC; 100]));
        drop(rx.recv().await.unwrap());
        assert!(second.await);
        let (message, _) = rx.recv().await.unwrap();
        assert_eq!(message.unwrap().as_payload().len(), WS_MAX_MESSAGE_BYTES);
        assert!(rx.try_recv().is_err(), "the microphone's packet was late");
        for _ in 0..READ_AHEAD {
            inbox.put_now(Message::binary(vec![OPCODE_MIC; 100]));
        }
        assert!(rx.try_recv().is_ok());
    }

    /// Frames are taken while few wait, so the time one waits counts from when it was ready, and
    /// left with their sender past that.
    /// However many shards come at once, no more than two leave together, and the rate is kept by
    /// timers that run late.
    #[test]
    fn shards_leave_evenly_at_the_pace_of_their_path() {
        let (start, pace, len) = (Instant::now(), 750_000, 1200);
        for late in [0, 1] {
            let (mut now, mut next) = (start, start);
            let mut left: Vec<Instant> = Vec::new();
            for _ in 0..1000 {
                let at = after(&mut next, now, len, pace, 2 * TICK);
                if at > now {
                    now = at + Duration::from_millis(late);
                }
                left.push(now);
            }
            for few in left.windows(4) {
                let between = few[3].duration_since(few[0]);
                assert!(
                    between > Duration::from_millis(1),
                    "four within {between:?}"
                );
            }
            let rate = 1000.0 * len as f64 / now.duration_since(start).as_secs_f64();
            assert!(
                (0.97..1.03).contains(&(rate / pace as f64)),
                "{rate:.0} B/s"
            );
        }
    }

    /// Of a large frame what a socket holds leaves at once, and the rest as it is read; one that
    /// fits is not held back, and neither is the next.
    #[test]
    fn a_frame_leaves_in_what_a_socket_holds() {
        let held = Duration::from_secs_f64(SOCKET_HOLDS as f64 / SOCKET_READS as f64);
        let (start, len) = (Instant::now(), 1149);
        let mut next = start;
        let mut frame = |began: Instant, bytes: usize| {
            let mut now = began;
            let mut at_once = 0;
            for _ in 0..bytes / len {
                let at = after(&mut next, now, len, SOCKET_READS, held);
                now = now.max(at);
                at_once += usize::from(now == began) * len;
            }
            (at_once, now - began)
        };
        let interval = Duration::from_micros(16_667);
        for turn in 0..3 {
            let began = start + interval * (2 * turn + 1);
            let (at_once, took) = frame(began, 125_000);
            assert!(at_once.abs_diff(SOCKET_HOLDS) <= 2 * len, "{at_once}");
            assert!(took < Duration::from_millis(1), "{took:?}");
            assert_eq!(
                frame(began + interval, 40_000),
                (40_000 / len * len, Duration::ZERO)
            );
        }
    }

    /// Shards fill the kernel's larger sends only where they are gone at once: the sound behind
    /// them waits no longer for it than [`NO_TIME`] on any path, and on a narrow one not at all.
    #[test]
    fn more_shards_wait_only_where_they_leave_at_once() {
        let ms = Duration::from_millis;
        for (window, round_trip, waiting) in [
            // The window a session opens at, over a home's network and across an ocean.
            (38_400, Duration::from_micros(400), SHARDS_WAITING_MOST),
            (38_400, ms(100), SHARDS_WAITING),
            // 2 and 60 Mbit/s over 50 ms.
            (12_500, ms(50), SHARDS_WAITING),
            (375_000, ms(50), 15_000),
            (38_400, Duration::ZERO, SHARDS_WAITING_MOST),
        ] {
            let got = shards_waiting(window, round_trip);
            assert_eq!(got, waiting, "{window} bytes over {round_trip:?}");
            let rate = window as f64 / round_trip.as_secs_f64();
            let longer = (got - SHARDS_WAITING) as f64 / rate;
            assert!(longer <= NO_TIME.as_secs_f64());
        }
    }

    #[test]
    fn a_short_queue_waits_in_the_link_and_the_rest_with_its_sender() {
        let lane = Arc::new(Lane::default());
        let link = PathLink {
            lane: lane.clone(),
            path: Arc::default(),
            line: Arc::default(),
        };
        let ago = |ms| Instant::now().checked_sub(Duration::from_millis(ms));
        for (pending, front, takes) in [
            (0, None, true),
            (60_000, ago(5000), true),
            (100_000, ago(100), true),
            (100_000, ago(5000), false),
        ] {
            lane.pending.store(pending, Ordering::Release);
            *lane.front.lock() = front;
            assert_eq!(link.takes_bulk(), takes, "{pending} bytes wait");
        }
    }
}
