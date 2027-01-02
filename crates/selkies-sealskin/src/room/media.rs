/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The packets of a room's cameras and microphones.
//!
//! Each begins with the eight letters its sender is known by, which the server compares with its own
//! record, and a byte for what it is. A camera's picture has a byte behind that whether it is a key
//! frame, and sound one that is always zero. Sound without a codec, which a browser that has none
//! sends, has no such byte.

/// A camera's picture: VP8.
const VIDEO: u8 = 0x01;
/// Opus at 48 kHz in one channel.
const SOUND: u8 = 0x02;
/// Samples of 16 bits at 16 kHz in one channel, least byte first.
const SAMPLES: u8 = 0x04;

/// What of a packet stands before its payload.
const HEAD: usize = 10;
/// The largest packet the server passes on.
pub const MOST: usize = 1024 * 1024;
/// The largest sound of one packet: 120 ms at Opus' highest rate, and as long in samples.
const MOST_SOUND: usize = 8 * 1024;

/// By which a room's packets name their sender: eight letters, new with each connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicId([u8; 8]);

impl PublicId {
    /// The id a room's state names.
    #[must_use]
    pub fn read(id: &str) -> Option<Self> {
        id.as_bytes().try_into().ok().map(Self)
    }
}

impl From<PublicId> for u64 {
    /// The id as a number, for who keeps things by it.
    fn from(id: PublicId) -> Self {
        Self::from_be_bytes(id.0)
    }
}

/// What a packet holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Picture { key: bool },
    Opus,
    Samples,
}

/// A packet of somebody's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    pub from: PublicId,
    pub kind: Kind,
    pub payload: &'a [u8],
}

impl<'a> Packet<'a> {
    /// Reads a packet; `None` for one that is none, or that holds nothing.
    #[must_use]
    pub fn read(bytes: &'a [u8]) -> Option<Self> {
        let (from, rest) = bytes.split_first_chunk::<8>()?;
        let (&kind, rest) = rest.split_first()?;
        let (kind, payload) = match kind {
            VIDEO => {
                let (&flag, payload) = rest.split_first()?;
                (Kind::Picture { key: flag == 1 }, payload)
            }
            SOUND => (Kind::Opus, rest.get(1..)?),
            SAMPLES => (Kind::Samples, rest),
            _ => return None,
        };
        let most = match kind {
            Kind::Picture { .. } => MOST,
            Kind::Opus | Kind::Samples => MOST_SOUND,
        };
        (!payload.is_empty() && payload.len() <= most).then_some(Self {
            from: PublicId(*from),
            kind,
            payload,
        })
    }

    /// The bytes of the packet.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(HEAD + self.payload.len());
        bytes.extend_from_slice(&self.from.0);
        match self.kind {
            Kind::Picture { key } => bytes.extend([VIDEO, u8::from(key)]),
            Kind::Opus => bytes.extend([SOUND, 0]),
            Kind::Samples => bytes.push(SAMPLES),
        }
        bytes.extend_from_slice(self.payload);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_is_read_as_the_room_page_writes_it() {
        let from = PublicId::read("a1b2c3d4").expect("an id");
        for (bytes, kind) in [
            (&b"a1b2c3d4\x01\x01xyz"[..], Kind::Picture { key: true }),
            (b"a1b2c3d4\x01\x00xyz", Kind::Picture { key: false }),
            (b"a1b2c3d4\x02\x00xyz", Kind::Opus),
            (b"a1b2c3d4\x04xyz", Kind::Samples),
        ] {
            let packet = Packet::read(bytes).expect("a packet");
            assert_eq!(
                (packet.from, packet.kind, packet.payload),
                (from, kind, &b"xyz"[..])
            );
            assert_eq!(packet.to_bytes(), bytes);
        }
    }

    #[test]
    fn what_is_no_packet_is_nothing() {
        assert_eq!(PublicId::read("a1b2"), None);
        for bytes in [
            &b""[..],
            b"a1b2c3d4",
            b"a1b2c3d4\x01",
            b"a1b2c3d4\x01\x01",
            b"a1b2c3d4\x02\x00",
            b"a1b2c3d4\x03\x01configuration",
            b"a1b2c3d4\x7f\x01xyz",
        ] {
            assert_eq!(Packet::read(bytes), None, "{bytes:?}");
        }
        let long = [&b"a1b2c3d4\x02\x00"[..], &vec![0; MOST_SOUND + 1]].concat();
        assert_eq!(Packet::read(&long), None);
    }
}
