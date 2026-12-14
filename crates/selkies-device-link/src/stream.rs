/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Incremental reassembly of the USB/IP requests inside tunnel `DATA` bytes.
//!
//! USB/IP has no transport-message boundaries: one chunk can end in any field,
//! and one can carry several requests. [`StreamDecoder`] retains only an
//! incomplete suffix, determines each request's exact size from its fixed
//! opcode or URB fields, and hands whole requests to the `selkies-usb` codec.
//! It begins in the operation phase, where device-list and import requests are
//! eight and forty bytes, and enters the URB phase only after a successful
//! import tells it to. URB submits are forty-eight bytes plus the payload an
//! `OUT` transfer declares; `IN` submits and unlinks end at the fixed header.
//! Negative or oversize transfer lengths, isochronous packet counts, and
//! nonzero start frames are rejected as soon as their fields arrive.
//!
//! Malformed framing poisons the stream instead of searching for another
//! plausible header and silently losing bytes. [`MAX_BUFFERED`] admits four
//! maximum-size submits in one push; exceeding it or another framing error
//! makes every later push fail until the transport replaces the decoder.

use std::fmt;

use selkies_usb::CodecError;
use selkies_usb::usbip::{
    CMD_SUBMIT, CMD_UNLINK, DIR_IN, DIR_OUT, OpRequest, RET_SUBMIT, RET_UNLINK, UrbRequest,
    parse_request, parse_urb_request,
};

/// The fixed size of an operation's common header on the wire.
const OP_HEADER: usize = 8;
/// The fixed size of an import operation on the wire.
const OP_IMPORT: usize = 40;
/// The fixed size of every URB command header on the wire.
const URB_HEADER: usize = 48;
/// The policy bound the USB/IP codec applies to a transfer and its payload.
const MAX_TRANSFER_LENGTH: usize = 65536;
/// The total size of a maximum-size `OUT` submit.
const MAX_SUBMIT: usize = URB_HEADER + MAX_TRANSFER_LENGTH;

/// The most incomplete or not-yet-pushed input one decoder holds.
///
/// Four whole maximum-size submits fit, leaving headroom above 256 KiB for
/// their headers. The decoder never grows its input buffer beyond this bound.
pub const MAX_BUFFERED: usize = 4 * MAX_SUBMIT;

/// One complete request reassembled from the byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMessage {
    /// A device-list or import operation.
    Operation(OpRequest),
    /// A submit or unlink after an import succeeded.
    Urb(UrbRequest),
}

/// Why a stream cannot continue, including the buffering policy failure the
/// message codec does not define.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    /// A complete request, or a field available early, violated the codec.
    Codec(CodecError),
    /// One push would grow the retained input past `limit` bytes.
    BufferLimit {
        /// The fixed retained-input bound.
        limit: usize,
        /// The size the push would have produced, saturated on overflow.
        attempted: usize,
    },
    /// The import succeeded without an import request having been decoded.
    ImportRequired,
    /// An earlier error makes another request's boundary unknowable.
    Poisoned,
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Codec(error) => error.fmt(f),
            StreamError::BufferLimit { limit, attempted } => {
                write!(
                    f,
                    "a stream push needs {attempted} buffered bytes over the {limit}-byte bound"
                )
            }
            StreamError::ImportRequired => {
                f.write_str("the URB phase requires a decoded import request")
            }
            StreamError::Poisoned => {
                f.write_str("the USB/IP stream is poisoned by an earlier error")
            }
        }
    }
}

impl std::error::Error for StreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StreamError::Codec(error) => Some(error),
            _ => None,
        }
    }
}

impl From<CodecError> for StreamError {
    fn from(error: CodecError) -> Self {
        StreamError::Codec(error)
    }
}

/// Which wire grammar determines the next request's extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Operations,
    Urbs,
}

/// A bounded incremental decoder for one client's half of a USB/IP stream.
///
/// A successful import calls [`StreamDecoder::enter_urb_phase`] before pushing
/// any later bytes. A failed import does not, so a client may list devices or
/// select another exact bus id without its next operation being read as a URB.
pub struct StreamDecoder {
    buffer: Vec<u8>,
    phase: Phase,
    import_seen: bool,
    poisoned: bool,
}

impl StreamDecoder {
    /// A decoder starting in the operation phase with no retained bytes.
    pub fn new() -> Self {
        StreamDecoder {
            buffer: Vec::new(),
            phase: Phase::Operations,
            import_seen: false,
            poisoned: false,
        }
    }

    /// The retained suffix size, always at most [`MAX_BUFFERED`].
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Adds one arbitrary tunnel `DATA` chunk and returns every request it
    /// completes up to an import decision or an incomplete suffix.
    ///
    /// Decoding stops after an import because the rest of a coalesced chunk is
    /// operations after a refused import but URBs after a successful one. Once
    /// the caller has decided, it calls `push(&[])` to continue that remainder.
    /// The returned order is wire order. On error no boundary search is made;
    /// this decoder and the session above it must be closed.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<ClientMessage>, StreamError> {
        if self.poisoned {
            return Err(StreamError::Poisoned);
        }
        let attempted = self.buffer.len().saturating_add(data.len());
        if attempted > MAX_BUFFERED {
            self.poisoned = true;
            return Err(StreamError::BufferLimit {
                limit: MAX_BUFFERED,
                attempted,
            });
        }
        self.buffer.extend_from_slice(data);
        match self.decode_available() {
            Ok(messages) => Ok(messages),
            Err(error) => {
                self.poisoned = true;
                Err(error)
            }
        }
    }

    /// Switches a successfully imported stream to URB framing.
    ///
    /// Bytes retained after the decoded import are reinterpreted as URBs, so
    /// an import and its first transfer may share one tunnel DATA chunk.
    pub fn enter_urb_phase(&mut self) -> Result<(), StreamError> {
        if !self.import_seen {
            return Err(StreamError::ImportRequired);
        }
        self.phase = Phase::Urbs;
        Ok(())
    }

    /// Decodes all complete requests currently retained and leaves one
    /// incomplete suffix untouched.
    fn decode_available(&mut self) -> Result<Vec<ClientMessage>, StreamError> {
        let mut messages = Vec::new();
        while let Some(length) = self.next_length()? {
            let packet: Vec<u8> = self.buffer.drain(..length).collect();
            match self.phase {
                Phase::Operations => {
                    let request = parse_request(&packet)?;
                    let imported = matches!(&request, OpRequest::Import { .. });
                    if imported {
                        self.import_seen = true;
                    }
                    messages.push(ClientMessage::Operation(request));
                    if imported {
                        return Ok(messages);
                    }
                }
                Phase::Urbs => {
                    messages.push(ClientMessage::Urb(parse_urb_request(&packet)?));
                }
            }
        }
        Ok(messages)
    }

    /// The next request's exact extent, or `None` while its bytes are partial.
    fn next_length(&self) -> Result<Option<usize>, StreamError> {
        match self.phase {
            Phase::Operations => self.next_operation_length(),
            Phase::Urbs => self.next_urb_length(),
        }
    }

    /// The operation extent selected by the common header's request opcode.
    fn next_operation_length(&self) -> Result<Option<usize>, StreamError> {
        if self.buffer.len() < OP_HEADER {
            return Ok(None);
        }
        let length = match u16::from_be_bytes([self.buffer[2], self.buffer[3]]) {
            0x8005 => OP_HEADER,
            0x8003 => OP_IMPORT,
            _ => {
                let error =
                    parse_request(&self.buffer[..OP_HEADER])
                        .err()
                        .unwrap_or(CodecError::Unknown {
                            what: "the USB/IP opcode",
                            value: i64::from(u16::from_be_bytes([self.buffer[2], self.buffer[3]])),
                        });
                return Err(StreamError::Codec(error));
            }
        };
        Ok((self.buffer.len() >= length).then_some(length))
    }

    /// The URB extent selected by its command, direction, and transfer bound.
    fn next_urb_length(&self) -> Result<Option<usize>, StreamError> {
        if self.buffer.len() < 4 {
            return Ok(None);
        }
        let command =
            u32::from_be_bytes(self.buffer[..4].try_into().expect("four bytes are present"));
        match command {
            CMD_SUBMIT => self.next_submit_length(),
            CMD_UNLINK => Ok((self.buffer.len() >= URB_HEADER).then_some(URB_HEADER)),
            RET_SUBMIT | RET_UNLINK => Err(StreamError::Codec(CodecError::Unsupported {
                what: "a response where a request belongs",
            })),
            other => Err(StreamError::Codec(CodecError::Unknown {
                what: "the URB command",
                value: i64::from(other),
            })),
        }
    }

    /// A submit's payload extent, checking every available semantic field
    /// before waiting for the rest of its potentially large `OUT` payload.
    fn next_submit_length(&self) -> Result<Option<usize>, StreamError> {
        if self.buffer.len() >= 16 {
            let direction = u32::from_be_bytes(
                self.buffer[12..16]
                    .try_into()
                    .expect("the direction field is present"),
            );
            if direction != DIR_OUT && direction != DIR_IN {
                return Err(StreamError::Codec(CodecError::Unknown {
                    what: "the URB direction",
                    value: i64::from(direction),
                }));
            }
        }
        if self.buffer.len() < 28 {
            return Ok(None);
        }
        let declared = i32::from_be_bytes(
            self.buffer[24..28]
                .try_into()
                .expect("the transfer length is present"),
        );
        let transfer_length = checked_transfer_length(declared)?;
        if self.buffer.len() >= 32 {
            let start_frame = i32::from_be_bytes(
                self.buffer[28..32]
                    .try_into()
                    .expect("the start frame is present"),
            );
            if start_frame != 0 {
                return Err(StreamError::Codec(CodecError::Reserved {
                    what: "the start frame of a non-isochronous CMD_SUBMIT",
                    value: i64::from(start_frame),
                }));
            }
        }
        if self.buffer.len() >= 36 {
            let packets = i32::from_be_bytes(
                self.buffer[32..36]
                    .try_into()
                    .expect("the packet count is present"),
            );
            if packets != -1 {
                return Err(StreamError::Codec(CodecError::Unsupported {
                    what: "an isochronous CMD_SUBMIT",
                }));
            }
        }
        if self.buffer.len() < URB_HEADER {
            return Ok(None);
        }
        let direction = u32::from_be_bytes(
            self.buffer[12..16]
                .try_into()
                .expect("the direction field is present"),
        );
        let length = if direction == DIR_OUT {
            URB_HEADER + transfer_length
        } else {
            URB_HEADER
        };
        Ok((self.buffer.len() >= length).then_some(length))
    }
}

impl Default for StreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// A transfer length suitable for USB/IP's non-isochronous request bound.
fn checked_transfer_length(declared: i32) -> Result<usize, StreamError> {
    let length = usize::try_from(declared).map_err(|_| {
        StreamError::Codec(CodecError::OutOfRange {
            what: "the transfer buffer length",
            value: i64::from(declared),
        })
    })?;
    if length > MAX_TRANSFER_LENGTH {
        return Err(StreamError::Codec(CodecError::OutOfRange {
            what: "the transfer buffer length",
            value: i64::from(declared),
        }));
    }
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use selkies_usb::usbip::{
        CmdSubmit, CmdUnlink, Direction, encode_cmd_submit, encode_cmd_unlink, encode_request,
    };

    /// A valid non-control submit with `direction` and an optional OUT payload.
    fn submit(direction: Direction, length: usize, seqnum: u32) -> CmdSubmit {
        CmdSubmit {
            seqnum,
            devid: 7,
            direction,
            ep: 1,
            transfer_flags: 0,
            transfer_buffer_length: i32::try_from(length).expect("test lengths fit"),
            start_frame: 0,
            number_of_packets: -1,
            interval: 8,
            setup: [0; 8],
            data: if direction == Direction::Out {
                vec![0x5a; length]
            } else {
                Vec::new()
            },
        }
    }

    /// A stream that has completed the operation phase through a valid import.
    fn urb_decoder() -> StreamDecoder {
        let mut decoder = StreamDecoder::new();
        let import = encode_request(&OpRequest::Import {
            busid: "3-2".to_owned(),
        })
        .expect("an import encodes");
        decoder.push(&import).expect("an import decodes");
        decoder.enter_urb_phase().expect("the import opens URBs");
        decoder
    }

    #[test]
    fn every_split_of_a_short_operation_preserves_its_boundaries() {
        for split in 0..=OP_HEADER {
            let mut decoder = StreamDecoder::new();
            let request = encode_request(&OpRequest::DeviceList).expect("a request encodes");
            assert!(decoder.push(&request[..split]).unwrap().is_empty() || split == OP_HEADER);
            let messages = decoder
                .push(&request[split..])
                .expect("the remainder decodes");
            if split == OP_HEADER {
                assert_eq!(messages, []);
            } else {
                assert_eq!(messages, [ClientMessage::Operation(OpRequest::DeviceList)]);
            }
        }
    }

    #[test]
    fn bytewise_and_coalesced_requests_decode_alike() {
        let list = encode_request(&OpRequest::DeviceList).expect("a list request encodes");
        let import = encode_request(&OpRequest::Import {
            busid: "3-2".to_owned(),
        })
        .expect("an import encodes");
        let mut stream = list;
        stream.extend_from_slice(&import);
        let expected = [
            ClientMessage::Operation(OpRequest::DeviceList),
            ClientMessage::Operation(OpRequest::Import {
                busid: "3-2".to_owned(),
            }),
        ];
        let mut coalesced = StreamDecoder::new();
        assert_eq!(coalesced.push(&stream).unwrap(), expected);
        let mut bytewise = StreamDecoder::new();
        let mut actual = Vec::new();
        for byte in stream {
            actual.extend(bytewise.push(&[byte]).unwrap());
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn coalesced_urbs_include_the_exact_out_payload_and_no_in_payload() {
        let out = encode_cmd_submit(&submit(Direction::Out, 5, 1)).expect("an OUT encodes");
        let input = encode_cmd_submit(&submit(Direction::In, 9, 2)).expect("an IN encodes");
        let unlink = encode_cmd_unlink(&CmdUnlink {
            seqnum: 3,
            devid: 7,
            unlink_seqnum: 1,
        });
        let mut stream = out;
        stream.extend_from_slice(&input);
        stream.extend_from_slice(&unlink);
        assert_eq!(
            urb_decoder().push(&stream).unwrap(),
            [
                ClientMessage::Urb(UrbRequest::Submit(submit(Direction::Out, 5, 1))),
                ClientMessage::Urb(UrbRequest::Submit(submit(Direction::In, 9, 2))),
                ClientMessage::Urb(UrbRequest::Unlink(CmdUnlink {
                    seqnum: 3,
                    devid: 7,
                    unlink_seqnum: 1,
                })),
            ]
        );
    }

    #[test]
    fn an_out_submit_can_split_at_every_byte() {
        let request = encode_cmd_submit(&submit(Direction::Out, 4, 19)).expect("a submit encodes");
        for split in 0..=request.len() {
            let mut decoder = urb_decoder();
            let mut messages = decoder.push(&request[..split]).unwrap();
            messages.extend(decoder.push(&request[split..]).unwrap());
            assert_eq!(
                messages,
                [ClientMessage::Urb(UrbRequest::Submit(submit(
                    Direction::Out,
                    4,
                    19
                )))],
                "split at {split}"
            );
        }
    }

    #[test]
    fn bad_lengths_and_isochronous_fields_fail_before_the_payload() {
        for (at, value, length) in [(24, -1i32, 28), (24, 65537, 28), (28, 1, 32), (32, 0, 36)] {
            let mut request =
                encode_cmd_submit(&submit(Direction::Out, 100, 1)).expect("a submit encodes");
            request[at..at + 4].copy_from_slice(&value.to_be_bytes());
            let mut decoder = urb_decoder();
            assert!(decoder.push(&request[..length]).is_err());
            assert!(matches!(decoder.push(&[]), Err(StreamError::Poisoned)));
        }
    }

    #[test]
    fn four_maximum_submits_fit_and_the_next_full_buffer_is_refused() {
        let maximum = encode_cmd_submit(&submit(Direction::Out, MAX_TRANSFER_LENGTH, 1))
            .expect("a maximum submit encodes");
        let mut decoder = urb_decoder();
        let messages = decoder
            .push(&maximum.repeat(4))
            .expect("four submits decode");
        assert_eq!(messages.len(), 4);
        assert_eq!(decoder.buffered_len(), 0);

        let list = encode_request(&OpRequest::DeviceList).expect("a list encodes");
        let mut limited = StreamDecoder::new();
        let error = limited.push(&list.repeat(MAX_BUFFERED / OP_HEADER + 1));
        assert!(matches!(error, Err(StreamError::BufferLimit { .. })));
        assert_eq!(limited.buffered_len(), 0);
        assert_eq!(limited.push(&list), Err(StreamError::Poisoned));
    }

    #[test]
    fn urb_phase_requires_an_import_request() {
        assert_eq!(
            StreamDecoder::new().enter_urb_phase(),
            Err(StreamError::ImportRequired)
        );
    }

    #[test]
    fn an_import_and_first_urb_can_be_coalesced_across_the_phase_change() {
        let mut decoder = StreamDecoder::new();
        let mut bytes = encode_request(&OpRequest::Import {
            busid: "3-2".to_owned(),
        })
        .expect("an import encodes");
        bytes.extend_from_slice(&encode_cmd_submit(&submit(Direction::Out, 3, 7)).unwrap());
        assert_eq!(
            decoder.push(&bytes).unwrap(),
            [ClientMessage::Operation(OpRequest::Import {
                busid: "3-2".to_owned(),
            })]
        );
        decoder.enter_urb_phase().unwrap();
        assert_eq!(
            decoder.push(&[]).unwrap(),
            [ClientMessage::Urb(UrbRequest::Submit(submit(
                Direction::Out,
                3,
                7
            )))]
        );
    }
}
