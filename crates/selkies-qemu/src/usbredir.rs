// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Virtual USB devices exposed to QEMU over the SPICE `usbredir` v0.7+ protocol.
//!
//! Speaks directly to QEMU's `-device usb-redir,chardev=...` over a native D-Bus
//! `org.qemu.Display1.Chardev` socket pair without any guest drivers or extra host sockets:
//!
//! - [`UsbRedirDevice::HidComposite`]: 1000 Hz USB 2.0 high-speed composite HID device exposing a
//!   boot keyboard (`EP 0x81`), a 5-button absolute tablet with wheel + AC Pan (`EP 0x82`), and a
//!   5-button 16-bit relative mouse with wheel + AC Pan (`EP 0x83`).
//! - [`UsbRedirDevice::Webcam`]: USB 2.0 high-speed UVC 1.10 MJPEG camera (`BULK IN EP 0x81`,
//!   `640x480` and `1280x720` @ 30 fps) fed from Selkies' `SKWC` shared-memory webcam socket
//!   (`selkies_webcam0.sock`) or any raw MJPEG byte stream.
//!
//! All virtual devices use generic Linux Foundation USB identifiers (`0x1d6b:0x0104` for composite
//! HID and `0x1d6b:0x0102` for UVC webcam).

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fmt;
use std::io::IoSliceMut;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::{debug, info, warn};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::UnixStream;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};

// ---------------------------------------------------------------------------
// SPICE usbredir protocol constants (usbredirproto.h)
// ---------------------------------------------------------------------------

const USBREDIR_VERSION_STRING: &str = "selkies-qemu 0.7.1";

const PKT_HELLO: u32 = 0;
const PKT_DEVICE_CONNECT: u32 = 1;
const PKT_DEVICE_DISCONNECT: u32 = 2;
const PKT_RESET: u32 = 3;
const PKT_INTERFACE_INFO: u32 = 4;
const PKT_EP_INFO: u32 = 5;
const PKT_SET_CONFIGURATION: u32 = 6;
const PKT_GET_CONFIGURATION: u32 = 7;
const PKT_CONFIGURATION_STATUS: u32 = 8;
const PKT_SET_ALT_SETTING: u32 = 9;
const PKT_GET_ALT_SETTING: u32 = 10;
const PKT_ALT_SETTING_STATUS: u32 = 11;
const PKT_START_ISO_STREAM: u32 = 12;
const PKT_STOP_ISO_STREAM: u32 = 13;
const PKT_ISO_STREAM_STATUS: u32 = 14;
const PKT_START_INTERRUPT_RECEIVING: u32 = 15;
const PKT_STOP_INTERRUPT_RECEIVING: u32 = 16;
const PKT_INTERRUPT_RECEIVING_STATUS: u32 = 17;
const PKT_ALLOC_BULK_STREAMS: u32 = 18;
const PKT_FREE_BULK_STREAMS: u32 = 19;
const PKT_BULK_STREAMS_STATUS: u32 = 20;
const PKT_CANCEL_DATA_PACKET: u32 = 21;
const PKT_FILTER_REJECT: u32 = 22;
const PKT_FILTER_FILTER: u32 = 23;
const PKT_DEVICE_DISCONNECT_ACK: u32 = 24;
const PKT_START_BULK_RECEIVING: u32 = 25;
const PKT_STOP_BULK_RECEIVING: u32 = 26;
const PKT_CONTROL_PACKET: u32 = 100;
const PKT_BULK_PACKET: u32 = 101;
const PKT_ISO_PACKET: u32 = 102;
const PKT_INTERRUPT_PACKET: u32 = 103;

const CAP_CONNECT_DEVICE_VERSION: u32 = 0;
const CAP_FILTER: u32 = 1;
const CAP_DEVICE_DISCONNECT_ACK: u32 = 2;
const CAP_EP_INFO_MAX_PACKET_SIZE: u32 = 3;
const CAP_64BITS_IDS: u32 = 4;
const CAP_32BITS_BULK_LENGTH: u32 = 5;

const HOST_CAPS: u32 = (1 << CAP_CONNECT_DEVICE_VERSION)
    | (1 << CAP_FILTER)
    | (1 << CAP_DEVICE_DISCONNECT_ACK)
    | (1 << CAP_EP_INFO_MAX_PACKET_SIZE)
    | (1 << CAP_64BITS_IDS)
    | (1 << CAP_32BITS_BULK_LENGTH);

const STATUS_SUCCESS: u8 = 0;
const STATUS_CANCELLED: u8 = 1;
const STATUS_INVAL: u8 = 2;
const STATUS_STALL: u8 = 4;

const SPEED_HIGH: u8 = 2;
const EP_TYPE_BULK: u8 = 2;
const EP_TYPE_INTERRUPT: u8 = 3;
const EP_TYPE_INVALID: u8 = 255;

const HEADER32_LEN: usize = 12;
const HEADER64_LEN: usize = 16;
const CONTROL_HEADER_LEN: usize = 10;
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECT_ACK_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_PACKET_PAYLOAD: usize = 1024 * 1024;
const MAX_PENDING_BULK: usize = 64;

/// Maximum accepted size of one MJPEG frame, including SOI and EOI markers.
pub const MAX_MJPEG_FRAME_BYTES: usize = 4 * 1024 * 1024;

// Generic Linux Foundation USB identifiers (zero vendor spoofing).
const GENERIC_VENDOR_ID: u16 = 0x1d6b;
const HID_COMPOSITE_PRODUCT_ID: u16 = 0x0104;
const WEBCAM_PRODUCT_ID: u16 = 0x0102;
const DEVICE_BCD_VERSION: u16 = 0x0100;
const MANUFACTURER_STRING: &str = "Selkies";
const HID_PRODUCT_STRING: &str = "Selkies Virtual Input";
const HID_SERIAL_STRING: &str = "selkies-hid-01";
const WEBCAM_PRODUCT_STRING: &str = "Selkies Virtual Camera";
const WEBCAM_SERIAL_STRING: &str = "selkies-uvc-01";

const DT_DEVICE: u8 = 0x01;
const DT_CONFIG: u8 = 0x02;
const DT_STRING: u8 = 0x03;
const DT_INTERFACE: u8 = 0x04;
const DT_ENDPOINT: u8 = 0x05;
const DT_IAD: u8 = 0x0B;
const DT_HID: u8 = 0x21;
const DT_HID_REPORT: u8 = 0x22;
const CS_INTERFACE: u8 = 0x24;

/// Virtual USB device profile served over a QEMU `org.qemu.usbredir` D-Bus chardev.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsbRedirDevice {
    /// 1000 Hz USB 2.0 composite HID (boot keyboard + 5-button abs tablet + 5-button rel mouse).
    HidComposite,
    /// USB 2.0 UVC 1.10 MJPEG webcam (`640x480` and `1280x720` @ 30 fps).
    Webcam,
}

impl fmt::Display for UsbRedirDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HidComposite => f.write_str("hid"),
            Self::Webcam => f.write_str("webcam"),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire framing and capability negotiation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct Negotiated {
    peer_caps: u32,
}

impl Negotiated {
    fn both(self, cap: u32) -> bool {
        (HOST_CAPS & self.peer_caps) & (1 << cap) != 0
    }

    fn ids64(self) -> bool {
        self.both(CAP_64BITS_IDS)
    }

    fn header_len(self) -> usize {
        if self.ids64() {
            HEADER64_LEN
        } else {
            HEADER32_LEN
        }
    }

    fn device_connect_len(self) -> usize {
        if self.both(CAP_CONNECT_DEVICE_VERSION) {
            12
        } else {
            10
        }
    }

    fn ep_info_len(self) -> usize {
        if self.both(CAP_EP_INFO_MAX_PACKET_SIZE) {
            160
        } else {
            96
        }
    }
}

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn push_header(buf: &mut Vec<u8>, ptype: u32, length: u32, id: u64, ids64: bool) {
    buf.extend_from_slice(&ptype.to_le_bytes());
    buf.extend_from_slice(&length.to_le_bytes());
    if ids64 {
        buf.extend_from_slice(&id.to_le_bytes());
    } else {
        buf.extend_from_slice(&(id as u32).to_le_bytes());
    }
}

fn decode_header(buf: &[u8], ids64: bool) -> Option<(u32, u32, u64)> {
    let hl = if ids64 { HEADER64_LEN } else { HEADER32_LEN };
    if buf.len() < hl {
        return None;
    }
    let ptype = le32(buf, 0);
    let len = le32(buf, 4);
    let id = if ids64 {
        u64::from_le_bytes(buf[8..16].try_into().expect("8-byte id"))
    } else {
        u64::from(le32(buf, 8))
    };
    Some((ptype, len, id))
}

fn encode_hello(version: &str, caps: u32) -> Vec<u8> {
    let mut payload = [0u8; 68];
    let v = version.as_bytes();
    let n = v.len().min(63);
    payload[..n].copy_from_slice(&v[..n]);
    payload[64..68].copy_from_slice(&caps.to_le_bytes());
    let mut out = Vec::with_capacity(HEADER32_LEN + payload.len());
    push_header(&mut out, PKT_HELLO, payload.len() as u32, 0, false);
    out.extend_from_slice(&payload);
    out
}

fn parse_hello(payload: &[u8]) -> Option<(String, u32)> {
    if payload.len() < 64 || !(payload.len() - 64).is_multiple_of(4) {
        return None;
    }
    let nul = payload[..64].iter().position(|&b| b == 0).unwrap_or(64);
    let version = String::from_utf8_lossy(&payload[..nul]).into_owned();
    let caps = if payload.len() >= 68 {
        le32(payload, 64)
    } else {
        0
    };
    Some((version, caps))
}

/// Outbound packet buffer for one `usbredir` session.
#[derive(Default)]
struct Wire {
    neg: Negotiated,
    buf: Vec<u8>,
}

impl Wire {
    fn packet(&mut self, ptype: u32, id: u64, type_hdr: &[u8], data: &[u8]) {
        let len = (type_hdr.len() + data.len()) as u32;
        push_header(&mut self.buf, ptype, len, id, self.neg.ids64());
        self.buf.extend_from_slice(type_hdr);
        self.buf.extend_from_slice(data);
    }

    fn interrupt(&mut self, id: u64, ep: u8, status: u8, length: u16, data: &[u8]) {
        let l = length.to_le_bytes();
        self.packet(PKT_INTERRUPT_PACKET, id, &[ep, status, l[0], l[1]], data);
    }

    fn bulk(&mut self, id: u64, ep: u8, status: u8, length: u32, data: &[u8]) {
        let lo = (length as u16).to_le_bytes();
        let mut hdr = [ep, status, lo[0], lo[1], 0, 0, 0, 0, 0, 0];
        let hdr_len = if self.neg.both(CAP_32BITS_BULK_LENGTH) {
            let hi = ((length >> 16) as u16).to_le_bytes();
            hdr[8] = hi[0];
            hdr[9] = hi[1];
            10
        } else {
            8
        };
        self.packet(PKT_BULK_PACKET, id, &hdr[..hdr_len], data);
    }
}

// ---------------------------------------------------------------------------
// HID report descriptors & UVC constants
// ---------------------------------------------------------------------------

/// 5-button, 16-bit relative mouse with vertical wheel and horizontal AC Pan (7-byte report).
pub const MOUSE_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, // Buttons 1..5
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, //
    0x95, 0x01, 0x75, 0x03, 0x81, 0x03, // 3-bit padding
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, // X, Y
    0x16, 0x01, 0x80, 0x26, 0xFF, 0x7F, // Logical -32767..32767
    0x75, 0x10, 0x95, 0x02, 0x81, 0x06, // 2 x 16-bit Input (Data,Var,Rel)
    0x09, 0x38, // Usage (Wheel)
    0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, //
    0x05, 0x0C, 0x0A, 0x38, 0x02, // Usage Page (Consumer), Usage (AC Pan)
    0x95, 0x01, 0x81, 0x06, //
    0xC0, //   End Collection
    0xC0, // End Collection
];

/// Length of a report-protocol mouse input report.
pub const MOUSE_REPORT_LEN: usize = 7;

/// Standard 63-byte boot-keyboard report descriptor (no report ID).
pub const KEYBOARD_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x06, // Usage (Keyboard)
    0xA1, 0x01, // Collection (Application)
    0x75, 0x01, 0x95, 0x08, // 8 x 1-bit modifiers
    0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, // Keyboard LeftCtrl..RightGUI
    0x15, 0x00, 0x25, 0x01, 0x81, 0x02, // Input (Data,Var,Abs)
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01, // Reserved byte
    0x95, 0x05, 0x75, 0x01, // 5 LED bits
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, // Num Lock..Kana
    0x91, 0x02, // Output (Data,Var,Abs)
    0x95, 0x01, 0x75, 0x03, 0x91, 0x01, // 3-bit output padding
    0x95, 0x06, 0x75, 0x08, // Six keycode array bytes
    0x15, 0x00, 0x25, 0xFF, // Logical 0..255
    0x05, 0x07, 0x19, 0x00, 0x29, 0xFF, // Usage Page 0x07, usages 0..255
    0x81, 0x00, // Input (Data,Array,Abs)
    0xC0, // End Collection
];

/// Length of a boot/report-protocol keyboard input report.
pub const KEYBOARD_REPORT_LEN: usize = 8;

/// Absolute five-button tablet with vertical wheel and horizontal AC Pan (7-byte report).
pub const TABLET_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, // Buttons 1..5
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81,
    0x01, // 3-bit padding
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, // X, Y
    0x15, 0x00, 0x26, 0xFF, 0x7F, // Logical 0..32767
    0x35, 0x00, 0x46, 0xFF, 0x7F, // Physical 0..32767
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, // 2 x 16-bit Input (Data,Var,Abs)
    0x05, 0x01, 0x09, 0x38, // Wheel
    0x15, 0x81, 0x25, 0x7F, // Logical -127..127
    0x35, 0x00, 0x45, 0x00, // Reset physical range
    0x75, 0x08, 0x95, 0x01, 0x81, 0x06, // 8-bit relative wheel
    0x05, 0x0C, 0x0A, 0x38, 0x02, // Consumer AC Pan
    0x95, 0x01, 0x81, 0x06, // 8-bit relative horizontal wheel
    0xC0, //   End Collection
    0xC0, // End Collection
];

/// Length of an absolute-tablet input report.
pub const TABLET_REPORT_LEN: usize = 7;

/// UVC frame sizes exposed by the webcam (`bFrameIndex` = position + 1).
pub const UVC_FRAME_SIZES: [(u16, u16); 2] = [(640, 480), (1280, 720)];
/// 30 fps in 100 ns units.
pub const UVC_FRAME_INTERVAL: u32 = 333_333;
/// `dwMaxPayloadTransferSize` offered for bulk streaming.
pub const UVC_MAX_PAYLOAD_TRANSFER: u32 = 16 * 1024;
const UVC_CLOCK_HZ: u32 = 48_000_000;
const UVC_BULK_MAX_PACKET: u16 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Func {
    Keyboard {
        iface: u8,
        ep_in: u8,
    },
    Tablet {
        iface: u8,
        ep_in: u8,
    },
    Mouse {
        iface: u8,
        ep_in: u8,
    },
    Uvc {
        vc_iface: u8,
        vs_iface: u8,
        ep_in: u8,
    },
}

#[derive(Debug, Clone, Copy)]
struct InterfaceMeta {
    num: u8,
    class: u8,
    subclass: u8,
    protocol: u8,
}

#[derive(Debug, Clone, Copy)]
struct EndpointMeta {
    address: u8,
    ep_type: u8,
    interval: u8,
    interface: u8,
    max_packet_size: u16,
}

/// Complete descriptor set and metadata for one virtual USB device.
#[derive(Debug, Clone)]
struct DeviceModel {
    kind: UsbRedirDevice,
    speed: u8,
    device_class: u8,
    device_subclass: u8,
    device_protocol: u8,
    vendor_id: u16,
    product_id: u16,
    bcd_device: u16,
    manufacturer: &'static str,
    product: &'static str,
    serial: &'static str,
    interfaces: Vec<InterfaceMeta>,
    endpoints: Vec<EndpointMeta>,
    funcs: Vec<Func>,
    device_descriptor: Vec<u8>,
    config_descriptor: Vec<u8>,
}

fn hid_class_descriptor(report_len: usize) -> [u8; 9] {
    let l = (report_len as u16).to_le_bytes();
    [9, DT_HID, 0x11, 0x01, 0x00, 0x01, DT_HID_REPORT, l[0], l[1]]
}

fn push_interface(cfg: &mut Vec<u8>, num: u8, num_eps: u8, class: u8, subclass: u8, protocol: u8) {
    cfg.extend_from_slice(&[
        9,
        DT_INTERFACE,
        num,
        0,
        num_eps,
        class,
        subclass,
        protocol,
        0,
    ]);
}

fn push_endpoint(cfg: &mut Vec<u8>, addr: u8, attrs: u8, max_pkt: u16, interval: u8) {
    let mp = max_pkt.to_le_bytes();
    cfg.extend_from_slice(&[7, DT_ENDPOINT, addr, attrs, mp[0], mp[1], interval]);
}

struct HidInterfaceSpec {
    iface: u8,
    subclass: u8,
    protocol: u8,
    report_len: usize,
    ep_in: u8,
    max_pkt: u16,
    interval: u8,
}

fn push_hid_interface(
    cfg: &mut Vec<u8>,
    ifaces: &mut Vec<InterfaceMeta>,
    eps: &mut Vec<EndpointMeta>,
    spec: HidInterfaceSpec,
) {
    push_interface(cfg, spec.iface, 1, 0x03, spec.subclass, spec.protocol);
    cfg.extend_from_slice(&hid_class_descriptor(spec.report_len));
    push_endpoint(
        cfg,
        spec.ep_in,
        EP_TYPE_INTERRUPT,
        spec.max_pkt,
        spec.interval,
    );
    ifaces.push(InterfaceMeta {
        num: spec.iface,
        class: 0x03,
        subclass: spec.subclass,
        protocol: spec.protocol,
    });
    eps.push(EndpointMeta {
        address: spec.ep_in,
        ep_type: EP_TYPE_INTERRUPT,
        interval: spec.interval,
        interface: spec.iface,
        max_packet_size: spec.max_pkt,
    });
}

fn push_uvc_interfaces(
    cfg: &mut Vec<u8>,
    ifaces: &mut Vec<InterfaceMeta>,
    eps: &mut Vec<EndpointMeta>,
    vc_iface: u8,
    vs_iface: u8,
    ep_in: u8,
) {
    cfg.extend_from_slice(&[8, DT_IAD, vc_iface, 2, 0x0E, 0x03, 0x00, 0]);

    // VideoControl (VC) interface.
    push_interface(cfg, vc_iface, 0, 0x0E, 0x01, 0x00);
    let mut vc_hdr = Vec::with_capacity(48);
    // VC_HEADER (UVC 1.10).
    let clk = UVC_CLOCK_HZ.to_le_bytes();
    vc_hdr.extend_from_slice(&[
        13,
        CS_INTERFACE,
        0x01,
        0x10,
        0x01,
        0,
        0,
        clk[0],
        clk[1],
        clk[2],
        clk[3],
        1,
        vs_iface,
    ]);
    // VC_INPUT_TERMINAL (ID 1, ITT_CAMERA = 0x0201).
    vc_hdr.extend_from_slice(&[
        17,
        CS_INTERFACE,
        0x02,
        1,
        0x01,
        0x02,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        2,
        0,
        0,
    ]);
    // VC_PROCESSING_UNIT (ID 2, src 1; 12 bytes with bmVideoStandards for Windows usbvideo.sys).
    vc_hdr.extend_from_slice(&[12, CS_INTERFACE, 0x05, 2, 1, 0, 0, 2, 0, 0, 0, 0]);
    // VC_OUTPUT_TERMINAL (ID 3, TT_STREAMING = 0x0101, src 2).
    vc_hdr.extend_from_slice(&[9, CS_INTERFACE, 0x03, 3, 0x01, 0x01, 0, 2, 0]);
    let vc_total = (vc_hdr.len() as u16).to_le_bytes();
    vc_hdr[5] = vc_total[0];
    vc_hdr[6] = vc_total[1];
    cfg.extend_from_slice(&vc_hdr);
    ifaces.push(InterfaceMeta {
        num: vc_iface,
        class: 0x0E,
        subclass: 0x01,
        protocol: 0x00,
    });

    // VideoStreaming (VS) interface (bulk IN, alt 0).
    push_interface(cfg, vs_iface, 1, 0x0E, 0x02, 0x00);
    let mut vs_hdr = Vec::with_capacity(128);
    // VS_INPUT_HEADER.
    vs_hdr.extend_from_slice(&[
        14,
        CS_INTERFACE,
        0x01,
        1,
        0,
        0,
        ep_in,
        0x00,
        3,
        0,
        0,
        0,
        1,
        0,
    ]);
    // VS_FORMAT_MJPEG (format index 1).
    vs_hdr.extend_from_slice(&[
        11,
        CS_INTERFACE,
        0x06,
        1,
        UVC_FRAME_SIZES.len() as u8,
        0x01,
        1,
        0,
        0,
        0,
        0,
    ]);
    for (idx, &(w, h)) in UVC_FRAME_SIZES.iter().enumerate() {
        let max_buf = u32::from(w) * u32::from(h) * 2;
        let bitrate = max_buf.saturating_mul(30 * 8);
        let mut fd = Vec::with_capacity(30);
        fd.extend_from_slice(&[30, CS_INTERFACE, 0x07, (idx + 1) as u8, 0x00]);
        fd.extend_from_slice(&w.to_le_bytes());
        fd.extend_from_slice(&h.to_le_bytes());
        fd.extend_from_slice(&bitrate.to_le_bytes());
        fd.extend_from_slice(&bitrate.to_le_bytes());
        fd.extend_from_slice(&max_buf.to_le_bytes());
        fd.extend_from_slice(&UVC_FRAME_INTERVAL.to_le_bytes());
        fd.push(1);
        fd.extend_from_slice(&UVC_FRAME_INTERVAL.to_le_bytes());
        vs_hdr.extend_from_slice(&fd);
    }
    // VS_COLORFORMAT (sRGB / BT.601 / sRGB).
    vs_hdr.extend_from_slice(&[6, CS_INTERFACE, 0x0D, 1, 1, 4]);
    let vs_total = (vs_hdr.len() as u16).to_le_bytes();
    vs_hdr[4] = vs_total[0];
    vs_hdr[5] = vs_total[1];
    cfg.extend_from_slice(&vs_hdr);
    push_endpoint(cfg, ep_in, EP_TYPE_BULK, UVC_BULK_MAX_PACKET, 0);
    ifaces.push(InterfaceMeta {
        num: vs_iface,
        class: 0x0E,
        subclass: 0x02,
        protocol: 0x00,
    });
    eps.push(EndpointMeta {
        address: ep_in,
        ep_type: EP_TYPE_BULK,
        interval: 0,
        interface: vs_iface,
        max_packet_size: UVC_BULK_MAX_PACKET,
    });
}

impl DeviceModel {
    fn for_device(kind: UsbRedirDevice) -> Self {
        let mut cfg = vec![9, DT_CONFIG, 0, 0, 0, 1, 0, 0x80, 250];
        let mut ifaces = Vec::new();
        let mut eps = Vec::new();
        let mut funcs = Vec::new();

        let (
            device_class,
            device_subclass,
            device_protocol,
            vendor_id,
            product_id,
            product,
            serial,
        ) = match kind {
            UsbRedirDevice::HidComposite => {
                // High-speed bInterval = 4 -> 2^(4-1) * 125 us = 1 ms (1000 Hz).
                push_hid_interface(
                    &mut cfg,
                    &mut ifaces,
                    &mut eps,
                    HidInterfaceSpec {
                        iface: 0,
                        subclass: 1,
                        protocol: 1,
                        report_len: KEYBOARD_REPORT_DESCRIPTOR.len(),
                        ep_in: 0x81,
                        max_pkt: 8,
                        interval: 4,
                    },
                );
                funcs.push(Func::Keyboard {
                    iface: 0,
                    ep_in: 0x81,
                });
                push_hid_interface(
                    &mut cfg,
                    &mut ifaces,
                    &mut eps,
                    HidInterfaceSpec {
                        iface: 1,
                        subclass: 0,
                        protocol: 0,
                        report_len: TABLET_REPORT_DESCRIPTOR.len(),
                        ep_in: 0x82,
                        max_pkt: 8,
                        interval: 4,
                    },
                );
                funcs.push(Func::Tablet {
                    iface: 1,
                    ep_in: 0x82,
                });
                push_hid_interface(
                    &mut cfg,
                    &mut ifaces,
                    &mut eps,
                    HidInterfaceSpec {
                        iface: 2,
                        subclass: 1,
                        protocol: 2,
                        report_len: MOUSE_REPORT_DESCRIPTOR.len(),
                        ep_in: 0x83,
                        max_pkt: 8,
                        interval: 4,
                    },
                );
                funcs.push(Func::Mouse {
                    iface: 2,
                    ep_in: 0x83,
                });
                (
                    0x00,
                    0x00,
                    0x00,
                    GENERIC_VENDOR_ID,
                    HID_COMPOSITE_PRODUCT_ID,
                    HID_PRODUCT_STRING,
                    HID_SERIAL_STRING,
                )
            }
            UsbRedirDevice::Webcam => {
                push_uvc_interfaces(&mut cfg, &mut ifaces, &mut eps, 0, 1, 0x81);
                funcs.push(Func::Uvc {
                    vc_iface: 0,
                    vs_iface: 1,
                    ep_in: 0x81,
                });
                (
                    0xEF,
                    0x02,
                    0x01,
                    GENERIC_VENDOR_ID,
                    WEBCAM_PRODUCT_ID,
                    WEBCAM_PRODUCT_STRING,
                    WEBCAM_SERIAL_STRING,
                )
            }
        };

        let total = (cfg.len() as u16).to_le_bytes();
        cfg[2] = total[0];
        cfg[3] = total[1];
        cfg[4] = ifaces.len() as u8;

        let vid = vendor_id.to_le_bytes();
        let pid = product_id.to_le_bytes();
        let bcd = DEVICE_BCD_VERSION.to_le_bytes();
        let device_descriptor = vec![
            18,
            DT_DEVICE,
            0x00,
            0x02,
            device_class,
            device_subclass,
            device_protocol,
            64,
            vid[0],
            vid[1],
            pid[0],
            pid[1],
            bcd[0],
            bcd[1],
            1,
            2,
            3,
            1,
        ];

        Self {
            kind,
            speed: SPEED_HIGH,
            device_class,
            device_subclass,
            device_protocol,
            vendor_id,
            product_id,
            bcd_device: DEVICE_BCD_VERSION,
            manufacturer: MANUFACTURER_STRING,
            product,
            serial,
            interfaces: ifaces,
            endpoints: eps,
            funcs,
            device_descriptor,
            config_descriptor: cfg,
        }
    }

    fn has_interface(&self, iface: u8) -> bool {
        self.interfaces.iter().any(|i| i.num == iface)
    }

    fn endpoint(&self, addr: u8) -> Option<&EndpointMeta> {
        self.endpoints.iter().find(|e| e.address == addr)
    }

    fn func_for_iface(&self, iface: u8) -> Option<Func> {
        self.funcs.iter().copied().find(|f| match *f {
            Func::Keyboard { iface: i, .. }
            | Func::Tablet { iface: i, .. }
            | Func::Mouse { iface: i, .. } => i == iface,
            Func::Uvc {
                vc_iface, vs_iface, ..
            } => vc_iface == iface || vs_iface == iface,
        })
    }

    fn hid_report_descriptor(&self, iface: u8) -> Option<&'static [u8]> {
        match self.func_for_iface(iface)? {
            Func::Keyboard { .. } => Some(KEYBOARD_REPORT_DESCRIPTOR),
            Func::Tablet { .. } => Some(TABLET_REPORT_DESCRIPTOR),
            Func::Mouse { .. } => Some(MOUSE_REPORT_DESCRIPTOR),
            Func::Uvc { .. } => None,
        }
    }

    fn poll_interval(&self, ep_addr: u8) -> Duration {
        let Some(ep) = self.endpoint(ep_addr) else {
            return Duration::from_millis(1);
        };
        if self.speed == SPEED_HIGH {
            let exp = u32::from(ep.interval.clamp(1, 16) - 1);
            Duration::from_micros(125u64 << exp)
        } else {
            Duration::from_millis(u64::from(ep.interval.max(1)))
        }
    }

    fn string_descriptor(&self, index: u8) -> Option<Vec<u8>> {
        if index == 0 {
            return Some(vec![4, DT_STRING, 0x09, 0x04]);
        }
        let s = match index {
            1 => self.manufacturer,
            2 => self.product,
            3 => self.serial,
            _ => return None,
        };
        let units: Vec<u16> = s.encode_utf16().collect();
        let len = 2 + units.len() * 2;
        let mut out = Vec::with_capacity(len);
        out.push(len as u8);
        out.push(DT_STRING);
        for u in units {
            out.extend_from_slice(&u.to_le_bytes());
        }
        Some(out)
    }

    fn interface_info_payload(&self) -> Vec<u8> {
        let mut out = vec![0u8; 132];
        out[0..4].copy_from_slice(&(self.interfaces.len() as u32).to_le_bytes());
        for (idx, iface) in self.interfaces.iter().enumerate() {
            out[4 + idx] = iface.num;
            out[36 + idx] = iface.class;
            out[68 + idx] = iface.subclass;
            out[100 + idx] = iface.protocol;
        }
        out
    }

    fn ep_info_payload(&self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        out[..32].fill(EP_TYPE_INVALID);
        for ep in &self.endpoints {
            let idx = usize::from(ep.address & 0x0F) + if ep.address & 0x80 != 0 { 16 } else { 0 };
            out[idx] = ep.ep_type;
            out[32 + idx] = ep.interval;
            out[64 + idx] = ep.interface;
            if len >= 160 {
                let mp = ep.max_packet_size.to_le_bytes();
                out[96 + idx * 2] = mp[0];
                out[96 + idx * 2 + 1] = mp[1];
            }
        }
        out
    }

    fn device_connect_payload(&self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        out.push(self.speed);
        out.push(self.device_class);
        out.push(self.device_subclass);
        out.push(self.device_protocol);
        out.extend_from_slice(&self.vendor_id.to_le_bytes());
        out.extend_from_slice(&self.product_id.to_le_bytes());
        if len >= 12 {
            out.extend_from_slice(&self.bcd_device.to_le_bytes());
        }
        out
    }
}

// ---------------------------------------------------------------------------
// HID input state & evdev -> USB HID Usage Page 0x07 translation
// ---------------------------------------------------------------------------

/// Encodes a report-protocol 5-button relative mouse input report.
pub fn encode_mouse_report(buttons: u8, dx: i16, dy: i16, wheel: i8, pan: i8) -> [u8; 7] {
    let x = dx.to_le_bytes();
    let y = dy.to_le_bytes();
    [
        buttons & 0x1F,
        x[0],
        x[1],
        y[0],
        y[1],
        wheel as u8,
        pan as u8,
    ]
}

/// Encodes an absolute 5-button tablet input report (`0..=32767` on both axes).
pub fn encode_tablet_report(buttons: u8, x: u16, y: u16, wheel: i8, pan: i8) -> [u8; 7] {
    let xb = x.min(0x7FFF).to_le_bytes();
    let yb = y.min(0x7FFF).to_le_bytes();
    [
        buttons & 0x1F,
        xb[0],
        xb[1],
        yb[0],
        yb[1],
        wheel as u8,
        pan as u8,
    ]
}

/// Translates a Linux `BTN_*` mouse button code into a HID button bitmask bit (`0..=4`).
pub fn linux_button_to_hid_bit(linux_button: u32) -> Option<u8> {
    match linux_button {
        0x110 => Some(1 << 0), // BTN_LEFT
        0x111 => Some(1 << 1), // BTN_RIGHT
        0x112 => Some(1 << 2), // BTN_MIDDLE
        0x113 => Some(1 << 3), // BTN_SIDE (back)
        0x114 => Some(1 << 4), // BTN_EXTRA (forward)
        _ => None,
    }
}

/// Translates a Linux evdev key code (`KEY_*`) to a USB HID Usage Page `0x07` usage ID.
pub fn evdev_to_hid_usage(evdev_code: u32) -> Option<u8> {
    let usage = match evdev_code {
        1 => 0x29,   // KEY_ESC
        2 => 0x1E,   // KEY_1
        3 => 0x1F,   // KEY_2
        4 => 0x20,   // KEY_3
        5 => 0x21,   // KEY_4
        6 => 0x22,   // KEY_5
        7 => 0x23,   // KEY_6
        8 => 0x24,   // KEY_7
        9 => 0x25,   // KEY_8
        10 => 0x26,  // KEY_9
        11 => 0x27,  // KEY_0
        12 => 0x2D,  // KEY_MINUS
        13 => 0x2E,  // KEY_EQUAL
        14 => 0x2A,  // KEY_BACKSPACE
        15 => 0x2B,  // KEY_TAB
        16 => 0x14,  // KEY_Q
        17 => 0x1A,  // KEY_W
        18 => 0x08,  // KEY_E
        19 => 0x15,  // KEY_R
        20 => 0x17,  // KEY_T
        21 => 0x1C,  // KEY_Y
        22 => 0x18,  // KEY_U
        23 => 0x0C,  // KEY_I
        24 => 0x12,  // KEY_O
        25 => 0x13,  // KEY_P
        26 => 0x2F,  // KEY_LEFTBRACE
        27 => 0x30,  // KEY_RIGHTBRACE
        28 => 0x28,  // KEY_ENTER
        29 => 0xE0,  // KEY_LEFTCTRL
        30 => 0x04,  // KEY_A
        31 => 0x16,  // KEY_S
        32 => 0x07,  // KEY_D
        33 => 0x09,  // KEY_F
        34 => 0x0A,  // KEY_G
        35 => 0x0B,  // KEY_H
        36 => 0x0D,  // KEY_J
        37 => 0x0E,  // KEY_K
        38 => 0x0F,  // KEY_L
        39 => 0x33,  // KEY_SEMICOLON
        40 => 0x34,  // KEY_APOSTROPHE
        41 => 0x35,  // KEY_GRAVE
        42 => 0xE1,  // KEY_LEFTSHIFT
        43 => 0x31,  // KEY_BACKSLASH
        44 => 0x1D,  // KEY_Z
        45 => 0x1B,  // KEY_X
        46 => 0x06,  // KEY_C
        47 => 0x19,  // KEY_V
        48 => 0x05,  // KEY_B
        49 => 0x11,  // KEY_N
        50 => 0x10,  // KEY_M
        51 => 0x36,  // KEY_COMMA
        52 => 0x37,  // KEY_DOT
        53 => 0x38,  // KEY_SLASH
        54 => 0xE5,  // KEY_RIGHTSHIFT
        55 => 0x55,  // KEY_KPASTERISK
        56 => 0xE2,  // KEY_LEFTALT
        57 => 0x2C,  // KEY_SPACE
        58 => 0x39,  // KEY_CAPSLOCK
        59 => 0x3A,  // KEY_F1
        60 => 0x3B,  // KEY_F2
        61 => 0x3C,  // KEY_F3
        62 => 0x3D,  // KEY_F4
        63 => 0x3E,  // KEY_F5
        64 => 0x3F,  // KEY_F6
        65 => 0x40,  // KEY_F7
        66 => 0x41,  // KEY_F8
        67 => 0x42,  // KEY_F9
        68 => 0x43,  // KEY_F10
        69 => 0x53,  // KEY_NUMLOCK
        70 => 0x47,  // KEY_SCROLLLOCK
        71 => 0x5F,  // KEY_KP7
        72 => 0x60,  // KEY_KP8
        73 => 0x61,  // KEY_KP9
        74 => 0x56,  // KEY_KPMINUS
        75 => 0x5C,  // KEY_KP4
        76 => 0x5D,  // KEY_KP5
        77 => 0x5E,  // KEY_KP6
        78 => 0x57,  // KEY_KPPLUS
        79 => 0x59,  // KEY_KP1
        80 => 0x5A,  // KEY_KP2
        81 => 0x5B,  // KEY_KP3
        82 => 0x62,  // KEY_KP0
        83 => 0x63,  // KEY_KPDOT
        85 => 0x94,  // KEY_ZENKAKUHANKAKU
        86 => 0x64,  // KEY_102ND
        87 => 0x44,  // KEY_F11
        88 => 0x45,  // KEY_F12
        89 => 0x87,  // KEY_RO
        90 => 0x92,  // KEY_KATAKANA
        91 => 0x93,  // KEY_HIRAGANA
        92 => 0x8A,  // KEY_HENKAN
        93 => 0x88,  // KEY_KATAKANAHIRAGANA
        94 => 0x8B,  // KEY_MUHENKAN
        95 => 0x8C,  // KEY_KPJPCOMMA
        96 => 0x58,  // KEY_KPENTER
        97 => 0xE4,  // KEY_RIGHTCTRL
        98 => 0x54,  // KEY_KPSLASH
        99 => 0x46,  // KEY_SYSRQ / PrintScreen
        100 => 0xE6, // KEY_RIGHTALT
        102 => 0x4A, // KEY_HOME
        103 => 0x52, // KEY_UP
        104 => 0x4B, // KEY_PAGEUP
        105 => 0x50, // KEY_LEFT
        106 => 0x4F, // KEY_RIGHT
        107 => 0x4D, // KEY_END
        108 => 0x51, // KEY_DOWN
        109 => 0x4E, // KEY_PAGEDOWN
        110 => 0x49, // KEY_INSERT
        111 => 0x4C, // KEY_DELETE
        113 => 0x7F, // KEY_MUTE
        114 => 0x81, // KEY_VOLUMEDOWN
        115 => 0x80, // KEY_VOLUMEUP
        116 => 0x66, // KEY_POWER
        117 => 0x67, // KEY_KPEQUAL
        119 => 0x48, // KEY_PAUSE
        121 => 0x85, // KEY_KPCOMMA
        122 => 0x90, // KEY_HANGEUL
        123 => 0x91, // KEY_HANJA
        124 => 0x89, // KEY_YEN
        125 => 0xE3, // KEY_LEFTMETA
        126 => 0xE7, // KEY_RIGHTMETA
        127 => 0x65, // KEY_COMPOSE / Menu
        128 => 0x78, // KEY_STOP
        129 => 0x79, // KEY_AGAIN
        131 => 0x7A, // KEY_UNDO
        133 => 0x7C, // KEY_COPY
        134 => 0x74, // KEY_OPEN
        135 => 0x7D, // KEY_PASTE
        136 => 0x7E, // KEY_FIND
        137 => 0x7B, // KEY_CUT
        138 => 0x75, // KEY_HELP
        183 => 0x68, // KEY_F13
        184 => 0x69, // KEY_F14
        185 => 0x6A, // KEY_F15
        186 => 0x6B, // KEY_F16
        187 => 0x6C, // KEY_F17
        188 => 0x6D, // KEY_F18
        189 => 0x6E, // KEY_F19
        190 => 0x6F, // KEY_F20
        191 => 0x70, // KEY_F21
        192 => 0x71, // KEY_F22
        193 => 0x72, // KEY_F23
        194 => 0x73, // KEY_F24
        _ => return None,
    };
    Some(usage)
}

const KEYBOARD_QUEUE_CAP: usize = 64;
const POINTER_QUEUE_CAP: usize = 64;

#[derive(Debug, Default)]
struct KeyboardState {
    modifiers: u8,
    keys: Vec<u8>,
    leds: u8,
    queue: VecDeque<[u8; KEYBOARD_REPORT_LEN]>,
}

impl KeyboardState {
    fn report(&self) -> [u8; KEYBOARD_REPORT_LEN] {
        let mut r = [0u8; KEYBOARD_REPORT_LEN];
        r[0] = self.modifiers;
        if self.keys.len() > 6 {
            // Standard HID ErrorRollOver (0x01) when >6 non-modifier keys are held simultaneously.
            r[2..8].fill(0x01);
        } else {
            for (slot, &usage) in r[2..8].iter_mut().zip(self.keys.iter()) {
                *slot = usage;
            }
        }
        r
    }

    fn apply_usage(&mut self, usage: u8, pressed: bool) -> bool {
        let changed = if (0xE0..=0xE7).contains(&usage) {
            let bit = 1u8 << (usage - 0xE0);
            let prev = self.modifiers;
            if pressed {
                self.modifiers |= bit;
            } else {
                self.modifiers &= !bit;
            }
            self.modifiers != prev
        } else if pressed {
            if self.keys.contains(&usage) {
                false
            } else {
                self.keys.push(usage);
                true
            }
        } else if let Some(pos) = self.keys.iter().position(|&k| k == usage) {
            self.keys.remove(pos);
            true
        } else {
            false
        };
        if changed {
            self.push_report();
        }
        changed
    }

    fn release_all(&mut self) -> bool {
        if self.modifiers == 0 && self.keys.is_empty() {
            return false;
        }
        self.modifiers = 0;
        self.keys.clear();
        self.push_report();
        true
    }

    fn push_report(&mut self) {
        if self.queue.len() >= KEYBOARD_QUEUE_CAP {
            self.queue.pop_front();
        }
        self.queue.push_back(self.report());
    }

    fn clear_on_disconnect(&mut self) {
        self.modifiers = 0;
        self.keys.clear();
        self.queue.clear();
    }
}

#[derive(Debug, Default)]
struct MouseAccum {
    dx: i64,
    dy: i64,
    wheel: i64,
    pan: i64,
    buttons: u8,
    buttons_dirty: bool,
}

impl MouseAccum {
    fn pending(&self) -> bool {
        self.dx != 0 || self.dy != 0 || self.wheel != 0 || self.pan != 0 || self.buttons_dirty
    }

    fn take_report(&mut self, boot: bool) -> Option<Vec<u8>> {
        if !self.pending() {
            return None;
        }
        let lim = if boot { 127 } else { 32_767 };
        let x = self.dx.clamp(-lim, lim);
        let y = self.dy.clamp(-lim, lim);
        self.dx -= x;
        self.dy -= y;
        self.buttons_dirty = false;
        if boot {
            self.wheel = 0;
            self.pan = 0;
            return Some(vec![self.buttons & 0x07, x as i8 as u8, y as i8 as u8]);
        }
        let w = self.wheel.clamp(-127, 127);
        let p = self.pan.clamp(-127, 127);
        self.wheel -= w;
        self.pan -= p;
        Some(encode_mouse_report(self.buttons, x as i16, y as i16, w as i8, p as i8).to_vec())
    }
}

#[derive(Debug, Default)]
struct TabletState {
    x: u16,
    y: u16,
    buttons: u8,
    wheel: i64,
    pan: i64,
    motion_dirty: bool,
    queue: VecDeque<[u8; TABLET_REPORT_LEN]>,
}

impl TabletState {
    fn pending(&self) -> bool {
        !self.queue.is_empty() || self.motion_dirty || self.wheel != 0 || self.pan != 0
    }

    fn set_abs(&mut self, x: u16, y: u16) -> bool {
        let x = x.min(0x7FFF);
        let y = y.min(0x7FFF);
        if self.x == x && self.y == y {
            return false;
        }
        self.x = x;
        self.y = y;
        self.motion_dirty = true;
        true
    }

    fn set_button(&mut self, bit: u8, pressed: bool) -> bool {
        let prev = self.buttons;
        if pressed {
            self.buttons |= bit & 0x1F;
        } else {
            self.buttons &= !(bit & 0x1F);
        }
        if self.buttons == prev {
            return false;
        }
        self.push_discrete();
        true
    }

    fn release_buttons(&mut self) -> bool {
        if self.buttons == 0 {
            return false;
        }
        self.buttons = 0;
        self.push_discrete();
        true
    }

    fn add_axis(&mut self, vertical: i32, horizontal: i32) -> bool {
        if vertical == 0 && horizontal == 0 {
            return false;
        }
        self.wheel = self.wheel.saturating_add(i64::from(vertical));
        self.pan = self.pan.saturating_add(i64::from(horizontal));
        true
    }

    fn push_discrete(&mut self) {
        if self.queue.len() >= POINTER_QUEUE_CAP {
            self.queue.pop_front();
        }
        self.queue
            .push_back(encode_tablet_report(self.buttons, self.x, self.y, 0, 0));
        self.motion_dirty = false;
    }

    fn take_report(&mut self) -> Option<[u8; TABLET_REPORT_LEN]> {
        if let Some(report) = self.queue.pop_front() {
            return Some(report);
        }
        if !self.motion_dirty && self.wheel == 0 && self.pan == 0 {
            return None;
        }
        let w = self.wheel.clamp(-127, 127);
        let p = self.pan.clamp(-127, 127);
        self.wheel -= w;
        self.pan -= p;
        self.motion_dirty = false;
        Some(encode_tablet_report(
            self.buttons,
            self.x,
            self.y,
            w as i8,
            p as i8,
        ))
    }

    fn clear_on_disconnect(&mut self) {
        self.buttons = 0;
        self.wheel = 0;
        self.pan = 0;
        self.motion_dirty = false;
        self.queue.clear();
    }
}

#[derive(Debug, Default)]
struct RelativeMouseState {
    accum: MouseAccum,
    queue: VecDeque<[u8; MOUSE_REPORT_LEN]>,
}

impl RelativeMouseState {
    fn pending(&self) -> bool {
        !self.queue.is_empty() || self.accum.pending()
    }

    fn add_delta(&mut self, dx: i32, dy: i32) -> bool {
        if dx == 0 && dy == 0 {
            return false;
        }
        self.accum.dx = self.accum.dx.saturating_add(i64::from(dx));
        self.accum.dy = self.accum.dy.saturating_add(i64::from(dy));
        true
    }

    fn set_button(&mut self, bit: u8, pressed: bool) -> bool {
        let prev = self.accum.buttons;
        if pressed {
            self.accum.buttons |= bit & 0x1F;
        } else {
            self.accum.buttons &= !(bit & 0x1F);
        }
        if self.accum.buttons == prev {
            return false;
        }
        if self.queue.len() >= POINTER_QUEUE_CAP {
            self.queue.pop_front();
        }
        self.queue
            .push_back(encode_mouse_report(self.accum.buttons, 0, 0, 0, 0));
        self.accum.buttons_dirty = false;
        true
    }

    fn release_buttons(&mut self) -> bool {
        if self.accum.buttons == 0 {
            return false;
        }
        self.accum.buttons = 0;
        if self.queue.len() >= POINTER_QUEUE_CAP {
            self.queue.pop_front();
        }
        self.queue.push_back(encode_mouse_report(0, 0, 0, 0, 0));
        self.accum.buttons_dirty = false;
        true
    }

    fn add_axis(&mut self, vertical: i32, horizontal: i32) -> bool {
        if vertical == 0 && horizontal == 0 {
            return false;
        }
        self.accum.wheel = self.accum.wheel.saturating_add(i64::from(vertical));
        self.accum.pan = self.accum.pan.saturating_add(i64::from(horizontal));
        true
    }

    fn take_report(&mut self, boot: bool) -> Option<Vec<u8>> {
        if let Some(report) = self.queue.pop_front() {
            if boot {
                return Some(vec![report[0] & 0x07, 0, 0]);
            }
            return Some(report.to_vec());
        }
        self.accum.take_report(boot)
    }

    fn clear_on_disconnect(&mut self) {
        self.accum = MouseAccum::default();
        self.queue.clear();
    }
}

#[derive(Debug, Default)]
struct InputShared {
    keyboard: Mutex<KeyboardState>,
    tablet: Mutex<TabletState>,
    relative: Mutex<RelativeMouseState>,
    keyboard_notify: Notify,
    tablet_notify: Notify,
    relative_notify: Notify,
    keyboard_ready: AtomicBool,
    tablet_ready: AtomicBool,
    mouse_ready: AtomicBool,
}

impl InputShared {
    fn clear_all(&self) {
        self.keyboard_ready.store(false, Ordering::Release);
        self.tablet_ready.store(false, Ordering::Release);
        self.mouse_ready.store(false, Ordering::Release);
        self.keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_on_disconnect();
        self.tablet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_on_disconnect();
        self.relative
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_on_disconnect();
    }
}

/// Non-blocking input handle feeding the virtual 1000 Hz USB HID composite device.
///
/// Every method returns `false` while the corresponding USB endpoint is not configured and polled
/// by the guest (for example, during early BIOS/GRUB boot or after disconnect), allowing callers
/// to fall back transparently to QEMU's D-Bus `Keyboard`/`Mouse` interfaces.
#[derive(Debug, Default)]
pub struct UsbRedirInput {
    shared: InputShared,
}

impl UsbRedirInput {
    /// Creates an idle input handle ready to be shared with a [`DeviceRuntime`].
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Returns `true` when the guest has configured and is polling the USB boot keyboard.
    pub fn is_keyboard_ready(&self) -> bool {
        self.shared.keyboard_ready.load(Ordering::Acquire)
    }

    /// Returns `true` when the guest has configured and is polling the USB absolute tablet.
    pub fn is_tablet_ready(&self) -> bool {
        self.shared.tablet_ready.load(Ordering::Acquire)
    }

    /// Returns `true` when the guest has configured and is polling the USB relative mouse.
    pub fn is_mouse_ready(&self) -> bool {
        self.shared.mouse_ready.load(Ordering::Acquire)
    }

    /// Returns `true` when any USB HID endpoint is active.
    pub fn is_ready(&self) -> bool {
        self.is_keyboard_ready() || self.is_tablet_ready() || self.is_mouse_ready()
    }

    /// Queues a Linux evdev key press or release. Returns `false` if the USB keyboard is not ready
    /// or the key code has no HID usage mapping.
    pub fn send_key(&self, evdev_code: u32, pressed: bool) -> bool {
        if !self.is_keyboard_ready() {
            return false;
        }
        let Some(usage) = evdev_to_hid_usage(evdev_code) else {
            return false;
        };
        let changed = self
            .shared
            .keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply_usage(usage, pressed);
        if changed {
            self.shared.keyboard_notify.notify_one();
        }
        true
    }

    /// Queues an absolute pointer move scaled into the tablet's `0..=32767` logical range.
    pub fn send_pointer_abs(&self, x: u32, y: u32, width: u32, height: u32) -> bool {
        if !self.is_tablet_ready() {
            return false;
        }
        let sx = scale_to_hid_abs(x, width);
        let sy = scale_to_hid_abs(y, height);
        let changed = self
            .shared
            .tablet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_abs(sx, sy);
        if changed {
            self.shared.tablet_notify.notify_one();
        }
        true
    }

    /// Queues a relative pointer delta.
    pub fn send_pointer_rel(&self, dx: i32, dy: i32) -> bool {
        if !self.is_mouse_ready() {
            return false;
        }
        let changed = self
            .shared
            .relative
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_delta(dx, dy);
        if changed {
            self.shared.relative_notify.notify_one();
        }
        true
    }

    /// Queues a Linux `BTN_*` pointer button press or release on the active pointer endpoint.
    pub fn send_pointer_button(&self, linux_button: u32, pressed: bool) -> bool {
        let Some(bit) = linux_button_to_hid_bit(linux_button) else {
            return false;
        };
        if self.is_tablet_ready() {
            let changed = self
                .shared
                .tablet
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_button(bit, pressed);
            if changed {
                self.shared.tablet_notify.notify_one();
            }
            return true;
        }
        if self.is_mouse_ready() {
            let changed = self
                .shared
                .relative
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_button(bit, pressed);
            if changed {
                self.shared.relative_notify.notify_one();
            }
            return true;
        }
        false
    }

    /// Queues vertical / horizontal wheel detents on the active pointer endpoint.
    pub fn send_pointer_axis(&self, vertical: i32, horizontal: i32) -> bool {
        if self.is_tablet_ready() {
            let changed = self
                .shared
                .tablet
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .add_axis(vertical, horizontal);
            if changed {
                self.shared.tablet_notify.notify_one();
            }
            return true;
        }
        if self.is_mouse_ready() {
            let changed = self
                .shared
                .relative
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .add_axis(vertical, horizontal);
            if changed {
                self.shared.relative_notify.notify_one();
            }
            return true;
        }
        false
    }

    /// Releases any held USB pointer buttons across both tablet and relative mouse endpoints.
    pub fn release_pointer_buttons(&self) {
        if self.is_tablet_ready()
            && self
                .shared
                .tablet
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release_buttons()
        {
            self.shared.tablet_notify.notify_one();
        }
        if self.is_mouse_ready()
            && self
                .shared
                .relative
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release_buttons()
        {
            self.shared.relative_notify.notify_one();
        }
    }

    /// Releases all held USB keyboard keys and pointer buttons.
    pub fn release_all(&self) {
        if self.is_keyboard_ready()
            && self
                .shared
                .keyboard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release_all()
        {
            self.shared.keyboard_notify.notify_one();
        }
        self.release_pointer_buttons();
    }
}

fn scale_to_hid_abs(coord: u32, extent: u32) -> u16 {
    if extent <= 1 {
        return 0;
    }
    let max_coord = u64::from(extent - 1);
    let clamped = u64::from(coord).min(max_coord);
    let scaled = (clamped * 0x7FFF + max_coord / 2) / max_coord;
    scaled.min(0x7FFF) as u16
}

// ---------------------------------------------------------------------------
// UVC 1.10 webcam handle, probe/commit negotiation & JPEG helpers
// ---------------------------------------------------------------------------

type FrameSlot = Option<Arc<Vec<u8>>>;

#[derive(Debug)]
struct WebcamShared {
    tx: watch::Sender<FrameSlot>,
    streaming: AtomicBool,
    resolution: AtomicU32,
}

/// Handle feeding live MJPEG frames into the virtual UVC 1.10 webcam.
#[derive(Clone, Debug)]
pub struct UsbRedirWebcamHandle {
    shared: Arc<WebcamShared>,
}

impl Default for UsbRedirWebcamHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl UsbRedirWebcamHandle {
    /// Creates an idle webcam handle ready to be shared with a [`DeviceRuntime`] and feeder task.
    pub fn new() -> Self {
        Self {
            shared: Arc::new(WebcamShared {
                tx: watch::channel(None).0,
                streaming: AtomicBool::new(false),
                resolution: AtomicU32::new(0),
            }),
        }
    }

    /// Publishes the latest MJPEG frame. Until a live frame arrives, a neutral placeholder is served.
    pub fn push_mjpeg_frame(&self, frame: Vec<u8>) {
        if frame.len() > MAX_MJPEG_FRAME_BYTES {
            warn!(
                target: "usbredir",
                "dropping oversized MJPEG frame ({} bytes > {MAX_MJPEG_FRAME_BYTES})",
                frame.len()
            );
            return;
        }
        if frame.len() < 4 || frame[0] != 0xFF || frame[1] != 0xD8 {
            debug!(
                target: "usbredir",
                "dropping non-JPEG frame (len={})",
                frame.len()
            );
            return;
        }
        let _ = self.shared.tx.send(Some(Arc::new(frame)));
    }

    /// Returns `true` while the guest has committed a UVC format and is streaming.
    pub fn is_streaming(&self) -> bool {
        self.shared.streaming.load(Ordering::Acquire)
    }

    /// Returns the guest-committed `(width, height)` while streaming.
    pub fn negotiated_resolution(&self) -> Option<(u16, u16)> {
        let packed = self.shared.resolution.load(Ordering::Acquire);
        if packed == 0 {
            None
        } else {
            Some(((packed >> 16) as u16, packed as u16))
        }
    }
}

const UVC_PROBE_LEN: usize = 26;
const UVC_PROBE_LEN_1_1: usize = 34;
const UVC_PROBE_LEN_1_5: usize = 48;
const UVC_REQUEST_ERROR_NONE: u8 = 0x00;
const UVC_REQUEST_ERROR_INVALID_REQUEST: u8 = 0x06;
const UVC_REQUEST_ERROR_INVALID_VALUE: u8 = 0x07;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UvcProbe {
    hint: u16,
    format_index: u8,
    frame_index: u8,
    frame_interval: u32,
    max_frame_size: u32,
    max_payload_size: u32,
}

impl UvcProbe {
    fn for_frame(frame_index: u8) -> Self {
        let idx = frame_index.clamp(1, UVC_FRAME_SIZES.len() as u8);
        let (w, h) = UVC_FRAME_SIZES[usize::from(idx - 1)];
        Self {
            hint: 0x0001,
            format_index: 1,
            frame_index: idx,
            frame_interval: UVC_FRAME_INTERVAL,
            max_frame_size: u32::from(w) * u32::from(h) * 2,
            max_payload_size: UVC_MAX_PAYLOAD_TRANSFER,
        }
    }

    fn resolution(self) -> (u16, u16) {
        let idx = self.frame_index.clamp(1, UVC_FRAME_SIZES.len() as u8);
        UVC_FRAME_SIZES[usize::from(idx - 1)]
    }

    fn negotiate(proposed: &Self) -> Self {
        let mut out = Self::for_frame(proposed.frame_index.max(1));
        out.hint = proposed.hint;
        out
    }

    fn encode_for_len(self, requested: usize) -> Vec<u8> {
        let len = if requested <= UVC_PROBE_LEN {
            UVC_PROBE_LEN
        } else if requested <= UVC_PROBE_LEN_1_1 {
            UVC_PROBE_LEN_1_1
        } else {
            UVC_PROBE_LEN_1_5
        };
        let mut out = vec![0u8; len];
        out[0..2].copy_from_slice(&self.hint.to_le_bytes());
        out[2] = self.format_index;
        out[3] = self.frame_index;
        out[4..8].copy_from_slice(&self.frame_interval.to_le_bytes());
        out[18..22].copy_from_slice(&self.max_frame_size.to_le_bytes());
        out[22..26].copy_from_slice(&self.max_payload_size.to_le_bytes());
        if len >= UVC_PROBE_LEN_1_1 {
            out[26..30].copy_from_slice(&UVC_CLOCK_HZ.to_le_bytes());
            out[30] = 0x03; // bmFramingInfo: FID + EOF valid
            out[31] = 1; // bPreferedVersion
            out[32] = 1; // bMinVersion
            out[33] = 1; // bMaxVersion
        }
        out
    }
}

fn decode_uvc_set_cur(data: &[u8]) -> Result<UvcProbe, u8> {
    if data.len() < UVC_PROBE_LEN {
        return Err(UVC_REQUEST_ERROR_INVALID_VALUE);
    }
    let format_index = data[2];
    if format_index > 1 {
        return Err(UVC_REQUEST_ERROR_INVALID_VALUE);
    }
    let frame_index = data[3];
    if usize::from(frame_index) > UVC_FRAME_SIZES.len() {
        return Err(UVC_REQUEST_ERROR_INVALID_VALUE);
    }
    let mut probe = UvcProbe::for_frame(frame_index.max(1));
    probe.hint = le16(data, 0);
    Ok(probe)
}

/// Parses width and height from a baseline/progressive JPEG SOF marker.
pub fn parse_jpeg_dimensions(jpeg: &[u8]) -> Option<(u16, u16)> {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 1 < jpeg.len() {
        while i < jpeg.len() && jpeg[i] != 0xFF {
            i += 1;
        }
        while i < jpeg.len() && jpeg[i] == 0xFF {
            i += 1;
        }
        if i >= jpeg.len() {
            return None;
        }
        let marker = jpeg[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        if matches!(marker, 0x01 | 0xD0..=0xD8) {
            continue;
        }
        if i + 2 > jpeg.len() {
            return None;
        }
        let seg_len = usize::from(u16::from_be_bytes([jpeg[i], jpeg[i + 1]]));
        if seg_len < 2 || i + seg_len > jpeg.len() {
            return None;
        }
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) && seg_len >= 7
        {
            let h = u16::from_be_bytes([jpeg[i + 3], jpeg[i + 4]]);
            let w = u16::from_be_bytes([jpeg[i + 5], jpeg[i + 6]]);
            return Some((w, h));
        }
        i += seg_len;
    }
    None
}

/// Generates a minimal valid baseline grey MJPEG frame for `(width, height)` used before the first
/// live browser frame arrives.
pub fn placeholder_mjpeg(width: u16, height: u16) -> Vec<u8> {
    let w = width.max(16);
    let h = height.max(16);
    let mcu_cols = usize::from(w.div_ceil(8));
    let mcu_rows = usize::from(h.div_ceil(8));
    let mcus = mcu_cols * mcu_rows;

    let mut out = Vec::with_capacity(256 + mcus);
    // SOI
    out.extend_from_slice(&[0xFF, 0xD8]);
    // DQT: single luminance table (id 0) with constant quantization = 16.
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
    out.extend_from_slice(&[16u8; 64]);
    // SOF0: 8-bit, single grayscale component (1x1 sampling).
    out.extend_from_slice(&[
        0xFF,
        0xC0,
        0x00,
        0x0B,
        8,
        (h >> 8) as u8,
        h as u8,
        (w >> 8) as u8,
        w as u8,
        1,
        1,
        0x11,
        0,
    ]);
    // DHT: DC table 0 (symbol 0 = code '0', length 1).
    out.extend_from_slice(&[
        0xFF, 0xC4, 0x00, 0x14, 0x00, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00,
    ]);
    // DHT: AC table 0 (symbol 0x00 = EOB = code '0', length 1).
    out.extend_from_slice(&[
        0xFF, 0xC4, 0x00, 0x14, 0x10, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00,
    ]);
    // SOS
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 1, 1, 0x00, 0x00, 0x3F, 0x00]);
    // Each MCU is 2 zero bits ('0' DC diff=0, '0' AC EOB). Pack 4 MCUs per 0x00 byte.
    let total_bits = mcus * 2;
    let full_bytes = total_bits / 8;
    out.resize(out.len() + full_bytes, 0x00);
    let rem_bits = total_bits % 8;
    if rem_bits > 0 {
        let pad = (1u8 << (8 - rem_bits)) - 1;
        out.push(pad);
    }
    // EOI
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

/// Splits one MJPEG frame into UVC 1.10 bulk payloads with 12-byte payload headers (FID, EOF, PTS,
/// and SCR).
pub fn frame_to_uvc_payloads(
    jpeg: &[u8],
    fid: bool,
    pts: u32,
    sof_counter: u16,
    max_payload: usize,
) -> Vec<Vec<u8>> {
    const HDR_LEN: usize = 12;
    let max_body = max_payload.max(HDR_LEN + 1) - HDR_LEN;
    let chunks_count = jpeg.len().div_ceil(max_body).max(1);
    let mut payloads = Vec::with_capacity(chunks_count);
    for (idx, body) in jpeg.chunks(max_body).enumerate() {
        let is_last = idx + 1 == chunks_count;
        let mut flags = 0x80 | 0x04 | 0x08; // EOH | PTS | SCR
        if fid {
            flags |= 0x01;
        }
        if is_last {
            flags |= 0x02; // EOF
        }
        let mut p = Vec::with_capacity(HDR_LEN + body.len());
        p.push(HDR_LEN as u8);
        p.push(flags);
        p.extend_from_slice(&pts.to_le_bytes());
        p.extend_from_slice(&pts.to_le_bytes());
        p.extend_from_slice(&(sof_counter & 0x07FF).to_le_bytes());
        p.extend_from_slice(body);
        payloads.push(p);
    }
    payloads
}

/// Extracts complete `0xFF 0xD8 .. 0xFF 0xD9` JPEG images from a raw MJPEG byte stream.
#[derive(Debug, Default)]
pub struct MjpegStreamParser {
    buf: Vec<u8>,
}

impl MjpegStreamParser {
    /// Creates an empty parser.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds bytes and returns any complete JPEG frames extracted.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(bytes);
        let mut frames = Vec::new();
        loop {
            let Some(soi) = find_marker(&self.buf, 0xD8) else {
                // Keep a trailing 0xFF in case SOI straddles a chunk boundary.
                if self.buf.last() == Some(&0xFF) {
                    self.buf.drain(..self.buf.len() - 1);
                } else {
                    self.buf.clear();
                }
                break;
            };
            if soi > 0 {
                self.buf.drain(..soi);
            }
            let Some(eoi_rel) = find_marker(&self.buf[2..], 0xD9) else {
                if self.buf.len() > MAX_MJPEG_FRAME_BYTES {
                    self.buf.clear();
                }
                break;
            };
            let end = 2 + eoi_rel + 2;
            if end <= MAX_MJPEG_FRAME_BYTES {
                frames.push(self.buf[..end].to_vec());
            }
            self.buf.drain(..end);
        }
        frames
    }
}

fn find_marker(data: &[u8], second: u8) -> Option<usize> {
    data.windows(2).position(|w| w[0] == 0xFF && w[1] == second)
}

// ---------------------------------------------------------------------------
// Session runtime & protocol state machine
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct HidSession {
    iface: u8,
    ep_in: u8,
    interval: Duration,
    next_at: Instant,
}

type CachedPlaceholder = ((u16, u16), Arc<Vec<u8>>);

#[derive(Debug)]
struct UvcSession {
    vs_iface: u8,
    ep_in: u8,
    probe: UvcProbe,
    commit: UvcProbe,
    vc_error: u8,
    streaming: bool,
    fid: bool,
    chunks: VecDeque<Vec<u8>>,
    offset: usize,
    next_frame_at: Instant,
    epoch: Instant,
    frame_rx: watch::Receiver<FrameSlot>,
    last_frame: FrameSlot,
    placeholder: Option<CachedPlaceholder>,
}

impl UvcSession {
    fn stop(&mut self) {
        self.streaming = false;
        self.chunks.clear();
        self.offset = 0;
    }

    fn reset_transfer(&mut self, now: Instant) {
        self.chunks.clear();
        self.offset = 0;
        self.next_frame_at = now;
    }

    fn load_next_frame(&mut self, now: Instant) {
        if self.frame_rx.has_changed().unwrap_or(false) {
            let latest = self.frame_rx.borrow_and_update().clone();
            if latest.is_some() {
                self.last_frame = latest;
            }
        }
        let target = self.commit.resolution();
        let live_ok = self
            .last_frame
            .as_ref()
            .is_some_and(|jpeg| parse_jpeg_dimensions(jpeg).is_none_or(|dims| dims == target));
        let jpeg = if live_ok {
            Arc::clone(self.last_frame.as_ref().expect("live frame present"))
        } else {
            let need_new = self
                .placeholder
                .as_ref()
                .is_none_or(|(dims, _)| *dims != target);
            if need_new {
                self.placeholder = Some((target, Arc::new(placeholder_mjpeg(target.0, target.1))));
            }
            Arc::clone(&self.placeholder.as_ref().expect("placeholder present").1)
        };
        let elapsed = now.saturating_duration_since(self.epoch);
        let pts = ((elapsed.as_nanos() * u128::from(UVC_CLOCK_HZ)) / 1_000_000_000) as u32;
        let sof = (elapsed.as_millis() as u16) & 0x07FF;
        let max_payload = (self.commit.max_payload_size as usize).clamp(512, 64 * 1024);
        self.fid = !self.fid;
        self.chunks = frame_to_uvc_payloads(&jpeg, self.fid, pts, sof, max_payload).into();
        self.offset = 0;
        let interval = Duration::from_nanos(u64::from(self.commit.frame_interval) * 100);
        self.next_frame_at = advance_phase_deadline(self.next_frame_at, now, interval);
    }
}

#[derive(Debug, Clone, Copy)]
struct Setup {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
}

enum Ctrl {
    In(Vec<u8>),
    Out,
    Stall,
}

#[derive(Debug, Clone, Copy)]
struct BulkRequest {
    id: u64,
    ep: u8,
    len: u32,
}

/// Shared runtime backing one virtual `usbredir` device across reconnects.
#[derive(Debug)]
pub struct DeviceRuntime {
    model: DeviceModel,
    input: Option<Arc<UsbRedirInput>>,
    webcam: Option<Arc<WebcamShared>>,
}

impl DeviceRuntime {
    /// Builds a runtime for the 1000 Hz composite HID device backed by `input`.
    pub fn for_hid(input: Arc<UsbRedirInput>) -> Arc<Self> {
        Arc::new(Self {
            model: DeviceModel::for_device(UsbRedirDevice::HidComposite),
            input: Some(input),
            webcam: None,
        })
    }

    /// Builds a runtime for the UVC 1.10 MJPEG webcam backed by `webcam`.
    pub fn for_webcam(webcam: &UsbRedirWebcamHandle) -> Arc<Self> {
        Arc::new(Self {
            model: DeviceModel::for_device(UsbRedirDevice::Webcam),
            input: None,
            webcam: Some(Arc::clone(&webcam.shared)),
        })
    }

    /// Returns the virtual USB device kind.
    pub fn kind(&self) -> UsbRedirDevice {
        self.model.kind
    }

    /// Marks all guest-readiness flags inactive (called on stream disconnect/shutdown).
    pub fn clear_ready(&self) {
        if let Some(input) = &self.input {
            input.shared.clear_all();
        }
        if let Some(webcam) = &self.webcam {
            webcam.streaming.store(false, Ordering::Release);
            webcam.resolution.store(0, Ordering::Release);
        }
    }
}

struct Session<'a> {
    rt: &'a DeviceRuntime,
    wire: Wire,
    hello_done: bool,
    hello_deadline: Instant,
    configuration: u8,
    alt: [u8; 8],
    hid_idle: [u8; 8],
    hid_protocol: [u8; 8],
    irq_active: u16,
    next_irq_id: u64,
    pending_bulk: VecDeque<BulkRequest>,
    disconnect_acked: bool,
    keyboard: Option<HidSession>,
    tablet: Option<HidSession>,
    mouse: Option<HidSession>,
    uvc: Option<UvcSession>,
}

impl<'a> Session<'a> {
    fn new(rt: &'a DeviceRuntime, now: Instant) -> Self {
        let mut keyboard = None;
        let mut tablet = None;
        let mut mouse = None;
        let mut uvc = None;

        for f in &rt.model.funcs {
            match *f {
                Func::Keyboard { iface, ep_in } => {
                    keyboard = Some(HidSession {
                        iface,
                        ep_in,
                        interval: rt.model.poll_interval(ep_in),
                        next_at: now,
                    });
                }
                Func::Tablet { iface, ep_in } => {
                    tablet = Some(HidSession {
                        iface,
                        ep_in,
                        interval: rt.model.poll_interval(ep_in),
                        next_at: now,
                    });
                }
                Func::Mouse { iface, ep_in } => {
                    mouse = Some(HidSession {
                        iface,
                        ep_in,
                        interval: rt.model.poll_interval(ep_in),
                        next_at: now,
                    });
                }
                Func::Uvc {
                    vc_iface: _,
                    vs_iface,
                    ep_in,
                } => {
                    let frame_rx = rt.webcam.as_ref().map_or_else(
                        || watch::channel(None).1,
                        |w| {
                            let mut rx = w.tx.subscribe();
                            rx.mark_changed();
                            rx
                        },
                    );
                    uvc = Some(UvcSession {
                        vs_iface,
                        ep_in,
                        probe: UvcProbe::for_frame(1),
                        commit: UvcProbe::for_frame(1),
                        vc_error: UVC_REQUEST_ERROR_NONE,
                        streaming: false,
                        fid: false,
                        chunks: VecDeque::new(),
                        offset: 0,
                        next_frame_at: now,
                        epoch: now,
                        frame_rx,
                        last_frame: None,
                        placeholder: None,
                    });
                }
            }
        }

        let mut wire = Wire::default();
        wire.buf
            .extend_from_slice(&encode_hello(USBREDIR_VERSION_STRING, HOST_CAPS));

        Self {
            rt,
            wire,
            hello_done: false,
            hello_deadline: now + HELLO_TIMEOUT,
            configuration: 0,
            alt: [0; 8],
            hid_idle: [0; 8],
            hid_protocol: [1; 8],
            irq_active: 0,
            next_irq_id: 1,
            pending_bulk: VecDeque::new(),
            disconnect_acked: false,
            keyboard,
            tablet,
            mouse,
            uvc,
        }
    }

    fn model(&self) -> &DeviceModel {
        &self.rt.model
    }

    fn irq_is_active(&self, ep: u8) -> bool {
        self.irq_active & (1 << (ep & 0x0F)) != 0
    }

    fn set_irq_active(&mut self, ep: u8, on: bool) {
        let bit = 1u16 << (ep & 0x0F);
        if on {
            self.irq_active |= bit;
        } else {
            self.irq_active &= !bit;
        }
        self.sync_input_ready();
    }

    fn sync_input_ready(&self) {
        let Some(input) = &self.rt.input else {
            return;
        };
        let configured = self.configuration == 1;
        let kb_ready = configured
            && self
                .keyboard
                .as_ref()
                .is_some_and(|k| self.irq_is_active(k.ep_in));
        let tab_ready = configured
            && self
                .tablet
                .as_ref()
                .is_some_and(|t| self.irq_is_active(t.ep_in));
        let mouse_ready = configured
            && self
                .mouse
                .as_ref()
                .is_some_and(|m| self.irq_is_active(m.ep_in));

        let changed = (input.shared.keyboard_ready.swap(kb_ready, Ordering::AcqRel) != kb_ready)
            | (input.shared.tablet_ready.swap(tab_ready, Ordering::AcqRel) != tab_ready)
            | (input.shared.mouse_ready.swap(mouse_ready, Ordering::AcqRel) != mouse_ready);
        if changed {
            info!(
                target: "usbredir",
                "usbredir HID readiness changed: keyboard={kb_ready}, tablet={tab_ready}, mouse={mouse_ready}"
            );
        }
    }

    fn set_uvc_streaming(&mut self, on: bool, now: Instant) {
        let Some(u) = &mut self.uvc else { return };
        if on {
            u.stop();
            u.streaming = true;
            u.next_frame_at = now;
        } else {
            u.stop();
        }
        if let Some(w) = &self.rt.webcam {
            let (width, height) = u.commit.resolution();
            w.resolution.store(
                if on {
                    (u32::from(width) << 16) | u32::from(height)
                } else {
                    0
                },
                Ordering::Release,
            );
            w.streaming.store(on, Ordering::Release);
        }
    }

    fn stop_all_streams(&mut self, now: Instant) {
        for i in 0..16u8 {
            if self.irq_active & (1 << i) != 0 {
                self.set_irq_active(0x80 | i, false);
            }
        }
        self.set_uvc_streaming(false, now);
    }

    fn cancel_pending_bulk(&mut self) {
        while let Some(req) = self.pending_bulk.pop_front() {
            self.wire.bulk(req.id, req.ep, STATUS_CANCELLED, 0, &[]);
        }
    }

    fn set_alt_setting(&mut self, iface: u8, alt: u8, now: Instant) -> bool {
        if !self.model().has_interface(iface) || alt != 0 {
            return false;
        }
        self.alt[usize::from(iface & 7)] = alt;
        if self.uvc.as_ref().is_some_and(|u| u.vs_iface == iface) {
            self.set_uvc_streaming(false, now);
        }
        true
    }

    fn announce_device(&mut self) {
        let neg = self.wire.neg;
        let intf = self.model().interface_info_payload();
        let ep = self.model().ep_info_payload(neg.ep_info_len());
        let conn = self
            .model()
            .device_connect_payload(neg.device_connect_len());
        self.wire.packet(PKT_INTERFACE_INFO, 0, &intf, &[]);
        self.wire.packet(PKT_EP_INFO, 0, &ep, &[]);
        self.wire.packet(PKT_DEVICE_CONNECT, 0, &conn, &[]);
    }

    fn handle_packet(&mut self, ptype: u32, id: u64, p: &[u8], now: Instant) -> Result<(), String> {
        if !self.hello_done {
            if ptype != PKT_HELLO {
                return Err(format!("expected usbredir hello, got packet type {ptype}"));
            }
            let (version, caps) = parse_hello(p).ok_or("malformed usbredir hello")?;
            self.wire.neg = Negotiated { peer_caps: caps };
            self.hello_done = true;
            debug!(
                target: "usbredir",
                "usbredir hello from {version:?} (caps={caps:#x})"
            );
            self.announce_device();
            return Ok(());
        }

        match ptype {
            PKT_HELLO => warn!(target: "usbredir", "duplicate usbredir hello ignored"),
            PKT_RESET => {
                self.stop_all_streams(now);
                self.cancel_pending_bulk();
                self.configuration = 0;
                if let Some(input) = &self.rt.input {
                    input.shared.clear_all();
                }
                self.alt = [0; 8];
                self.hid_protocol = [1; 8];
                self.hid_idle = [0; 8];
                if let Some(u) = &mut self.uvc {
                    u.probe = UvcProbe::for_frame(1);
                    u.commit = UvcProbe::for_frame(1);
                    u.vc_error = UVC_REQUEST_ERROR_NONE;
                    u.reset_transfer(now);
                }
                self.set_uvc_streaming(false, now);
            }
            PKT_SET_CONFIGURATION => {
                let Some(&cfg) = p.first() else {
                    return Ok(());
                };
                let status = if cfg <= 1 {
                    self.stop_all_streams(now);
                    self.configuration = cfg;
                    if let Some(input) = &self.rt.input {
                        input.shared.clear_all();
                    }
                    self.alt = [0; 8];
                    STATUS_SUCCESS
                } else {
                    STATUS_STALL
                };
                self.wire.packet(
                    PKT_CONFIGURATION_STATUS,
                    id,
                    &[status, self.configuration],
                    &[],
                );
            }
            PKT_GET_CONFIGURATION => {
                self.wire.packet(
                    PKT_CONFIGURATION_STATUS,
                    id,
                    &[STATUS_SUCCESS, self.configuration],
                    &[],
                );
            }
            PKT_SET_ALT_SETTING => {
                if p.len() < 2 {
                    return Ok(());
                }
                let (iface, alt) = (p[0], p[1]);
                let ok = self.set_alt_setting(iface, alt, now);
                let status = if ok { STATUS_SUCCESS } else { STATUS_STALL };
                let cur = if ok { alt } else { 0xFF };
                self.wire
                    .packet(PKT_ALT_SETTING_STATUS, id, &[status, iface, cur], &[]);
            }
            PKT_GET_ALT_SETTING => {
                let Some(&iface) = p.first() else {
                    return Ok(());
                };
                let (status, alt) = if self.model().has_interface(iface) {
                    (STATUS_SUCCESS, self.alt[usize::from(iface & 7)])
                } else {
                    (STATUS_INVAL, 0xFF)
                };
                self.wire
                    .packet(PKT_ALT_SETTING_STATUS, id, &[status, iface, alt], &[]);
            }
            PKT_START_ISO_STREAM | PKT_STOP_ISO_STREAM => {
                let ep = p.first().copied().unwrap_or(0);
                let status = if ptype == PKT_START_ISO_STREAM {
                    STATUS_STALL
                } else {
                    STATUS_SUCCESS
                };
                self.wire
                    .packet(PKT_ISO_STREAM_STATUS, id, &[status, ep], &[]);
            }
            PKT_START_INTERRUPT_RECEIVING => {
                let Some(&ep) = p.first() else {
                    return Ok(());
                };
                let valid = ep & 0x80 != 0
                    && self
                        .model()
                        .endpoint(ep)
                        .is_some_and(|e| e.ep_type == EP_TYPE_INTERRUPT);
                if valid {
                    self.set_irq_active(ep, true);
                }
                let status = if valid { STATUS_SUCCESS } else { STATUS_INVAL };
                self.wire
                    .packet(PKT_INTERRUPT_RECEIVING_STATUS, id, &[status, ep], &[]);
            }
            PKT_STOP_INTERRUPT_RECEIVING => {
                let Some(&ep) = p.first() else {
                    return Ok(());
                };
                self.set_irq_active(ep, false);
                self.wire.packet(
                    PKT_INTERRUPT_RECEIVING_STATUS,
                    id,
                    &[STATUS_SUCCESS, ep],
                    &[],
                );
            }
            PKT_ALLOC_BULK_STREAMS | PKT_FREE_BULK_STREAMS => {
                let mut hdr = [0u8; 9];
                if let Some(eps) = p.get(..4) {
                    hdr[..4].copy_from_slice(eps);
                }
                hdr[8] = STATUS_STALL;
                self.wire.packet(PKT_BULK_STREAMS_STATUS, id, &hdr, &[]);
            }
            PKT_CANCEL_DATA_PACKET => {
                if let Some(pos) = self.pending_bulk.iter().position(|r| r.id == id) {
                    let req = self.pending_bulk.remove(pos).expect("index in range");
                    self.wire.bulk(req.id, req.ep, STATUS_CANCELLED, 0, &[]);
                }
            }
            PKT_FILTER_REJECT => {
                warn!(target: "usbredir", "QEMU usb-redir filter rejected virtual device");
            }
            PKT_FILTER_FILTER => debug!(target: "usbredir", "usbredir filter rules received"),
            PKT_DEVICE_DISCONNECT_ACK => self.disconnect_acked = true,
            PKT_START_BULK_RECEIVING | PKT_STOP_BULK_RECEIVING | PKT_ISO_PACKET => {}
            PKT_CONTROL_PACKET => self.on_control(id, p, now),
            PKT_BULK_PACKET => self.on_bulk(id, p),
            PKT_INTERRUPT_PACKET => self.on_interrupt(id, p),
            other => debug!(target: "usbredir", "unhandled usbredir packet type {other}"),
        }
        Ok(())
    }

    fn on_control(&mut self, id: u64, p: &[u8], now: Instant) {
        if p.len() < CONTROL_HEADER_LEN {
            return;
        }
        let setup = Setup {
            request_type: p[2],
            request: p[1],
            value: le16(p, 4),
            index: le16(p, 6),
            length: le16(p, 8),
        };
        let data = &p[CONTROL_HEADER_LEN..];
        let result = self.handle_control(setup, data, now);
        let v = setup.value.to_le_bytes();
        let i = setup.index.to_le_bytes();
        let mut hdr = [
            0,
            setup.request,
            setup.request_type,
            STATUS_SUCCESS,
            v[0],
            v[1],
            i[0],
            i[1],
            0,
            0,
        ];
        match result {
            Ctrl::In(mut d) => {
                d.truncate(usize::from(setup.length));
                hdr[0] = 0x80;
                hdr[8..10].copy_from_slice(&(d.len() as u16).to_le_bytes());
                self.wire.packet(PKT_CONTROL_PACKET, id, &hdr, &d);
            }
            Ctrl::Out => {
                hdr[8..10].copy_from_slice(&(data.len() as u16).to_le_bytes());
                self.wire.packet(PKT_CONTROL_PACKET, id, &hdr, &[]);
            }
            Ctrl::Stall => {
                hdr[0] = setup.request_type & 0x80;
                hdr[3] = STATUS_STALL;
                self.wire.packet(PKT_CONTROL_PACKET, id, &hdr, &[]);
            }
        }
    }

    fn handle_control(&mut self, s: Setup, data: &[u8], now: Instant) -> Ctrl {
        let dir_in = s.request_type & 0x80 != 0;
        let kind = (s.request_type >> 5) & 0x03;
        let recipient = s.request_type & 0x1F;
        match (kind, s.request) {
            (0, 0x06) if dir_in => self.get_descriptor(recipient, s.value, s.index),
            (0, 0x00) if dir_in => Ctrl::In(vec![0, 0]),
            (0, 0x01) => {
                if recipient == 2
                    && s.value == 0
                    && let Some(u) = &mut self.uvc
                    && u.ep_in == s.index as u8
                {
                    u.reset_transfer(now);
                }
                Ctrl::Out
            }
            (0, 0x03) | (0, 0x05) => Ctrl::Out,
            (0, 0x08) if dir_in => Ctrl::In(vec![self.configuration]),
            (0, 0x09) if s.value <= 1 => {
                self.stop_all_streams(now);
                self.configuration = s.value as u8;
                if let Some(input) = &self.rt.input {
                    input.shared.clear_all();
                }
                Ctrl::Out
            }
            (0, 0x0A) if dir_in && self.model().has_interface(s.index as u8) => {
                Ctrl::In(vec![self.alt[usize::from(s.index & 7)]])
            }
            (0, 0x0B) => {
                if self.set_alt_setting(s.index as u8, s.value as u8, now) {
                    Ctrl::Out
                } else {
                    Ctrl::Stall
                }
            }
            (1, _) if recipient == 1 => self.class_interface_request(s, data, now),
            _ => Ctrl::Stall,
        }
    }

    fn get_descriptor(&self, recipient: u8, value: u16, index: u16) -> Ctrl {
        let dtype = (value >> 8) as u8;
        let didx = value as u8;
        let m = self.model();
        let out = match (recipient, dtype) {
            (0, DT_DEVICE) => Some(m.device_descriptor.clone()),
            (0, DT_CONFIG) if didx == 0 => Some(m.config_descriptor.clone()),
            (0, DT_STRING) => m.string_descriptor(didx),
            (1, DT_HID_REPORT) => m.hid_report_descriptor(index as u8).map(<[u8]>::to_vec),
            (1, DT_HID) => m
                .hid_report_descriptor(index as u8)
                .map(|d| hid_class_descriptor(d.len()).to_vec()),
            _ => None,
        };
        out.map_or(Ctrl::Stall, Ctrl::In)
    }

    fn class_interface_request(&mut self, s: Setup, data: &[u8], now: Instant) -> Ctrl {
        let iface = s.index as u8;
        match self.model().func_for_iface(iface) {
            Some(Func::Keyboard { .. } | Func::Tablet { .. } | Func::Mouse { .. }) => {
                self.hid_request(s, data)
            }
            Some(Func::Uvc { vc_iface, .. }) if vc_iface == iface => self.uvc_vc_request(s),
            Some(Func::Uvc { vs_iface, .. }) if vs_iface == iface => self.uvc_request(s, data, now),
            _ => Ctrl::Stall,
        }
    }

    fn hid_request(&mut self, s: Setup, data: &[u8]) -> Ctrl {
        let iface = s.index as u8;
        let slot = usize::from(iface & 7);
        let func = self.model().func_for_iface(iface);
        let report_type = (s.value >> 8) as u8;
        match s.request {
            0x01 => match (func, report_type) {
                (Some(Func::Mouse { .. }), 1) => {
                    let buttons = self.rt.input.as_ref().map_or(0, |input| {
                        input
                            .shared
                            .relative
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .accum
                            .buttons
                    });
                    if self.hid_protocol[slot] == 0 {
                        Ctrl::In(vec![buttons & 0x07, 0, 0])
                    } else {
                        Ctrl::In(encode_mouse_report(buttons, 0, 0, 0, 0).to_vec())
                    }
                }
                (Some(Func::Keyboard { .. }), 1) => {
                    self.rt.input.as_ref().map_or(Ctrl::Stall, |i| {
                        let report = i
                            .shared
                            .keyboard
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .report();
                        Ctrl::In(report.to_vec())
                    })
                }
                (Some(Func::Keyboard { .. }), 2) => {
                    self.rt.input.as_ref().map_or(Ctrl::Stall, |i| {
                        let leds = i
                            .shared
                            .keyboard
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .leds;
                        Ctrl::In(vec![leds])
                    })
                }
                (Some(Func::Tablet { .. }), 1) => self.rt.input.as_ref().map_or(Ctrl::Stall, |i| {
                    let state = i.shared.tablet.lock().unwrap_or_else(|e| e.into_inner());
                    Ctrl::In(encode_tablet_report(state.buttons, state.x, state.y, 0, 0).to_vec())
                }),
                _ => Ctrl::Stall,
            },
            0x02 => Ctrl::In(vec![self.hid_idle[slot]]),
            0x03 if !matches!(func, Some(Func::Tablet { .. })) => {
                Ctrl::In(vec![self.hid_protocol[slot]])
            }
            0x09 => match func {
                Some(Func::Keyboard { .. }) if report_type == 2 => {
                    let Some(&leds) = data.first() else {
                        return Ctrl::Stall;
                    };
                    let Some(input) = &self.rt.input else {
                        return Ctrl::Stall;
                    };
                    input
                        .shared
                        .keyboard
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .leds = leds & 0x1F;
                    Ctrl::Out
                }
                Some(Func::Mouse { .. }) => Ctrl::Out,
                _ => Ctrl::Stall,
            },
            0x0A => {
                self.hid_idle[slot] = (s.value >> 8) as u8;
                Ctrl::Out
            }
            0x0B if !matches!(func, Some(Func::Tablet { .. })) => {
                self.hid_protocol[slot] = (s.value & 1) as u8;
                Ctrl::Out
            }
            _ => Ctrl::Stall,
        }
    }

    fn uvc_vc_request(&mut self, s: Setup) -> Ctrl {
        const SET_CUR: u8 = 0x01;
        const GET_CUR: u8 = 0x81;
        const GET_INFO: u8 = 0x86;
        const VC_VIDEO_POWER_MODE_CONTROL: u8 = 0x01;
        const VC_REQUEST_ERROR_CODE_CONTROL: u8 = 0x02;

        let selector = (s.value >> 8) as u8;
        let Some(u) = &mut self.uvc else {
            return Ctrl::Stall;
        };
        match (selector, s.request) {
            (VC_VIDEO_POWER_MODE_CONTROL, GET_CUR) => Ctrl::In(vec![0x00]),
            (VC_VIDEO_POWER_MODE_CONTROL, GET_INFO) => Ctrl::In(vec![0x03]),
            (VC_VIDEO_POWER_MODE_CONTROL, SET_CUR) => {
                u.vc_error = UVC_REQUEST_ERROR_NONE;
                Ctrl::Out
            }
            (VC_REQUEST_ERROR_CODE_CONTROL, GET_CUR) => Ctrl::In(vec![u.vc_error]),
            (VC_REQUEST_ERROR_CODE_CONTROL, GET_INFO) => Ctrl::In(vec![0x01]),
            _ => {
                u.vc_error = UVC_REQUEST_ERROR_INVALID_REQUEST;
                Ctrl::Stall
            }
        }
    }

    fn uvc_request(&mut self, s: Setup, data: &[u8], now: Instant) -> Ctrl {
        const SET_CUR: u8 = 0x01;
        const GET_CUR: u8 = 0x81;
        const GET_MIN: u8 = 0x82;
        const GET_MAX: u8 = 0x83;
        const GET_RES: u8 = 0x84;
        const GET_LEN: u8 = 0x85;
        const GET_INFO: u8 = 0x86;
        const GET_DEF: u8 = 0x87;
        const VS_PROBE_CONTROL: u8 = 0x01;
        const VS_COMMIT_CONTROL: u8 = 0x02;

        let selector = (s.value >> 8) as u8;
        let Some(u) = &mut self.uvc else {
            return Ctrl::Stall;
        };
        let req_len = usize::from(s.length);
        match (selector, s.request) {
            (VS_PROBE_CONTROL | VS_COMMIT_CONTROL, GET_LEN) => {
                Ctrl::In((UVC_PROBE_LEN_1_1 as u16).to_le_bytes().to_vec())
            }
            (VS_PROBE_CONTROL | VS_COMMIT_CONTROL, GET_INFO) => Ctrl::In(vec![0x03]),
            (VS_PROBE_CONTROL, SET_CUR) => match decode_uvc_set_cur(data) {
                Ok(proposed) => {
                    u.probe = UvcProbe::negotiate(&proposed);
                    u.vc_error = UVC_REQUEST_ERROR_NONE;
                    Ctrl::Out
                }
                Err(code) => {
                    u.vc_error = code;
                    Ctrl::Stall
                }
            },
            (VS_PROBE_CONTROL, GET_CUR) => Ctrl::In(u.probe.encode_for_len(req_len)),
            (VS_PROBE_CONTROL, GET_MIN | GET_DEF) => {
                Ctrl::In(UvcProbe::for_frame(1).encode_for_len(req_len))
            }
            (VS_PROBE_CONTROL, GET_MAX) => {
                Ctrl::In(UvcProbe::for_frame(UVC_FRAME_SIZES.len() as u8).encode_for_len(req_len))
            }
            (VS_PROBE_CONTROL, GET_RES) => {
                Ctrl::In(vec![0; req_len.clamp(UVC_PROBE_LEN, UVC_PROBE_LEN_1_5)])
            }
            (VS_COMMIT_CONTROL, SET_CUR) => match decode_uvc_set_cur(data) {
                Ok(proposed) => {
                    u.commit = UvcProbe::negotiate(&proposed);
                    u.probe = u.commit;
                    u.vc_error = UVC_REQUEST_ERROR_NONE;
                    self.set_uvc_streaming(true, now);
                    Ctrl::Out
                }
                Err(code) => {
                    u.vc_error = code;
                    Ctrl::Stall
                }
            },
            (VS_COMMIT_CONTROL, GET_CUR) => Ctrl::In(u.commit.encode_for_len(req_len)),
            _ => {
                u.vc_error = UVC_REQUEST_ERROR_INVALID_REQUEST;
                Ctrl::Stall
            }
        }
    }

    fn on_interrupt(&mut self, id: u64, p: &[u8]) {
        if p.len() < 4 {
            return;
        }
        let ep = p[0];
        let len = le16(p, 2);
        if ep & 0x80 != 0 {
            return;
        }
        self.wire.interrupt(id, ep, STATUS_STALL, len, &[]);
    }

    fn on_bulk(&mut self, id: u64, p: &[u8]) {
        if p.len() < 8 {
            return;
        }
        let ep = p[0];
        let mut len = u32::from(le16(p, 2));
        if self.wire.neg.both(CAP_32BITS_BULK_LENGTH) && p.len() >= 10 {
            len |= u32::from(le16(p, 8)) << 16;
        }
        let is_uvc = self.uvc.as_ref().is_some_and(|u| u.ep_in == ep);
        if is_uvc && self.pending_bulk.len() < MAX_PENDING_BULK {
            self.pending_bulk.push_back(BulkRequest { id, ep, len });
        } else {
            self.wire.bulk(id, ep, STATUS_STALL, 0, &[]);
        }
    }

    fn service(&mut self, now: Instant) -> Option<Instant> {
        let mut deadline: Option<Instant> = None;
        let mut want = |t: Instant| {
            deadline = Some(deadline.map_or(t, |d| d.min(t)));
        };
        if !self.hello_done {
            want(self.hello_deadline);
            return deadline;
        }

        // Boot keyboard interrupt IN (preserves every queued key transition).
        let kb_active = self
            .keyboard
            .as_ref()
            .is_some_and(|k| self.irq_is_active(k.ep_in));
        if kb_active && let (Some(k), Some(input)) = (&mut self.keyboard, &self.rt.input) {
            let pending = !input
                .shared
                .keyboard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .queue
                .is_empty();
            if pending {
                if now >= k.next_at {
                    let report = input
                        .shared
                        .keyboard
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .queue
                        .pop_front();
                    if let Some(report) = report {
                        let rid = self.next_irq_id;
                        self.next_irq_id += 1;
                        self.wire.interrupt(
                            rid,
                            k.ep_in,
                            STATUS_SUCCESS,
                            report.len() as u16,
                            &report,
                        );
                    }
                    k.next_at = advance_phase_deadline(k.next_at, now, k.interval);
                    if !input
                        .shared
                        .keyboard
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .queue
                        .is_empty()
                    {
                        want(k.next_at);
                    }
                } else {
                    want(k.next_at);
                }
            }
        }

        // Absolute tablet interrupt IN.
        let tab_active = self
            .tablet
            .as_ref()
            .is_some_and(|t| self.irq_is_active(t.ep_in));
        if tab_active && let (Some(t), Some(input)) = (&mut self.tablet, &self.rt.input) {
            let pending = input
                .shared
                .tablet
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending();
            if pending {
                if now >= t.next_at {
                    let report = input
                        .shared
                        .tablet
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take_report();
                    if let Some(report) = report {
                        let rid = self.next_irq_id;
                        self.next_irq_id += 1;
                        self.wire.interrupt(
                            rid,
                            t.ep_in,
                            STATUS_SUCCESS,
                            report.len() as u16,
                            &report,
                        );
                    }
                    t.next_at = advance_phase_deadline(t.next_at, now, t.interval);
                    if input
                        .shared
                        .tablet
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending()
                    {
                        want(t.next_at);
                    }
                } else {
                    want(t.next_at);
                }
            }
        }

        // Relative mouse interrupt IN.
        let mouse_active = self
            .mouse
            .as_ref()
            .is_some_and(|m| self.irq_is_active(m.ep_in));
        if mouse_active && let (Some(m), Some(input)) = (&mut self.mouse, &self.rt.input) {
            let pending = input
                .shared
                .relative
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending();
            if pending {
                if now >= m.next_at {
                    let boot = self.hid_protocol[usize::from(m.iface & 7)] == 0;
                    let report = input
                        .shared
                        .relative
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take_report(boot);
                    if let Some(report) = report {
                        let rid = self.next_irq_id;
                        self.next_irq_id += 1;
                        self.wire.interrupt(
                            rid,
                            m.ep_in,
                            STATUS_SUCCESS,
                            report.len() as u16,
                            &report,
                        );
                    }
                    m.next_at = advance_phase_deadline(m.next_at, now, m.interval);
                    if input
                        .shared
                        .relative
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending()
                    {
                        want(m.next_at);
                    }
                } else {
                    want(m.next_at);
                }
            }
        }

        // UVC bulk IN video payloads.
        if let Some(u) = &mut self.uvc
            && u.streaming
        {
            while !self.pending_bulk.is_empty() {
                if u.chunks.is_empty() {
                    if now < u.next_frame_at {
                        want(u.next_frame_at);
                        break;
                    }
                    u.load_next_frame(now);
                }
                let Some(req) = self.pending_bulk.pop_front() else {
                    break;
                };
                let Some(chunk) = u.chunks.front() else {
                    break;
                };
                let rest = &chunk[u.offset..];
                let n = rest.len().min(req.len as usize);
                self.wire
                    .bulk(req.id, req.ep, STATUS_SUCCESS, n as u32, &rest[..n]);
                u.offset += n;
                if u.offset >= chunk.len() {
                    u.chunks.pop_front();
                    u.offset = 0;
                }
            }
        }

        deadline
    }
}

fn advance_phase_deadline(next_at: Instant, now: Instant, interval: Duration) -> Instant {
    if interval.is_zero() {
        return now;
    }
    let candidate = next_at + interval;
    if candidate > now {
        return candidate;
    }
    let behind_ns = now.saturating_duration_since(next_at).as_nanos();
    let period_ns = interval.as_nanos();
    let periods = (behind_ns / period_ns).saturating_add(1);
    if let Ok(add_ns) = u64::try_from(periods.saturating_mul(period_ns)) {
        next_at + Duration::from_nanos(add_ns)
    } else {
        now + interval
    }
}

fn drain_packets(sess: &mut Session<'_>, rbuf: &mut Vec<u8>, now: Instant) -> Result<(), String> {
    let mut pos = 0;
    loop {
        let neg = sess.wire.neg;
        let hl = neg.header_len();
        let Some((ptype, len, id)) = decode_header(&rbuf[pos..], neg.ids64()) else {
            break;
        };
        let len = len as usize;
        if len > MAX_PACKET_PAYLOAD {
            return Err(format!(
                "usbredir packet type {ptype} too large ({len} bytes)"
            ));
        }
        if rbuf.len() - pos < hl + len {
            break;
        }
        let start = pos + hl;
        sess.handle_packet(ptype, id, &rbuf[start..start + len], now)?;
        pos = start + len;
    }
    rbuf.drain(..pos);
    Ok(())
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => sleep_until(d).await,
        None => std::future::pending().await,
    }
}

async fn input_notified(input: &Option<Arc<UsbRedirInput>>) {
    let Some(input) = input else {
        return std::future::pending().await;
    };
    tokio::select! {
        () = input.shared.keyboard_notify.notified() => {}
        () = input.shared.tablet_notify.notified() => {}
        () = input.shared.relative_notify.notified() => {}
    }
}

/// Drives one connected `usbredir` stream until clean shutdown (`Ok`) or peer/protocol error.
///
/// # Errors
///
/// Returns an error if the stream closes unexpectedly, times out waiting for `hello`, or receives
/// malformed/oversized frames.
pub async fn run_session<S>(
    stream: S,
    rt: &DeviceRuntime,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let mut sess = Session::new(rt, Instant::now());
    let input = rt.input.clone();
    let mut rbuf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut deadline: Option<Instant> = Some(sess.hello_deadline);

    loop {
        if !sess.wire.buf.is_empty() {
            wr.write_all(&sess.wire.buf)
                .await
                .map_err(|e| format!("usbredir write: {e}"))?;
            sess.wire.buf.clear();
        }
        tokio::select! {
            r = rd.read(&mut chunk) => {
                let n = r.map_err(|e| format!("usbredir read: {e}"))?;
                if n == 0 {
                    return Err("QEMU closed the usbredir stream".to_owned());
                }
                rbuf.extend_from_slice(&chunk[..n]);
                drain_packets(&mut sess, &mut rbuf, Instant::now())?;
            }
            () = input_notified(&input) => {}
            () = sleep_until_opt(deadline) => {}
            r = shutdown.changed() => {
                if r.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        let now = Instant::now();
        if !sess.hello_done && now >= sess.hello_deadline {
            return Err("timed out waiting for usbredir hello from QEMU".to_owned());
        }
        deadline = sess.service(now);
    }

    if !sess.hello_done {
        return Ok(());
    }
    sess.wire.packet(PKT_DEVICE_DISCONNECT, 0, &[], &[]);
    wr.write_all(&sess.wire.buf)
        .await
        .map_err(|e| format!("usbredir write: {e}"))?;
    sess.wire.buf.clear();
    if sess.wire.neg.both(CAP_DEVICE_DISCONNECT_ACK) {
        let wait_ack = async {
            while !sess.disconnect_acked {
                let n = rd.read(&mut chunk).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                rbuf.extend_from_slice(&chunk[..n]);
                drain_packets(&mut sess, &mut rbuf, Instant::now())?;
            }
            Ok::<(), String>(())
        };
        let _ = timeout(DISCONNECT_ACK_TIMEOUT, wait_ack).await;
    }
    let _ = wr.shutdown().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Selkies SKWC shared-memory & raw MJPEG webcam feeder
// ---------------------------------------------------------------------------

/// Selkies `v4l2-interposer` shared-memory webcam protocol magic (`'SKWC'` little-endian).
const SKWC_MAGIC: u32 = 0x434B_5753;
const SKWC_CONFIG_SIZE: usize = 64;
const SKWC_HEADER_SIZE: usize = 64;
const SKWC_CTRL_MIN_SIZE: usize = 24;
const SKWC_MAX_SLOTS: u32 = 64;
const SKWC_SEQLOCK_RETRIES: usize = 4;
const MJPEG_SOURCE_RETRY_INITIAL: Duration = Duration::from_millis(250);
const MJPEG_SOURCE_RETRY_MAX: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SkwcWebcamConfig {
    width: u32,
    height: u32,
    fourcc: u32,
    n_slots: u32,
    slot_size: u32,
    data_offset: u32,
    ctrl_offset: u32,
    ctrl_stride: u32,
}

impl SkwcWebcamConfig {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < SKWC_CONFIG_SIZE {
            return Err(format!("short SKWC config: {} bytes", bytes.len()));
        }
        let u32_at = |off: usize| -> u32 {
            u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
        };
        let magic = u32_at(0);
        if magic != SKWC_MAGIC {
            return Err(format!("unexpected SKWC magic {magic:#x}"));
        }
        let version = u32_at(4);
        if version != 1 {
            return Err(format!("unsupported SKWC version {version}"));
        }
        let width = u32_at(8);
        let height = u32_at(12);
        let fourcc = u32_at(16);
        const FOURCC_MJPG: u32 = u32::from_le_bytes(*b"MJPG");
        const FOURCC_JPEG: u32 = u32::from_le_bytes(*b"JPEG");
        if fourcc != FOURCC_MJPG && fourcc != FOURCC_JPEG {
            let tag = fourcc.to_le_bytes();
            return Err(format!(
                "unsupported SKWC pixel format {:?} ({fourcc:#x}); set SELKIES_WEBCAM_PIXEL_FORMAT=MJPEG",
                String::from_utf8_lossy(&tag)
            ));
        }
        let n_slots = u32_at(28);
        let slot_size = u32_at(32);
        let data_offset = u32_at(36);
        let ctrl_offset = u32_at(40);
        let ctrl_stride = u32_at(44);

        if n_slots == 0 || n_slots > SKWC_MAX_SLOTS {
            return Err(format!("invalid SKWC n_slots={n_slots}"));
        }
        if slot_size == 0 || (slot_size as usize) > MAX_MJPEG_FRAME_BYTES {
            return Err(format!("invalid SKWC slot_size={slot_size}"));
        }
        if (ctrl_stride as usize) < SKWC_CTRL_MIN_SIZE {
            return Err(format!("invalid SKWC ctrl_stride={ctrl_stride}"));
        }
        let _ = u64::from(ctrl_offset)
            .checked_add(u64::from(n_slots).saturating_mul(u64::from(ctrl_stride)))
            .ok_or_else(|| "SKWC ctrl table offset overflow".to_owned())?;
        let _ = u64::from(data_offset)
            .checked_add(u64::from(n_slots).saturating_mul(u64::from(slot_size)))
            .ok_or_else(|| "SKWC data region offset overflow".to_owned())?;

        Ok(Self {
            width,
            height,
            fourcc,
            n_slots,
            slot_size,
            data_offset,
            ctrl_offset,
            ctrl_stride,
        })
    }
}

fn read_skwc_latest_frame(
    file: &std::fs::File,
    cfg: &SkwcWebcamConfig,
    last_frame_seq: &mut u64,
    scratch: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, String> {
    let mut hdr = [0u8; SKWC_HEADER_SIZE];
    let mut ctrl1 = [0u8; SKWC_CTRL_MIN_SIZE];
    let mut ctrl2 = [0u8; 4];

    for _ in 0..SKWC_SEQLOCK_RETRIES {
        file.read_exact_at(&mut hdr, 0)
            .map_err(|err| format!("SKWC header read_at: {err}"))?;
        let latest_slot = u32::from_le_bytes([hdr[48], hdr[49], hdr[50], hdr[51]]);
        let latest_frame_seq = u64::from_le_bytes([
            hdr[56], hdr[57], hdr[58], hdr[59], hdr[60], hdr[61], hdr[62], hdr[63],
        ]);
        if latest_slot >= cfg.n_slots
            || (latest_frame_seq != 0 && latest_frame_seq == *last_frame_seq)
        {
            return Ok(None);
        }

        let ctrl_pos =
            u64::from(cfg.ctrl_offset) + u64::from(latest_slot) * u64::from(cfg.ctrl_stride);
        let data_pos =
            u64::from(cfg.data_offset) + u64::from(latest_slot) * u64::from(cfg.slot_size);
        file.read_exact_at(&mut ctrl1, ctrl_pos)
            .map_err(|err| format!("SKWC ctrl read_at: {err}"))?;
        let seq1 = u32::from_le_bytes([ctrl1[0], ctrl1[1], ctrl1[2], ctrl1[3]]);
        if seq1 & 1 != 0 {
            std::thread::yield_now();
            continue;
        }
        let bytesused = u32::from_le_bytes([ctrl1[4], ctrl1[5], ctrl1[6], ctrl1[7]]);
        let frame_seq = u64::from_le_bytes([
            ctrl1[8], ctrl1[9], ctrl1[10], ctrl1[11], ctrl1[12], ctrl1[13], ctrl1[14], ctrl1[15],
        ]);
        if latest_frame_seq != 0 && frame_seq != 0 && frame_seq != latest_frame_seq {
            std::thread::yield_now();
            continue;
        }
        if bytesused == 0
            || bytesused > cfg.slot_size
            || (bytesused as usize) > MAX_MJPEG_FRAME_BYTES
        {
            return Ok(None);
        }
        if frame_seq != 0 && frame_seq == *last_frame_seq {
            return Ok(None);
        }
        scratch.resize(bytesused as usize, 0);
        file.read_exact_at(scratch, data_pos)
            .map_err(|err| format!("SKWC frame read_at: {err}"))?;
        file.read_exact_at(&mut ctrl2, ctrl_pos)
            .map_err(|err| format!("SKWC ctrl verify read_at: {err}"))?;
        let seq2 = u32::from_le_bytes(ctrl2);
        if seq1 == seq2 {
            *last_frame_seq = if frame_seq != 0 {
                frame_seq
            } else {
                latest_frame_seq
            };
            return Ok(Some(scratch.clone()));
        }
        std::thread::yield_now();
    }
    Ok(None)
}

async fn recv_unix_with_fds(
    stream: &UnixStream,
    buf: &mut [u8],
) -> std::io::Result<(usize, Vec<OwnedFd>)> {
    let mut cmsg_space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
    loop {
        stream.readable().await?;
        let res = stream.try_io(Interest::READABLE, || {
            let mut iov = [IoSliceMut::new(buf)];
            let mut anc = RecvAncillaryBuffer::new(&mut cmsg_space);
            #[cfg(target_os = "linux")]
            let flags = RecvFlags::CMSG_CLOEXEC;
            #[cfg(not(target_os = "linux"))]
            let flags = RecvFlags::empty();
            let msg =
                recvmsg(stream.as_fd(), &mut iov, &mut anc, flags).map_err(std::io::Error::from)?;
            let mut fds = Vec::new();
            for c in anc.drain() {
                if let RecvAncillaryMessage::ScmRights(iter) = c {
                    fds.extend(iter);
                }
            }
            Ok((msg.bytes, fds))
        });
        match res {
            Ok(v) => return Ok(v),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }
}

async fn feed_mjpeg_stream<R>(
    mut reader: R,
    mut parser: MjpegStreamParser,
    handle: &UsbRedirWebcamHandle,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
{
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = tokio::select! {
            result = reader.read(&mut chunk) => {
                result.map_err(|err| format!("MJPEG source read: {err}"))?
            }
            _ = shutdown.changed() => return Ok(()),
        };
        if n == 0 {
            return Ok(());
        }
        for frame in parser.push(&chunk[..n]) {
            handle.push_mjpeg_frame(frame);
        }
    }
}

async fn feed_unix_webcam_socket(
    mut stream: UnixStream,
    handle: &UsbRedirWebcamHandle,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let mut initial = vec![0u8; 64 * 1024];
    let mut n = 0usize;
    let mut shm_fd: Option<OwnedFd> = None;
    loop {
        let (got, fds) = tokio::select! {
            res = recv_unix_with_fds(&stream, &mut initial[n..]) => {
                res.map_err(|err| format!("webcam socket initial read: {err}"))?
            }
            _ = shutdown.changed() => return Ok(()),
        };
        if shm_fd.is_none() {
            shm_fd = fds.into_iter().next();
        }
        if got == 0 {
            if n == 0 {
                return Ok(());
            }
            break;
        }
        n += got;
        let maybe_skwc = n < 4
            || u32::from_le_bytes([initial[0], initial[1], initial[2], initial[3]]) == SKWC_MAGIC;
        if !maybe_skwc || n >= SKWC_CONFIG_SIZE {
            break;
        }
    }

    if n >= SKWC_CONFIG_SIZE
        && let Some(fd) = shm_fd
        && u32::from_le_bytes([initial[0], initial[1], initial[2], initial[3]]) == SKWC_MAGIC
    {
        let cfg = SkwcWebcamConfig::parse(&initial[..SKWC_CONFIG_SIZE])?;
        let shm_file = std::fs::File::from(fd);
        info!(
            target: "usbredir",
            "Selkies SKWC webcam shared memory attached: {}x{}, fourcc={:#x}, slots={}",
            cfg.width,
            cfg.height,
            cfg.fourcc,
            cfg.n_slots
        );
        let mut last_frame_seq = 0u64;
        let mut scratch = Vec::new();
        if n > SKWC_CONFIG_SIZE
            && let Some(frame) =
                read_skwc_latest_frame(&shm_file, &cfg, &mut last_frame_seq, &mut scratch)?
        {
            handle.push_mjpeg_frame(frame);
        }
        let mut doorbell = [0u8; 64];
        loop {
            let k = tokio::select! {
                res = stream.read(&mut doorbell) => {
                    res.map_err(|err| format!("SKWC doorbell read: {err}"))?
                }
                _ = shutdown.changed() => return Ok(()),
            };
            if k == 0 {
                return Ok(());
            }
            if let Some(frame) =
                read_skwc_latest_frame(&shm_file, &cfg, &mut last_frame_seq, &mut scratch)?
            {
                handle.push_mjpeg_frame(frame);
            }
        }
    }

    let mut parser = MjpegStreamParser::new();
    for frame in parser.push(&initial[..n]) {
        handle.push_mjpeg_frame(frame);
    }
    feed_mjpeg_stream(stream, parser, handle, shutdown).await
}

async fn feed_mjpeg_file(
    path: PathBuf,
    handle: UsbRedirWebcamHandle,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        use std::io::Read as _;
        let mut file = std::fs::File::open(&path)
            .map_err(|err| format!("open MJPEG source {}: {err}", path.display()))?;
        let mut parser = MjpegStreamParser::new();
        let mut chunk = [0u8; 64 * 1024];
        while !*shutdown.borrow() {
            let n = file
                .read(&mut chunk)
                .map_err(|err| format!("read MJPEG source {}: {err}", path.display()))?;
            if n == 0 {
                break;
            }
            for frame in parser.push(&chunk[..n]) {
                handle.push_mjpeg_frame(frame);
            }
        }
        Ok(())
    })
    .await
    .map_err(|err| format!("MJPEG file feeder task failed: {err}"))?
}

/// Reads live webcam frames from a Selkies `SKWC` (`SCM_RIGHTS` `memfd` + doorbell) Unix socket or
/// raw MJPEG socket/file until `shutdown`, reconnecting with bounded backoff on disconnect.
pub async fn run_webcam_mjpeg_feeder(
    path: PathBuf,
    handle: UsbRedirWebcamHandle,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = MJPEG_SOURCE_RETRY_INITIAL;
    let mut waiting_logged = false;
    while !*shutdown.borrow() {
        let is_socket = match std::fs::metadata(&path) {
            Ok(meta) => Ok(meta.file_type().is_socket()),
            Err(err) => Err(err),
        };
        match is_socket {
            Ok(true) => {
                let connected = tokio::select! {
                    res = UnixStream::connect(&path) => res,
                    _ = shutdown.changed() => return,
                };
                match connected {
                    Ok(stream) => {
                        waiting_logged = false;
                        info!(
                            target: "usbredir",
                            "usbredir webcam source connected: {}",
                            path.display()
                        );
                        let started = Instant::now();
                        if let Err(err) =
                            feed_unix_webcam_socket(stream, &handle, &mut shutdown).await
                        {
                            debug!(
                                target: "usbredir",
                                "usbredir webcam source {} disconnected: {err}",
                                path.display()
                            );
                        }
                        if *shutdown.borrow() {
                            return;
                        }
                        if started.elapsed() > Duration::from_secs(10) {
                            backoff = MJPEG_SOURCE_RETRY_INITIAL;
                        }
                    }
                    Err(err) => {
                        if !waiting_logged {
                            info!(
                                target: "usbredir",
                                "waiting for usbredir webcam socket {}: {err}",
                                path.display()
                            );
                            waiting_logged = true;
                        }
                    }
                }
            }
            Ok(false) => {
                waiting_logged = false;
                let started = Instant::now();
                if let Err(err) =
                    feed_mjpeg_file(path.clone(), handle.clone(), shutdown.clone()).await
                {
                    debug!(
                        target: "usbredir",
                        "usbredir MJPEG file {} ended: {err}",
                        path.display()
                    );
                }
                if *shutdown.borrow() {
                    return;
                }
                if started.elapsed() > Duration::from_secs(10) {
                    backoff = MJPEG_SOURCE_RETRY_INITIAL;
                }
            }
            Err(err) => {
                if !waiting_logged {
                    info!(
                        target: "usbredir",
                        "waiting for usbredir webcam source {}: {err}",
                        path.display()
                    );
                    waiting_logged = true;
                }
            }
        }
        tokio::select! {
            () = sleep(backoff) => {}
            _ = shutdown.changed() => return,
        }
        backoff = (backoff * 2).min(MJPEG_SOURCE_RETRY_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn hello_roundtrip_and_header_width_switch() {
        let pkt = encode_hello("selkies-test", HOST_CAPS);
        let (ptype, len, id) = decode_header(&pkt, false).unwrap();
        assert_eq!(ptype, PKT_HELLO);
        assert_eq!(len, 68);
        assert_eq!(id, 0);
        let (ver, caps) = parse_hello(&pkt[HEADER32_LEN..]).unwrap();
        assert_eq!(ver, "selkies-test");
        assert_eq!(caps, HOST_CAPS);

        let mut buf = Vec::new();
        push_header(&mut buf, PKT_BULK_PACKET, 512, 0x0102_0304_0506_0708, true);
        let (ptype, len, id) = decode_header(&buf, true).unwrap();
        assert_eq!(ptype, PKT_BULK_PACKET);
        assert_eq!(len, 512);
        assert_eq!(id, 0x0102_0304_0506_0708);
    }

    #[test]
    fn descriptors_use_generic_ids_and_valid_lengths() {
        let hid = DeviceModel::for_device(UsbRedirDevice::HidComposite);
        assert_eq!(hid.vendor_id, 0x1d6b);
        assert_eq!(hid.product_id, 0x0104);
        assert_eq!(hid.interfaces.len(), 3);
        assert_eq!(hid.endpoints.len(), 3);
        assert_eq!(
            usize::from(le16(&hid.config_descriptor, 2)),
            hid.config_descriptor.len()
        );
        assert_eq!(hid.poll_interval(0x81), Duration::from_millis(1));
        assert_eq!(hid.poll_interval(0x82), Duration::from_millis(1));
        assert_eq!(hid.poll_interval(0x83), Duration::from_millis(1));

        let cam = DeviceModel::for_device(UsbRedirDevice::Webcam);
        assert_eq!(cam.vendor_id, 0x1d6b);
        assert_eq!(cam.product_id, 0x0102);
        assert_eq!(cam.interfaces.len(), 2);
        assert_eq!(cam.endpoints.len(), 1);
        assert_eq!(
            usize::from(le16(&cam.config_descriptor, 2)),
            cam.config_descriptor.len()
        );
        assert_eq!(cam.device_descriptor[4..7], [0xEF, 0x02, 0x01]);
    }

    #[test]
    fn evdev_hid_keyboard_tablet_and_mouse_reports() {
        assert_eq!(evdev_to_hid_usage(30), Some(0x04)); // KEY_A
        assert_eq!(evdev_to_hid_usage(29), Some(0xE0)); // KEY_LEFTCTRL
        assert_eq!(evdev_to_hid_usage(28), Some(0x28)); // KEY_ENTER

        let mut kb = KeyboardState::default();
        assert!(kb.apply_usage(0xE0, true));
        assert!(kb.apply_usage(0x04, true));
        assert_eq!(kb.report(), [0x01, 0x00, 0x04, 0, 0, 0, 0, 0]);
        assert!(kb.release_all());
        assert_eq!(kb.report(), [0; 8]);

        assert_eq!(scale_to_hid_abs(0, 1920), 0);
        assert_eq!(scale_to_hid_abs(1919, 1920), 0x7FFF);

        let mut tab = TabletState::default();
        assert!(tab.set_abs(1000, 2000));
        assert!(tab.set_button(1, true));
        let click = tab.take_report().unwrap();
        assert_eq!(click[0], 1);
        assert_eq!(le16(&click, 1), 1000);
        assert_eq!(le16(&click, 3), 2000);

        let mut rel = RelativeMouseState::default();
        assert!(rel.add_delta(40_000, -10));
        let r1 = rel.take_report(false).unwrap();
        assert_eq!(i16::from_le_bytes([r1[1], r1[2]]), 32_767);
        assert_eq!(i16::from_le_bytes([r1[3], r1[4]]), -10);
        let r2 = rel.take_report(false).unwrap();
        assert_eq!(i16::from_le_bytes([r2[1], r2[2]]), 7_233);
        assert_eq!(i16::from_le_bytes([r2[3], r2[4]]), 0);
    }

    #[test]
    fn uvc_probe_jpeg_parser_payload_framing_and_skwc_reader() {
        let probe = UvcProbe::for_frame(2);
        assert_eq!(probe.resolution(), (1280, 720));
        let wire = probe.encode_for_len(UVC_PROBE_LEN_1_1);
        assert_eq!(wire.len(), 34);
        let decoded = decode_uvc_set_cur(&wire).unwrap();
        assert_eq!(decoded.resolution(), (1280, 720));

        let jpeg = placeholder_mjpeg(640, 480);
        assert_eq!(parse_jpeg_dimensions(&jpeg), Some((640, 480)));

        let payloads = frame_to_uvc_payloads(&jpeg, true, 1234, 7, 128);
        assert!(!payloads.is_empty());
        assert_eq!(payloads[0][0], 12);
        assert_eq!(payloads[0][1] & 0x01, 0x01); // FID set
        assert_eq!(payloads.last().unwrap()[1] & 0x02, 0x02); // EOF on last

        let mut parser = MjpegStreamParser::new();
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0x00, 0x11]);
        stream.extend_from_slice(&jpeg);
        stream.extend_from_slice(&jpeg);
        let extracted = parser.push(&stream);
        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0], jpeg);

        // Build a synthetic SKWC memfd-like temp file and read a frame via seqlock.
        let mut cfg_bytes = [0u8; SKWC_CONFIG_SIZE];
        cfg_bytes[0..4].copy_from_slice(&SKWC_MAGIC.to_le_bytes());
        cfg_bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        cfg_bytes[8..12].copy_from_slice(&640u32.to_le_bytes());
        cfg_bytes[12..16].copy_from_slice(&480u32.to_le_bytes());
        cfg_bytes[16..20].copy_from_slice(b"MJPG");
        cfg_bytes[28..32].copy_from_slice(&2u32.to_le_bytes()); // n_slots
        cfg_bytes[32..36].copy_from_slice(&4096u32.to_le_bytes()); // slot_size
        cfg_bytes[36..40].copy_from_slice(&128u32.to_le_bytes()); // data_offset
        cfg_bytes[40..44].copy_from_slice(&64u32.to_le_bytes()); // ctrl_offset
        cfg_bytes[44..48].copy_from_slice(&32u32.to_le_bytes()); // ctrl_stride
        let cfg = SkwcWebcamConfig::parse(&cfg_bytes).unwrap();

        let mut tmp = tempfile::tempfile().unwrap();
        let mut shm = vec![0u8; 128 + 2 * 4096];
        shm[48..52].copy_from_slice(&1u32.to_le_bytes()); // latest_slot = 1
        shm[56..64].copy_from_slice(&42u64.to_le_bytes()); // latest_frame_seq = 42
        let ctrl1 = 64 + 32;
        shm[ctrl1..ctrl1 + 4].copy_from_slice(&2u32.to_le_bytes()); // even seq
        shm[ctrl1 + 4..ctrl1 + 8].copy_from_slice(&(jpeg.len() as u32).to_le_bytes());
        shm[ctrl1 + 8..ctrl1 + 16].copy_from_slice(&42u64.to_le_bytes());
        let data1 = 128 + 4096;
        shm[data1..data1 + jpeg.len()].copy_from_slice(&jpeg);
        tmp.write_all(&shm).unwrap();

        let mut last_seq = 0u64;
        let mut scratch = Vec::new();
        let got = read_skwc_latest_frame(&tmp, &cfg, &mut last_seq, &mut scratch)
            .unwrap()
            .unwrap();
        assert_eq!(got, jpeg);
        assert_eq!(last_seq, 42);
        // Same seq does not re-read.
        assert!(
            read_skwc_latest_frame(&tmp, &cfg, &mut last_seq, &mut scratch)
                .unwrap()
                .is_none()
        );
    }

    async fn read_packet<R: AsyncRead + Unpin>(rd: &mut R, ids64: bool) -> (u32, u64, Vec<u8>) {
        let hl = if ids64 { HEADER64_LEN } else { HEADER32_LEN };
        let mut hdr = vec![0u8; hl];
        rd.read_exact(&mut hdr).await.unwrap();
        let (ptype, len, id) = decode_header(&hdr, ids64).unwrap();
        let mut body = vec![0u8; len as usize];
        rd.read_exact(&mut body).await.unwrap();
        (ptype, id, body)
    }

    #[tokio::test]
    async fn hid_session_connects_delivers_reports_and_disconnects() {
        let (dev_stream, mut host_stream) = tokio::io::duplex(64 * 1024);
        let input = UsbRedirInput::new();
        let rt = DeviceRuntime::for_hid(Arc::clone(&input));
        let (stop_tx, mut stop_rx) = watch::channel(false);

        let task = tokio::spawn(async move { run_session(dev_stream, &rt, &mut stop_rx).await });

        // Read device hello (32-bit header) and reply with QEMU hello.
        let (ptype, _, payload) = read_packet(&mut host_stream, false).await;
        assert_eq!(ptype, PKT_HELLO);
        assert!(parse_hello(&payload).is_some());
        host_stream
            .write_all(&encode_hello("qemu-mock", HOST_CAPS))
            .await
            .unwrap();

        // After hello, 64-bit IDs are negotiated: expect interface_info, ep_info, device_connect.
        let (p1, _, _) = read_packet(&mut host_stream, true).await;
        let (p2, _, _) = read_packet(&mut host_stream, true).await;
        let (p3, _, conn) = read_packet(&mut host_stream, true).await;
        assert_eq!(
            (p1, p2, p3),
            (PKT_INTERFACE_INFO, PKT_EP_INFO, PKT_DEVICE_CONNECT)
        );
        assert_eq!(le16(&conn, 4), GENERIC_VENDOR_ID);
        assert_eq!(le16(&conn, 6), HID_COMPOSITE_PRODUCT_ID);

        // Configure and start interrupt receiving on keyboard EP 0x81.
        let mut tx = Vec::new();
        push_header(&mut tx, PKT_SET_CONFIGURATION, 1, 10, true);
        tx.push(1);
        push_header(&mut tx, PKT_START_INTERRUPT_RECEIVING, 1, 11, true);
        tx.push(0x81);
        host_stream.write_all(&tx).await.unwrap();

        let (st1, _, b1) = read_packet(&mut host_stream, true).await;
        let (st2, _, b2) = read_packet(&mut host_stream, true).await;
        assert_eq!(st1, PKT_CONFIGURATION_STATUS);
        assert_eq!(b1, [STATUS_SUCCESS, 1]);
        assert_eq!(st2, PKT_INTERRUPT_RECEIVING_STATUS);
        assert_eq!(b2, [STATUS_SUCCESS, 0x81]);
        assert!(input.is_keyboard_ready());

        // Inject KEY_A press and verify 8-byte boot keyboard report arrives on EP 0x81.
        assert!(input.send_key(30, true));
        let (pkt, _, body) = read_packet(&mut host_stream, true).await;
        assert_eq!(pkt, PKT_INTERRUPT_PACKET);
        assert_eq!(body[0], 0x81);
        assert_eq!(body[1], STATUS_SUCCESS);
        assert_eq!(&body[4..], &[0x00, 0x00, 0x04, 0, 0, 0, 0, 0]);

        // Graceful shutdown sends device_disconnect and waits for ack.
        let _ = stop_tx.send(true);
        let (disc, _, _) = read_packet(&mut host_stream, true).await;
        assert_eq!(disc, PKT_DEVICE_DISCONNECT);
        let mut ack = Vec::new();
        push_header(&mut ack, PKT_DEVICE_DISCONNECT_ACK, 0, 0, true);
        host_stream.write_all(&ack).await.unwrap();

        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn webcam_session_negotiates_uvc_and_streams_mjpeg_bulk_payload() {
        let (dev_stream, mut host_stream) = tokio::io::duplex(64 * 1024);
        let webcam = UsbRedirWebcamHandle::new();
        let rt = DeviceRuntime::for_webcam(&webcam);
        let (stop_tx, mut stop_rx) = watch::channel(false);

        let task = tokio::spawn(async move { run_session(dev_stream, &rt, &mut stop_rx).await });

        let _ = read_packet(&mut host_stream, false).await;
        host_stream
            .write_all(&encode_hello("qemu-mock", HOST_CAPS))
            .await
            .unwrap();
        let _ = read_packet(&mut host_stream, true).await;
        let _ = read_packet(&mut host_stream, true).await;
        let (_, _, conn) = read_packet(&mut host_stream, true).await;
        assert_eq!(le16(&conn, 4), GENERIC_VENDOR_ID);
        assert_eq!(le16(&conn, 6), WEBCAM_PRODUCT_ID);

        // Commit 640x480 via VS_COMMIT_CONTROL SET_CUR (bmRequestType=0x21, bRequest=0x01, wValue=0x0200, wIndex=1).
        let commit_data = UvcProbe::for_frame(1).encode_for_len(UVC_PROBE_LEN_1_1);
        let mut ctrl = Vec::new();
        push_header(
            &mut ctrl,
            PKT_CONTROL_PACKET,
            (CONTROL_HEADER_LEN + commit_data.len()) as u32,
            20,
            true,
        );
        let len_le = (commit_data.len() as u16).to_le_bytes();
        ctrl.extend_from_slice(&[
            0x00, 0x01, 0x21, 0x00, 0x00, 0x02, 0x01, 0x00, len_le[0], len_le[1],
        ]);
        ctrl.extend_from_slice(&commit_data);
        host_stream.write_all(&ctrl).await.unwrap();

        let (cpkt, cid, cbody) = read_packet(&mut host_stream, true).await;
        assert_eq!(cpkt, PKT_CONTROL_PACKET);
        assert_eq!(cid, 20);
        assert_eq!(cbody[3], STATUS_SUCCESS);
        assert!(webcam.is_streaming());
        assert_eq!(webcam.negotiated_resolution(), Some((640, 480)));

        // Issue a bulk IN request on EP 0x81 and verify a valid UVC payload with SOI..EOI arrives.
        let mut bulk = Vec::new();
        push_header(&mut bulk, PKT_BULK_PACKET, 10, 21, true);
        let req_len = 16_384u32;
        bulk.extend_from_slice(&[
            0x81,
            0x00,
            (req_len as u16).to_le_bytes()[0],
            (req_len as u16).to_le_bytes()[1],
            0,
            0,
            0,
            0,
            ((req_len >> 16) as u16).to_le_bytes()[0],
            ((req_len >> 16) as u16).to_le_bytes()[1],
        ]);
        host_stream.write_all(&bulk).await.unwrap();

        let (bpkt, bid, bbody) = read_packet(&mut host_stream, true).await;
        assert_eq!(bpkt, PKT_BULK_PACKET);
        assert_eq!(bid, 21);
        assert_eq!(bbody[0], 0x81);
        assert_eq!(bbody[1], STATUS_SUCCESS);
        let payload = &bbody[10..];
        assert!(payload.len() > 14);
        assert_eq!(payload[0], 12); // UVC header len
        assert_eq!(payload[1] & 0x02, 0x02); // EOF set
        assert_eq!(&payload[12..14], &[0xFF, 0xD8]); // JPEG SOI

        let _ = stop_tx.send(true);
        let _ = read_packet(&mut host_stream, true).await;
        let mut ack = Vec::new();
        push_header(&mut ack, PKT_DEVICE_DISCONNECT_ACK, 0, 0, true);
        host_stream.write_all(&ack).await.unwrap();
        task.await.unwrap().unwrap();
    }
}
