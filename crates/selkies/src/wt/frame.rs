/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! How the messages of the data plane (`ws::protocol`) are framed on WebTransport streams.
//!
//! The control stream, and a page's stream of its own, carry messages one after the other behind
//! a header of [`HEADER`] bytes: the kind, the payload's length, and a mark, both `u32`
//! big-endian. The server's mark is the number of bulk messages sent before this one, which the
//! page hands over first; 0 waits for none. A page's is the number it has handed over, which it
//! asks for no more.
//!
//! A bulk message (a video frame, a JPEG stripe, padding) comes in datagrams (`wt::repair`) or on
//! a stream to itself: a lane byte, the message's number in the lane, the number of control
//! messages sent before it, then the message to the stream's end. The page hands bulk messages
//! over in the lane's order, each once those control messages have been. A [`LANE_LOOSE`] message
//! is handed over as it comes: audio too large for a datagram.

use bytes::{Buf, Bytes, BytesMut};

/// What a framed message is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text = 1,
    Binary = 2,
    Ping = 3,
    Pong = 4,
    /// A close code (`u16`, big-endian) and its reason; the last message of a stream.
    Close = 5,
    /// A page's request for shards of a bulk message ([`again`]).
    Again = 6,
    /// Nothing but its mark: the lane went quiet, and what it sent last has nothing behind it
    /// that would show it lost.
    Quiet = 7,
}

/// The most shards a page asks for in one request; a page that misses more asks for all.
pub const AGAIN_MAX: usize = 1024;
/// The longest payload of a ping, a pong, or a close, as over a WebSocket.
const SHORT_MAX: usize = 125;

impl Kind {
    fn of(byte: u8) -> Option<Kind> {
        Some(match byte {
            1 => Kind::Text,
            2 => Kind::Binary,
            3 => Kind::Ping,
            4 => Kind::Pong,
            5 => Kind::Close,
            6 => Kind::Again,
            7 => Kind::Quiet,
            _ => return None,
        })
    }

    /// The longest payload of the kind, where a message may have `max`.
    fn longest(self, max: usize) -> usize {
        match self {
            Kind::Text | Kind::Binary => max,
            Kind::Again => 4 + 2 * AGAIN_MAX,
            Kind::Ping | Kind::Pong | Kind::Close | Kind::Quiet => SHORT_MAX,
        }
    }
}

/// Bytes ahead of a framed message's payload.
pub const HEADER: usize = 9;
/// Bytes ahead of a bulk message on its stream.
pub const LANE_HEADER: usize = 9;
/// The lane whose messages the page hands over in order.
pub const LANE_BULK: u8 = 0;
/// A message of no lane.
pub const LANE_LOOSE: u8 = 1;

/// The header of a framed message.
pub fn header(kind: Kind, len: u32, mark: u32) -> [u8; HEADER] {
    let mut out = [0; HEADER];
    out[0] = kind as u8;
    out[1..5].copy_from_slice(&len.to_be_bytes());
    out[5..9].copy_from_slice(&mark.to_be_bytes());
    out
}

/// The header of a bulk message's stream.
pub fn lane_header(lane: u8, number: u32, controls: u32) -> [u8; LANE_HEADER] {
    let mut out = [0; LANE_HEADER];
    out[0] = lane;
    out[1..5].copy_from_slice(&number.to_be_bytes());
    out[5..9].copy_from_slice(&controls.to_be_bytes());
    out
}

/// Why a peer's stream is no stream of messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("message kind {0}")]
    Kind(u8),
    #[error("message of {0} bytes")]
    TooLarge(u32),
}

/// A message off a peer's stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Framed {
    pub kind: Kind,
    pub mark: u32,
    pub data: Bytes,
}

/// Messages off a peer's stream. A length over its kind's limit is refused as its header is read,
/// and what a header announces is held only as it arrives.
pub struct Reader {
    held: BytesMut,
    max: usize,
}

impl Reader {
    pub fn new(max: usize) -> Reader {
        Reader {
            held: BytesMut::new(),
            max,
        }
    }

    /// Take the stream's next bytes.
    pub fn push(&mut self, chunk: &[u8]) {
        self.held.extend_from_slice(chunk);
    }

    /// The next whole message, `None` until more bytes come.
    pub fn message(&mut self) -> Result<Option<Framed>, FrameError> {
        let Some(head) = self.held.first_chunk::<HEADER>() else {
            return Ok(None);
        };
        let kind = Kind::of(head[0]).ok_or(FrameError::Kind(head[0]))?;
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]);
        let mark = u32::from_be_bytes([head[5], head[6], head[7], head[8]]);
        let size = usize::try_from(len)
            .ok()
            .filter(|size| *size <= kind.longest(self.max))
            .ok_or(FrameError::TooLarge(len))?;
        if self.held.len() < HEADER + size {
            return Ok(None);
        }
        self.held.advance(HEADER);
        let data = self.held.split_to(size).freeze();
        Ok(Some(Framed { kind, mark, data }))
    }
}

/// What a page asks for again: a bulk message's number, and the block and place of each shard, none
/// for all of them. `None` for a request that is none.
pub fn again(data: &[u8]) -> Option<(u32, &[[u8; 2]])> {
    let (number, places) = data.split_first_chunk::<4>()?;
    let (places, rest) = places.as_chunks::<2>();
    rest.is_empty()
        .then_some((u32::from_be_bytes(*number), places))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_come_whole_however_the_stream_is_cut() {
        let mut wire = Vec::new();
        for (kind, payload) in [
            (Kind::Text, b"kd,65".as_slice()),
            (Kind::Pong, b""),
            (Kind::Binary, &[6, 0, 1, 9]),
        ] {
            wire.extend_from_slice(&header(kind, payload.len() as u32, 0));
            wire.extend_from_slice(payload);
        }
        for cut in 1..wire.len() {
            let mut reader = Reader::new(64);
            let mut got = Vec::new();
            for chunk in wire.chunks(cut) {
                reader.push(chunk);
                while let Some(message) = reader.message().unwrap() {
                    got.push(message);
                }
            }
            assert_eq!(got.len(), 3, "in pieces of {cut}");
            assert_eq!((got[0].kind, got[0].mark), (Kind::Text, 0));
            assert_eq!(got[0].data, b"kd,65"[..]);
            assert_eq!(got[2].data, [6, 0, 1, 9][..]);
        }
    }

    #[test]
    fn a_length_over_the_limit_is_refused_before_its_payload() {
        let mut reader = Reader::new(64);
        reader.push(&header(Kind::Text, 65, 0));
        assert_eq!(reader.message(), Err(FrameError::TooLarge(65)));
        let mut reader = Reader::new(64);
        reader.push(&header(Kind::Binary, u32::MAX, 0));
        assert_eq!(reader.message(), Err(FrameError::TooLarge(u32::MAX)));
        let mut reader = Reader::new(64);
        reader.push(&[9; HEADER]);
        assert_eq!(reader.message(), Err(FrameError::Kind(9)));
        for (kind, longest) in [(Kind::Again, 2052), (Kind::Close, 125), (Kind::Pong, 125)] {
            let mut reader = Reader::new(1 << 20);
            reader.push(&header(kind, longest, 0));
            assert_eq!(reader.message(), Ok(None), "{kind:?}");
            let mut reader = Reader::new(1 << 20);
            reader.push(&header(kind, longest + 1, 0));
            assert_eq!(reader.message(), Err(FrameError::TooLarge(longest + 1)));
        }
    }
}
