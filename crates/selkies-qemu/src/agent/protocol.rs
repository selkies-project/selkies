// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the SPICE guest agent and its peer write on the port `com.redhat.spice.0`.
//!
//! The stream is chunks, each the number of a port and a length, both 32 bits, all numbers little
//! endian. A message is a header (version, type, 64 bits nobody uses, length) and its body, and
//! goes over one or more chunks of its port; a chunk holds no more than one message. The tokens
//! of the SPICE protocol are between its server and its client and do not come here, where the
//! stream's own back pressure holds.
//!
//! Everything read is the guest's: [`Reader`] takes memory only for bytes that came, skips a
//! message larger than its type has reason to be, and refuses a stream that is out of step.

use std::collections::VecDeque;

use bytes::Bytes;

/// The largest copy carried in either direction, as large as a page may send the server.
pub const MAX_COPY: usize = 64 * 1024 * 1024;
/// The largest message of any other type, more than any of them needs.
const MAX_MESSAGE: usize = 128 * 1024;
/// What precedes the bytes of a copy at most: its selection and its kind.
const COPY_HEAD: usize = 8;

const CLIENT_PORT: u32 = 1;
const VERSION: u32 = 1;
const CHUNK_HEAD: usize = 8;
const MESSAGE_HEAD: usize = 20;
/// The most a chunk to the guest holds, a larger one of which it takes for an error.
const MAX_CHUNK: usize = 2048;

/// The types of message the bridge reads or writes.
pub mod kind {
    pub const MOUSE_STATE: u32 = 1;
    pub const SCREENS: u32 = 2;
    pub const CLIPBOARD: u32 = 4;
    pub const CAPABILITIES: u32 = 6;
    pub const GRAB: u32 = 7;
    pub const REQUEST: u32 = 8;
    pub const RELEASE: u32 = 9;
    pub const FILE_START: u32 = 10;
    pub const FILE_STATUS: u32 = 11;
    pub const FILE_DATA: u32 = 12;
    pub const MAX_CLIPBOARD: u32 = 14;
}

/// What one side of the port says it can do, a bit each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities(pub u32);

impl Capabilities {
    pub const MOUSE_STATE: Self = Self(1);
    pub const SCREENS: Self = Self(1 << 1);
    pub const REPLY: Self = Self(1 << 2);
    pub const CLIPBOARD_BY_DEMAND: Self = Self(1 << 5);
    /// Clipboard messages say which selection they are about.
    pub const SELECTION: Self = Self(1 << 6);
    pub const LINES_END_WITH_LF: Self = Self(1 << 8);
    pub const LINES_END_WITH_CRLF: Self = Self(1 << 9);
    pub const MAX_CLIPBOARD: Self = Self(1 << 10);
    pub const NO_FILES: Self = Self(1 << 13);
    pub const FILE_ERRORS: Self = Self(1 << 14);
    pub const NO_RELEASE_ON_REGRAB: Self = Self(1 << 16);
    /// A grab carries the number of grabs before it.
    pub const GRAB_SERIAL: Self = Self(1 << 17);

    /// Whether `one` is among them.
    pub fn has(self, one: Self) -> bool {
        self.0 & one.0 != 0
    }

    /// These and `more`.
    pub const fn and(self, more: Self) -> Self {
        Self(self.0 | more.0)
    }
}

/// What a copy is, by the number the protocol gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Kind {
    Text = 1,
    Png = 2,
    Bmp = 3,
    Tiff = 4,
    Jpeg = 5,
}

impl Kind {
    /// The kinds in the order they are taken where a copy comes in several. Text goes first: what
    /// programs copy as text and as a picture of it is text.
    pub const PREFERRED: [Self; 5] = [Self::Text, Self::Png, Self::Bmp, Self::Tiff, Self::Jpeg];

    /// The mime type a program asks for it by.
    pub fn mime(self) -> &'static str {
        match self {
            Self::Text => "text/plain;charset=utf-8",
            Self::Png => "image/png",
            Self::Bmp => "image/bmp",
            Self::Tiff => "image/tiff",
            Self::Jpeg => "image/jpeg",
        }
    }

    /// Whether `data` is what the kind says, as far as its first bytes tell.
    pub fn fits(self, data: &[u8]) -> bool {
        match self {
            Self::Text => std::str::from_utf8(data).is_ok(),
            Self::Png => data.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Bmp => data.starts_with(b"BM"),
            Self::Tiff => data.starts_with(b"II*\0") || data.starts_with(b"MM\0*"),
            Self::Jpeg => data.starts_with(b"\xff\xd8\xff"),
        }
    }
}

/// A copy, in the one kind it is carried in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    pub kind: Kind,
    pub data: Bytes,
}

/// Where the pointer is on one screen, and what is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mouse {
    pub x: u32,
    pub y: u32,
    pub buttons: u32,
    pub display: u8,
}

/// How the guest's agent answers for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// It has made the file and takes its bytes.
    Send,
    /// It has the whole file.
    Done,
    /// It could not make or write the file.
    Failed,
    /// It does not take the file, for the reason given.
    Refused(&'static str),
}

/// A message of the guest's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromGuest {
    Capabilities {
        /// Whether it wants ours in return, as an agent that starts does.
        asks: bool,
        has: Capabilities,
    },
    /// Something was copied in the guest; `kind` is the best of what it offers that is carried.
    Grab {
        selection: u8,
        serial: Option<u32>,
        kind: Option<Kind>,
    },
    /// A program in the guest pastes.
    Request {
        selection: u8,
        kind: u32,
    },
    Copy {
        selection: u8,
        kind: u32,
        data: Bytes,
    },
    Release {
        selection: u8,
    },
    File {
        id: u32,
        status: FileStatus,
    },
}

/// Takes numbers off the front of a body.
struct Fields(Bytes);

impl Fields {
    fn u32(&mut self) -> Option<u32> {
        let (number, _) = self.0.split_first_chunk()?;
        let number = u32::from_le_bytes(*number);
        let _ = self.0.split_to(4);
        Some(number)
    }

    /// The selection a clipboard message is about: the first where the guest does not say.
    /// An agent that gives up its clipboard as it goes writes the one byte and no padding.
    fn selection(&mut self, guest: Capabilities) -> Option<u8> {
        if !guest.has(Capabilities::SELECTION) {
            return Some(0);
        }
        let selection = *self.0.first()?;
        let _ = self.0.split_to(self.0.len().min(4));
        Some(selection)
    }
}

impl FromGuest {
    /// The message of type `kind` from a guest that can do `guest`; `None` for one too short, and
    /// for a type the bridge has no use for.
    pub fn parse(kind: u32, body: Bytes, guest: Capabilities) -> Option<Self> {
        let mut fields = Fields(body);
        match kind {
            kind::CAPABILITIES => Some(Self::Capabilities {
                asks: fields.u32()? != 0,
                has: Capabilities(fields.u32().unwrap_or(0)),
            }),
            kind::GRAB => {
                let selection = fields.selection(guest)?;
                let serial = if guest.has(Capabilities::GRAB_SERIAL) {
                    Some(fields.u32()?)
                } else {
                    None
                };
                let (offered, _) = fields.0.as_chunks();
                let offers = |kind: &Kind| {
                    offered
                        .iter()
                        .any(|o| u32::from_le_bytes(*o) == *kind as u32)
                };
                Some(Self::Grab {
                    selection,
                    serial,
                    kind: Kind::PREFERRED.into_iter().find(offers),
                })
            }
            kind::REQUEST => Some(Self::Request {
                selection: fields.selection(guest)?,
                kind: fields.u32()?,
            }),
            kind::CLIPBOARD => Some(Self::Copy {
                selection: fields.selection(guest)?,
                kind: fields.u32()?,
                data: fields.0,
            }),
            kind::RELEASE => Some(Self::Release {
                selection: fields.selection(guest)?,
            }),
            kind::FILE_STATUS => Some(Self::File {
                id: fields.u32()?,
                status: match fields.u32()? {
                    0 => FileStatus::Send,
                    1 => FileStatus::Refused("the virtual machine cancelled the transfer"),
                    3 => FileStatus::Done,
                    4 => FileStatus::Refused("the virtual machine has not enough free space"),
                    5 => FileStatus::Refused("the virtual machine's session is locked"),
                    6 => FileStatus::Refused("nobody is logged in to the virtual machine"),
                    7 => FileStatus::Refused("the virtual machine's agent takes no files"),
                    _ => FileStatus::Failed,
                },
            }),
            _ => None,
        }
    }
}

/// Puts the guest's messages together from its stream.
#[derive(Debug, Default)]
pub struct Reader {
    /// The part of a chunk's or a message's header that came so far.
    chunk_head: Vec<u8>,
    message_head: Vec<u8>,
    /// Bytes to come of the chunk being read, and of its message's body.
    chunk_left: usize,
    body_left: usize,
    /// The body so far, and how much of it is kept.
    body: Vec<u8>,
    keeps: usize,
}

/// Moves bytes from the front of `input` until `head` has `size`; whether it does.
fn fill(head: &mut Vec<u8>, size: usize, input: &mut &[u8]) -> bool {
    let (taken, rest) = input.split_at((size - head.len()).min(input.len()));
    head.extend_from_slice(taken);
    *input = rest;
    head.len() == size
}

fn number(head: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]])
}

impl Reader {
    /// Takes bytes from the front of `input` until a message is whole, and returns its type and
    /// body; `None` once `input` is used up. Of a message too large nothing is left, and of a
    /// copy, too large or where none is wanted, what precedes its bytes.
    ///
    /// # Errors
    ///
    /// Says why the stream makes no sense. It cannot be read on from there.
    pub fn next(
        &mut self,
        input: &mut &[u8],
        wants_copy: bool,
    ) -> Result<Option<(u32, Bytes)>, &'static str> {
        while !input.is_empty() {
            if self.chunk_left == 0 {
                if !fill(&mut self.chunk_head, CHUNK_HEAD, input) {
                    break;
                }
                if number(&self.chunk_head, 0) != CLIENT_PORT {
                    return Err("a chunk for another port");
                }
                self.chunk_left = usize::try_from(number(&self.chunk_head, 4))
                    .map_err(|_| "a chunk larger than memory")?;
                self.chunk_head.clear();
                continue;
            }
            let (mut chunk, _) = input.split_at(self.chunk_left.min(input.len()));
            let before = chunk.len();
            let whole = self.read(&mut chunk, wants_copy);
            let used = before - chunk.len();
            self.chunk_left -= used;
            *input = &input[used..];
            if let Some(message) = whole? {
                if self.chunk_left > 0 {
                    return Err("a chunk larger than its message");
                }
                return Ok(Some(message));
            }
        }
        Ok(None)
    }

    /// Reads one message from its chunks' bytes, which it takes from `chunk`.
    fn read(
        &mut self,
        chunk: &mut &[u8],
        wants_copy: bool,
    ) -> Result<Option<(u32, Bytes)>, &'static str> {
        if self.message_head.len() < MESSAGE_HEAD {
            if !fill(&mut self.message_head, MESSAGE_HEAD, chunk) {
                return Ok(None);
            }
            if number(&self.message_head, 0) != VERSION {
                return Err("a message of another version of the protocol");
            }
            self.body_left = usize::try_from(number(&self.message_head, 16))
                .map_err(|_| "a message larger than memory")?;
            let (whole, otherwise) = match number(&self.message_head, 4) {
                kind::CLIPBOARD if wants_copy => (MAX_COPY + COPY_HEAD, COPY_HEAD),
                kind::CLIPBOARD => (COPY_HEAD, COPY_HEAD),
                _ => (MAX_MESSAGE, 0),
            };
            self.keeps = if self.body_left <= whole {
                self.body_left
            } else {
                otherwise
            };
        }
        let (bytes, rest) = chunk.split_at(self.body_left.min(chunk.len()));
        *chunk = rest;
        self.body_left -= bytes.len();
        let room = self.keeps - self.body.len();
        self.body.extend_from_slice(&bytes[..room.min(bytes.len())]);
        if self.body_left > 0 {
            return Ok(None);
        }
        let kind = number(&self.message_head, 4);
        self.message_head.clear();
        Ok(Some((kind, std::mem::take(&mut self.body).into())))
    }

    /// How many bytes are held of a message that is not whole.
    pub fn held(&self) -> usize {
        self.body.len()
    }
}

/// Messages on their way to the guest.
#[derive(Debug, Default)]
pub struct Writer {
    /// Each message as its header with the fields before its data, and the data.
    messages: VecDeque<(Bytes, Bytes)>,
}

impl Writer {
    /// Adds the message of type `kind` whose body is `fields` and then `data`.
    ///
    /// # Panics
    ///
    /// Panics where the body is larger than the protocol can say, 4 GiB.
    pub fn push(&mut self, kind: u32, fields: &[u8], data: Bytes) {
        let size = u32::try_from(fields.len() + data.len()).expect("a message under 4 GiB");
        let mut head = Vec::with_capacity(MESSAGE_HEAD + fields.len());
        for word in [VERSION, kind, 0, 0, size] {
            head.extend_from_slice(&word.to_le_bytes());
        }
        head.extend_from_slice(fields);
        self.messages.push_back((head.into(), data));
    }

    /// How many messages are not written yet.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Whether all are written.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Appends chunks to `out` until it holds `size` bytes or nothing is left.
    pub fn write(&mut self, out: &mut Vec<u8>, size: usize) {
        while out.len() < size
            && let Some((head, data)) = self.messages.front_mut()
        {
            let chunk = (head.len() + data.len()).min(MAX_CHUNK);
            out.extend_from_slice(&CLIENT_PORT.to_le_bytes());
            out.extend_from_slice(&u32::try_from(chunk).unwrap_or(0).to_le_bytes());
            let of_head = head.split_to(chunk.min(head.len()));
            out.extend_from_slice(&of_head);
            out.extend_from_slice(&data.split_to(chunk - of_head.len()));
            if head.is_empty() && data.is_empty() {
                self.messages.pop_front();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(messages: &[(u32, &[u8], Bytes)]) -> Vec<u8> {
        let mut writer = Writer::default();
        for (kind, fields, data) in messages {
            writer.push(*kind, fields, data.clone());
        }
        let mut out = Vec::new();
        writer.write(&mut out, usize::MAX);
        out
    }

    fn read(mut stream: &[u8], piece: usize) -> Result<Vec<(u32, Bytes)>, &'static str> {
        let mut reader = Reader::default();
        let mut got = Vec::new();
        while !stream.is_empty() {
            let (mut input, rest) = stream.split_at(piece.min(stream.len()));
            stream = rest;
            while let Some(message) = reader.next(&mut input, true)? {
                got.push(message);
            }
        }
        Ok(got)
    }

    #[test]
    fn a_stream_reads_the_same_however_it_is_cut() {
        let picture = Bytes::from(vec![7_u8; 5000]);
        let messages: [(u32, &[u8], Bytes); 3] = [
            (kind::CLIPBOARD, &[0, 0, 0, 0, 2, 0, 0, 0], picture),
            (kind::RELEASE, &[], Bytes::new()),
            (kind::CAPABILITIES, &[1, 0, 0, 0, 9, 0, 0, 0], Bytes::new()),
        ];
        let stream = written(&messages);
        let whole = read(&stream, stream.len()).unwrap();
        assert_eq!(whole.len(), 3);
        assert_eq!(whole[0].1.len(), 5008);
        for piece in [1, 7, 8, 27, 2048] {
            assert_eq!(read(&stream, piece).unwrap(), whole, "in pieces of {piece}");
        }
        // Cut short, the last message is not there.
        assert_eq!(read(&stream[..stream.len() - 1], 64).unwrap().len(), 2);
    }

    #[test]
    fn a_stream_out_of_step_is_refused() {
        let stream = written(&[(kind::RELEASE, &[0; 4], Bytes::new())]);
        let with = |at: usize, value: u8| {
            let mut stream = stream.clone();
            stream[at] = value;
            read(&stream, 5)
        };
        assert_eq!(with(0, 2), Err("a chunk for another port"));
        assert_eq!(
            with(8, 2),
            Err("a message of another version of the protocol")
        );
        assert_eq!(with(24, 3), Err("a chunk larger than its message"));
        // A longer body than comes is waited for.
        assert_eq!(with(24, 5), Ok(vec![]));
    }

    #[test]
    fn a_message_takes_memory_only_for_what_came_and_may() {
        // 4 GiB announced and 100 bytes sent, of a type with small messages and of a copy.
        for kind in [kind::GRAB, kind::CLIPBOARD, 99] {
            let mut stream = Vec::new();
            for word in [CLIENT_PORT, u32::MAX, VERSION, kind, 0, 0, u32::MAX - 20] {
                stream.extend_from_slice(&word.to_le_bytes());
            }
            stream.extend_from_slice(&[1; 100]);
            let mut reader = Reader::default();
            assert_eq!(reader.next(&mut stream.as_slice(), true), Ok(None));
            let head = if kind == kind::CLIPBOARD {
                COPY_HEAD
            } else {
                0
            };
            assert_eq!(reader.held(), head);
        }
        // A copy nobody asked for is passed over, and what follows it is read.
        let stream = written(&[
            (
                kind::CLIPBOARD,
                &[2; COPY_HEAD],
                Bytes::from(vec![0; 90_000]),
            ),
            (kind::RELEASE, &[], Bytes::new()),
        ]);
        let mut reader = Reader::default();
        let mut input = stream.as_slice();
        assert_eq!(
            reader.next(&mut input, false),
            Ok(Some((kind::CLIPBOARD, vec![2; COPY_HEAD].into())))
        );
        assert_eq!(
            reader.next(&mut input, false),
            Ok(Some((kind::RELEASE, Bytes::new())))
        );
    }

    #[test]
    fn messages_too_short_for_their_type_are_left() {
        let linux = Capabilities::SELECTION.and(Capabilities::GRAB_SERIAL);
        for kind in 0..20 {
            for size in 0..12 {
                let body = Bytes::from(vec![0; size]);
                let _ = FromGuest::parse(kind, body.clone(), linux);
                let _ = FromGuest::parse(kind, body, Capabilities::default());
            }
        }
        let parse = |kind, body: &'static [u8]| FromGuest::parse(kind, body.into(), linux);
        assert_eq!(parse(kind::GRAB, &[0, 0, 0, 0, 1]), None);
        assert_eq!(parse(kind::FILE_STATUS, &[0, 0, 0, 0]), None);
        // The one byte an agent writes as it goes.
        assert_eq!(
            parse(kind::RELEASE, &[1]),
            Some(FromGuest::Release { selection: 1 })
        );
        assert_eq!(
            parse(
                kind::GRAB,
                &[0, 0, 0, 0, 7, 0, 0, 0, 5, 0, 0, 0, 2, 0, 0, 0, 6, 0, 0, 0]
            ),
            Some(FromGuest::Grab {
                selection: 0,
                serial: Some(7),
                kind: Some(Kind::Png)
            })
        );
    }
}
