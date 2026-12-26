/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Everything the server sends on a session, put back into the order it was written in
//! ([`selkies_wt::order`]), the shards joined and the lost ones asked for ([`selkies_wt::join`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use quinn::{Connection, RecvStream};
use selkies_wt::frame::{self, AGAIN_MAX, Framed, Kind, LANE_HEADER, LANE_LOOSE};
use selkies_wt::join::{Joiner, Whole};
use selkies_wt::order::{Order, Turn};
use selkies_wt::repair::OPCODE_SHARD;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_websockets::{CloseCode, Message};
use web_transport_proto::{StreamUni, VarInt};

use super::session::{Held, LOOK, OPCODE_HERE, Outgoing};
use crate::link::{Incoming, LinkError};
use crate::ws::protocol::MAX_REASSEMBLED_BYTES;

/// How often lost shards are looked for while a message waits for some.
const ASK: Duration = Duration::from_millis(4);
/// How long nothing may come before the server is pinged, and before the session counts as silent. A
/// still screen is quiet too, so the pings go out more often than a lossy path loses.
const QUIET: Duration = Duration::from_secs(1);
const SILENT: Duration = Duration::from_secs(2);
/// The largest message taken off a stream.
const MESSAGE_MAX: usize = 2 * MAX_REASSEMBLED_BYTES;
/// The longest reason a close carries.
const REASON_MAX: usize = 123;
/// The messages on streams of their own that are read at once.
const STREAMS: usize = 16;

pub(super) struct Reader {
    pub conn: Connection,
    pub outbox: mpsc::Sender<Outgoing>,
    /// What stands ahead of a datagram's payload.
    pub prefix: Bytes,
    /// The bulk messages handed over, which the server then keeps no longer.
    pub taken: Arc<AtomicU32>,
    pub silence: watch::Sender<bool>,
    pub inbox: mpsc::Sender<Result<Incoming, LinkError>>,
    pub _held: Held,
}

/// Why the reading ended without an error: the session's reader is gone, or the session was closed.
struct Ended;

enum Stop {
    Ended,
    Broken(String),
}

impl From<Ended> for Stop {
    fn from(_: Ended) -> Stop {
        Stop::Ended
    }
}

fn broken(what: impl std::fmt::Display) -> Stop {
    Stop::Broken(what.to_string())
}

/// What the messages of the session are put together in.
#[derive(Default)]
struct Joined {
    shards: Joiner,
    order: Order,
    newest: Option<u32>,
}

/// One message off a stream of its own: its lane, its number, and the control messages before it.
/// `None` for a stream that is not the session's, HTTP/3's own among them, which is held open.
async fn read_bulk(mut recv: RecvStream) -> (Option<(u8, Whole)>, Option<RecvStream>) {
    let ours = match VarInt::read(&mut recv).await {
        Ok(kind) if StreamUni(kind) == StreamUni::WEBTRANSPORT => {
            VarInt::read(&mut recv).await.is_ok()
        }
        _ => false,
    };
    if !ours {
        return (None, Some(recv));
    }
    let Ok(mut all) = recv
        .read_to_end(LANE_HEADER + MESSAGE_MAX)
        .await
        .map(Bytes::from)
    else {
        return (None, None);
    };
    let Some(&[lane, a, b, c, d, e, f, g, h]) = all.first_chunk::<LANE_HEADER>() else {
        return (None, None);
    };
    let whole = Whole {
        number: u32::from_be_bytes([a, b, c, d]),
        controls: u32::from_be_bytes([e, f, g, h]),
        data: all.split_off(LANE_HEADER),
    };
    (Some((lane, whole)), None)
}

/// The close a payload names, as a WebSocket's: without a code where it has none that one may carry,
/// and its reason no longer than one takes.
fn close_message(payload: &[u8]) -> Message {
    let code = payload
        .first_chunk::<2>()
        .map(|code| u16::from_be_bytes(*code));
    let code = code.and_then(|code| CloseCode::try_from(code).ok());
    let reason = String::from_utf8_lossy(payload.get(2..).unwrap_or_default());
    let end = (0..=REASON_MAX)
        .rev()
        .find(|end| reason.is_char_boundary(*end));
    let reason = reason.get(..end.unwrap_or(0)).unwrap_or(&reason);
    Message::close(code.filter(|code| !code.is_reserved()), reason)
}

impl Reader {
    pub async fn run(self, control: RecvStream, connect: RecvStream) {
        let stopped = self.read(control, connect).await;
        if let Err(Stop::Broken(why)) = stopped {
            let _ = self.inbox.send(Err(LinkError::WebTransport(why))).await;
        }
    }

    async fn hand(&self, incoming: Incoming) -> Result<(), Stop> {
        let handed = self.inbox.send(Ok(incoming)).await;
        handed.map_err(|_| Stop::Ended)
    }

    /// Queue a message for the control stream. A server that takes none is as good as gone, and is
    /// not waited for: it may itself be waiting for this end to read.
    fn say(&self, kind: Kind, payload: Bytes) -> Result<(), Stop> {
        let said = self.outbox.try_send((kind, payload));
        said.map_err(|_| broken("the server takes no messages"))
    }

    fn ping(&self) {
        let mut ping = BytesMut::from(self.prefix.as_ref());
        ping.put_u8(OPCODE_HERE);
        let _ = self.conn.send_datagram(ping.freeze());
    }

    async fn read(&self, mut control: RecvStream, mut connect: RecvStream) -> Result<(), Stop> {
        let mut framed = frame::Reader::new(MESSAGE_MAX);
        let mut joined = Joined::default();
        let mut streams = JoinSet::new();
        let mut own = Vec::new();
        let mut look = tokio::time::interval(LOOK);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ask = tokio::time::interval(ASK);
        ask.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (mut heard, mut looked) = (Instant::now(), Instant::now());
        loop {
            tokio::select! {
                got = self.conn.read_datagram() => {
                    let got = got.map_err(broken)?;
                    heard = Instant::now();
                    self.datagram(&mut joined, &got, heard).await?;
                }
                chunk = control.read_chunk(64 * 1024, true) => {
                    let Some(chunk) = chunk.map_err(broken)? else {
                        return Err(broken("the server ended the control stream"));
                    };
                    heard = Instant::now();
                    framed.push(&chunk.bytes);
                    while let Some(message) = framed.message().map_err(broken)? {
                        self.control(&mut joined, message, heard).await?;
                    }
                }
                stream = self.conn.accept_uni(), if streams.len() < STREAMS => {
                    streams.spawn(read_bulk(stream.map_err(broken)?));
                }
                Some(read) = streams.join_next() => {
                    let (message, kept) = read.map_err(broken)?;
                    heard = Instant::now();
                    // HTTP/3 has two more of its own; what a server opens beyond them is let go.
                    own.extend(kept.filter(|_| own.len() < 4));
                    match message {
                        Some((LANE_LOOSE, whole)) => {
                            self.hand(Incoming::Message(Message::binary(whole.data))).await?;
                        }
                        Some((_, whole)) => {
                            joined.shards.done(whole.number, heard).map_err(broken)?;
                            self.arrived(&mut joined, whole).await?;
                        }
                        None => {}
                    }
                }
                _ = ask.tick(), if joined.shards.waits() => {
                    for missing in joined.shards.missing(Instant::now()) {
                        let places = missing.places.as_slice();
                        let places = if places.len() > AGAIN_MAX { &[] } else { places };
                        let mut payload = BytesMut::with_capacity(4 + 2 * places.len());
                        payload.put_u32(missing.number);
                        payload.put_slice(places.as_flattened());
                        self.say(Kind::Again, payload.freeze())?;
                    }
                }
                _ = look.tick() => {
                    let now = Instant::now();
                    // Not looked at for a while, the machine having slept: the server gets its time anew.
                    if now - looked > SILENT / 2 {
                        heard = now;
                    }
                    looked = now;
                    if now - heard >= QUIET {
                        self.ping();
                    }
                    let was = *self.silence.borrow();
                    let silent = now - heard >= if was { QUIET } else { SILENT };
                    self.silence.send_if_modified(|said| std::mem::replace(said, silent) != silent);
                }
                () = self.inbox.closed() => return Err(Ended.into()),
                // The CONNECT stream ends with the session.
                ended = connect.read_chunk(1024, true) => {
                    if !matches!(ended, Ok(Some(_))) {
                        return Err(broken("the server ended the session"));
                    }
                }
            }
        }
    }

    async fn datagram(&self, joined: &mut Joined, got: &Bytes, now: Instant) -> Result<(), Stop> {
        // Behind the session's quarter stream id, one connection having one session.
        let id = got.first().map_or(0, |b| 1usize << (b >> 6));
        if got.len() <= id {
            return Ok(());
        }
        let body = got.slice(id..);
        match body[0] {
            OPCODE_SHARD => match joined.shards.push(&body, now).map_err(broken)? {
                Some(whole) => self.arrived(joined, whole).await,
                None => Ok(()),
            },
            OPCODE_HERE => Ok(()),
            // Sound, which waits for nothing.
            _ => self.hand(Incoming::Message(Message::binary(body))).await,
        }
    }

    /// Take a bulk message that came whole, once however often it did.
    async fn arrived(&self, joined: &mut Joined, whole: Whole) -> Result<(), Stop> {
        if joined.order.has(whole.number) {
            return Ok(());
        }
        let past = |last: u32| whole.number.wrapping_sub(last) as i32 > 0;
        let newest = joined.newest.is_none_or(past);
        if newest {
            joined.newest = Some(whole.number);
        }
        let data = whole.data.clone();
        self.hand(Incoming::Arrived { data, newest }).await?;
        let Whole {
            number,
            controls,
            data,
        } = whole;
        joined.order.bulk(number, controls, data).map_err(broken)?;
        self.turns(joined).await
    }

    async fn control(&self, joined: &mut Joined, got: Framed, now: Instant) -> Result<(), Stop> {
        match got.kind {
            Kind::Quiet => return joined.shards.sent(got.mark, now).map_err(broken),
            Kind::Close => {
                joined.order.flush();
                self.turns(joined).await?;
                self.hand(Incoming::Message(close_message(&got.data)))
                    .await?;
                return Err(Ended.into());
            }
            _ => {}
        }
        let ordered = joined.order.control(got.kind, got.mark, got.data);
        ordered.map_err(broken)?;
        self.turns(joined).await
    }

    /// Hand over all whose turn has come.
    async fn turns(&self, joined: &mut Joined) -> Result<(), Stop> {
        while let Some(turn) = joined.order.turn() {
            self.taken.store(joined.order.taken(), Ordering::Relaxed);
            match turn {
                Turn::Bulk(data) | Turn::Control(Kind::Binary, data) => {
                    self.hand(Incoming::Message(Message::binary(data))).await?;
                }
                Turn::Control(Kind::Text, data) => {
                    if std::str::from_utf8(&data).is_err() {
                        return Err(broken("text that is not UTF-8"));
                    }
                    self.hand(Incoming::Message(Message::text(data))).await?;
                }
                // Answered in its place, so that the pong says that all before it arrived.
                Turn::Control(Kind::Ping, data) => self.say(Kind::Pong, data)?,
                Turn::Control(..) => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A peer's close makes a message whatever it holds: the constructor asserts on both.
    #[test]
    fn any_close_a_peer_sends_is_one() {
        let of = |code: u16, reason: &[u8]| [&code.to_be_bytes()[..], reason].concat();
        for payload in [
            Vec::new(),
            vec![3],
            of(1005, b"reserved"),
            of(9, b"no such code"),
            of(65_535, b""),
            of(4000, &[0xff; 123]),
            of(4000, "\u{20ac}".repeat(41).as_bytes()),
        ] {
            assert!(close_message(&payload).is_close());
        }
        let told = close_message(&of(4000, b"server shutting down"));
        let (code, reason) = told.as_close().expect("a close");
        assert_eq!((u16::from(code), reason), (4000, "server shutting down"));
    }
}
