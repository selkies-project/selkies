/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The client's end of a WebSocket (RFC 6455) whose binary messages carry the protocol's bytes,
//! as the bridges in front of virtual machines' consoles serve it.
//!
//! The two directions share nothing but the socket: [`Incoming`] takes the server's frames apart
//! on the thread that reads the session, [`Masker`] frames what the writing thread sends, and a
//! ping's answer is left for that thread too, so no write lands inside another. A frame's payload
//! is handed on as it arrives and never held, whatever length the server gives it.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, BufRead, Read, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha1::{Digest, Sha1};

use super::handshake::Failure;

/// What a server appends to the client's key before it hashes it.
const ACCEPT_SUFFIX: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// The longest response head read.
const MAX_HEAD: u64 = 16 * 1024;
/// The longest payload of a control frame.
const MAX_CONTROL: u64 = 125;

/// The frame types.
mod opcode {
    pub const CONTINUATION: u8 = 0;
    pub const BINARY: u8 = 2;
    pub const CLOSE: u8 = 8;
    pub const PING: u8 = 9;
    pub const PONG: u8 = 10;
}

/// Ask the server at `authority` to turn the connection into a WebSocket at `path`, and check
/// that it did. A bridge that forbids it has refused the settings; any other answer may be for a
/// machine that is not up yet.
pub fn upgrade(
    stream: &mut (impl BufRead + Write),
    authority: &str,
    path: &str,
) -> Result<(), Failure> {
    let mut masker = Masker::default();
    let nonce: Vec<u8> = (0..4).flat_map(|_| masker.next()).collect();
    let key = BASE64.encode(nonce);
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Protocol: binary\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut head = Vec::new();
    let mut limited = stream.take(MAX_HEAD);
    while !head.ends_with(b"\r\n\r\n") {
        let read = limited
            .read_until(b'\n', &mut head)
            .map_err(|e| format!("read: {e}"))?;
        if read == 0 {
            return Err(Failure::Lost(
                "the bridge did not answer the WebSocket handshake".to_string(),
            ));
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.lines();
    let status = lines.next().unwrap_or_default();
    let code = status.split(' ').nth(1);
    if code != Some("101") {
        let why = format!(
            "the bridge answered {:?} in place of a WebSocket; check the URL's path",
            super::wire::printable(status)
        );
        return Err(match code {
            Some("401" | "403") => Failure::Refused(why),
            _ => Failure::Lost(why),
        });
    }
    let accept = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-accept"))
        .map(|(_, value)| value.trim());
    if accept != Some(&accept_of(&key)) {
        return Err(Failure::Lost(
            "the bridge's WebSocket handshake answers another request".to_string(),
        ));
    }
    Ok(())
}

/// The proof a server owes for `key`.
pub(super) fn accept_of(key: &str) -> String {
    let mut hash = Sha1::new();
    hash.update(key.as_bytes());
    hash.update(ACCEPT_SUFFIX);
    BASE64.encode(hash.finalize())
}

/// The masks of the frames a client sends, which a server's side of the network must not be able
/// to foresee: a hash keyed from the operating system's randomness over a counter.
#[derive(Default)]
pub struct Masker {
    keyed: RandomState,
    count: u64,
}

impl Masker {
    fn next(&mut self) -> [u8; 4] {
        let mut hash = self.keyed.build_hasher();
        hash.write_u64(self.count);
        self.count += 1;
        let [a, b, c, d, ..] = hash.finish().to_ne_bytes();
        [a, b, c, d]
    }

    /// `payload` as one masked binary frame.
    pub fn binary(&mut self, payload: &[u8]) -> Vec<u8> {
        self.frame(opcode::BINARY, payload)
    }

    /// The answer to a ping.
    pub fn pong(&mut self, payload: &[u8]) -> Vec<u8> {
        self.frame(opcode::PONG, payload)
    }

    fn frame(&mut self, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        match payload.len() {
            len @ 0..=125 => frame.push(0x80 | len as u8),
            len @ 126..=0xffff => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }
        let mask = self.next();
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
        frame
    }
}

/// The payload bytes of the server's data frames as one stream, which ends at a close frame.
pub struct Incoming<R, P> {
    from: R,
    /// What of the open data frame's payload is unread.
    left: u64,
    closed: bool,
    /// Takes a ping's payload, to be answered by whoever writes.
    pinged: P,
}

impl<R: Read, P: FnMut(Vec<u8>)> Incoming<R, P> {
    pub fn new(from: R, pinged: P) -> Self {
        Self {
            from,
            left: 0,
            closed: false,
            pinged,
        }
    }

    /// Read frame heads, and control frames whole, up to the next data byte or the close.
    fn next_payload(&mut self) -> io::Result<()> {
        while self.left == 0 && !self.closed {
            let mut head = [0; 2];
            self.from.read_exact(&mut head)?;
            let (kind, last) = (head[0] & 15, head[0] & 0x80 != 0);
            let length = match head[1] & 0x7f {
                126 => {
                    let mut length = [0; 2];
                    self.from.read_exact(&mut length)?;
                    u64::from(u16::from_be_bytes(length))
                }
                127 => {
                    let mut length = [0; 8];
                    self.from.read_exact(&mut length)?;
                    u64::from_be_bytes(length)
                }
                short => u64::from(short),
            };
            if head[1] & 0x80 != 0 {
                return Err(io::Error::other("the WebSocket server masked a frame"));
            }
            if head[0] & 0x70 != 0 {
                return Err(io::Error::other(
                    "the WebSocket server used an extension nobody asked for",
                ));
            }
            match kind {
                opcode::CONTINUATION | opcode::BINARY => self.left = length,
                opcode::CLOSE | opcode::PING | opcode::PONG if last && length <= MAX_CONTROL => {
                    let mut payload = vec![0; length as usize];
                    self.from.read_exact(&mut payload)?;
                    match kind {
                        opcode::CLOSE => self.closed = true,
                        opcode::PING => (self.pinged)(payload),
                        _ => {}
                    }
                }
                _ => {
                    return Err(io::Error::other(format!(
                        "the WebSocket server sent a frame of type {kind} and {length} bytes"
                    )));
                }
            }
        }
        Ok(())
    }
}

impl<R: Read, P: FnMut(Vec<u8>)> Read for Incoming<R, P> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.next_payload()?;
        let room = usize::try_from(self.left).map_or(bytes.len(), |left| left.min(bytes.len()));
        if room == 0 {
            return Ok(0);
        }
        let read = self.from.read(&mut bytes[..room])?;
        self.left -= read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(frames: &[u8]) -> (io::Result<Vec<u8>>, Vec<Vec<u8>>) {
        let mut pings = Vec::new();
        let mut payload = Vec::new();
        let read = Incoming::new(frames, |ping| pings.push(ping)).read_to_end(&mut payload);
        (read.map(|_| payload), pings)
    }

    #[test]
    fn a_servers_proof_is_the_one_the_standards_example_gives() {
        assert_eq!(
            accept_of("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn data_runs_on_across_frames_and_the_pings_between_them() {
        let mut frames = vec![0x02, 2, b'a', b'b', 0x89, 3, 1, 2, 3, 0x80, 126, 0, 1, b'c'];
        frames.extend([
            0x82, 0, 0x8a, 1, 9, 0x82, 1, b'd', 0x88, 2, 3, 0xe8, 0x82, 1, b'x',
        ]);
        let (payload, pings) = read_all(&frames);
        assert_eq!(payload.unwrap(), b"abcd", "nothing is read past the close");
        assert_eq!(pings, [vec![1, 2, 3]]);
    }

    #[test]
    fn a_frame_the_protocol_forbids_ends_the_stream() {
        let masked = [0x82, 0x81, 0, 0, 0, 0, b'a'];
        let text = [0x81, 1, b'a'];
        let compressed = [0xc2, 1, b'a'];
        let long_ping = [0x89, 126, 1, 0];
        for frames in [&masked[..], &text, &compressed, &long_ping] {
            assert!(read_all(frames).0.is_err(), "{frames:?}");
        }
    }

    #[test]
    fn a_frame_of_any_stated_length_holds_no_more_than_was_read() {
        let mut frames = vec![0x82, 127];
        frames.extend(u64::MAX.to_be_bytes());
        frames.extend(b"abc");
        let mut incoming = Incoming::new(&frames[..], |_| {});
        let mut bytes = [0; 64];
        assert_eq!(incoming.read(&mut bytes).unwrap(), 3);
        assert_eq!(&bytes[..3], b"abc");
    }

    #[test]
    fn a_frame_sent_is_masked_and_unmasks_to_its_payload_at_every_length() {
        let mut masker = Masker::default();
        for (len, head) in [(5, 2), (126, 4), (70_000, 10)] {
            let payload: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let frame = masker.binary(&payload);
            assert_eq!(frame[0], 0x82);
            assert_eq!(frame[1] & 0x80, 0x80);
            let (mask, body) = frame[head..].split_at(4);
            let sent: Vec<u8> = body
                .iter()
                .zip(mask.iter().cycle())
                .map(|(b, m)| b ^ m)
                .collect();
            assert_eq!(sent, payload);
        }
        assert_ne!(masker.next(), masker.next());
    }
}
