/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The framing one USB tunnel speaks over a WebSocket or a WebRTC data
//! channel.
//!
//! Every transport message is one complete frame: a sixteen-byte header and
//! the payload whose length it names, never split and never carrying another
//! frame, so a frame that parses is exactly what the peer sent. `DATA` chunks
//! have no USB/IP packet-boundary meaning; a USB/IP message may span them.
//! The header carries the Selkies outer opcode
//! `0x08` (the byte a message router picks a tunnel frame by), the tunnel
//! protocol version, the frame kind, a reserved byte, the nonzero id of the
//! tunnel the frame belongs to, and the payload length, all big-endian past
//! the first four bytes.
//!
//! Flow runs on credit: the side receiving device bytes grants the other room
//! to send with `CREDIT`, a `DATA` frame spends it, `INITIAL_CREDIT` is what
//! a tunnel starts with and the most one grant may carry, and
//! `MAX_CONNECTION_IN_FLIGHT` is the most bytes one connection may have
//! pending across every tunnel it carries. `MAX_TUNNEL_DATA` keeps a frame
//! inside one transport message whole. `OPEN` starts a tunnel, `CLOSE` and
//! `CLOSED` end it, and the reason and outcome enums say which side ended it
//! and how the device came back.
//!
//! The codec holds the frame's bytes alone: no tunnel state, no sequencing,
//! and no device behind it. A tunnel id is opaque to it beyond being nonzero.

use crate::{CodecError, reported};

/// The Selkies outer opcode every tunnel frame starts with, the byte a
/// WebSocket or WebRTC message router picks a tunnel frame by.
pub const OUTER_OPCODE: u8 = 0x08;

/// The most `DATA` bytes one frame may carry, so a frame always fits one
/// transport message whole.
pub const MAX_TUNNEL_DATA: usize = 16384;

/// The credit a tunnel starts with, and the most one `CREDIT` grant may
/// carry.
pub const INITIAL_CREDIT: u32 = 65536;

/// The most bytes one connection may have in flight across every tunnel it
/// carries.
pub const MAX_CONNECTION_IN_FLIGHT: usize = 262144;

/// The one tunnel protocol version this codec speaks.
const VERSION: u8 = 1;

/// The header every frame starts with: opcode, version, kind, reserved byte,
/// tunnel id, and payload length.
const HEADER: usize = 16;

const KIND_OPEN: u8 = 1;
const KIND_DATA: u8 = 2;
const KIND_CREDIT: u8 = 3;
const KIND_CLOSE: u8 = 4;
const KIND_CLOSED: u8 = 5;

/// Why a tunnel is closing, the one-byte reason a `CLOSE` frame carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The tunnel ended the way tunnels normally do.
    Normal,
    /// The user asked for the device back.
    UserRelease,
    /// The far end went away.
    PeerEof,
    /// The grant that let the tunnel hold the device was withdrawn.
    Revoked,
    /// The transport under the tunnel failed.
    TransportLost,
    /// The peer broke the framing.
    ProtocolError,
    /// The device is gone.
    DeviceLost,
    /// A resource the tunnel needed ran out.
    ResourceLimit,
}

impl CloseReason {
    /// The reason's one-byte value on the wire.
    fn wire(self) -> u8 {
        match self {
            CloseReason::Normal => 1,
            CloseReason::UserRelease => 2,
            CloseReason::PeerEof => 3,
            CloseReason::Revoked => 4,
            CloseReason::TransportLost => 5,
            CloseReason::ProtocolError => 6,
            CloseReason::DeviceLost => 7,
            CloseReason::ResourceLimit => 8,
        }
    }

    /// The reason a one-byte value names, or why it names none.
    fn from_wire(byte: u8) -> Result<Self, CodecError> {
        match byte {
            1 => Ok(CloseReason::Normal),
            2 => Ok(CloseReason::UserRelease),
            3 => Ok(CloseReason::PeerEof),
            4 => Ok(CloseReason::Revoked),
            5 => Ok(CloseReason::TransportLost),
            6 => Ok(CloseReason::ProtocolError),
            7 => Ok(CloseReason::DeviceLost),
            8 => Ok(CloseReason::ResourceLimit),
            other => Err(CodecError::Unknown {
                what: "the CLOSE reason",
                value: i64::from(other),
            }),
        }
    }
}

/// How a tunnel's end came back, the one-byte outcome a `CLOSED` frame
/// carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedOutcome {
    /// The device is back for others to use.
    Released,
    /// Releasing it failed; the operator must look.
    ReleaseFailed,
    /// The tunnel ended without hearing whether the device released.
    Unconfirmed,
    /// No device was attached to release.
    NoDevice,
}

impl ClosedOutcome {
    /// The outcome's one-byte value on the wire.
    fn wire(self) -> u8 {
        match self {
            ClosedOutcome::Released => 1,
            ClosedOutcome::ReleaseFailed => 2,
            ClosedOutcome::Unconfirmed => 3,
            ClosedOutcome::NoDevice => 4,
        }
    }

    /// The outcome a one-byte value names, or why it names none.
    fn from_wire(byte: u8) -> Result<Self, CodecError> {
        match byte {
            1 => Ok(ClosedOutcome::Released),
            2 => Ok(ClosedOutcome::ReleaseFailed),
            3 => Ok(ClosedOutcome::Unconfirmed),
            4 => Ok(ClosedOutcome::NoDevice),
            other => Err(CodecError::Unknown {
                what: "the CLOSED outcome",
                value: i64::from(other),
            }),
        }
    }
}

/// What a frame carries, one variant per kind byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelBody {
    /// The tunnel opens; the payload is empty.
    Open,
    /// Device bytes, one to `MAX_TUNNEL_DATA` of them.
    Data(Vec<u8>),
    /// Room granted to send, one to `INITIAL_CREDIT` bytes at a time.
    Credit(u32),
    /// The sender is closing the tunnel, and why.
    Close(CloseReason),
    /// The tunnel is closed, and how its end came back.
    Closed(ClosedOutcome),
}

/// One complete tunnel message: the nonzero id of its tunnel and what it
/// carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelFrame {
    /// The tunnel the frame belongs to, never zero.
    pub tunnel_id: u64,
    /// What the frame carries.
    pub body: TunnelBody,
}

/// Encodes `frame` as the one complete message it is.
///
/// Fails where a frame a caller built does not hold: a zero tunnel id, a
/// `DATA` payload outside one to `MAX_TUNNEL_DATA` bytes, or a credit count
/// outside one to `INITIAL_CREDIT`.
pub fn encode_frame(frame: &TunnelFrame) -> Result<Vec<u8>, CodecError> {
    if frame.tunnel_id == 0 {
        return Err(CodecError::OutOfRange {
            what: "the tunnel id",
            value: 0,
        });
    }
    let (kind, payload) = body_bytes(&frame.body)?;
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.push(OUTER_OPCODE);
    out.push(VERSION);
    out.push(kind);
    out.push(0);
    out.extend_from_slice(&frame.tunnel_id.to_be_bytes());
    out.extend_from_slice(&wire_length(payload.len())?.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decodes one complete message into its frame, refusing one that ends
/// inside its header or payload or carries bytes past the payload its length
/// names.
pub fn decode_frame(message: &[u8]) -> Result<TunnelFrame, CodecError> {
    if message.len() < HEADER {
        return Err(CodecError::Short {
            what: "a tunnel frame",
            needed: HEADER,
            have: message.len(),
        });
    }
    if message[0] != OUTER_OPCODE {
        return Err(CodecError::Unknown {
            what: "the outer opcode",
            value: i64::from(message[0]),
        });
    }
    if message[1] != VERSION {
        return Err(CodecError::Unknown {
            what: "the tunnel version",
            value: i64::from(message[1]),
        });
    }
    if message[3] != 0 {
        return Err(CodecError::Reserved {
            what: "the tunnel header's reserved byte",
            value: i64::from(message[3]),
        });
    }
    let tunnel_id = u64::from_be_bytes(
        message[4..12]
            .try_into()
            .expect("the header holds eight bytes"),
    );
    if tunnel_id == 0 {
        return Err(CodecError::OutOfRange {
            what: "the tunnel id",
            value: 0,
        });
    }
    let length = u32::from_be_bytes([message[12], message[13], message[14], message[15]]);
    let payload = &message[HEADER..];
    let declared = usize::try_from(length).map_err(|_| CodecError::OutOfRange {
        what: "the tunnel payload length",
        value: i64::from(length),
    })?;
    if payload.len() < declared {
        return Err(CodecError::Short {
            what: "the payload of a tunnel frame",
            needed: declared,
            have: payload.len(),
        });
    }
    if payload.len() > declared {
        return Err(CodecError::Trailing {
            what: "a tunnel frame",
            extra: payload.len() - declared,
        });
    }
    let kind = message[2];
    let body = match kind {
        KIND_OPEN if payload.is_empty() => TunnelBody::Open,
        KIND_DATA => {
            if payload.is_empty() || payload.len() > MAX_TUNNEL_DATA {
                return Err(CodecError::OutOfRange {
                    what: "the DATA payload length",
                    value: i64::from(length),
                });
            }
            TunnelBody::Data(payload.to_vec())
        }
        KIND_CREDIT if payload.len() == 4 => {
            let count = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
            if count == 0 || count > INITIAL_CREDIT {
                return Err(CodecError::OutOfRange {
                    what: "the CREDIT count",
                    value: i64::from(count),
                });
            }
            TunnelBody::Credit(count)
        }
        KIND_CLOSE if payload.len() == 1 => TunnelBody::Close(CloseReason::from_wire(payload[0])?),
        KIND_CLOSED if payload.len() == 1 => {
            TunnelBody::Closed(ClosedOutcome::from_wire(payload[0])?)
        }
        _ => return Err(wrong_shape(kind, payload.len())),
    };
    Ok(TunnelFrame { tunnel_id, body })
}

/// The body's kind byte and payload bytes, held to what its kind may carry.
fn body_bytes(body: &TunnelBody) -> Result<(u8, Vec<u8>), CodecError> {
    Ok(match body {
        TunnelBody::Open => (KIND_OPEN, Vec::new()),
        TunnelBody::Data(data) => {
            if data.is_empty() || data.len() > MAX_TUNNEL_DATA {
                return Err(CodecError::OutOfRange {
                    what: "the DATA payload length",
                    value: reported(data.len()),
                });
            }
            (KIND_DATA, data.clone())
        }
        TunnelBody::Credit(count) => {
            if *count == 0 || *count > INITIAL_CREDIT {
                return Err(CodecError::OutOfRange {
                    what: "the CREDIT count",
                    value: i64::from(*count),
                });
            }
            (KIND_CREDIT, count.to_be_bytes().to_vec())
        }
        TunnelBody::Close(reason) => (KIND_CLOSE, vec![reason.wire()]),
        TunnelBody::Closed(outcome) => (KIND_CLOSED, vec![outcome.wire()]),
    })
}

/// A payload's wire length field, refusing a payload no `u32` can name.
fn wire_length(len: usize) -> Result<u32, CodecError> {
    u32::try_from(len).map_err(|_| CodecError::OutOfRange {
        what: "the payload length",
        value: reported(len),
    })
}

/// The error for a kind whose payload is not the one length that kind takes,
/// or for a kind byte no frame defines.
fn wrong_shape(kind: u8, have: usize) -> CodecError {
    match kind {
        KIND_OPEN => CodecError::Length {
            what: "the OPEN payload",
            expected: 0,
            have,
        },
        KIND_CREDIT => CodecError::Length {
            what: "the CREDIT payload",
            expected: 4,
            have,
        },
        KIND_CLOSE => CodecError::Length {
            what: "the CLOSE payload",
            expected: 1,
            have,
        },
        KIND_CLOSED => CodecError::Length {
            what: "the CLOSED payload",
            expected: 1,
            have,
        },
        other => CodecError::Unknown {
            what: "the tunnel frame kind",
            value: i64::from(other),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(tunnel_id: u64, body: TunnelBody) -> TunnelFrame {
        TunnelFrame { tunnel_id, body }
    }

    /// A well-formed frame carrying `kind` and `payload`, built the way the
    /// encoder does so malformed inputs can deviate from it in one field.
    fn raw(kind: u8, tunnel_id: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![OUTER_OPCODE, VERSION, kind, 0];
        out.extend_from_slice(&tunnel_id.to_be_bytes());
        out.extend_from_slice(
            &u32::try_from(payload.len())
                .expect("test payloads fit the wire length")
                .to_be_bytes(),
        );
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn the_flow_constants_are_pinned() {
        assert_eq!(MAX_TUNNEL_DATA, 16384);
        assert_eq!(INITIAL_CREDIT, 65536);
        assert_eq!(MAX_CONNECTION_IN_FLIGHT, 262144);
    }

    #[test]
    fn frames_of_every_kind_round_trip() {
        let frames = [
            frame(7, TunnelBody::Open),
            frame(0x0102_0304_0506_0708, TunnelBody::Data(vec![9, 8, 7])),
            frame(1, TunnelBody::Credit(512)),
            frame(2, TunnelBody::Close(CloseReason::TransportLost)),
            frame(3, TunnelBody::Closed(ClosedOutcome::ReleaseFailed)),
        ];
        for original in frames {
            let encoded = encode_frame(&original).expect("a valid frame encodes");
            assert_eq!(
                decode_frame(&encoded).expect("an encoded frame parses"),
                original
            );
        }
    }

    #[test]
    fn a_frame_is_sixteen_header_bytes_with_its_fields_in_order() {
        assert_eq!(
            encode_frame(&frame(
                0x0011_2233_4455_6677,
                TunnelBody::Credit(0x0000_BEEF)
            ))
            .expect("a valid frame encodes"),
            [
                OUTER_OPCODE,
                VERSION,
                KIND_CREDIT,
                0,
                0x00,
                0x11,
                0x22,
                0x33,
                0x44,
                0x55,
                0x66,
                0x77,
                0,
                0,
                0,
                4,
                0,
                0,
                0xBE,
                0xEF,
            ]
        );
    }

    #[test]
    fn corpus_frames_match_their_canonical_encoding() {
        for bytes in [
            &include_bytes!("../fuzz/seeds/tunnel/open.bin")[..],
            &include_bytes!("../fuzz/seeds/tunnel/data.bin")[..],
            &include_bytes!("../fuzz/seeds/tunnel/credit.bin")[..],
        ] {
            let parsed = decode_frame(bytes).expect("a corpus frame parses");
            assert_eq!(encode_frame(&parsed), Ok(bytes.to_vec()));
        }
        assert!(decode_frame(include_bytes!("../fuzz/seeds/tunnel/truncated-data.bin")).is_err());
    }

    #[test]
    fn close_reasons_and_outcomes_carry_fixed_values() {
        assert_eq!(
            decode_frame(&raw(KIND_CLOSE, 4, &[1])),
            Ok(frame(4, TunnelBody::Close(CloseReason::Normal)))
        );
        assert_eq!(
            decode_frame(&raw(KIND_CLOSE, 4, &[8])),
            Ok(frame(4, TunnelBody::Close(CloseReason::ResourceLimit)))
        );
        assert_eq!(
            decode_frame(&raw(KIND_CLOSED, 4, &[1])),
            Ok(frame(4, TunnelBody::Closed(ClosedOutcome::Released)))
        );
        assert_eq!(
            decode_frame(&raw(KIND_CLOSED, 4, &[4])),
            Ok(frame(4, TunnelBody::Closed(ClosedOutcome::NoDevice)))
        );
    }

    #[test]
    fn short_and_trailing_frames_are_refused() {
        let encoded = encode_frame(&frame(9, TunnelBody::Data(vec![1, 2, 3])))
            .expect("a valid frame encodes");
        assert_eq!(
            decode_frame(&encoded[..15]),
            Err(CodecError::Short {
                what: "a tunnel frame",
                needed: HEADER,
                have: 15,
            })
        );
        let mut truncated = encoded.clone();
        truncated.truncate(HEADER + 2);
        assert_eq!(
            decode_frame(&truncated),
            Err(CodecError::Short {
                what: "the payload of a tunnel frame",
                needed: 3,
                have: 2,
            })
        );
        let mut padded = encoded;
        padded.push(0);
        assert_eq!(
            decode_frame(&padded),
            Err(CodecError::Trailing {
                what: "a tunnel frame",
                extra: 1,
            })
        );
    }

    #[test]
    fn the_header_fields_are_checked() {
        let mut wrong_opcode = raw(KIND_OPEN, 5, &[]);
        wrong_opcode[0] = 0x09;
        assert_eq!(
            decode_frame(&wrong_opcode),
            Err(CodecError::Unknown {
                what: "the outer opcode",
                value: 9,
            })
        );
        let mut wrong_version = raw(KIND_OPEN, 5, &[]);
        wrong_version[1] = 2;
        assert_eq!(
            decode_frame(&wrong_version),
            Err(CodecError::Unknown {
                what: "the tunnel version",
                value: 2,
            })
        );
        let mut reserved = raw(KIND_OPEN, 5, &[]);
        reserved[3] = 1;
        assert_eq!(
            decode_frame(&reserved),
            Err(CodecError::Reserved {
                what: "the tunnel header's reserved byte",
                value: 1,
            })
        );
    }

    #[test]
    fn a_zero_tunnel_id_is_refused_on_both_sides() {
        assert_eq!(
            decode_frame(&raw(KIND_OPEN, 0, &[])),
            Err(CodecError::OutOfRange {
                what: "the tunnel id",
                value: 0,
            })
        );
        assert_eq!(
            encode_frame(&frame(0, TunnelBody::Open)),
            Err(CodecError::OutOfRange {
                what: "the tunnel id",
                value: 0,
            })
        );
    }

    #[test]
    fn payload_lengths_are_exact_per_kind() {
        assert_eq!(
            decode_frame(&raw(KIND_OPEN, 5, &[0])),
            Err(CodecError::Length {
                what: "the OPEN payload",
                expected: 0,
                have: 1,
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_CREDIT, 5, &[1, 2, 3])),
            Err(CodecError::Length {
                what: "the CREDIT payload",
                expected: 4,
                have: 3,
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_CREDIT, 5, &[1, 2, 3, 4, 5])),
            Err(CodecError::Length {
                what: "the CREDIT payload",
                expected: 4,
                have: 5,
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_CLOSE, 5, &[])),
            Err(CodecError::Length {
                what: "the CLOSE payload",
                expected: 1,
                have: 0,
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_CLOSED, 5, &[1, 2])),
            Err(CodecError::Length {
                what: "the CLOSED payload",
                expected: 1,
                have: 2,
            })
        );
    }

    #[test]
    fn data_payloads_are_bounded_and_never_empty() {
        assert_eq!(
            decode_frame(&raw(KIND_DATA, 5, &[])),
            Err(CodecError::OutOfRange {
                what: "the DATA payload length",
                value: 0,
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_DATA, 5, &[0; MAX_TUNNEL_DATA + 1])),
            Err(CodecError::OutOfRange {
                what: "the DATA payload length",
                value: reported(MAX_TUNNEL_DATA + 1),
            })
        );
        assert_eq!(
            encode_frame(&frame(5, TunnelBody::Data(Vec::new()))),
            Err(CodecError::OutOfRange {
                what: "the DATA payload length",
                value: 0,
            })
        );
        assert_eq!(
            encode_frame(&frame(5, TunnelBody::Data(vec![0; MAX_TUNNEL_DATA + 1]))),
            Err(CodecError::OutOfRange {
                what: "the DATA payload length",
                value: reported(MAX_TUNNEL_DATA + 1),
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_DATA, 5, &[0; MAX_TUNNEL_DATA])),
            Ok(frame(5, TunnelBody::Data(vec![0; MAX_TUNNEL_DATA])))
        );
    }

    #[test]
    fn credit_counts_are_bounded_and_nonzero() {
        assert_eq!(
            decode_frame(&raw(KIND_CREDIT, 5, &[0, 0, 0, 0])),
            Err(CodecError::OutOfRange {
                what: "the CREDIT count",
                value: 0,
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_CREDIT, 5, &u32::MAX.to_be_bytes())),
            Err(CodecError::OutOfRange {
                what: "the CREDIT count",
                value: i64::from(u32::MAX),
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_CREDIT, 5, &INITIAL_CREDIT.to_be_bytes())),
            Ok(frame(5, TunnelBody::Credit(INITIAL_CREDIT)))
        );
        assert_eq!(
            encode_frame(&frame(5, TunnelBody::Credit(0))),
            Err(CodecError::OutOfRange {
                what: "the CREDIT count",
                value: 0,
            })
        );
        assert_eq!(
            encode_frame(&frame(5, TunnelBody::Credit(INITIAL_CREDIT + 1))),
            Err(CodecError::OutOfRange {
                what: "the CREDIT count",
                value: i64::from(INITIAL_CREDIT + 1),
            })
        );
    }

    #[test]
    fn unknown_kinds_reasons_and_outcomes_are_refused() {
        assert_eq!(
            decode_frame(&raw(6, 5, &[])),
            Err(CodecError::Unknown {
                what: "the tunnel frame kind",
                value: 6,
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_CLOSE, 5, &[9])),
            Err(CodecError::Unknown {
                what: "the CLOSE reason",
                value: 9,
            })
        );
        assert_eq!(
            decode_frame(&raw(KIND_CLOSED, 5, &[5])),
            Err(CodecError::Unknown {
                what: "the CLOSED outcome",
                value: 5,
            })
        );
    }
}
