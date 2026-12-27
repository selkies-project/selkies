// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The browser's camera as a USB camera of the guest.
//!
//! QEMU's `usb-redir` device takes a USB device from whoever speaks the usbredir protocol on its
//! character device. This is one: a high-speed USB Video Class 1.1 camera that delivers MJPEG
//! over a bulk endpoint, in the one size and rate the Selkies webcam has, so guests drive it with
//! the class driver they bring. It is plugged in while the webcam socket is there, and reads the
//! webcam only while the guest streams.
//!
//! QEMU ends the virtual machine over a packet of the wrong length, so both sides' capabilities,
//! which decide the lengths, are fixed: a QEMU without [`CAPABILITIES`] is refused.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;

use log::{debug, info};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::webcam::{Format, Webcam};

const HELLO: u32 = 0;
const DEVICE_CONNECT: u32 = 1;
const RESET: u32 = 3;
const INTERFACE_INFO: u32 = 4;
const EP_INFO: u32 = 5;
const SET_CONFIGURATION: u32 = 6;
const GET_CONFIGURATION: u32 = 7;
const CONFIGURATION_STATUS: u32 = 8;
const SET_ALT_SETTING: u32 = 9;
const GET_ALT_SETTING: u32 = 10;
const ALT_SETTING_STATUS: u32 = 11;
const CANCEL_DATA_PACKET: u32 = 21;
const CONTROL_PACKET: u32 = 100;
const BULK_PACKET: u32 = 101;

/// Device version in `DEVICE_CONNECT`, packet sizes in `EP_INFO`, 64-bit ids, and 32-bit bulk
/// lengths: bits 1, 4, 5, and 6. QEMU asks for the last three on an xHCI controller.
const CAPABILITIES: u32 = 1 << 1 | 1 << 4 | 1 << 5 | 1 << 6;

const SUCCESS: u8 = 0;
const CANCELLED: u8 = 1;
const STALL: u8 = 4;

const HELLO_HEADER: usize = 12;
const HEADER: usize = 16;
const CONTROL_HEADER: usize = 10;
const BULK_HEADER: usize = 10;
/// The most a packet of QEMU's may hold: a control transfer's 64 KiB, or an old hello.
const MAX_PACKET: usize = 72 * 1024;
/// Transfers a guest may have waiting for a frame; Linux keeps five.
const MAX_PENDING: usize = 256;

const HIGH_SPEED: u8 = 2;
const VIDEO: u8 = 0x0E;
const CONTROL_INTERFACE: u8 = 0;
const STREAMING_INTERFACE: u8 = 1;
const BULK_IN: u8 = 0x81;
/// Vendor and product of the Linux Foundation's webcam gadget, and the device's version.
const IDENTITY: [u8; 6] = [0x6B, 0x1D, 0x02, 0x01, 0x00, 0x01];
/// Miscellaneous, with interface associations: what a device of several interfaces declares.
const DEVICE_CLASS: [u8; 3] = [0xEF, 0x02, 0x01];
/// Bytes of one payload transfer, header included.
const PAYLOAD: usize = 16 * 1024;
const PAYLOAD_HEADER: usize = 2;

const RETRY: Duration = Duration::from_secs(1);

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Offers the webcam at `socket` to the guest for as long as the future runs. `plug` hands QEMU
/// the other end of a new stream.
pub async fn run<P, F>(socket: PathBuf, mut plug: P)
where
    P: FnMut() -> F,
    F: Future<Output = Result<UnixStream, String>>,
{
    let mut told = String::new();
    loop {
        let ended = async {
            let webcam = Webcam::connect(&socket)
                .await
                .map_err(|error| format!("no webcam at {}: {error}", socket.display()))?;
            let stream = plug().await?;
            let Format { width, height, .. } = webcam.format();
            info!(target: "usbredir", "the guest has a {width}x{height} camera");
            Err::<(), _>(session(stream, webcam).await)
        }
        .await;
        if let Err(reason) = ended
            && reason != told
        {
            info!(target: "usbredir", "{reason}");
            told = reason;
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// Serves one plugged-in camera, and returns why it ended. The guest is answered whatever the
/// webcam's server does, since it waits seconds for each request that is left open.
async fn session(mut stream: UnixStream, webcam: Webcam) -> String {
    let mut camera = Camera::new(webcam.format());
    let mut webcam = Some(webcam);
    // The webcam while it is let go of.
    let mut stopping = None;
    let mut input = Vec::new();
    let mut reading = false;
    let ended: std::io::Result<()> = async {
        loop {
            stream.write_all(&camera.output).await?;
            camera.output.clear();
            if camera.streaming != reading
                && let Some(mut open) = webcam.take()
            {
                reading = camera.streaming;
                debug!(target: "usbredir", "the guest reads the camera: {reading}");
                if reading {
                    open.start()?;
                    webcam = Some(open);
                } else {
                    stopping = Some(Box::pin(open.stop()));
                }
            }
            tokio::select! {
                read = stream.read_buf(&mut input) => {
                    if read? == 0 {
                        return Err(std::io::Error::other("QEMU closed the stream"));
                    }
                    let used = camera.receive(&input).map_err(std::io::Error::other)?;
                    input.drain(..used);
                }
                stopped = async { stopping.as_mut().expect("it is let go of").await },
                    if stopping.is_some() =>
                {
                    stopping = None;
                    webcam = Some(stopped?);
                }
                // Without a doorbell while nobody reads, but it notices the server's end.
                frame = async { webcam.as_mut().expect("it is open").frame().await },
                    if webcam.is_some() => camera.show(frame?),
            }
        }
    }
    .await;
    match ended {
        Ok(()) => unreachable!("the loop ends with an error"),
        Err(error) => format!("the guest's camera is unplugged: {error}"),
    }
}

/// The answer to a control request.
enum Reply {
    Data(Vec<u8>),
    Done,
    Stall,
}

/// The device's end of the protocol, apart from its stream: bytes in, bytes out.
struct Camera {
    format: Format,
    output: Vec<u8>,
    greeted: bool,
    configuration: u8,
    /// Whether the guest reads pictures.
    streaming: bool,
    /// Bulk transfers waiting for data, by id and length.
    pending: VecDeque<(u64, usize)>,
    /// The newest picture, once the one being sent is out.
    next: Option<Vec<u8>>,
    picture: Vec<u8>,
    sent: usize,
    /// The payload transfer under way.
    payload: Vec<u8>,
    payload_sent: usize,
    /// Changes with every picture.
    frame_id: u8,
}

impl Camera {
    fn new(format: Format) -> Self {
        let mut camera = Self {
            format,
            output: Vec::new(),
            greeted: false,
            configuration: 0,
            streaming: false,
            pending: VecDeque::new(),
            next: None,
            picture: Vec::new(),
            sent: 0,
            payload: Vec::new(),
            payload_sent: 0,
            frame_id: 0,
        };
        let mut hello = [0; 68];
        hello[..7].copy_from_slice(b"selkies");
        hello[64..].copy_from_slice(&CAPABILITIES.to_le_bytes());
        camera.output.extend(HELLO.to_le_bytes());
        camera.output.extend(68_u32.to_le_bytes());
        camera.output.extend([0; 4]);
        camera.output.extend(hello);
        camera
    }

    fn packet(&mut self, kind: u32, id: u64, header: &[u8], data: &[u8]) {
        let length = u32::try_from(header.len() + data.len()).unwrap_or(u32::MAX);
        self.output.extend(kind.to_le_bytes());
        self.output.extend(length.to_le_bytes());
        self.output.extend(id.to_le_bytes());
        self.output.extend(header);
        self.output.extend(data);
    }

    fn bulk(&mut self, id: u64, status: u8, data: &[u8]) {
        let [a, b, c, d] = u32::try_from(data.len()).unwrap_or(0).to_le_bytes();
        let header: [u8; BULK_HEADER] = [BULK_IN, status, a, b, 0, 0, 0, 0, c, d];
        self.packet(BULK_PACKET, id, &header, data);
    }

    /// Handles the whole packets at the start of `input` and returns their length.
    fn receive(&mut self, input: &[u8]) -> Result<usize, String> {
        let mut used = 0;
        loop {
            let rest = &input[used..];
            let header = if self.greeted { HEADER } else { HELLO_HEADER };
            if rest.len() < header {
                return Ok(used);
            }
            let (kind, length) = (le32(rest, 0), le32(rest, 4) as usize);
            if length > MAX_PACKET {
                return Err(format!("QEMU sent a packet of {length} bytes"));
            }
            let Some(body) = rest.get(header..header + length) else {
                return Ok(used);
            };
            if self.greeted {
                let id = u64::from(le32(rest, 8)) | u64::from(le32(rest, 12)) << 32;
                self.handle(kind, id, body);
            } else {
                let offered = body.get(64..68).map_or(0, |caps| le32(caps, 0));
                if kind != HELLO || offered & CAPABILITIES != CAPABILITIES {
                    return Err("QEMU lacks the usbredir capabilities a camera needs".to_owned());
                }
                self.greeted = true;
                self.plug_in();
            }
            used += header + length;
        }
    }

    fn plug_in(&mut self) {
        let mut interfaces = [0; 132];
        interfaces[0] = 2;
        for number in [CONTROL_INTERFACE, STREAMING_INTERFACE] {
            let at = usize::from(number);
            interfaces[4 + at] = number;
            interfaces[36 + at] = VIDEO;
            interfaces[68 + at] = number + 1;
        }
        self.packet(INTERFACE_INFO, 0, &interfaces, &[]);

        // By endpoint, those out before those in: type, interval, interface, and packet size.
        let mut endpoints = [0; 160];
        endpoints[..32].fill(0xFF);
        for (at, kind, interface, size) in [
            (0, 0, 0, 64_u16),
            (16, 0, 0, 64),
            (17, 2, STREAMING_INTERFACE, 512),
        ] {
            endpoints[at] = kind;
            endpoints[64 + at] = interface;
            endpoints[96 + at * 2..][..2].copy_from_slice(&size.to_le_bytes());
        }
        self.packet(EP_INFO, 0, &endpoints, &[]);

        let [class, subclass, protocol] = DEVICE_CLASS;
        self.packet(
            DEVICE_CONNECT,
            0,
            &[HIGH_SPEED, class, subclass, protocol],
            &IDENTITY,
        );
    }

    fn handle(&mut self, kind: u32, id: u64, body: &[u8]) {
        match (kind, body) {
            (RESET, _) => {
                self.halt();
                self.configuration = 0;
            }
            (SET_CONFIGURATION, [configuration, ..]) => {
                let status = if *configuration <= 1 {
                    self.halt();
                    self.configuration = *configuration;
                    SUCCESS
                } else {
                    STALL
                };
                self.packet(CONFIGURATION_STATUS, id, &[status, self.configuration], &[]);
            }
            (GET_CONFIGURATION, _) => {
                self.packet(
                    CONFIGURATION_STATUS,
                    id,
                    &[SUCCESS, self.configuration],
                    &[],
                );
            }
            (SET_ALT_SETTING | GET_ALT_SETTING, [interface, rest @ ..]) => {
                let alternate = if kind == SET_ALT_SETTING { rest } else { &[] };
                let known = *interface <= STREAMING_INTERFACE && matches!(alternate, [] | [0, ..]);
                if known && kind == SET_ALT_SETTING && *interface == STREAMING_INTERFACE {
                    self.halt();
                }
                let status = if known { SUCCESS } else { STALL };
                self.packet(ALT_SETTING_STATUS, id, &[status, *interface, 0], &[]);
            }
            (CANCEL_DATA_PACKET, _) => {
                if let Some(at) = self.pending.iter().position(|(pending, _)| *pending == id) {
                    self.pending.remove(at);
                    self.bulk(id, CANCELLED, &[]);
                }
            }
            (CONTROL_PACKET, _) if body.len() >= CONTROL_HEADER => self.control(id, body),
            (BULK_PACKET, _) if body.len() >= BULK_HEADER => {
                if body[0] != BULK_IN || self.pending.len() >= MAX_PENDING {
                    let mut header = [0; BULK_HEADER];
                    header[..2].copy_from_slice(&[body[0], STALL]);
                    self.packet(BULK_PACKET, id, &header, &[]);
                    return;
                }
                let length = u32::from(le16(body, 2)) | u32::from(le16(body, 8)) << 16;
                self.pending.push_back((id, length as usize));
                self.streaming = true;
                self.send();
            }
            _ => debug!(target: "usbredir", "ignoring a packet of type {kind}"),
        }
    }

    /// Ends the guest's reading, and what it still waits for.
    fn halt(&mut self) {
        while let Some((id, _)) = self.pending.pop_front() {
            self.bulk(id, CANCELLED, &[]);
        }
        self.streaming = false;
        self.next = None;
        self.picture.clear();
        self.payload.clear();
        self.sent = 0;
        self.payload_sent = 0;
    }

    /// Takes a new picture, which replaces one that has not begun.
    fn show(&mut self, picture: Vec<u8>) {
        if self.streaming {
            self.next = Some(picture);
            self.send();
        }
    }

    /// Answers waiting transfers as far as there is a picture. A transfer that ends short ends
    /// its payload; one shorter than a payload leaves the rest to the next.
    fn send(&mut self) {
        while let Some((id, length)) = self.pending.front().copied() {
            if self.payload_sent == self.payload.len() && !self.next_payload() {
                return;
            }
            self.pending.pop_front();
            let end = self.payload.len().min(self.payload_sent + length);
            let payload = std::mem::take(&mut self.payload);
            self.bulk(id, SUCCESS, &payload[self.payload_sent..end]);
            self.payload = payload;
            self.payload_sent = end;
        }
    }

    /// Puts the next piece of the picture behind a payload header, or begins the next picture.
    fn next_payload(&mut self) -> bool {
        if self.sent == self.picture.len() {
            let Some(next) = self.next.take() else {
                return false;
            };
            self.picture = next;
            self.sent = 0;
            self.frame_id ^= 1;
        }
        let end = self.picture.len().min(self.sent + PAYLOAD - PAYLOAD_HEADER);
        // End of header, and end of frame with the last piece.
        let last = u8::from(end == self.picture.len()) << 1;
        self.payload.clear();
        self.payload.extend([2, 0x80 | last | self.frame_id]);
        self.payload.extend(&self.picture[self.sent..end]);
        self.payload_sent = 0;
        self.sent = end;
        true
    }

    fn control(&mut self, id: u64, body: &[u8]) {
        let (header, data) = body.split_at(CONTROL_HEADER);
        let (request, kind) = (header[1], header[2]);
        let (value, index, length) = (le16(header, 4), le16(header, 6), le16(header, 8));
        let mut answer: [u8; CONTROL_HEADER] = [0; CONTROL_HEADER];
        answer.copy_from_slice(header);
        // The direction decides whether QEMU expects data.
        answer[0] = kind & 0x80;
        let mut sent = Vec::new();
        match self.request(kind, request, value, index, data) {
            Reply::Data(mut data) => {
                data.truncate(usize::from(length));
                sent = data;
            }
            Reply::Done => {}
            Reply::Stall => answer[3] = STALL,
        }
        if kind & 0x80 != 0 {
            let length = u16::try_from(sent.len()).unwrap_or(0);
            answer[8..].copy_from_slice(&length.to_le_bytes());
        }
        self.packet(CONTROL_PACKET, id, &answer, &sent);
    }

    /// QEMU handles the address, the configuration, and alternate settings itself.
    fn request(&mut self, kind: u8, request: u8, value: u16, index: u16, data: &[u8]) -> Reply {
        const CLEAR_FEATURE: u8 = 0x01;
        const GET_DESCRIPTOR: u8 = 0x06;
        const SET_CUR: u8 = 0x01;
        const GET_CUR: u8 = 0x81;
        const GET_MIN: u8 = 0x82;
        const GET_MAX: u8 = 0x83;
        const GET_RES: u8 = 0x84;
        const GET_LEN: u8 = 0x85;
        const GET_INFO: u8 = 0x86;
        const GET_DEF: u8 = 0x87;
        /// Selectors of the streaming interface, in the high byte of the value.
        const PROBE: u16 = 0x0100;
        const COMMIT: u16 = 0x0200;

        let streaming = u16::from(STREAMING_INTERFACE);
        match (kind, request, value) {
            (0x80, GET_DESCRIPTOR, _) => self.descriptor(value),
            // The status of the device, an interface, or an endpoint.
            (0x80..=0x82, 0, _) => Reply::Data(vec![0, 0]),
            // A bulk camera has no alternate setting to go to when the guest stops reading, so
            // the hosts clear the endpoint's halt instead.
            (0x02, CLEAR_FEATURE, 0) => {
                if index == u16::from(BULK_IN) {
                    self.halt();
                }
                Reply::Done
            }
            (0x21, SET_CUR, PROBE | COMMIT) if index == streaming && data.len() >= 26 => {
                Reply::Done
            }
            (0xA1, _, PROBE | COMMIT) if index == streaming => match request {
                GET_CUR | GET_MIN | GET_MAX | GET_DEF => Reply::Data(self.probe()),
                GET_RES => Reply::Data(vec![0; 34]),
                GET_LEN => Reply::Data(vec![34, 0]),
                GET_INFO => Reply::Data(vec![3]),
                _ => Reply::Stall,
            },
            _ => Reply::Stall,
        }
    }

    /// The one setting there is, whatever the guest proposes.
    fn probe(&self) -> Vec<u8> {
        // The hint that the interval is kept, then the first format and its first frame size.
        let mut probe = vec![1, 0, 1, 1];
        probe.extend(self.format.interval.to_le_bytes());
        probe.extend([0; 10]);
        probe.extend(self.format.frame_size.to_le_bytes());
        probe.extend((PAYLOAD as u32).to_le_bytes());
        probe.extend(CLOCK.to_le_bytes());
        // Frame id and end of frame are kept; the payload format's version.
        probe.extend([3, 1, 1, 1]);
        probe
    }

    fn descriptor(&self, value: u16) -> Reply {
        let [index, kind] = value.to_le_bytes();
        match (kind, index) {
            (1, _) => {
                let mut device = vec![18, 1, 0x00, 0x02];
                device.extend(DEVICE_CLASS);
                device.push(64);
                device.extend(IDENTITY);
                device.extend([1, 2, 0, 1]);
                Reply::Data(device)
            }
            (2, 0) => Reply::Data(configuration(self.format)),
            // Its strings are in English.
            (3, 0) => Reply::Data(vec![4, 3, 0x09, 0x04]),
            (3, 1 | 2) => {
                let text = ["Selkies", "Selkies Webcam"][usize::from(index - 1)];
                let mut string = vec![0, 3];
                string.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
                string[0] = u8::try_from(string.len()).unwrap_or(0);
                Reply::Data(string)
            }
            _ => Reply::Stall,
        }
    }
}

const CLOCK: u32 = 48_000_000;

/// The configuration with all its descriptors.
fn configuration(format: Format) -> Vec<u8> {
    const INTERFACE: u8 = 0x24;
    let interface =
        |number: u8, endpoints: u8| [9, 4, number, 0, endpoints, VIDEO, number + 1, 0, 0];
    let clock = CLOCK.to_le_bytes();

    let mut control = vec![13, INTERFACE, 1, 0x10, 0x01, 0, 0];
    control.extend(clock);
    control.extend([1, STREAMING_INTERFACE]);
    // The camera (1), a processing unit without controls (2), and the USB stream (3).
    control.extend([
        17, INTERFACE, 2, 1, 0x01, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0,
    ]);
    control.extend([12, INTERFACE, 5, 2, 1, 0, 0, 2, 0, 0, 0, 0]);
    control.extend([9, INTERFACE, 3, 3, 0x01, 0x01, 0, 2, 0]);
    let length = u16::try_from(control.len()).unwrap_or(0);
    control[5..7].copy_from_slice(&length.to_le_bytes());

    let mut streaming = vec![14, INTERFACE, 1, 1, 0, 0, BULK_IN, 0, 3, 0, 0, 0, 1, 0];
    // MJPEG with one frame size, which has one interval.
    streaming.extend([11, INTERFACE, 6, 1, 1, 0, 1, 0, 0, 0, 0]);
    let rate = u64::from(format.frame_size) * 8 * 10_000_000 / u64::from(format.interval);
    let rate = u32::try_from(rate).unwrap_or(u32::MAX).to_le_bytes();
    streaming.extend([30, INTERFACE, 7, 1, 0]);
    streaming.extend(format.width.to_le_bytes());
    streaming.extend(format.height.to_le_bytes());
    streaming.extend([rate, rate, format.frame_size.to_le_bytes()].concat());
    streaming.extend(format.interval.to_le_bytes());
    streaming.push(1);
    streaming.extend(format.interval.to_le_bytes());
    // BT.709 primaries and transfer, BT.601 matrix, as JPEG has it.
    streaming.extend([6, INTERFACE, 13, 1, 1, 4]);
    let length = u16::try_from(streaming.len()).unwrap_or(0);
    streaming[4..6].copy_from_slice(&length.to_le_bytes());

    // Bus powered, 500 mA; then the association of both interfaces.
    let mut all = vec![9, 2, 0, 0, 2, 1, 0, 0x80, 250];
    all.extend([8, 11, CONTROL_INTERFACE, 2, VIDEO, 3, 0, 0]);
    all.extend(interface(CONTROL_INTERFACE, 0));
    all.extend(control);
    all.extend(interface(STREAMING_INTERFACE, 1));
    all.extend(streaming);
    all.extend([7, 5, BULK_IN, 2, 0x00, 0x02, 0]);
    let length = u16::try_from(all.len()).unwrap_or(0);
    all[2..4].copy_from_slice(&length.to_le_bytes());
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webcam::tests::{Server, reads};

    const FORMAT: Format = Format {
        width: 1280,
        height: 720,
        interval: 333_333,
        frame_size: 1_843_200,
    };

    fn packet(kind: u32, id: u64, body: &[u8]) -> Vec<u8> {
        let mut packet = kind.to_le_bytes().to_vec();
        packet.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
        packet.extend(id.to_le_bytes());
        packet.extend(body);
        packet
    }

    fn hello(capabilities: u32) -> Vec<u8> {
        let mut body = [0; 68];
        body[64..].copy_from_slice(&capabilities.to_le_bytes());
        let mut packet = packet(HELLO, 0, &body);
        packet.drain(12..16);
        packet
    }

    fn bulk(id: u64, length: u32) -> Vec<u8> {
        let [a, b, c, d] = length.to_le_bytes();
        packet(BULK_PACKET, id, &[BULK_IN, 0, a, b, 0, 0, 0, 0, c, d])
    }

    fn control(kind: u8, request: u8, value: u16, index: u16, length: u16, data: &[u8]) -> Vec<u8> {
        let mut body = vec![kind & 0x80, request, kind, 0];
        body.extend([value, index, length].map(u16::to_le_bytes).concat());
        body.extend(data);
        packet(CONTROL_PACKET, 7, &body)
    }

    /// Splits what the camera sent as QEMU does, which takes one length for each header and, with
    /// a transfer, as much data as the header says.
    fn taken(camera: &mut Camera) -> Vec<(u32, u64, Vec<u8>)> {
        let output = std::mem::take(&mut camera.output);
        let mut rest = output.as_slice();
        let mut packets = Vec::new();
        while !rest.is_empty() {
            let (kind, length) = (le32(rest, 0), le32(rest, 4) as usize);
            let id = u64::from(le32(rest, 8)) | u64::from(le32(rest, 12)) << 32;
            let body = &rest[HEADER..HEADER + length];
            let expected = match kind {
                DEVICE_CONNECT => 10,
                INTERFACE_INFO => 132,
                EP_INFO => 160,
                CONFIGURATION_STATUS => 2,
                ALT_SETTING_STATUS => 3,
                CONTROL_PACKET if body[0] == 0 => 10,
                CONTROL_PACKET => 10 + usize::from(le16(body, 8)),
                BULK_PACKET if body[0] & 0x80 == 0 => 10,
                BULK_PACKET => 10 + (usize::from(le16(body, 2)) | usize::from(le16(body, 8)) << 16),
                _ => panic!("QEMU knows no packet of type {kind} from a device"),
            };
            assert_eq!(length, expected, "type {kind}");
            packets.push((kind, id, body.to_vec()));
            rest = &rest[HEADER + length..];
        }
        packets
    }

    fn plugged_in() -> Camera {
        let mut camera = Camera::new(FORMAT);
        camera.output.clear();
        // What QEMU 7.0 to 11 offers.
        let hello = hello(0b1111_0110);
        assert_eq!(camera.receive(&hello), Ok(hello.len()));
        let kinds: Vec<u32> = taken(&mut camera).iter().map(|packet| packet.0).collect();
        assert_eq!(kinds, [INTERFACE_INFO, EP_INFO, DEVICE_CONNECT]);
        camera
    }

    fn give(camera: &mut Camera, packet: &[u8]) -> Vec<(u32, u64, Vec<u8>)> {
        assert_eq!(camera.receive(packet), Ok(packet.len()));
        taken(camera)
    }

    #[test]
    fn a_qemu_without_the_capabilities_is_refused() {
        // Without 32-bit bulk lengths; what is no hello; a length no packet has.
        for bytes in [
            hello(0b1011_0110),
            packet(RESET, 0, &[]),
            [0_u32, u32::MAX, 0].map(u32::to_le_bytes).concat(),
        ] {
            assert!(Camera::new(FORMAT).receive(&bytes).is_err());
        }
    }

    #[test]
    fn the_descriptors_add_up() {
        let mut camera = plugged_in();
        let answer = give(&mut camera, &control(0x80, 6, 0x0200, 0, 512, &[]));
        let all = &answer[0].2[CONTROL_HEADER..];
        assert_eq!(usize::from(le16(all, 2)), all.len());
        let mut rest = all;
        let mut class_totals = Vec::new();
        let mut class_bytes = [0; 2];
        let mut interface = 0;
        while let Some(length) = rest.first().map(|length| usize::from(*length)) {
            let descriptor = &rest[..length];
            match descriptor[1] {
                4 => interface = usize::from(descriptor[2]),
                0x24 => {
                    class_bytes[interface] += length;
                    if descriptor[2] == 1 {
                        class_totals.push(usize::from(le16(descriptor, [5, 4][interface])));
                    }
                }
                _ => {}
            }
            rest = &rest[length..];
        }
        assert_eq!(class_totals, class_bytes);
        // A host first asks for the nine bytes that tell the length.
        let answer = give(&mut camera, &control(0x80, 6, 0x0200, 0, 9, &[]));
        assert_eq!(answer[0].2[CONTROL_HEADER..], all[..9]);
        // The interval, the frame size, and the payload a probe tells are the descriptor's.
        let answer = give(&mut camera, &control(0xA1, 0x81, 0x0100, 1, 34, &[]));
        let probe = &answer[0].2[CONTROL_HEADER..];
        assert_eq!((probe.len(), le32(probe, 4)), (34, FORMAT.interval));
        assert_eq!(le32(probe, 18), FORMAT.frame_size);
    }

    /// Puts the payloads of bulk answers together as a host's class driver does.
    fn pictures(answers: &[(u32, u64, Vec<u8>)]) -> Vec<Vec<u8>> {
        let mut pictures = Vec::new();
        let mut picture = Vec::new();
        for (_, _, body) in answers {
            let payload = &body[BULK_HEADER..];
            assert_eq!(payload[0], 2);
            picture.extend(&payload[2..]);
            if payload[1] & 2 != 0 {
                assert_eq!(payload[1] & 1, u8::from(pictures.len() % 2 == 0));
                pictures.push(std::mem::take(&mut picture));
            }
        }
        pictures
    }

    #[test]
    fn a_guest_that_waits_gets_whole_pictures_and_the_newest() {
        let mut camera = plugged_in();
        camera.show(vec![0; 9]);
        assert!(taken(&mut camera).is_empty(), "nobody reads yet");
        let first: Vec<u8> = (0..40_000_u32).map(|byte| byte as u8).collect();
        for id in 0..2 {
            assert!(give(&mut camera, &bulk(id, 16_384)).is_empty());
        }
        camera.show(first.clone());
        // The guest is slow: the second picture gives way to the third.
        camera.show(vec![2; 100]);
        camera.show(vec![3; 100]);
        let mut answers = taken(&mut camera);
        assert_eq!(answers.len(), 2);
        for id in 2..5 {
            answers.extend(give(&mut camera, &bulk(id, 16_384)));
        }
        assert_eq!(answers.iter().map(|answer| answer.1).max(), Some(3));
        assert_eq!(pictures(&answers), [first, vec![3; 100]]);
    }

    #[test]
    fn transfers_shorter_than_a_payload_carry_it_in_pieces() {
        let mut camera = plugged_in();
        for id in 0..3 {
            give(&mut camera, &bulk(id, 512));
        }
        camera.show(vec![9; 1300]);
        let pieces: Vec<u8> = taken(&mut camera)
            .iter()
            .flat_map(|(_, _, body)| body[BULK_HEADER..].to_vec())
            .collect();
        assert_eq!(pieces, [&[2, 0x83][..], &[9; 1300]].concat());
    }

    #[test]
    fn the_guest_stops_by_each_of_its_ways() {
        let ways = [
            control(0x02, 1, 0, 0x81, 0, &[]),
            packet(SET_ALT_SETTING, 1, &[1, 0]),
            packet(SET_CONFIGURATION, 1, &[1]),
            packet(RESET, 1, &[]),
        ];
        for way in ways {
            let mut camera = plugged_in();
            give(&mut camera, &bulk(41, 16_384));
            give(&mut camera, &bulk(42, 16_384));
            camera.show(vec![1; 20_000]);
            taken(&mut camera);
            give(&mut camera, &bulk(43, 16_384));
            let answers = give(&mut camera, &way);
            let cancelled = answers.iter().filter(|answer| answer.0 == BULK_PACKET);
            assert_eq!(
                cancelled.map(|a| (a.1, a.2[1])).collect::<Vec<_>>(),
                [(43, CANCELLED)]
            );
            assert!(!camera.streaming);
            // What was left of the picture is not the beginning of the next.
            give(&mut camera, &bulk(44, 16_384));
            camera.show(vec![5; 10]);
            assert_eq!(taken(&mut camera)[0].2[BULK_HEADER + 2..], [5; 10]);
        }
        let mut camera = plugged_in();
        give(&mut camera, &bulk(42, 16_384));
        let answers = give(&mut camera, &packet(CANCEL_DATA_PACKET, 42, &[]));
        assert_eq!((answers[0].1, answers[0].2[1]), (42, CANCELLED));
        assert!(give(&mut camera, &packet(CANCEL_DATA_PACKET, 42, &[])).is_empty());
    }

    /// Every packet of a guest's, whatever it holds, is answered in a form QEMU takes.
    #[test]
    fn no_packet_makes_an_answer_qemu_would_not_take() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % below as u64).unwrap()
        };
        let mut camera = plugged_in();
        for round in 0..200_000_u64 {
            let kinds = [
                3, 6, 7, 9, 10, 12, 15, 18, 21, 22, 25, 100, 100, 100, 101, 101, 103, 999,
            ];
            let mut body: Vec<u8> = (0..random(48)).map(|_| random(256) as u8).collect();
            if let [endpoint, _, kind, _, _, _, _, high, ..] = body.as_mut_slice() {
                *kind = [0x80, 0x81, 0x02, 0x21, 0xA1, *kind][random(6)];
                *high = 0;
                *endpoint = [*kind & 0x80, BULK_IN, *endpoint][random(3)];
            }
            give(
                &mut camera,
                &packet(kinds[random(kinds.len())], round, &body),
            );
            camera.show(vec![0; random(40_000)]);
            taken(&mut camera);
            assert!(camera.pending.len() <= MAX_PENDING);
        }
    }

    #[tokio::test]
    async fn the_webcam_is_read_while_the_guest_streams() {
        async fn answers(stream: &mut UnixStream, camera: &mut Camera, some: usize) {
            // `taken` checks and splits what a camera has sent: lend it one.
            camera.output.clear();
            let mut packets = 0;
            while packets < some {
                let mut header = [0; HEADER];
                stream.read_exact(&mut header).await.unwrap();
                let mut body = vec![0; le32(&header, 4) as usize];
                stream.read_exact(&mut body).await.unwrap();
                camera.output.extend(header);
                camera.output.extend(body);
                packets += 1;
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cam.sock");
        let mut server = Server::new(&path);
        let (ours, mut qemu) = UnixStream::pair().unwrap();
        let mut ours = Some(ours);
        let camera = tokio::spawn(run(path, move || {
            std::future::ready(ours.take().ok_or_else(|| "one stream".to_owned()))
        }));
        let idle = server.accept().await;
        qemu.read_exact(&mut [0; HELLO_HEADER + 68]).await.unwrap();
        qemu.write_all(&hello(CAPABILITIES)).await.unwrap();
        let mut copy = Camera::new(FORMAT);
        answers(&mut qemu, &mut copy, 3).await;
        assert_eq!(taken(&mut copy).len(), 3);
        assert!(!reads(&idle).await, "the guest does not stream yet");

        qemu.write_all(&bulk(1, 16_384)).await.unwrap();
        assert!(reads(&idle).await);
        server.publish(b"picture");
        idle.try_write(&[1]).unwrap();
        answers(&mut qemu, &mut copy, 1).await;
        let mut shown = taken(&mut copy);
        assert_eq!(pictures(&shown), [b"picture"]);

        qemu.write_all(&control(0x02, 1, 0, 0x81, 0, &[]))
            .await
            .unwrap();
        answers(&mut qemu, &mut copy, 1).await;
        assert_eq!(taken(&mut copy).len(), 1);
        // The server has yet to answer, and the guest goes on asking.
        qemu.write_all(&control(0x80, 6, 0x0100, 0, 18, &[]))
            .await
            .unwrap();
        let answered = answers(&mut qemu, &mut copy, 1);
        let answered = tokio::time::timeout(Duration::from_secs(5), answered).await;
        assert!(answered.is_ok(), "the guest waits for the server");
        assert_eq!(taken(&mut copy).len(), 1);
        let again = server.accept().await;
        assert!(!reads(&again).await, "the guest stopped");
        qemu.write_all(&bulk(2, 16_384)).await.unwrap();
        assert!(reads(&again).await, "and reads once more");
        server.publish(b"another");
        again.try_write(&[1]).unwrap();
        answers(&mut qemu, &mut copy, 1).await;
        shown.extend(taken(&mut copy));
        assert_eq!(pictures(&shown), [b"picture", b"another"]);
        // The server's end unplugs the camera.
        drop((again, idle));
        assert_eq!(qemu.read(&mut [0; 8]).await.unwrap(), 0);
        camera.abort();
    }

    /// Packets of every type with any body, as a guest's USB driver can have QEMU send.
    #[test]
    fn no_packets_of_a_guest_panic_or_have_the_answers_grow() {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state >> 33).unwrap() % below
        };
        const KINDS: [u32; 10] = [
            RESET,
            SET_CONFIGURATION,
            GET_CONFIGURATION,
            SET_ALT_SETTING,
            GET_ALT_SETTING,
            CANCEL_DATA_PACKET,
            CONTROL_PACKET,
            BULK_PACKET,
            CONTROL_PACKET,
            99,
        ];
        for _ in 0..500 {
            let mut camera = Camera::new(FORMAT);
            camera.receive(&hello(u32::MAX)).unwrap();
            for _ in 0..200 {
                let mut body = vec![0; random(48)];
                for byte in &mut body {
                    *byte = [0, 1, 2, 0x21, 0x80, 0x81, 0xA1, 0xFF][random(8)];
                }
                let kind = KINDS[random(KINDS.len())];
                let packet = packet(kind, random(4) as u64, &body);
                camera.output.clear();
                assert_eq!(camera.receive(&packet), Ok(packet.len()));
                if random(4) == 0 {
                    camera.show(vec![7; random(60_000)]);
                }
                assert!(camera.pending.len() <= MAX_PENDING);
                assert!(camera.output.len() <= 256 * 1024);
            }
        }
    }
}
