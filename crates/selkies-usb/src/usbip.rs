/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The USB/IP wire protocol a tunneled device speaks, as its v1.1.1 defines
//! it and in the shape this codec carries it.
//!
//! Before any transfer, a client asks for the devices the other side exports
//! (`OP_REQ_DEVLIST`) and attaches one by bus id (`OP_REQ_IMPORT`); the
//! exporting side answers (`OP_REP_DEVLIST`, `OP_REP_IMPORT`) with the
//! records of what it has. A device-list reply carries the 312-byte device
//! records followed by their four-byte interface records. An import reply
//! carries only each 312-byte record, including the interface count without
//! those records. Device and interface counts have a policy bound of 32, and
//! a whole list must also fit `MAX_TUNNEL_DATA`. Every number in a record is
//! a value the exporting side supplied; the codec carries them and invents none.
//!
//! A transfer rides a URB: a twenty-byte basic header and, to forty-eight
//! bytes fixed on the wire, the command or return header after it. This
//! codec carries the control, interrupt, and bulk transfers a remote desktop
//! needs; an isochronous one is refused as the unsupported thing it is here
//! rather than parsed as something else. Every non-isochronous start frame is
//! zero and packet count is `-1`. A `CMD_SUBMIT` carries its device id, an
//! `OUT` payload of exactly its transfer length, and no `IN` payload. A
//! `RET_SUBMIT` carries the original sequence, status, actual length, and
//! only the bytes an `IN` moved. Its zero direction field cannot validate that
//! payload, so parsing also takes the original submit's direction and buffer
//! bound. `CMD_UNLINK` preserves the client's device id; both unlink forms
//! fix direction and endpoint at zero.
//!
//! Every parser takes one complete USB/IP message. USB/IP is a byte stream,
//! not a datagram protocol: a tunnel `DATA` chunk may end at any byte, and the
//! caller reassembles stream bytes before calling one. The bytes are all this
//! module holds; no device, driver, or socket is behind them, and none is
//! claimed to work.

use std::cmp::Ordering;

use crate::{CodecError, reported};

/// A `CMD_SUBMIT`: the host asks the device to run one transfer.
pub const CMD_SUBMIT: u32 = 1;
/// A `CMD_UNLINK`: the host cancels one submit.
pub const CMD_UNLINK: u32 = 2;
/// A `RET_SUBMIT`: the device side answers one submit.
pub const RET_SUBMIT: u32 = 3;
/// A `RET_UNLINK`: the device side answers one unlink.
pub const RET_UNLINK: u32 = 4;
/// An `OUT` transfer moves its payload to the device.
pub const DIR_OUT: u32 = 0;
/// An `IN` transfer moves its payload from the device.
pub const DIR_IN: u32 = 1;

/// The protocol version this codec speaks, v1.1.1.
const OP_VERSION: u16 = 0x0111;
/// The eight-byte `OP` common header every `OP` message starts with:
/// version, opcode, status.
const OP_HEADER: usize = 8;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
/// An `OP_REQ_IMPORT`: the eight-byte header and the fixed 32-byte bus id.
const IMPORT_REQUEST: usize = OP_HEADER + BUSID_FIELD;
/// A successful `OP_REP_IMPORT`: the eight-byte header and one device
/// record.
const IMPORT_REPLY: usize = OP_HEADER + DEVICE_RECORD;
/// The fixed 32-byte bus id field.
const BUSID_FIELD: usize = 32;
/// The most characters a bus id may carry, leaving its NUL in the field.
const BUSID_MAX: usize = 31;
/// The fixed 256-byte device path field.
const PATH_FIELD: usize = 256;
/// One device record: the path, the bus id, six numbers, six bytes, and the
/// interface count.
const DEVICE_RECORD: usize = 312;
/// One interface record: class, subclass, protocol, and a zero byte.
const INTERFACE_RECORD: usize = 4;
/// The policy bound on devices in one list. Encoding separately checks the complete list against
/// `MAX_TUNNEL_DATA`; a smaller list with fewer interfaces is not exempt from this bound.
const MAX_DEVICES: u32 = 32;
/// The most interfaces one device may carry, the part `MAX_DEVICES` leaves
/// out.
const MAX_INTERFACES: u8 = 32;
/// The URB basic header: command, sequence number, device, direction,
/// endpoint.
const URB_BASIC: usize = 20;
/// The URB header every command and return pads to, so one length check
/// covers every one of them.
const URB_HEADER: usize = 48;
/// The most bytes one transfer may declare or move.
const MAX_TRANSFER_LENGTH: usize = 65536;
/// The `number_of_packets` of a transfer that is not isochronous, the only
/// value this codec carries.
const ISO_NONE: i32 = -1;

/// Why a fixed bus id field was refused, in phrases the paths that share the
/// rule can both raise.
const BUSID_NOT_TERMINATED: &str = "a busid that is not NUL-terminated and zero-padded";
const BUSID_NOT_VALID: &str =
    "a busid outside one to thirty-one characters of ASCII alnum or `_ . : -`";

/// Whether `busid` meets Selkies' identifier policy: one to thirty-one ASCII
/// alphanumerics or `_ . : -`, never empty and never long enough to lose its
/// NUL in USB/IP's fixed 32-byte field. This is deliberately narrower than the
/// protocol, whose bus ids are supplied by the exporting implementation.
pub fn valid_busid(busid: &str) -> bool {
    (1..=BUSID_MAX).contains(&busid.len())
        && busid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

/// One interface a device carries, the four bytes its record holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbInterface {
    /// The interface's class.
    pub class: u8,
    /// The interface's subclass.
    pub subclass: u8,
    /// The interface's protocol.
    pub protocol: u8,
}

/// One exported device, as its 312-byte record carries it: what it is on the
/// bus and the interfaces its current configuration has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    /// Where the device lives on the exporting host, a descriptive string at
    /// most 255 bytes long with no NUL in it.
    pub path: String,
    /// The bus id the device is attached by, as `valid_busid` takes it.
    pub busid: String,
    /// The bus the device sits on.
    pub busnum: u32,
    /// The device's number on its bus.
    pub devnum: u32,
    /// The device's speed, as the exporting side reports it.
    pub speed: u32,
    /// The vendor id.
    pub vendor: u16,
    /// The product id.
    pub product: u16,
    /// The device release number, in binary-coded decimal.
    pub bcd_device: u16,
    /// The device class.
    pub device_class: u8,
    /// The device subclass.
    pub device_subclass: u8,
    /// The device protocol.
    pub device_protocol: u8,
    /// The configuration the device runs in.
    pub configuration_value: u8,
    /// How many configurations the device has.
    pub num_configurations: u8,
    /// The interface count on the wire. An import reply carries this count without the records.
    pub num_interfaces: u8,
    /// The records a device-list reply carries after the count. An import reply leaves this empty.
    pub interfaces: Vec<UsbInterface>,
}

/// An `OP` command a client sends before any transfer: the exported devices,
/// or one of them to attach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpRequest {
    /// `OP_REQ_DEVLIST`: list the devices this side exports.
    DeviceList,
    /// `OP_REQ_IMPORT`: attach the device on `busid`.
    Import {
        /// The bus id of the device to attach, as `valid_busid` takes it.
        busid: String,
    },
}

/// An `OP_REP_IMPORT`: the device the other side attached, or the nonzero
/// status its import was refused with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportReply {
    /// The import took; the record of the attached device follows.
    Success(UsbDevice),
    /// The import was refused; the status is the peer's, carried as it was.
    Failure(u32),
}

/// An `OP` answer to a client's command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpReply {
    /// `OP_REP_DEVLIST`: the devices this side exports. This codec carries
    /// only the successful form.
    DeviceList(Vec<UsbDevice>),
    /// `OP_REP_IMPORT`: the attached device, or why it was not.
    Import(ImportReply),
}

/// The direction a transfer moves its payload, from the host's side of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The host writes the payload to the device.
    Out,
    /// The host reads one back.
    In,
}

/// A `CMD_SUBMIT`: one transfer the host asks the device to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdSubmit {
    /// The sequence number the answer carries back.
    pub seqnum: u32,
    /// The device the transfer is for, as the exporting side numbered it.
    pub devid: u32,
    /// Which way the payload moves.
    pub direction: Direction,
    /// The endpoint number, zero for the control endpoint.
    pub ep: u32,
    /// The transfer's flags, as the host set them.
    pub transfer_flags: u32,
    /// How many bytes the transfer moves: the payload an `OUT` carries, the
    /// most an `IN` may return.
    pub transfer_buffer_length: i32,
    /// Zero for every non-isochronous transfer this codec carries.
    pub start_frame: i32,
    /// `ISO_NONE` for every transfer this codec carries; anything else names
    /// an isochronous one and is refused.
    pub number_of_packets: i32,
    /// The polling interval of an interrupt transfer, zero for the rest.
    pub interval: i32,
    /// The eight setup bytes a control transfer carries.
    pub setup: [u8; 8],
    /// The payload an `OUT` transfer carries; an `IN` request carries none.
    pub data: Vec<u8>,
}

/// A `CMD_UNLINK`: the host cancels one submit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdUnlink {
    /// The sequence number of this unlink, which its answer carries back.
    pub seqnum: u32,
    /// The device the canceled submit targeted, preserved from the client request.
    pub devid: u32,
    /// The sequence number of the `CMD_SUBMIT` being canceled.
    pub unlink_seqnum: u32,
}

/// A `RET_SUBMIT`: the device side's answer to one `CMD_SUBMIT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetSubmit {
    /// The sequence number of the submit this answers.
    pub seqnum: u32,
    /// The direction of the original submit; the response header itself leaves direction zero.
    pub direction: Direction,
    /// The buffer bound of the original submit, needed to validate the actual length.
    pub transfer_buffer_length: i32,
    /// The URB status the device reported, negative for an error.
    pub status: i32,
    /// How many bytes the transfer moved.
    pub actual_length: i32,
    /// The bytes an `IN` transfer moved; an `OUT` answer carries none.
    pub data: Vec<u8>,
}

/// A `RET_UNLINK`: the device side's answer to one `CMD_UNLINK`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetUnlink {
    /// The sequence number of the unlink this answers.
    pub seqnum: u32,
    /// The unlink result: `-ECONNRESET` after a successful cancellation, zero when the submit
    /// had already completed or was not pending.
    pub status: i32,
}

/// A URB request the device side of a tunnel receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrbRequest {
    /// One transfer to run.
    Submit(CmdSubmit),
    /// One earlier submit to cancel.
    Unlink(CmdUnlink),
}

/// Encodes an `OP_REQ_DEVLIST` or `OP_REQ_IMPORT`.
///
/// Fails where an import names a bus id outside what `valid_busid` takes.
pub fn encode_request(request: &OpRequest) -> Result<Vec<u8>, CodecError> {
    let mut out = match request {
        OpRequest::DeviceList => op_header_bytes(OP_REQ_DEVLIST, 0),
        OpRequest::Import { .. } => op_header_bytes(OP_REQ_IMPORT, 0),
    };
    if let OpRequest::Import { busid } = request {
        if !valid_busid(busid) {
            return Err(CodecError::BadString {
                what: BUSID_NOT_VALID,
            });
        }
        out.extend_from_slice(busid.as_bytes());
        out.resize(IMPORT_REQUEST, 0);
    }
    Ok(out)
}

/// Decodes an `OP_REQ_DEVLIST` or `OP_REQ_IMPORT`, refusing any other
/// opcode, a status a request does not carry, or a byte past the request's
/// fields.
pub fn parse_request(message: &[u8]) -> Result<OpRequest, CodecError> {
    let (code, status) = op_header(message)?;
    match code {
        OP_REQ_DEVLIST => {
            request_status_clear(status)?;
            exact(message.len(), OP_HEADER, "an OP_REQ_DEVLIST")?;
            Ok(OpRequest::DeviceList)
        }
        OP_REQ_IMPORT => {
            request_status_clear(status)?;
            exact(message.len(), IMPORT_REQUEST, "an OP_REQ_IMPORT")?;
            Ok(OpRequest::Import {
                busid: decode_busid(&message[OP_HEADER..IMPORT_REQUEST])?,
            })
        }
        other => Err(CodecError::Unknown {
            what: "the USB/IP opcode",
            value: i64::from(other),
        }),
    }
}

/// Encodes an `OP_REP_DEVLIST` or `OP_REP_IMPORT`.
///
/// Fails where a record does not hold: a path with a NUL in it or longer
/// than 255 bytes, a bus id outside `valid_busid`, more than `MAX_DEVICES`
/// devices or `MAX_INTERFACES` interfaces on one, a device list that cannot
/// fit one tunnel `DATA` frame, or an import refusal whose status is zero.
pub fn encode_reply(reply: &OpReply) -> Result<Vec<u8>, CodecError> {
    match reply {
        OpReply::DeviceList(devices) => {
            let count = u32::try_from(devices.len()).map_err(|_| CodecError::OutOfRange {
                what: "the device count of an OP_REP_DEVLIST",
                value: reported(devices.len()),
            })?;
            if count > MAX_DEVICES {
                return Err(CodecError::OutOfRange {
                    what: "the device count of an OP_REP_DEVLIST",
                    value: i64::from(count),
                });
            }
            let mut out = op_header_bytes(OP_REP_DEVLIST, 0);
            out.extend_from_slice(&count.to_be_bytes());
            for device in devices {
                encode_device(device, &mut out)?;
            }
            if out.len() > crate::tunnel::MAX_TUNNEL_DATA {
                return Err(CodecError::OutOfRange {
                    what: "the size of an OP_REP_DEVLIST",
                    value: reported(out.len()),
                });
            }
            Ok(out)
        }
        OpReply::Import(ImportReply::Success(device)) => {
            let mut out = op_header_bytes(OP_REP_IMPORT, 0);
            encode_device_record(device, &mut out)?;
            Ok(out)
        }
        OpReply::Import(ImportReply::Failure(status)) => {
            if *status == 0 {
                return Err(CodecError::Incoherent {
                    what: "an OP_REP_IMPORT failure with status zero",
                });
            }
            Ok(op_header_bytes(OP_REP_IMPORT, *status))
        }
    }
}

/// Decodes an `OP_REP_DEVLIST` or `OP_REP_IMPORT`, refusing any other
/// opcode, a device list that is not a success, an import success without
/// its device record, an import refusal with bytes past its header, or a
/// byte past any record.
pub fn parse_reply(message: &[u8]) -> Result<OpReply, CodecError> {
    let (code, status) = op_header(message)?;
    match code {
        OP_REP_DEVLIST => {
            if status != 0 {
                return Err(CodecError::Unsupported {
                    what: "an OP_REP_DEVLIST that is not a success",
                });
            }
            if message.len() < OP_HEADER + 4 {
                return Err(CodecError::Short {
                    what: "an OP_REP_DEVLIST",
                    needed: OP_HEADER + 4,
                    have: message.len(),
                });
            }
            let count = u32::from_be_bytes([message[8], message[9], message[10], message[11]]);
            if count > MAX_DEVICES {
                return Err(CodecError::OutOfRange {
                    what: "the device count of an OP_REP_DEVLIST",
                    value: i64::from(count),
                });
            }
            let mut rest = &message[OP_HEADER + 4..];
            let mut devices = Vec::new();
            for _ in 0..count {
                let (device, tail) = parse_device(rest)?;
                devices.push(device);
                rest = tail;
            }
            exact(rest.len(), 0, "an OP_REP_DEVLIST")?;
            Ok(OpReply::DeviceList(devices))
        }
        OP_REP_IMPORT => {
            if status == 0 {
                exact(message.len(), IMPORT_REPLY, "an OP_REP_IMPORT")?;
                let (device, rest) = parse_device_record(&message[OP_HEADER..])?;
                exact(rest.len(), 0, "an OP_REP_IMPORT")?;
                Ok(OpReply::Import(ImportReply::Success(device)))
            } else {
                exact(message.len(), OP_HEADER, "a refused OP_REP_IMPORT")?;
                Ok(OpReply::Import(ImportReply::Failure(status)))
            }
        }
        other => Err(CodecError::Unknown {
            what: "the USB/IP opcode",
            value: i64::from(other),
        }),
    }
}

/// Decodes one complete `CMD_SUBMIT` or `CMD_UNLINK`, refusing the `RET`
/// commands and any other.
///
/// A `CMD_SUBMIT` must carry a control, interrupt, or bulk transfer: its
/// `number_of_packets` is `ISO_NONE` and its transfer length zero to
/// `MAX_TRANSFER_LENGTH`, its payload exactly that length for an `OUT`
/// transfer and absent for an `IN`. An isochronous submit is refused rather
/// than misread.
pub fn parse_urb_request(data: &[u8]) -> Result<UrbRequest, CodecError> {
    if data.len() < URB_HEADER {
        return Err(CodecError::Short {
            what: "a URB",
            needed: URB_HEADER,
            have: data.len(),
        });
    }
    let command = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    match command {
        CMD_SUBMIT => Ok(UrbRequest::Submit(parse_cmd_submit(data)?)),
        CMD_UNLINK => {
            exact(data.len(), URB_HEADER, "a CMD_UNLINK")?;
            zeros(&data[12..20], "the direction and endpoint of a CMD_UNLINK")?;
            zeros(&data[24..], "the CMD_UNLINK padding")?;
            Ok(UrbRequest::Unlink(CmdUnlink {
                seqnum: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
                devid: u32::from_be_bytes([data[8], data[9], data[10], data[11]]),
                unlink_seqnum: u32::from_be_bytes([data[20], data[21], data[22], data[23]]),
            }))
        }
        RET_SUBMIT | RET_UNLINK => Err(CodecError::Unsupported {
            what: "a response where a request belongs",
        }),
        other => Err(CodecError::Unknown {
            what: "the URB command",
            value: i64::from(other),
        }),
    }
}

/// Encodes a non-isochronous `CMD_SUBMIT` and exactly the payload its direction and length carry.
pub fn encode_cmd_submit(submit: &CmdSubmit) -> Result<Vec<u8>, CodecError> {
    let expected = checked_length(submit.transfer_buffer_length, "the transfer buffer length")?;
    if submit.number_of_packets != ISO_NONE {
        return Err(CodecError::Unsupported {
            what: "an isochronous CMD_SUBMIT",
        });
    }
    if submit.start_frame != 0 {
        return Err(CodecError::Reserved {
            what: "the start frame of a non-isochronous CMD_SUBMIT",
            value: i64::from(submit.start_frame),
        });
    }
    if submit.ep != 0 {
        zeros(&submit.setup, "the setup bytes of a non-control CMD_SUBMIT")?;
    }
    match submit.direction {
        Direction::Out if submit.data.len() != expected => {
            return Err(CodecError::Incoherent {
                what: "an OUT CMD_SUBMIT whose data and transfer length disagree",
            });
        }
        Direction::In if !submit.data.is_empty() => {
            return Err(CodecError::Incoherent {
                what: "an IN CMD_SUBMIT carrying transfer data",
            });
        }
        _ => {}
    }
    let direction = match submit.direction {
        Direction::Out => DIR_OUT,
        Direction::In => DIR_IN,
    };
    let mut out = Vec::with_capacity(URB_HEADER + submit.data.len());
    out.extend_from_slice(&CMD_SUBMIT.to_be_bytes());
    out.extend_from_slice(&submit.seqnum.to_be_bytes());
    out.extend_from_slice(&submit.devid.to_be_bytes());
    out.extend_from_slice(&direction.to_be_bytes());
    out.extend_from_slice(&submit.ep.to_be_bytes());
    out.extend_from_slice(&submit.transfer_flags.to_be_bytes());
    out.extend_from_slice(&submit.transfer_buffer_length.to_be_bytes());
    out.extend_from_slice(&submit.start_frame.to_be_bytes());
    out.extend_from_slice(&submit.number_of_packets.to_be_bytes());
    out.extend_from_slice(&submit.interval.to_be_bytes());
    out.extend_from_slice(&submit.setup);
    out.extend_from_slice(&submit.data);
    Ok(out)
}

/// Encodes a `CMD_UNLINK`: its own sequence and device ids, the target submit at offset twenty,
/// and zero direction, endpoint, and padding fields.
pub fn encode_cmd_unlink(unlink: &CmdUnlink) -> Vec<u8> {
    let mut out = vec![0; URB_HEADER];
    out[..4].copy_from_slice(&CMD_UNLINK.to_be_bytes());
    out[4..8].copy_from_slice(&unlink.seqnum.to_be_bytes());
    out[8..12].copy_from_slice(&unlink.devid.to_be_bytes());
    out[20..24].copy_from_slice(&unlink.unlink_seqnum.to_be_bytes());
    out
}

/// Encodes a non-isochronous `RET_SUBMIT`. The original submit supplies direction and buffer
/// bound; only its sequence number, status, actual length, and returned bytes remain in the reply.
pub fn encode_ret_submit(ret: &RetSubmit) -> Result<Vec<u8>, CodecError> {
    let expected = checked_length(ret.transfer_buffer_length, "the transfer buffer length")?;
    let actual = checked_length(ret.actual_length, "the actual length")?;
    if actual > expected {
        return Err(CodecError::Incoherent {
            what: "a RET_SUBMIT whose actual length exceeds its transfer buffer",
        });
    }
    match ret.direction {
        Direction::Out if !ret.data.is_empty() => {
            return Err(CodecError::Incoherent {
                what: "an OUT RET_SUBMIT carrying response data",
            });
        }
        Direction::In if ret.data.len() != actual => {
            return Err(CodecError::Incoherent {
                what: "an IN RET_SUBMIT whose data and actual length disagree",
            });
        }
        _ => {}
    }
    let mut out = Vec::with_capacity(URB_HEADER + ret.data.len());
    out.extend_from_slice(&RET_SUBMIT.to_be_bytes());
    out.extend_from_slice(&ret.seqnum.to_be_bytes());
    out.extend_from_slice(&[0; 12]);
    out.extend_from_slice(&ret.status.to_be_bytes());
    out.extend_from_slice(&ret.actual_length.to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes());
    out.extend_from_slice(&ISO_NONE.to_be_bytes());
    out.extend_from_slice(&[0; 12]);
    out.extend_from_slice(&ret.data);
    Ok(out)
}

/// Decodes one complete non-isochronous `RET_SUBMIT` against its original submit's direction and
/// buffer bound. A truncated `IN` reply therefore cannot masquerade as an `OUT` reply with no data.
pub fn parse_ret_submit(
    data: &[u8],
    direction: Direction,
    transfer_buffer_length: i32,
) -> Result<RetSubmit, CodecError> {
    if data.len() < URB_HEADER {
        return Err(CodecError::Short {
            what: "a RET_SUBMIT",
            needed: URB_HEADER,
            have: data.len(),
        });
    }
    let command = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if command != RET_SUBMIT {
        return Err(CodecError::Unsupported {
            what: "a URB that is not a RET_SUBMIT",
        });
    }
    zeros(
        &data[8..20],
        "the reserved device, direction, and endpoint of a RET_SUBMIT",
    )?;
    zeros(
        &data[28..32],
        "the start frame of a non-isochronous RET_SUBMIT",
    )?;
    let number_of_packets = i32::from_be_bytes([data[32], data[33], data[34], data[35]]);
    if number_of_packets != ISO_NONE {
        return Err(CodecError::Unsupported {
            what: "an isochronous RET_SUBMIT",
        });
    }
    zeros(
        &data[36..48],
        "the error count and padding of a non-isochronous RET_SUBMIT",
    )?;
    let status = i32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    let actual_length = i32::from_be_bytes([data[24], data[25], data[26], data[27]]);
    let expected = checked_length(transfer_buffer_length, "the transfer buffer length")?;
    let actual = checked_length(actual_length, "the actual length")?;
    if actual > expected {
        return Err(CodecError::Incoherent {
            what: "a RET_SUBMIT whose actual length exceeds its transfer buffer",
        });
    }
    let payload = &data[URB_HEADER..];
    let moved = match direction {
        Direction::Out => {
            if !payload.is_empty() {
                return Err(CodecError::Trailing {
                    what: "an OUT RET_SUBMIT",
                    extra: payload.len(),
                });
            }
            Vec::new()
        }
        Direction::In => match payload.len().cmp(&actual) {
            Ordering::Equal => payload.to_vec(),
            Ordering::Less => {
                return Err(CodecError::Short {
                    what: "the data of an IN RET_SUBMIT",
                    needed: actual,
                    have: payload.len(),
                });
            }
            Ordering::Greater => {
                return Err(CodecError::Trailing {
                    what: "an IN RET_SUBMIT",
                    extra: payload.len() - actual,
                });
            }
        },
    };
    Ok(RetSubmit {
        seqnum: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
        direction,
        transfer_buffer_length,
        status,
        actual_length,
        data: moved,
    })
}

/// Encodes a `RET_UNLINK`: the forty-eight bytes both sides fix, the unlink
/// status at offset twenty, and zero everywhere else.
pub fn encode_ret_unlink(ret: &RetUnlink) -> Vec<u8> {
    let mut out = vec![0; URB_HEADER];
    out[..4].copy_from_slice(&RET_UNLINK.to_be_bytes());
    out[4..8].copy_from_slice(&ret.seqnum.to_be_bytes());
    out[20..24].copy_from_slice(&ret.status.to_be_bytes());
    out
}

/// Decodes one complete `RET_UNLINK`, refusing anything but its forty-eight
/// bytes or a nonzero byte in its reserved span or padding.
pub fn parse_ret_unlink(data: &[u8]) -> Result<RetUnlink, CodecError> {
    if data.len() < URB_HEADER {
        return Err(CodecError::Short {
            what: "a RET_UNLINK",
            needed: URB_HEADER,
            have: data.len(),
        });
    }
    let command = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if command != RET_UNLINK {
        return Err(CodecError::Unsupported {
            what: "a URB that is not a RET_UNLINK",
        });
    }
    Ok(RetUnlink {
        seqnum: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
        status: i32::from_be_bytes(ret_unlink_fields(data)?),
    })
}

/// The `OP` common header every `OP` message starts with: its version checked
/// against the one this codec speaks, its opcode, and its status.
fn op_header(message: &[u8]) -> Result<(u16, u32), CodecError> {
    if message.len() < OP_HEADER {
        return Err(CodecError::Short {
            what: "an OP message",
            needed: OP_HEADER,
            have: message.len(),
        });
    }
    let version = u16::from_be_bytes([message[0], message[1]]);
    if version != OP_VERSION {
        return Err(CodecError::Unsupported {
            what: "a USB/IP version other than 1.1.1",
        });
    }
    let code = u16::from_be_bytes([message[2], message[3]]);
    let status = u32::from_be_bytes([message[4], message[5], message[6], message[7]]);
    Ok((code, status))
}

/// The eight bytes of an `OP` message's header, with the version this codec
/// speaks.
fn op_header_bytes(code: u16, status: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(OP_HEADER);
    out.extend_from_slice(&OP_VERSION.to_be_bytes());
    out.extend_from_slice(&code.to_be_bytes());
    out.extend_from_slice(&status.to_be_bytes());
    out
}

/// A request's status field, which the protocol leaves zero: a request with
/// one set is refused.
fn request_status_clear(status: u32) -> Result<(), CodecError> {
    if status == 0 {
        Ok(())
    } else {
        Err(CodecError::Reserved {
            what: "the status of a request",
            value: i64::from(status),
        })
    }
}

/// A message of exactly `expected` bytes: a shorter one names what it is
/// missing, a longer one what it carries past its last field.
fn exact(have: usize, expected: usize, what: &'static str) -> Result<(), CodecError> {
    match have.cmp(&expected) {
        Ordering::Less => Err(CodecError::Short {
            what,
            needed: expected,
            have,
        }),
        Ordering::Greater => Err(CodecError::Trailing {
            what,
            extra: have - expected,
        }),
        Ordering::Equal => Ok(()),
    }
}

/// A span the protocol leaves zero, as both sides write it; a nonzero byte in
/// one is refused.
fn zeros(bytes: &[u8], what: &'static str) -> Result<(), CodecError> {
    if let Some(&byte) = bytes.iter().find(|&&b| b != 0) {
        return Err(CodecError::Reserved {
            what,
            value: i64::from(byte),
        });
    }
    Ok(())
}

/// A wire length as a `usize`, refusing the negative and the oversize alike:
/// every length this codec carries fits `MAX_TRANSFER_LENGTH`.
fn checked_length(declared: i32, what: &'static str) -> Result<usize, CodecError> {
    let length = usize::try_from(declared).map_err(|_| CodecError::OutOfRange {
        what,
        value: i64::from(declared),
    })?;
    if length > MAX_TRANSFER_LENGTH {
        return Err(CodecError::OutOfRange {
            what,
            value: i64::from(declared),
        });
    }
    Ok(length)
}

/// The direction a wire value names, or why it names none.
fn direction_from_wire(value: u32) -> Result<Direction, CodecError> {
    match value {
        DIR_OUT => Ok(Direction::Out),
        DIR_IN => Ok(Direction::In),
        other => Err(CodecError::Unknown {
            what: "the URB direction",
            value: i64::from(other),
        }),
    }
}

/// Splits a NUL-terminated, zero-padded fixed string field into the bytes
/// before its NUL. The field must carry its NUL and hold nothing but zeros
/// after it; what the bytes before it may hold is the caller's, which knows
/// the field it is reading.
fn split_fixed<'a>(field: &'a [u8], what: &'static str) -> Result<&'a [u8], CodecError> {
    let Some(nul) = field.iter().position(|&b| b == 0) else {
        return Err(CodecError::BadString { what });
    };
    if field[nul + 1..].iter().any(|&b| b != 0) {
        return Err(CodecError::BadString { what });
    }
    Ok(&field[..nul])
}

/// The bus id a fixed 32-byte field carries: NUL-terminated, zero-padded,
/// and inside what `valid_busid` takes.
fn decode_busid(field: &[u8]) -> Result<String, CodecError> {
    let raw = split_fixed(field, BUSID_NOT_TERMINATED)?;
    let busid = String::from_utf8(raw.to_vec()).map_err(|_| CodecError::BadString {
        what: "a busid that is not UTF-8",
    })?;
    if !valid_busid(&busid) {
        return Err(CodecError::BadString {
            what: BUSID_NOT_VALID,
        });
    }
    Ok(busid)
}

/// The device path a fixed 256-byte field carries: NUL-terminated,
/// zero-padded, UTF-8, and at most 255 bytes before its NUL.
fn decode_path(field: &[u8]) -> Result<String, CodecError> {
    let raw = split_fixed(
        field,
        "a device path that is not NUL-terminated and zero-padded",
    )?;
    String::from_utf8(raw.to_vec()).map_err(|_| CodecError::BadString {
        what: "a device path that is not UTF-8",
    })
}

/// The fields of a `RET_UNLINK`: its result at offset twenty and zero reserved and padding spans.
fn ret_unlink_fields(data: &[u8]) -> Result<[u8; 4], CodecError> {
    exact(data.len(), URB_HEADER, "a RET_UNLINK")?;
    zeros(&data[8..20], "the reserved span of a RET_UNLINK")?;
    zeros(&data[24..], "the RET_UNLINK padding")?;
    Ok([data[20], data[21], data[22], data[23]])
}

/// The `CMD_SUBMIT` arm of `parse_urb_request`, whose forty-eight-byte
/// header it has already checked. After the basic header the wire carries
/// the flags, the transfer length, the start frame, the packet count, the
/// interval, and eight setup bytes, then the payload an `OUT` transfer
/// carries.
fn parse_cmd_submit(data: &[u8]) -> Result<CmdSubmit, CodecError> {
    let basic = &data[..URB_BASIC];
    let submit = &data[URB_BASIC..URB_HEADER];
    let direction = direction_from_wire(u32::from_be_bytes([
        basic[12], basic[13], basic[14], basic[15],
    ]))?;
    let transfer_buffer_length = i32::from_be_bytes([submit[4], submit[5], submit[6], submit[7]]);
    let number_of_packets = i32::from_be_bytes([submit[12], submit[13], submit[14], submit[15]]);
    if number_of_packets != ISO_NONE {
        return Err(CodecError::Unsupported {
            what: "an isochronous CMD_SUBMIT",
        });
    }
    let start_frame = i32::from_be_bytes([submit[8], submit[9], submit[10], submit[11]]);
    if start_frame != 0 {
        return Err(CodecError::Reserved {
            what: "the start frame of a non-isochronous CMD_SUBMIT",
            value: i64::from(start_frame),
        });
    }
    let ep = u32::from_be_bytes([basic[16], basic[17], basic[18], basic[19]]);
    let setup: [u8; 8] = submit[20..28]
        .try_into()
        .expect("the fixed header holds the setup bytes");
    if ep != 0 {
        zeros(&setup, "the setup bytes of a non-control CMD_SUBMIT")?;
    }
    let expected = checked_length(transfer_buffer_length, "the transfer buffer length")?;
    let payload = &data[URB_HEADER..];
    let data_bytes = match direction {
        Direction::Out => {
            if payload.len() < expected {
                return Err(CodecError::Short {
                    what: "the payload of a CMD_SUBMIT",
                    needed: expected,
                    have: payload.len(),
                });
            }
            if payload.len() > expected {
                return Err(CodecError::Trailing {
                    what: "a CMD_SUBMIT",
                    extra: payload.len() - expected,
                });
            }
            payload.to_vec()
        }
        Direction::In => {
            if !payload.is_empty() {
                return Err(CodecError::Trailing {
                    what: "an IN CMD_SUBMIT",
                    extra: payload.len(),
                });
            }
            Vec::new()
        }
    };
    Ok(CmdSubmit {
        seqnum: u32::from_be_bytes([basic[4], basic[5], basic[6], basic[7]]),
        devid: u32::from_be_bytes([basic[8], basic[9], basic[10], basic[11]]),
        direction,
        ep,
        transfer_flags: u32::from_be_bytes([submit[0], submit[1], submit[2], submit[3]]),
        transfer_buffer_length,
        start_frame,
        number_of_packets,
        interval: i32::from_be_bytes([submit[16], submit[17], submit[18], submit[19]]),
        setup,
        data: data_bytes,
    })
}

/// Writes one 312-byte device record, including its interface count but no interface records.
fn encode_device_record(device: &UsbDevice, out: &mut Vec<u8>) -> Result<(), CodecError> {
    if device.path.len() > PATH_FIELD - 1 || device.path.contains('\0') {
        return Err(CodecError::BadString {
            what: "a device path with a NUL in it or longer than 255 bytes",
        });
    }
    if !valid_busid(&device.busid) {
        return Err(CodecError::BadString {
            what: BUSID_NOT_VALID,
        });
    }
    if device.num_interfaces > MAX_INTERFACES {
        return Err(CodecError::OutOfRange {
            what: "the interface count of a device",
            value: i64::from(device.num_interfaces),
        });
    }
    let mut path_field = [0; PATH_FIELD];
    path_field[..device.path.len()].copy_from_slice(device.path.as_bytes());
    out.extend_from_slice(&path_field);
    let mut busid_field = [0; BUSID_FIELD];
    busid_field[..device.busid.len()].copy_from_slice(device.busid.as_bytes());
    out.extend_from_slice(&busid_field);
    out.extend_from_slice(&device.busnum.to_be_bytes());
    out.extend_from_slice(&device.devnum.to_be_bytes());
    out.extend_from_slice(&device.speed.to_be_bytes());
    out.extend_from_slice(&device.vendor.to_be_bytes());
    out.extend_from_slice(&device.product.to_be_bytes());
    out.extend_from_slice(&device.bcd_device.to_be_bytes());
    out.push(device.device_class);
    out.push(device.device_subclass);
    out.push(device.device_protocol);
    out.push(device.configuration_value);
    out.push(device.num_configurations);
    out.push(device.num_interfaces);
    Ok(())
}

/// Writes a device record and the interface records an `OP_REP_DEVLIST` carries after it.
fn encode_device(device: &UsbDevice, out: &mut Vec<u8>) -> Result<(), CodecError> {
    let interface_count =
        u8::try_from(device.interfaces.len()).map_err(|_| CodecError::OutOfRange {
            what: "the interface count of a device",
            value: reported(device.interfaces.len()),
        })?;
    if interface_count != device.num_interfaces {
        return Err(CodecError::Incoherent {
            what: "a device whose interface count and records disagree",
        });
    }
    encode_device_record(device, out)?;
    for interface in &device.interfaces {
        out.extend_from_slice(&[interface.class, interface.subclass, interface.protocol, 0]);
    }
    Ok(())
}

/// Parses one 312-byte device record, carrying its interface count but consuming no interface
/// records. The remaining bytes belong to a device list or the next message, as the caller says.
fn parse_device_record(bytes: &[u8]) -> Result<(UsbDevice, &[u8]), CodecError> {
    if bytes.len() < DEVICE_RECORD {
        return Err(CodecError::Short {
            what: "a device record",
            needed: DEVICE_RECORD,
            have: bytes.len(),
        });
    }
    let (record, rest) = bytes.split_at(DEVICE_RECORD);
    let path = decode_path(&record[..PATH_FIELD])?;
    let busid = decode_busid(&record[PATH_FIELD..PATH_FIELD + BUSID_FIELD])?;
    let numbers = &record[PATH_FIELD + BUSID_FIELD..];
    let interface_count = numbers[23];
    if interface_count > MAX_INTERFACES {
        return Err(CodecError::OutOfRange {
            what: "the interface count of a device",
            value: i64::from(interface_count),
        });
    }
    Ok((
        UsbDevice {
            path,
            busid,
            busnum: u32::from_be_bytes([numbers[0], numbers[1], numbers[2], numbers[3]]),
            devnum: u32::from_be_bytes([numbers[4], numbers[5], numbers[6], numbers[7]]),
            speed: u32::from_be_bytes([numbers[8], numbers[9], numbers[10], numbers[11]]),
            vendor: u16::from_be_bytes([numbers[12], numbers[13]]),
            product: u16::from_be_bytes([numbers[14], numbers[15]]),
            bcd_device: u16::from_be_bytes([numbers[16], numbers[17]]),
            device_class: numbers[18],
            device_subclass: numbers[19],
            device_protocol: numbers[20],
            configuration_value: numbers[21],
            num_configurations: numbers[22],
            num_interfaces: interface_count,
            interfaces: Vec::new(),
        },
        rest,
    ))
}

/// Parses a device record and exactly the interface records its count names for a device list.
fn parse_device(bytes: &[u8]) -> Result<(UsbDevice, &[u8]), CodecError> {
    let (mut device, mut rest) = parse_device_record(bytes)?;
    for _ in 0..device.num_interfaces {
        if rest.len() < INTERFACE_RECORD {
            return Err(CodecError::Short {
                what: "an interface record",
                needed: INTERFACE_RECORD,
                have: rest.len(),
            });
        }
        let (interface, tail) = rest.split_at(INTERFACE_RECORD);
        if interface[3] != 0 {
            return Err(CodecError::Reserved {
                what: "the padding of an interface record",
                value: i64::from(interface[3]),
            });
        }
        device.interfaces.push(UsbInterface {
            class: interface[0],
            subclass: interface[1],
            protocol: interface[2],
        });
        rest = tail;
    }
    Ok((device, rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::{MAX_TUNNEL_DATA, TunnelBody, TunnelFrame, decode_frame, encode_frame};

    /// A device as an exporting side would report it, on `busid`, carrying
    /// `interfaces` interfaces of its own.
    fn device(busid: &str, interfaces: usize) -> UsbDevice {
        UsbDevice {
            path: format!("/sys/devices/pci0000:00/0000:00:14.0/usb3/{busid}"),
            busid: busid.to_owned(),
            busnum: 3,
            devnum: 4,
            speed: 3,
            vendor: 0x1d6b,
            product: 0x0002,
            bcd_device: 0x0404,
            device_class: 9,
            device_subclass: 0,
            device_protocol: 1,
            configuration_value: 1,
            num_configurations: 1,
            num_interfaces: u8::try_from(interfaces).expect("test interface counts fit a byte"),
            interfaces: (0..interfaces)
                .map(|i| UsbInterface {
                    class: 3,
                    subclass: 1,
                    protocol: u8::try_from(i).unwrap(),
                })
                .collect(),
        }
    }

    /// A `CMD_SUBMIT` for `direction` that declares `length` and carries
    /// `data`, laid out as the wire lays it out.
    fn cmd_submit_bytes(
        direction: u32,
        length: i32,
        data: &[u8],
        number_of_packets: i32,
    ) -> Vec<u8> {
        let seqnum = 7u32;
        let devid = 0x0300_0001u32;
        let ep = 0u32;
        let flags = 0x1234_5678u32;
        let start_frame = 0i32;
        let interval = 0i32;
        let setup = [1, 2, 3, 4, 5, 6, 7, 8];
        let mut out = Vec::with_capacity(URB_HEADER + data.len());
        out.extend_from_slice(&CMD_SUBMIT.to_be_bytes());
        out.extend_from_slice(&seqnum.to_be_bytes());
        out.extend_from_slice(&devid.to_be_bytes());
        out.extend_from_slice(&direction.to_be_bytes());
        out.extend_from_slice(&ep.to_be_bytes());
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(&start_frame.to_be_bytes());
        out.extend_from_slice(&number_of_packets.to_be_bytes());
        out.extend_from_slice(&interval.to_be_bytes());
        out.extend_from_slice(&setup);
        out.extend_from_slice(data);
        out
    }

    /// Reassembles one byte stream after it crossed separately framed chunks of arbitrary size.
    fn through_tunnel(bytes: &[u8]) -> Vec<u8> {
        let mut stream = Vec::new();
        for chunk in bytes.chunks(MAX_TUNNEL_DATA) {
            let frame = TunnelFrame {
                tunnel_id: 1,
                body: TunnelBody::Data(chunk.to_vec()),
            };
            let encoded = encode_frame(&frame).expect("a data frame encodes");
            let decoded = decode_frame(&encoded).expect("a data frame parses");
            assert_eq!(decoded.tunnel_id, 1);
            let TunnelBody::Data(chunk) = decoded.body else {
                panic!("not a data frame");
            };
            stream.extend_from_slice(&chunk);
        }
        stream
    }

    #[test]
    fn the_wire_constants_are_pinned() {
        assert_eq!(CMD_SUBMIT, 1);
        assert_eq!(CMD_UNLINK, 2);
        assert_eq!(RET_SUBMIT, 3);
        assert_eq!(RET_UNLINK, 4);
        assert_eq!(DIR_OUT, 0);
        assert_eq!(DIR_IN, 1);
        assert_eq!(OP_VERSION, 0x0111);
        assert_eq!(DEVICE_RECORD, 312);
        assert_eq!(INTERFACE_RECORD, 4);
        assert_eq!(URB_HEADER, 48);
        assert_eq!(MAX_TRANSFER_LENGTH, 65536);
    }

    #[test]
    fn a_device_list_request_round_trips() {
        let encoded = encode_request(&OpRequest::DeviceList).expect("a request encodes");
        assert_eq!(encoded, [0x01, 0x11, 0x80, 0x05, 0, 0, 0, 0]);
        assert_eq!(parse_request(&encoded), Ok(OpRequest::DeviceList));
    }

    #[test]
    fn an_import_request_round_trips_with_a_padded_busid() {
        let encoded = encode_request(&OpRequest::Import {
            busid: "3-2".to_owned(),
        })
        .expect("a request encodes");
        assert_eq!(encoded.len(), IMPORT_REQUEST);
        assert_eq!(&encoded[..4], &[0x01, 0x11, 0x80, 0x03]);
        assert_eq!(&encoded[8..12], b"3-2\0");
        assert_eq!(
            parse_request(&encoded),
            Ok(OpRequest::Import {
                busid: "3-2".to_owned()
            })
        );
    }

    #[test]
    fn busids_are_validated_on_both_sides() {
        assert!(valid_busid("3-2"));
        assert!(valid_busid("usb3.2:1.0"));
        assert!(!valid_busid(""));
        assert!(!valid_busid(&"3".repeat(32)));
        assert!(!valid_busid("3 2"));
        assert!(!valid_busid("3;2"));
        for bad in ["", "3 2", "x".repeat(32).as_str()] {
            assert_eq!(
                encode_request(&OpRequest::Import {
                    busid: bad.to_owned()
                }),
                Err(CodecError::BadString {
                    what: BUSID_NOT_VALID
                })
            );
        }
        let request = OpRequest::Import {
            busid: "3-2".to_owned(),
        };
        let encoded = encode_request(&request).expect("a request encodes");
        let mut unterminated = encoded.clone();
        unterminated[8..40].fill(b'x');
        assert_eq!(
            parse_request(&unterminated),
            Err(CodecError::BadString {
                what: BUSID_NOT_TERMINATED
            })
        );
        let mut garbage = encoded.clone();
        garbage[16] = 1;
        assert_eq!(
            parse_request(&garbage),
            Err(CodecError::BadString {
                what: BUSID_NOT_TERMINATED
            })
        );
        let mut charset = encoded;
        charset[8] = b';';
        assert_eq!(
            parse_request(&charset),
            Err(CodecError::BadString {
                what: BUSID_NOT_VALID
            })
        );
    }

    #[test]
    fn a_devlist_reply_round_trips_and_worst_case_fits_a_frame() {
        let devices = vec![device("3-2", 2), device("3-3", 0)];
        let encoded = encode_reply(&OpReply::DeviceList(devices.clone())).expect("a reply encodes");
        assert_eq!(
            encoded.len(),
            OP_HEADER + 4 + 2 * DEVICE_RECORD + 2 * INTERFACE_RECORD
        );
        assert_eq!(&encoded[..4], &[0x01, 0x11, 0x00, 0x05]);
        assert_eq!(&encoded[8..12], &2u32.to_be_bytes());
        assert_eq!(&encoded[12..12 + 11], b"/sys/devices");
        let busid_end = 12 + PATH_FIELD;
        assert_eq!(&encoded[busid_end..busid_end + 3], b"3-2");
        let busnum_at = busid_end + BUSID_FIELD;
        assert_eq!(&encoded[busnum_at..busnum_at + 4], &3u32.to_be_bytes());
        assert_eq!(encoded[12 + DEVICE_RECORD - 1], 2);
        assert_eq!(parse_reply(&encoded), Ok(OpReply::DeviceList(devices)));
        let worst = vec![
            device("3-2", usize::from(MAX_INTERFACES));
            usize::try_from(MAX_DEVICES).expect("the bound fits a usize")
        ];
        let encoded = encode_reply(&OpReply::DeviceList(worst)).expect("a reply encodes");
        assert!(encoded.len() <= MAX_TUNNEL_DATA);
    }

    #[test]
    fn device_paths_are_validated_on_both_sides() {
        let mut nul = device("3-2", 0);
        nul.path = "a\0b".to_owned();
        assert_eq!(
            encode_reply(&OpReply::DeviceList(vec![nul])),
            Err(CodecError::BadString {
                what: "a device path with a NUL in it or longer than 255 bytes"
            })
        );
        let mut long = device("3-2", 0);
        long.path = "x".repeat(256);
        assert_eq!(
            encode_reply(&OpReply::DeviceList(vec![long])),
            Err(CodecError::BadString {
                what: "a device path with a NUL in it or longer than 255 bytes"
            })
        );
        let mut edge = device("3-2", 0);
        edge.path = "x".repeat(255);
        assert!(encode_reply(&OpReply::DeviceList(vec![edge])).is_ok());
        let encoded =
            encode_reply(&OpReply::DeviceList(vec![device("3-2", 0)])).expect("a reply encodes");
        let mut unterminated = encoded.clone();
        unterminated[12..12 + PATH_FIELD].fill(b'x');
        assert_eq!(
            parse_reply(&unterminated),
            Err(CodecError::BadString {
                what: "a device path that is not NUL-terminated and zero-padded"
            })
        );
        let mut garbage = encoded.clone();
        garbage[12 + 200] = 1;
        assert_eq!(
            parse_reply(&garbage),
            Err(CodecError::BadString {
                what: "a device path that is not NUL-terminated and zero-padded"
            })
        );
        let mut not_utf8 = encoded;
        not_utf8[12] = 0xff;
        assert_eq!(
            parse_reply(&not_utf8),
            Err(CodecError::BadString {
                what: "a device path that is not UTF-8"
            })
        );
    }

    #[test]
    fn device_and_interface_counts_are_bounded() {
        let too_many = vec![device("3-2", 0); 33];
        assert_eq!(
            encode_reply(&OpReply::DeviceList(too_many)),
            Err(CodecError::OutOfRange {
                what: "the device count of an OP_REP_DEVLIST",
                value: 33,
            })
        );
        assert_eq!(
            encode_reply(&OpReply::DeviceList(vec![device("3-2", 33)])),
            Err(CodecError::OutOfRange {
                what: "the interface count of a device",
                value: 33,
            })
        );
        let mut counted =
            encode_reply(&OpReply::DeviceList(vec![device("3-2", 0)])).expect("a reply encodes");
        counted[11] = 33;
        assert_eq!(
            parse_reply(&counted),
            Err(CodecError::OutOfRange {
                what: "the device count of an OP_REP_DEVLIST",
                value: 33,
            })
        );
        let mut many_interfaces =
            encode_reply(&OpReply::DeviceList(vec![device("3-2", 0)])).expect("a reply encodes");
        many_interfaces[12 + DEVICE_RECORD - 1] = 33;
        assert_eq!(
            parse_reply(&many_interfaces),
            Err(CodecError::OutOfRange {
                what: "the interface count of a device",
                value: 33,
            })
        );
    }

    #[test]
    fn an_import_reply_carries_exactly_its_bytes() {
        let attached = device("3-2", 1);
        let encoded = encode_reply(&OpReply::Import(ImportReply::Success(attached.clone())))
            .expect("a reply encodes");
        assert_eq!(encoded.len(), IMPORT_REPLY);
        assert_eq!(&encoded[..4], &[0x01, 0x11, 0x00, 0x03]);
        let mut parsed = attached;
        parsed.interfaces.clear();
        assert_eq!(
            parse_reply(&encoded),
            Ok(OpReply::Import(ImportReply::Success(parsed)))
        );
        let mut interface_trailing = encoded;
        interface_trailing.extend_from_slice(&[3, 1, 1, 0]);
        assert_eq!(
            parse_reply(&interface_trailing),
            Err(CodecError::Trailing {
                what: "an OP_REP_IMPORT",
                extra: INTERFACE_RECORD,
            })
        );
        let refused =
            encode_reply(&OpReply::Import(ImportReply::Failure(1))).expect("a refusal encodes");
        assert_eq!(refused, [0x01, 0x11, 0x00, 0x03, 0, 0, 0, 1]);
        assert_eq!(
            parse_reply(&refused),
            Ok(OpReply::Import(ImportReply::Failure(1)))
        );
        let mut trailing = refused;
        trailing.push(0);
        assert_eq!(
            parse_reply(&trailing),
            Err(CodecError::Trailing {
                what: "a refused OP_REP_IMPORT",
                extra: 1,
            })
        );
        let successless = [0x01, 0x11, 0x00, 0x03, 0, 0, 0, 0];
        assert_eq!(
            parse_reply(&successless),
            Err(CodecError::Short {
                what: "an OP_REP_IMPORT",
                needed: IMPORT_REPLY,
                have: OP_HEADER,
            })
        );
        assert_eq!(
            encode_reply(&OpReply::Import(ImportReply::Failure(0))),
            Err(CodecError::Incoherent {
                what: "an OP_REP_IMPORT failure with status zero",
            })
        );
    }

    #[test]
    fn a_cmd_submit_parses_with_its_golden_header() {
        let encoded = cmd_submit_bytes(DIR_OUT, 4, &[9, 8, 7, 6], ISO_NONE);
        assert_eq!(&encoded[0..4], &[0, 0, 0, 1]);
        assert_eq!(&encoded[4..8], &7u32.to_be_bytes());
        assert_eq!(&encoded[8..12], &0x0300_0001u32.to_be_bytes());
        assert_eq!(&encoded[12..16], &DIR_OUT.to_be_bytes());
        assert_eq!(&encoded[16..20], &0u32.to_be_bytes());
        assert_eq!(&encoded[20..24], &0x1234_5678u32.to_be_bytes());
        assert_eq!(&encoded[24..28], &4i32.to_be_bytes());
        assert_eq!(&encoded[40..48], &[1, 2, 3, 4, 5, 6, 7, 8]);
        let UrbRequest::Submit(submit) = parse_urb_request(&encoded).expect("a submit parses")
        else {
            panic!("not a submit");
        };
        assert_eq!(submit.seqnum, 7);
        assert_eq!(submit.devid, 0x0300_0001);
        assert_eq!(submit.direction, Direction::Out);
        assert_eq!(submit.ep, 0);
        assert_eq!(submit.transfer_flags, 0x1234_5678);
        assert_eq!(submit.transfer_buffer_length, 4);
        assert_eq!(submit.number_of_packets, ISO_NONE);
        assert_eq!(submit.setup, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(submit.data, [9, 8, 7, 6]);
        assert_eq!(encode_cmd_submit(&submit), Ok(encoded));
        let inbound = cmd_submit_bytes(DIR_IN, 512, &[], ISO_NONE);
        let UrbRequest::Submit(submit) = parse_urb_request(&inbound).expect("a submit parses")
        else {
            panic!("not a submit");
        };
        assert_eq!(submit.direction, Direction::In);
        assert_eq!(submit.transfer_buffer_length, 512);
        assert!(submit.data.is_empty());
        assert_eq!(encode_cmd_submit(&submit), Ok(inbound));
    }

    #[test]
    fn isochronous_submits_are_refused_rather_than_misread() {
        for packets in [0, 5, -2] {
            assert_eq!(
                parse_urb_request(&cmd_submit_bytes(DIR_OUT, 0, &[], packets)),
                Err(CodecError::Unsupported {
                    what: "an isochronous CMD_SUBMIT",
                })
            );
        }
    }

    #[test]
    fn noncanonical_submit_fields_are_refused() {
        let mut start = cmd_submit_bytes(DIR_OUT, 4, &[9, 8, 7, 6], ISO_NONE);
        start[28..32].copy_from_slice(&1i32.to_be_bytes());
        assert_eq!(
            parse_urb_request(&start),
            Err(CodecError::Reserved {
                what: "the start frame of a non-isochronous CMD_SUBMIT",
                value: 1,
            })
        );
        let mut non_control_setup = cmd_submit_bytes(DIR_OUT, 4, &[9, 8, 7, 6], ISO_NONE);
        non_control_setup[16..20].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(
            parse_urb_request(&non_control_setup),
            Err(CodecError::Reserved {
                what: "the setup bytes of a non-control CMD_SUBMIT",
                value: 1,
            })
        );
    }

    #[test]
    fn negative_and_oversize_lengths_and_payloads_are_refused() {
        let oversize = i32::try_from(MAX_TRANSFER_LENGTH).expect("the bound fits an i32") + 1;
        for bad in [-1, oversize] {
            assert_eq!(
                parse_urb_request(&cmd_submit_bytes(DIR_OUT, bad, &[], ISO_NONE)),
                Err(CodecError::OutOfRange {
                    what: "the transfer buffer length",
                    value: i64::from(bad),
                })
            );
        }
        let full = cmd_submit_bytes(
            DIR_OUT,
            i32::try_from(MAX_TRANSFER_LENGTH).expect("the bound fits an i32"),
            &[0; MAX_TRANSFER_LENGTH],
            ISO_NONE,
        );
        assert!(parse_urb_request(&full).is_ok());
        assert_eq!(
            parse_urb_request(&cmd_submit_bytes(DIR_OUT, 4, &[1, 2], ISO_NONE)),
            Err(CodecError::Short {
                what: "the payload of a CMD_SUBMIT",
                needed: 4,
                have: 2,
            })
        );
        assert_eq!(
            parse_urb_request(&cmd_submit_bytes(DIR_OUT, 1, &[1, 2], ISO_NONE)),
            Err(CodecError::Trailing {
                what: "a CMD_SUBMIT",
                extra: 1,
            })
        );
        assert_eq!(
            parse_urb_request(&cmd_submit_bytes(DIR_IN, 0, &[1], ISO_NONE)),
            Err(CodecError::Trailing {
                what: "an IN CMD_SUBMIT",
                extra: 1,
            })
        );
    }

    #[test]
    fn maximum_transfers_reassemble_across_tunnel_chunks() {
        let length = i32::try_from(MAX_TRANSFER_LENGTH).expect("the bound fits an i32");
        let submit = CmdSubmit {
            seqnum: 7,
            devid: 0x0300_0001,
            direction: Direction::Out,
            ep: 1,
            transfer_flags: 0,
            transfer_buffer_length: length,
            start_frame: 0,
            number_of_packets: ISO_NONE,
            interval: 1,
            setup: [0; 8],
            data: vec![0x5a; MAX_TRANSFER_LENGTH],
        };
        let encoded = encode_cmd_submit(&submit).expect("a submit encodes");
        assert_eq!(through_tunnel(&encoded), encoded);
        assert_eq!(
            parse_urb_request(&through_tunnel(&encoded)),
            Ok(UrbRequest::Submit(submit))
        );
        let inbound = RetSubmit {
            seqnum: 7,
            direction: Direction::In,
            transfer_buffer_length: length,
            status: 0,
            actual_length: length,
            data: vec![0xa5; MAX_TRANSFER_LENGTH],
        };
        let encoded = encode_ret_submit(&inbound).expect("a return encodes");
        assert_eq!(through_tunnel(&encoded), encoded);
        assert_eq!(
            parse_ret_submit(&through_tunnel(&encoded), Direction::In, length),
            Ok(inbound)
        );
        let outbound = RetSubmit {
            seqnum: 7,
            direction: Direction::Out,
            transfer_buffer_length: length,
            status: 0,
            actual_length: length,
            data: Vec::new(),
        };
        let encoded = encode_ret_submit(&outbound).expect("a return encodes");
        assert_eq!(
            parse_ret_submit(&through_tunnel(&encoded), Direction::Out, length),
            Ok(outbound)
        );
    }

    #[test]
    fn a_cmd_unlink_round_trips_with_its_device_id() {
        let unlink = CmdUnlink {
            seqnum: 0x0102,
            devid: 0x0300_0001,
            unlink_seqnum: 0x0304,
        };
        let encoded = encode_cmd_unlink(&unlink);
        assert_eq!(encoded.len(), URB_HEADER);
        assert_eq!(&encoded[0..4], &[0, 0, 0, 2]);
        assert_eq!(&encoded[4..8], &0x0102u32.to_be_bytes());
        assert_eq!(&encoded[8..12], &0x0300_0001u32.to_be_bytes());
        assert_eq!(&encoded[12..20], &[0; 8]);
        assert_eq!(&encoded[20..24], &0x0304u32.to_be_bytes());
        assert_eq!(&encoded[24..48], &[0; 24]);
        assert_eq!(parse_urb_request(&encoded), Ok(UrbRequest::Unlink(unlink)));
        let mut reserved = encoded.clone();
        reserved[12] = 1;
        assert_eq!(
            parse_urb_request(&reserved),
            Err(CodecError::Reserved {
                what: "the direction and endpoint of a CMD_UNLINK",
                value: 1,
            })
        );
        let mut padded = encoded;
        padded[40] = 1;
        assert_eq!(
            parse_urb_request(&padded),
            Err(CodecError::Reserved {
                what: "the CMD_UNLINK padding",
                value: 1,
            })
        );
    }

    #[test]
    fn a_ret_submit_round_trips_against_its_original_submit() {
        let inbound = RetSubmit {
            seqnum: 0x0102,
            direction: Direction::In,
            transfer_buffer_length: 8,
            status: 0,
            actual_length: 3,
            data: vec![9, 8, 7],
        };
        let encoded = encode_ret_submit(&inbound).expect("a return encodes");
        assert_eq!(encoded.len(), URB_HEADER + 3);
        assert_eq!(&encoded[0..4], &[0, 0, 0, 3]);
        assert_eq!(&encoded[4..8], &0x0102u32.to_be_bytes());
        assert_eq!(&encoded[8..20], &[0; 12]);
        assert_eq!(&encoded[20..24], &0i32.to_be_bytes());
        assert_eq!(&encoded[24..28], &3i32.to_be_bytes());
        assert_eq!(&encoded[28..32], &0i32.to_be_bytes());
        assert_eq!(&encoded[32..36], &ISO_NONE.to_be_bytes());
        assert_eq!(&encoded[36..48], &[0; 12]);
        assert_eq!(&encoded[48..], &[9, 8, 7]);
        assert_eq!(parse_ret_submit(&encoded, Direction::In, 8), Ok(inbound));

        let outbound = RetSubmit {
            seqnum: 5,
            direction: Direction::Out,
            transfer_buffer_length: 64,
            status: 0,
            actual_length: 64,
            data: Vec::new(),
        };
        let base = encode_ret_submit(&outbound).expect("a return encodes");
        assert_eq!(base.len(), URB_HEADER);
        assert_eq!(parse_ret_submit(&base, Direction::Out, 64), Ok(outbound));
        assert_eq!(
            parse_ret_submit(&encoded, Direction::Out, 8),
            Err(CodecError::Trailing {
                what: "an OUT RET_SUBMIT",
                extra: 3,
            })
        );
        assert_eq!(
            parse_ret_submit(&base, Direction::In, 64),
            Err(CodecError::Short {
                what: "the data of an IN RET_SUBMIT",
                needed: 64,
                have: 0,
            })
        );

        let incoherent = RetSubmit {
            seqnum: 5,
            direction: Direction::In,
            transfer_buffer_length: 8,
            status: 0,
            actual_length: 5,
            data: vec![1, 2, 3],
        };
        assert_eq!(
            encode_ret_submit(&incoherent),
            Err(CodecError::Incoherent {
                what: "an IN RET_SUBMIT whose data and actual length disagree",
            })
        );
        let negative = RetSubmit {
            seqnum: 5,
            direction: Direction::Out,
            transfer_buffer_length: 64,
            status: 0,
            actual_length: -1,
            data: Vec::new(),
        };
        assert_eq!(
            encode_ret_submit(&negative),
            Err(CodecError::OutOfRange {
                what: "the actual length",
                value: -1,
            })
        );
        let overlong = RetSubmit {
            transfer_buffer_length: 2,
            ..incoherent
        };
        assert_eq!(
            encode_ret_submit(&overlong),
            Err(CodecError::Incoherent {
                what: "a RET_SUBMIT whose actual length exceeds its transfer buffer",
            })
        );

        let mut truncated = encoded;
        truncated.truncate(URB_HEADER + 1);
        assert_eq!(
            parse_ret_submit(&truncated, Direction::In, 8),
            Err(CodecError::Short {
                what: "the data of an IN RET_SUBMIT",
                needed: 3,
                have: 1,
            })
        );
        let mut padded = base.clone();
        padded.extend_from_slice(&[1, 2]);
        assert_eq!(
            parse_ret_submit(&padded, Direction::Out, 64),
            Err(CodecError::Trailing {
                what: "an OUT RET_SUBMIT",
                extra: 2,
            })
        );
        let mut reserved = base.clone();
        reserved[8] = 1;
        assert_eq!(
            parse_ret_submit(&reserved, Direction::Out, 64),
            Err(CodecError::Reserved {
                what: "the reserved device, direction, and endpoint of a RET_SUBMIT",
                value: 1,
            })
        );
        let mut isochronous = base;
        isochronous[32..36].copy_from_slice(&0i32.to_be_bytes());
        assert_eq!(
            parse_ret_submit(&isochronous, Direction::Out, 64),
            Err(CodecError::Unsupported {
                what: "an isochronous RET_SUBMIT",
            })
        );
    }

    #[test]
    fn a_ret_unlink_round_trips_with_zero_reserved_and_padding() {
        let ret = RetUnlink {
            seqnum: 0x0102,
            status: -32,
        };
        let encoded = encode_ret_unlink(&ret);
        assert_eq!(encoded.len(), URB_HEADER);
        assert_eq!(&encoded[0..4], &[0, 0, 0, 4]);
        assert_eq!(&encoded[4..8], &0x0102u32.to_be_bytes());
        assert_eq!(&encoded[8..20], &[0; 12]);
        assert_eq!(&encoded[20..24], &(-32i32).to_be_bytes());
        assert_eq!(&encoded[24..48], &[0; 24]);
        assert_eq!(parse_ret_unlink(&encoded), Ok(ret));
        let mut padded = encoded;
        padded[30] = 1;
        assert_eq!(
            parse_ret_unlink(&padded),
            Err(CodecError::Reserved {
                what: "the RET_UNLINK padding",
                value: 1,
            })
        );
    }

    #[test]
    fn parse_urb_request_rejects_returns_and_unknown_commands() {
        for command in [RET_SUBMIT, RET_UNLINK] {
            let mut message = [0u8; URB_HEADER];
            message[..4].copy_from_slice(&command.to_be_bytes());
            assert_eq!(
                parse_urb_request(&message),
                Err(CodecError::Unsupported {
                    what: "a response where a request belongs",
                })
            );
        }
        let mut unknown = [0u8; URB_HEADER];
        unknown[..4].copy_from_slice(&7u32.to_be_bytes());
        assert_eq!(
            parse_urb_request(&unknown),
            Err(CodecError::Unknown {
                what: "the URB command",
                value: 7,
            })
        );
    }

    #[test]
    fn corpus_vectors_match_their_canonical_encoding() {
        for bytes in [
            &include_bytes!("../fuzz/seeds/usbip/devlist-reply.bin")[..],
            &include_bytes!("../fuzz/seeds/usbip/devlist-max.bin")[..],
            &include_bytes!("../fuzz/seeds/usbip/import-reply.bin")[..],
        ] {
            let parsed = parse_reply(bytes).expect("a corpus reply parses");
            assert_eq!(encode_reply(&parsed), Ok(bytes.to_vec()));
        }
        for (bytes, direction) in [
            (
                &include_bytes!("../fuzz/seeds/usbip/ret-submit-in.bin")[..],
                Direction::In,
            ),
            (
                &include_bytes!("../fuzz/seeds/usbip/ret-submit-out.bin")[..],
                Direction::Out,
            ),
        ] {
            let parsed = parse_ret_submit(bytes, direction, 2).expect("a corpus return parses");
            assert_eq!(encode_ret_submit(&parsed), Ok(bytes.to_vec()));
        }
        let bytes = include_bytes!("../fuzz/seeds/usbip/cmd-unlink.bin");
        let UrbRequest::Unlink(unlink) = parse_urb_request(bytes).expect("a corpus unlink parses")
        else {
            panic!("not a CMD_UNLINK");
        };
        assert_eq!(unlink.devid, 0x0300_0001);
        assert_eq!(encode_cmd_unlink(&unlink), bytes.to_vec());
        assert!(matches!(
            parse_urb_request(include_bytes!("../fuzz/seeds/usbip/isochronous.bin")),
            Err(CodecError::Unsupported { .. })
        ));
    }

    #[test]
    fn truncated_frames_are_refused_whatever_point_they_cut() {
        let unlink = encode_cmd_unlink(&CmdUnlink {
            seqnum: 1,
            devid: 0x0300_0001,
            unlink_seqnum: 2,
        });
        for cut in [5, 20, 47] {
            assert_eq!(
                parse_urb_request(&unlink[..cut]),
                Err(CodecError::Short {
                    what: "a URB",
                    needed: URB_HEADER,
                    have: cut,
                })
            );
            assert_eq!(
                parse_ret_unlink(&unlink[..cut]),
                Err(CodecError::Short {
                    what: "a RET_UNLINK",
                    needed: URB_HEADER,
                    have: cut,
                })
            );
        }
        let submit = cmd_submit_bytes(DIR_OUT, 4, &[9, 8, 7, 6], ISO_NONE);
        assert_eq!(
            parse_urb_request(&submit[..URB_HEADER + 2]),
            Err(CodecError::Short {
                what: "the payload of a CMD_SUBMIT",
                needed: 4,
                have: 2,
            })
        );
        assert_eq!(
            parse_ret_submit(&submit[..30], Direction::Out, 4),
            Err(CodecError::Short {
                what: "a RET_SUBMIT",
                needed: URB_HEADER,
                have: 30,
            })
        );
    }

    #[test]
    fn wrong_versions_opcodes_and_statuses_are_refused() {
        let request = encode_request(&OpRequest::DeviceList).expect("a request encodes");
        let mut wrong_version = request.clone();
        wrong_version[0] = 0x01;
        wrong_version[1] = 0x10;
        assert_eq!(
            parse_request(&wrong_version),
            Err(CodecError::Unsupported {
                what: "a USB/IP version other than 1.1.1",
            })
        );
        let mut wrong_opcode = request.clone();
        wrong_opcode[2] = 0x80;
        wrong_opcode[3] = 0x01;
        assert_eq!(
            parse_request(&wrong_opcode),
            Err(CodecError::Unknown {
                what: "the USB/IP opcode",
                value: 0x8001,
            })
        );
        let mut with_status = request;
        with_status[7] = 1;
        assert_eq!(
            parse_request(&with_status),
            Err(CodecError::Reserved {
                what: "the status of a request",
                value: 1,
            })
        );
        let mut refused_list =
            encode_reply(&OpReply::DeviceList(Vec::new())).expect("a reply encodes");
        refused_list[7] = 1;
        assert_eq!(
            parse_reply(&refused_list),
            Err(CodecError::Unsupported {
                what: "an OP_REP_DEVLIST that is not a success",
            })
        );
        let short = [0x01, 0x11, 0x80, 0x05];
        assert_eq!(
            parse_request(&short),
            Err(CodecError::Short {
                what: "an OP message",
                needed: OP_HEADER,
                have: 4,
            })
        );
    }
}
