/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The sender's contracts, each driven through the real `RtpSender`: a transport recording
//! what it is handed stands in for the socket, and the clock is the test's.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use super::super::clock;
use super::super::codecs;
use super::super::fec::RepairHeader;
use super::super::fec::tests::recover;
use super::super::packet::HeaderExtensions;
use super::super::packet::{
    ABS_CAPTURE_TIME_URI, ABS_SEND_TIME_URI, DEPENDENCY_DESCRIPTOR_URI, MID_URI, PLAYOUT_DELAY_URI,
    TRANSMISSION_OFFSET_URI, TRANSPORT_CC_URI, VIDEO_TIMING_URI,
};
use super::super::params::HeaderExtensionParameters;
use super::super::rtcp::{PsfbPacket, ReceiverInfo, RtpfbPacket, pack_twcc_fci};
use super::*;

/// The time a peer that never falls silent was last heard: ahead of any test's clock, and later
/// at every call, as each packet of a live peer makes it.
fn always_heard() -> f64 {
    1e9 + clock::monotonic()
}

/// A transport recording what it was handed; its refusals and backlog are the test's.
struct FakeTransport {
    twcc: TwccSender,
    pacer: Option<Pacer>,
    /// Every packet passed on to the wire.
    rtp: Vec<Vec<u8>>,
    /// The transport-wide number of every send attempted, refused or not.
    attempts: Vec<Option<u16>>,
    rtcp: Vec<Vec<u8>>,
    refusals: VecDeque<bool>,
    heard_at: f64,
    backlog: (usize, f64, f64),
    real_backlog: bool,
    room: Option<usize>,
    /// How many padding packets the pacer admits, and those it did.
    pad_allow: usize,
    padded: Vec<Vec<u8>>,
}

impl FakeTransport {
    fn new(now: f64) -> Self {
        Self {
            twcc: TwccSender::new(now),
            pacer: None,
            rtp: Vec::new(),
            attempts: Vec::new(),
            rtcp: Vec::new(),
            refusals: VecDeque::new(),
            heard_at: now,
            backlog: (0, 0.0, f64::INFINITY),
            real_backlog: false,
            room: None,
            pad_allow: 0,
            padded: Vec::new(),
        }
    }

    fn media(&self, pt: u8) -> Vec<Vec<u8>> {
        self.rtp
            .iter()
            .filter(|d| d[1] & 0x7F == pt)
            .cloned()
            .collect()
    }

    fn seqs(&self) -> Vec<u16> {
        self.rtp
            .iter()
            .map(|d| u16::from_be_bytes([d[2], d[3]]))
            .collect()
    }
}

impl SenderTransport for FakeTransport {
    fn send_rtp(
        &mut self,
        packet: Datagram<'_>,
        class: Class,
        twcc_seq: Option<u16>,
        now: f64,
    ) -> Verdict {
        self.attempts.push(twcc_seq);
        if self.refusals.pop_front() == Some(true) {
            return Verdict::Dropped;
        }
        let data = packet.to_vec();
        let verdict = match self.pacer.as_mut() {
            Some(pacer) => pacer.send(Bytes::from(data.clone()), class, twcc_seq, now),
            None => Verdict::SendNow,
        };
        if matches!(verdict, Verdict::SendNow | Verdict::Queued) {
            self.rtp.push(data);
        }
        if verdict == Verdict::SendNow
            && let Some(seq) = twcc_seq
        {
            self.twcc.released(seq, now);
        }
        verdict
    }

    fn send_rtcp(&mut self, compound: &[u8], _now: f64) {
        self.rtcp.push(compound.to_vec());
    }

    fn twcc(&mut self) -> &mut TwccSender {
        &mut self.twcc
    }

    fn pacer(&mut self) -> Option<&mut Pacer> {
        self.pacer.as_mut()
    }

    fn peer_heard_at(&self) -> f64 {
        self.heard_at
    }

    fn video_backlog(&mut self, now: f64) -> (usize, f64, f64) {
        if self.real_backlog {
            let (frames, wait) = self
                .pacer
                .as_ref()
                .map_or((0, 0.0), |p| (p.frames_pending(), p.backlog_s()));
            return (
                frames,
                wait + self.twcc.path_queue_s(),
                now - self.twcc.lost_at(),
            );
        }
        self.backlog
    }

    fn video_room(&mut self) -> Option<usize> {
        self.room
    }

    fn padding_room(&mut self, _size: usize, _now: f64) -> bool {
        let admitted = self.pad_allow > 0;
        self.pad_allow = self.pad_allow.saturating_sub(1);
        admitted
    }

    fn send_padding(&mut self, packet: Datagram<'_>, twcc_seq: u16, now: f64) {
        self.padded.push(packet.to_vec());
        self.twcc.released(twcc_seq, now);
    }
}

#[derive(Default)]
struct Shared {
    events: Vec<String>,
    log_sent: bool,
    selective: Option<bool>,
    beside: bool,
    taken: bool,
    resync_wired: bool,
}

/// Hooks recording every call as a line the checks read.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Shared>>);

impl Recorder {
    fn log(&self, line: String) {
        self.0.lock().unwrap().events.push(line);
    }

    fn events(&self) -> Vec<String> {
        self.0.lock().unwrap().events.clone()
    }

    fn clear(&self) {
        self.0.lock().unwrap().events.clear();
    }

    fn set_taken(&self, taken: bool) {
        self.0.lock().unwrap().taken = taken;
    }
}

impl SenderHooks for Recorder {
    fn on_frame_sent(&mut self, captured_ns: i64, size: usize) {
        if self.0.lock().unwrap().log_sent {
            self.log(format!("sent {captured_ns} {size}"));
        }
    }

    fn selective(&self) -> Option<bool> {
        self.0.lock().unwrap().selective
    }

    fn beside_owner(&self) -> bool {
        self.0.lock().unwrap().beside
    }

    fn on_resync(&mut self, frame_id: u16, reach: bool) -> Option<bool> {
        let (wired, taken) = {
            let shared = self.0.lock().unwrap();
            (shared.resync_wired, shared.taken)
        };
        if !wired {
            return None;
        }
        if !reach && !taken {
            return Some(false);
        }
        self.log(format!("resync {frame_id} {reach}"));
        Some(true)
    }

    fn on_frame_out(&mut self, frame_id: u16, keyframe: bool) {
        self.log(format!("out {frame_id} {keyframe}"));
    }

    fn on_frame_held(&mut self, frame_id: u16, keyframe: bool) {
        self.log(format!("held {frame_id} {keyframe}"));
    }

    fn lost_frame(&mut self, frame_id: u16) {
        self.log(format!("lost_frame {frame_id}"));
    }

    fn pli(&mut self) {
        self.log("pli".to_string());
    }
}

fn extensions(dd: bool) -> Vec<HeaderExtensionParameters> {
    let mut uris = vec![
        MID_URI,
        ABS_SEND_TIME_URI,
        TRANSPORT_CC_URI,
        PLAYOUT_DELAY_URI,
        VIDEO_TIMING_URI,
    ];
    if dd {
        uris.push(DEPENDENCY_DESCRIPTOR_URI);
    }
    uris.iter()
        .enumerate()
        .map(|(i, uri)| HeaderExtensionParameters::new(i as u8 + 1, uri))
        .collect()
}

fn parameters(mime: &str, dd: bool) -> SendParameters {
    SendParameters {
        codecs: vec![CodecParameters::new(mime, 90000, 96)],
        header_extensions: extensions(dd),
        mux_id: Some("0".into()),
        cname: Some("cname".into()),
    }
}

struct Harness {
    s: RtpSender,
    tr: FakeTransport,
    rec: Recorder,
    clock: f64,
}

impl Harness {
    fn new(dd: bool, selective: Option<bool>, taken: bool, mime: &str) -> Self {
        let clock = 1000.0;
        let rec = Recorder::default();
        {
            let mut shared = rec.0.lock().unwrap();
            shared.selective = selective;
            shared.taken = taken;
            shared.resync_wired = true;
        }
        let mut s = RtpSender::new(Kind::Video, Box::new(rec.clone()));
        s.start(&parameters(mime, dd)).unwrap();
        for seq in 1..5 {
            s.history.add(payload_packet(seq), 0.0, Some(seq));
        }
        Self {
            s,
            tr: FakeTransport::new(clock),
            rec,
            clock,
        }
    }

    fn selective() -> Self {
        Self::new(true, Some(true), true, "video/H264")
    }

    /// What the RTP path does with a frame: leave it out, describe it, and hand it over.
    fn send(
        &mut self,
        frame_id: u16,
        reference: Option<u16>,
        tag: u16,
        key: bool,
        anchor: bool,
    ) -> Option<(u16, Option<u16>)> {
        if !self
            .s
            .forward(frame_id, reference, key, anchor, &mut self.tr, self.clock)
        {
            self.s.frame_left = None;
            return None;
        }
        let described = self.s.describe(frame_id, reference, key);
        if described.is_none() {
            self.s.frame_left = None;
            self.s.undecodable(frame_id, reference);
            return None;
        }
        self.s.in_flight.push_back((tag, frame_id));
        described
    }

    /// `(frames, wait)` of the peer's backlog, as far behind as the checks need it.
    fn behind(&mut self, frames: usize, wait: f64) {
        self.tr.backlog.0 = frames;
        self.tr.backlog.1 = wait;
    }

    fn on_wire(&mut self, tag: u16, frame_id: Option<u16>) {
        self.s.note_frame_end(
            tag,
            FrameEnd {
                keyframe: false,
                timing: None,
                captured_ns: 0,
                size: 0,
                packets: 0,
                frame_id,
            },
        );
        self.s.frame_left(tag, self.clock);
    }

    fn resync(&mut self) -> bool {
        self.s.resync_held(&mut self.tr, self.clock)
    }

    fn numbered(&self) -> HashSet<u16> {
        self.s.frame_numbers.keys().collect()
    }

    fn hold(&mut self, frames: &[u16]) {
        for frame in frames {
            self.s.held.insert(*frame, ());
        }
    }

    fn unheld(
        &mut self,
        frame_id: u16,
        reference: Option<u16>,
        keyframe: bool,
        packets: &[(u16, u16)],
    ) {
        self.s.unheld.push_back(Unheld {
            frame_id,
            reference,
            keyframe,
            sent_at: self.clock,
            packets: packets.to_vec(),
        });
    }

    fn nack(&mut self, lost: &[u16]) {
        let packet = RtcpPacket::Rtpfb(RtpfbPacket::nack(1, 2, lost.to_vec()));
        self.s.handle_rtcp(&packet, &mut self.tr, self.clock);
    }

    fn fid(&self, frame: u16) -> String {
        format!("resync {frame} true")
    }
}

fn payload_packet(seq: u16) -> RtpPacket {
    let mut p = RtpPacket::new(96, seq, 0, 0);
    p.payload = Payload::from(&b"x"[..]);
    p
}

// ---- `video_timing_legs`

#[test]
fn video_timing_legs_from_the_capture() {
    const MS: i64 = 1_000_000;
    let capture = 5_000 * MS;
    let stamped = |start: i64, end: i64| FrameTiming {
        capture_ns: capture,
        encode_start_ns: capture + start * MS,
        encode_end_ns: capture + end * MS,
    };
    assert_eq!(
        video_timing_legs(Some(stamped(2, 9)), capture + 12 * MS, 99),
        (1, 2, 9, 12, 12, 0, 0)
    );
    assert_eq!(video_timing_legs(None, capture, 7), (1, 0, 0, 7, 7, 0, 0));
    assert_eq!(
        video_timing_legs(Some(FrameTiming::default()), capture, 7),
        (1, 0, 0, 7, 7, 0, 0)
    );
    assert_eq!(
        video_timing_legs(Some(stamped(70_000, 80_000)), capture + 90_000 * MS, 0),
        (1, 0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF, 0, 0)
    );
    let legs = video_timing_legs(Some(stamped(-1, 0)), capture, 0);
    assert_eq!(
        (legs.1, legs.2),
        (0, 0),
        "a stamp before the capture reads as zero"
    );
}

// ---- `rtp_color_space`

#[test]
fn color_space_per_codec_on_every_packet_of_a_key_frame() {
    assert_eq!(rtp_color_space(Codec::Vp8), Some((1, 13, 6, 1)));
    assert_eq!(rtp_color_space(Codec::Vp9), Some((1, 13, 1, 1)));
    for codec in [Codec::H264, Codec::H265, Codec::Av1] {
        assert_eq!(rtp_color_space(codec), None);
    }
    let mut params = parameters("video/VP8", false);
    params
        .header_extensions
        .push(HeaderExtensionParameters::new(
            7,
            super::super::packet::COLOR_SPACE_URI,
        ));
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&params).unwrap();
    let mut tr = FakeTransport::new(1000.0);
    let data = Bytes::from(vec![0x10u8; 3000]);
    s.push_frame(
        EncodedFrame {
            data,
            keyframe: true,
            ..Default::default()
        },
        &mut tr,
        1000.0,
    );
    s.push_frame(
        EncodedFrame {
            data: Bytes::from(vec![0x11u8; 3000]),
            timestamp: 3000,
            ..Default::default()
        },
        &mut tr,
        1000.1,
    );
    let map = s.header_extensions().clone();
    let parsed: Vec<RtpPacket> = tr
        .rtp
        .iter()
        .map(|d| RtpPacket::parse(&Bytes::from(d.clone()), &map).unwrap())
        .collect();
    assert_eq!(parsed.len(), 6);
    assert!(
        parsed[..3]
            .iter()
            .all(|p| p.extensions.color_space == Some((1, 13, 6, 1)))
    );
    assert!(
        parsed[3..]
            .iter()
            .all(|p| p.extensions.color_space.is_none())
    );
}

// ---- the capture clock

fn h264_frame() -> Bytes {
    let mut data = vec![0, 0, 0, 1, 0x65];
    data.extend_from_slice(&[0x88; 40]);
    Bytes::from(data)
}

fn ntp_seconds(ntp: u64) -> f64 {
    ntp as f64 / (1u64 << 32) as f64
}

#[test]
fn sender_reports_map_a_frame_to_its_capture_and_abs_capture_time_rides_as_paced() {
    const MS: i64 = 1_000_000;
    let mut params = parameters("video/H264", false);
    params
        .header_extensions
        .push(HeaderExtensionParameters::new(9, ABS_CAPTURE_TIME_URI));
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&params).unwrap();
    let start_ns = 2_000_000 * MS;
    let mut tr = FakeTransport::new(start_ns as f64 / 1e9);
    tr.heard_at = 1e12;
    let mut captures = std::collections::HashMap::new();
    let mut reports = Vec::new();
    let mut next_report = start_ns as f64 / 1e9 + 0.5;
    // 60 fps for 2.2 s; each frame reaches the sender 25 ms after its capture, as an encode
    // and a hop onto the loop would deliver it.
    for i in 0..132i64 {
        let capture = start_ns + i * 16_666_667;
        let at = (capture + 25 * MS) as f64 / 1e9;
        while next_report < at {
            reports.push(s.rtcp_report(next_report));
            next_report += 0.7;
        }
        let pts = ((capture - start_ns) * 9 / 100_000) as u32;
        captures.insert(pts, capture);
        s.push_frame(
            EncodedFrame {
                data: h264_frame(),
                timestamp: pts,
                keyframe: i == 0,
                timing: Some(FrameTiming {
                    capture_ns: capture,
                    encode_start_ns: capture + MS,
                    encode_end_ns: capture + 20 * MS,
                }),
                ..Default::default()
            },
            &mut tr,
            at,
        );
    }
    reports.push(s.rtcp_report(next_report));
    let map = s.header_extensions().clone();
    let packets: Vec<RtpPacket> = tr
        .rtp
        .iter()
        .map(|d| RtpPacket::parse(&Bytes::from(d.clone()), &map).unwrap())
        .collect();
    let origin = packets[0].timestamp;
    let parsed: Vec<(u64, u32)> = reports
        .iter()
        .filter_map(|c| match &RtcpPacket::parse(c).unwrap()[0] {
            RtcpPacket::Sr { sender_info, .. } if sender_info.ntp_timestamp != 0 => {
                Some((sender_info.ntp_timestamp, sender_info.rtp_timestamp))
            }
            _ => None,
        })
        .collect();
    assert!(parsed.len() >= 2, "{}", parsed.len());
    let mut worst = 0.0f64;
    for (ntp, rtp) in &parsed {
        for packet in &packets {
            let offset = f64::from(rtp.wrapping_sub(packet.timestamp) as i32);
            let estimate = ntp_seconds(*ntp) - offset / 90000.0;
            let capture = captures[&packet.timestamp.wrapping_sub(origin)];
            worst = worst.max((estimate - ntp_seconds(ntp_from_monotonic_ns(capture))).abs());
        }
    }
    assert!(worst < 0.001, "worst {} ms", worst * 1000.0);
    let stamped: Vec<&RtpPacket> = packets
        .iter()
        .filter(|p| p.extensions.abs_capture_time.is_some())
        .collect();
    assert!((2..=4).contains(&stamped.len()), "{}", stamped.len());
    assert_eq!(
        stamped[0].timestamp, packets[0].timestamp,
        "the key frame carries it"
    );
    let error = stamped
        .iter()
        .map(|p| {
            let capture = captures[&p.timestamp.wrapping_sub(origin)];
            (ntp_seconds(p.extensions.abs_capture_time.unwrap())
                - ntp_seconds(ntp_from_monotonic_ns(capture)))
            .abs()
        })
        .fold(0.0, f64::max);
    assert!(error < 0.001, "{error}");
    let mut firsts = HashSet::new();
    for p in &packets {
        let first = firsts.insert(p.timestamp);
        assert!(
            first || p.extensions.abs_capture_time.is_none(),
            "only a frame's first packet carries it"
        );
    }
}

#[test]
fn a_peer_that_did_not_negotiate_abs_capture_time_is_sent_none() {
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&parameters("video/H264", false)).unwrap();
    let mut tr = FakeTransport::new(1000.0);
    s.push_frame(
        EncodedFrame {
            data: h264_frame(),
            keyframe: true,
            ..Default::default()
        },
        &mut tr,
        1000.0,
    );
    let mut map = HeaderExtensionsMap::new();
    map.configure(&[HeaderExtensionParameters::new(9, ABS_CAPTURE_TIME_URI)]);
    assert!(!tr.rtp.is_empty());
    for d in &tr.rtp {
        assert_eq!(
            RtpPacket::parse(&Bytes::from(d.clone()), &map)
                .unwrap()
                .extensions
                .abs_capture_time,
            None
        );
    }
}

// ---- RTCP XR

#[test]
fn a_reference_time_is_answered_beside_every_sender_report() {
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&parameters("video/H264", false)).unwrap();
    let mut tr = FakeTransport::new(1000.0);
    s.send_report(&mut tr, 1000.0);
    assert!(
        !RtcpPacket::parse(&tr.rtcp[0])
            .unwrap()
            .iter()
            .any(|p| matches!(p, RtcpPacket::Xr(_))),
        "no DLRR before a reference time"
    );
    let ntp = 0xE9C2_1234_5678_9ABCu64;
    let rrtr = |ntp| {
        RtcpPacket::Xr(XrPacket {
            ssrc: 1,
            rrtr: Some(ntp),
            dlrr: vec![],
        })
    };
    s.handle_rtcp(&rrtr(ntp), &mut tr, 1000.0);
    let arrived = (1000.0f64 * 1e9) as i64;
    let report = s.dlrr_report(arrived + 250_000_000);
    assert_eq!(report.dlrr.len(), 1);
    let (ssrc, lrr, delay) = report.dlrr[0];
    assert_eq!((ssrc, lrr), (1, 0x1234_5678));
    assert!((i64::from(delay) - 16384).abs() <= 2, "{delay}");
    assert_eq!(report.ssrc, s.ssrc());
    s.handle_rtcp(&rrtr(ntp + (1 << 32)), &mut tr, 1000.0);
    assert_eq!(
        s.dlrr_report(arrived).dlrr.len(),
        1,
        "a newer one replaces the reporter's last"
    );
    for i in 0..3 {
        s.send_report(&mut tr, 1001.0 + f64::from(i));
    }
    for compound in &tr.rtcp[1..] {
        let packets = RtcpPacket::parse(compound).unwrap();
        assert!(matches!(packets[0], RtcpPacket::Sr { .. }));
        assert!(matches!(packets[1], RtcpPacket::Sdes { .. }));
        match &packets[2] {
            RtcpPacket::Xr(xr) => assert_eq!(xr.dlrr[0].1, 0x1235_5678),
            other => panic!("{other:?}"),
        }
    }
    for ssrc in 0..2 * RRTR_REPORTERS_MAX as u32 {
        s.handle_rtcp(
            &RtcpPacket::Xr(XrPacket {
                ssrc,
                rrtr: Some(1),
                dlrr: vec![],
            }),
            &mut tr,
            1005.0,
        );
    }
    assert_eq!(
        s.dlrr_report(arrived).dlrr.len(),
        RRTR_REPORTERS_MAX,
        "reporters are bounded"
    );
    s.stop(&mut tr, 1006.0);
    assert!(
        matches!(&RtcpPacket::parse(tr.rtcp.last().unwrap()).unwrap()[0], RtcpPacket::Bye { sources } if sources == &vec![s.ssrc()])
    );
}

// ---- reference invalidation: numbering

#[test]
fn frames_are_numbered_and_measured_back() {
    let mut h = Harness::selective();
    let s = &mut h.s;
    s.frame_number = 65534;
    assert_eq!(s.describe(100, None, true), Some((65534, None)));
    assert_eq!(s.describe(101, Some(100), false), Some((65535, Some(1))));
    assert_eq!(s.describe(102, Some(100), false), Some((0, Some(2))));
    assert_eq!(
        s.describe(103, Some(77), false),
        None,
        "one this sender never sent"
    );
    assert_eq!(s.describe(104, None, true), Some((1, None)));
    assert_eq!(
        s.describe(105, Some(102), false),
        None,
        "a key frame forgets the frames before it"
    );
    for fid in 200..206 + FRAME_NUMBERS_MEMORY as u16 {
        s.describe(fid, (fid > 200).then(|| fid - 1), fid == 200);
    }
    let newest = 205 + FRAME_NUMBERS_MEMORY as u16;
    let number = s.frame_number;
    assert_eq!(s.frame_numbers.len(), FRAME_NUMBERS_MEMORY);
    assert_eq!(s.describe(newest + 1, Some(205), false), None);
    assert_eq!(
        s.describe(newest + 2, Some(newest), false),
        Some((number, Some(1)))
    );
}

// ---- reference invalidation: the answer to a NACK

#[test]
fn a_second_nack_names_the_frame_lost_once() {
    let mut h = Harness::new(true, None, true, "video/H264");
    h.s.history = RtpHistory::new();
    for (seq, frame) in [(1, 10), (2, 10), (3, 11)] {
        h.s.history.add(payload_packet(seq), 0.0, Some(frame));
    }
    h.nack(&[2, 3]);
    assert_eq!(h.tr.seqs(), vec![2, 2, 3, 3], "each packet twice");
    assert!(h.rec.events().is_empty());
    h.nack(&[2]);
    assert_eq!(h.tr.seqs(), vec![2, 2, 3, 3, 2], "and once more");
    assert_eq!(h.rec.events(), vec!["lost_frame 10"]);
    h.nack(&[1, 3]);
    assert_eq!(h.rec.events(), vec!["lost_frame 10", "lost_frame 11"]);
    assert_eq!(h.tr.seqs(), vec![2, 2, 3, 3, 2, 1, 1, 3]);
    h.nack(&[99, 3]);
    assert_eq!(h.rec.events().last().unwrap(), "pli");
    assert_eq!(
        h.tr.seqs().len(),
        9,
        "a NACK past the history still repairs the rest"
    );
    h.nack(&[2, 1]);
    assert_eq!(
        h.rec.events(),
        vec!["lost_frame 10", "lost_frame 11", "pli"],
        "a frame is named lost once"
    );
    assert_eq!(h.tr.seqs()[9..], [2, 1]);
    h.s.history
        .age_lost(10, 2.0 * super::super::packet::RTP_HISTORY_S);
    h.s.history.add(payload_packet(5), 0.0, Some(10));
    h.s.history.nacked(5);
    h.nack(&[5]);
    assert_eq!(
        h.rec.events().last().unwrap(),
        "lost_frame 10",
        "past the horizon it can be named again"
    );

    h.s.rtt = Some(0.05);
    let now = h.clock;
    h.s.history.add(payload_packet(6), now - 1.0, Some(12));
    h.nack(&[6]);
    h.nack(&[6]);
    assert!(
        !h.rec.events().contains(&"lost_frame 12".to_string()),
        "before the repair had a round trip"
    );
    assert_eq!(h.tr.seqs()[h.tr.seqs().len() - 3..], [6, 6, 6]);
    h.s.history.age_repair(6, 0.1);
    h.s.history.repaired(6, now);
    h.nack(&[6]);
    assert!(
        !h.rec.events().contains(&"lost_frame 12".to_string()),
        "nor before a FlexFEC repair had"
    );
    h.s.history.age_repair(6, 0.1);
    h.tr.twcc.stand_queue(0.08);
    h.nack(&[6]);
    assert!(
        !h.rec.events().contains(&"lost_frame 12".to_string()),
        "nor while a repair may stand in the path's queue"
    );
    h.s.history.age_repair(6, 0.15);
    h.nack(&[6]);
    assert_eq!(h.rec.events().last().unwrap(), "lost_frame 12");
}

#[test]
fn a_retransmission_is_wrapped_as_rtx_under_its_own_transport_number() {
    let mut params = parameters("video/H264", false);
    let mut rtx = CodecParameters::new("video/rtx", 90000, 97);
    rtx.parameters.insert("apt".into(), "96".into());
    params.codecs.push(rtx);
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&params).unwrap();
    s.set_ssrcs(11, 22, 33);
    let mut tr = FakeTransport::new(1000.0);
    s.push_frame(
        EncodedFrame {
            data: h264_frame(),
            keyframe: true,
            ..Default::default()
        },
        &mut tr,
        1000.0,
    );
    let map = s.header_extensions().clone();
    let original = RtpPacket::parse(&Bytes::from(tr.rtp[0].clone()), &map).unwrap();
    s.handle_rtcp(
        &RtcpPacket::Rtpfb(RtpfbPacket::nack(1, 11, vec![original.sequence_number])),
        &mut tr,
        1000.1,
    );
    let copies: Vec<RtpPacket> = tr
        .media(97)
        .iter()
        .map(|d| RtpPacket::parse(&Bytes::from(d.clone()), &map).unwrap())
        .collect();
    assert_eq!(copies.len(), 2, "a first repair goes out twice");
    assert_eq!(copies[0].ssrc, 22);
    assert_eq!(
        copies[1].sequence_number,
        copies[0].sequence_number.wrapping_add(1)
    );
    let unwrapped = super::super::packet::unwrap_rtx(&copies[0], 96, 11);
    assert_eq!(unwrapped.sequence_number, original.sequence_number);
    assert_eq!(unwrapped.payload.to_bytes(), original.payload.to_bytes());
    let numbers: HashSet<Option<u16>> = [&original, &copies[0], &copies[1]]
        .iter()
        .map(|p| p.extensions.transport_sequence_number)
        .collect();
    assert_eq!(numbers.len(), 3, "each is a new packet on the wire");
    assert_eq!(s.packet_count(), 1, "the report counts media alone");
}

/// Under an AEAD profile the nonce is the SSRC and the sequence number: a copy that differs in
/// one header extension would be a second message under one nonce.
#[test]
fn a_retransmission_to_a_peer_without_rtx_is_the_packet_it_repeats() {
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&parameters("video/H264", false)).unwrap();
    s.rtx_payload_type = None;
    s.set_ssrcs(11, 22, 33);
    let mut tr = FakeTransport::new(1000.0);
    let frame = EncodedFrame {
        data: h264_frame(),
        keyframe: true,
        ..Default::default()
    };
    s.push_frame(frame, &mut tr, 1000.0);
    let map = s.header_extensions().clone();
    let original = tr.rtp[0].clone();
    let lost = RtpPacket::parse(&Bytes::from(original.clone()), &map).unwrap();
    assert!(lost.extensions.transport_sequence_number.is_some());
    let sent = tr.rtp.len();
    s.handle_rtcp(
        &RtcpPacket::Rtpfb(RtpfbPacket::nack(1, 11, vec![lost.sequence_number])),
        &mut tr,
        1000.1,
    );
    let copies = &tr.rtp[sent..];
    assert!(!copies.is_empty());
    assert!(copies.iter().all(|copy| *copy == original));
}

// ---- padding: the sender's side

#[test]
fn padding_resends_the_newest_large_packets_on_the_rtx_stream() {
    let source = |seq: u16| {
        let mut p = RtpPacket::new(96, seq, 0, 11);
        p.payload = Payload::from(vec![seq as u8; 1100]);
        p
    };
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&parameters("video/H264", false)).unwrap();
    s.set_ssrcs(11, 22, 33);
    let mut tr = FakeTransport::new(1000.0);
    tr.pad_allow = 3;
    assert_eq!(
        s.send_padding(100_000, &mut tr, 1000.0),
        0,
        "nothing pads before a packet was sent"
    );
    s.keep_padding_source(&payload_packet(999));
    assert!(
        s.padding_sources.is_empty(),
        "a small packet is no padding source"
    );
    for seq in 0..(PADDING_SOURCES as u16 + 2) {
        s.keep_padding_source(&source(1000 + seq));
    }
    assert!(
        s.padding_sources.len() == PADDING_SOURCES && s.padding_sources[0].sequence_number == 1002,
        "it keeps only the newest packets to pad with"
    );
    assert!(
        s.send_padding(100_000, &mut tr, 1000.0) == 0 && tr.twcc.window().padding_sent == 0,
        "nothing pads without RTX negotiated"
    );

    s.rtx_payload_type = Some(97);
    let got = s.send_padding(100_000, &mut tr, 1000.0);
    let map = s.header_extensions().clone();
    let packets: Vec<RtpPacket> = tr
        .padded
        .iter()
        .map(|d| RtpPacket::parse(&Bytes::from(d.clone()), &map).unwrap())
        .collect();
    assert!(
        packets.len() == 3
            && packets.iter().all(|p| p.payload_type == 97 && p.ssrc == 22)
            && got == tr.padded.iter().map(Vec::len).sum::<usize>(),
        "with RTX it resends its packets on the RTX stream while the pacer admits them: {} {got}",
        packets.len()
    );
    let originals: Vec<u16> = packets
        .iter()
        .map(|p| u16::from_be_bytes([p.payload.to_bytes()[0], p.payload.to_bytes()[1]]))
        .collect();
    assert_eq!(
        originals,
        vec![1002, 1003, 1004],
        "each carrying its original sequence number first"
    );
    assert!(
        packets
            .iter()
            .all(|p| p.extensions.transport_sequence_number.is_some())
            && tr.twcc.window().padding_sent == tr.twcc.window().bytes_sent
            && tr.twcc.window().padding_sent > 0,
        "numbered only once admitted, each as padding"
    );
    tr.pad_allow = 100;
    let got = s.send_padding(2500, &mut tr, 1000.0);
    assert!(
        (2500..2500 + 1300).contains(&got),
        "and stops at its budget: {got}"
    );
    tr.padded.clear();
    tr.pad_allow = 1;
    let first = tr.twcc.next(100, 1000.0).wrapping_add(1);
    assert!(s.send_train(600, false, &mut tr, 1000.0));
    assert_eq!(tr.padded.len(), 2, "a train is two packets at least");
    let arrivals = [Some(500.0), Some(512.0)];
    tr.twcc
        .process_feedback(&pack_twcc_fci(first, &arrivals, 0), 1000.2, 12_500.0);
    let (bytes, span_s) = tr.twcc.take_train().expect("both packets in");
    assert!(
        bytes > 2200 && (span_s - 0.012).abs() < 1e-6,
        "read by its first arrival and its last: {bytes} {span_s}"
    );
    assert_eq!(tr.twcc.take_train(), None, "once");
    assert!(!s.send_train(600, false, &mut tr, 1000.0), "none admitted");
    assert!(
        s.send_train(600, true, &mut tr, 1000.0),
        "ahead of the rest"
    );
    s.set_enabled(false);
    tr.pad_allow = 100;
    assert_eq!(
        s.send_padding(2500, &mut tr, 1000.0),
        0,
        "a paused page's sender pads nothing"
    );
}

// ---- a GOP reset: the sender's repairs

#[test]
fn an_abandoned_gop_is_gone_from_the_repairs() {
    let mut h = Harness::new(true, None, true, "video/H264");
    h.s.rtx_payload_type = Some(97);
    h.nack(&[1, 2]);
    assert_eq!(h.tr.attempts.len(), 4, "a first NACK's each sent twice");
    assert!((1..6).all(|s| !h.s.history.abandoned(s)));
    h.tr.refusals = VecDeque::from([false, true, false]);
    h.tr.attempts.clear();
    h.nack(&[1, 2, 3, 4]);
    assert_eq!(
        h.tr.attempts.len(),
        2,
        "a batch stops at the repair the pacer refused"
    );
    assert!((1..5).all(|s| h.s.history.abandoned(s)));
    assert_eq!(h.rec.events(), vec!["lost_frame 1"]);
    assert_ne!(
        h.tr.attempts[0], h.tr.attempts[1],
        "a repair goes out under its own number"
    );
    h.tr.attempts.clear();
    h.rec.clear();
    h.nack(&[3, 4]);
    assert!(
        h.tr.attempts.is_empty() && h.rec.events().is_empty(),
        "a late NACK for an abandoned packet is ignored"
    );
    for seq in [6, 7] {
        h.s.history.add(payload_packet(seq), 0.0, Some(seq));
    }
    h.nack(&[4, 7]);
    assert_eq!(h.tr.attempts.len(), 2, "a packet sent after is repaired");
    assert!(h.rec.events().is_empty());
    for seq in [40000, 40001] {
        h.s.history.add(payload_packet(seq), 0.0, Some(seq));
    }
    h.tr.attempts.clear();
    h.nack(&[40001]);
    assert_eq!(
        h.tr.attempts.len(),
        2,
        "half the numbering after an abandonment"
    );
    h.rec.clear();
    h.nack(&[99]);
    assert_eq!(h.rec.events(), vec!["pli"]);
}

// ---- resync

#[test]
fn a_pacer_cut_is_answered_without_a_key_frame() {
    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, false);
    h.send(3, Some(2), 30, false, false);
    h.send(4, Some(3), 40, false, false);
    h.on_wire(20, None);
    assert_eq!(
        h.s.in_flight,
        VecDeque::from([(30, 3), (40, 4)]),
        "frames whose last packet left"
    );
    let now = h.clock;
    assert!(
        h.s.pacer_resync(Some(25), &mut h.tr, now),
        "a reset cutting frames 3 and 4"
    );
    assert_eq!(h.rec.events(), vec![h.fid(3)]);
    assert_eq!(h.numbered(), HashSet::from([1, 2]));
    assert!(
        (1..5).all(|q| h.s.history.abandoned(q)),
        "the repairs of what was sent before it end"
    );
    assert_eq!(h.send(5, Some(4), 50, false, false), None);
    assert_eq!(h.send(6, Some(5), 60, false, false), None);
    assert_eq!(
        h.rec.events(),
        vec![h.fid(3)],
        "held back, the report not repeated, no key frame"
    );
    let resumed = h.send(7, Some(2), 70, false, false);
    assert_eq!(
        resumed,
        Some((4, Some(3))),
        "its descriptor points back past the two cut"
    );
    assert!(h.s.resync_since.is_none());

    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, false);
    let now = h.clock;
    h.s.pacer_resync(Some(15), &mut h.tr, now);
    h.clock += RESYNC_S + 0.01;
    h.send(3, Some(2), 30, false, false);
    assert!(
        h.rec.events().contains(&"pli".to_string()) && h.s.resync_since.is_some(),
        "never predicted past: the run holds later deltas until the requested key arrives"
    );

    let mut h = Harness::new(false, Some(true), true, "video/H264");
    h.s.in_flight.push_back((10, 1));
    let now = h.clock;
    assert!(
        !h.s.pacer_resync(Some(5), &mut h.tr, now),
        "without the descriptor"
    );
    assert!(h.rec.events().is_empty());
    let mut h = Harness::selective();
    let now = h.clock;
    assert!(
        !h.s.pacer_resync(Some(5), &mut h.tr, now),
        "with nothing described in flight"
    );
    let mut h = Harness::new(true, Some(false), true, "video/H264");
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, false);
    let now = h.clock;
    assert!(
        !h.s.pacer_resync(Some(15), &mut h.tr, now),
        "for the display's owner"
    );
    assert!(h.rec.events().is_empty());
}

#[test]
fn a_real_pacer_cut_reaches_the_sender_through_the_verdict() {
    let mut h = Harness::selective();
    let mut pacer = Pacer::new(8_000_000, h.clock);
    pacer.set_credit(0.0, h.clock);
    h.tr.pacer = Some(pacer);
    h.tr.real_backlog = true;
    h.tr.heard_at = 1e12;
    let frame = |id: u16, reference, key, size: usize| {
        let mut data = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        data.resize(5 + size, 0x88);
        EncodedFrame {
            data: Bytes::from(data),
            timestamp: u32::from(id) * 3000,
            keyframe: key,
            dependency: Some((id, reference)),
            ..Default::default()
        }
    };
    let now = h.clock;
    h.s.push_frame(frame(1, None, true, 20_000), &mut h.tr, now);
    // Past the 120 ms budget at the pace: the key frame sized the floor, so this overflows it.
    h.s.push_frame(frame(2, Some(1), false, 1_000_000), &mut h.tr, now);
    assert_eq!(h.s.resyncs, 1);
    assert!(
        h.s.key_sent_at.is_none(),
        "a reset does not leave the key it dropped answering later repairs"
    );
    let pacer = h.tr.pacer.as_ref().unwrap();
    assert_eq!(pacer.stats().resyncs, 1, "{:?}", pacer.snapshot());
    assert_eq!(
        pacer.stats().keyreqs,
        0,
        "no key frame on the shared stream"
    );
    assert!(!pacer.gop_dead());
    assert!(
        h.s.frame_ends
            .iter()
            .all(|(tag, _)| h.tr.twcc.history_seqs().contains(tag))
    );
    assert!(h.rec.events().contains(&h.fid(1)), "{:?}", h.rec.events());
    let now = h.clock;
    let room = h.tr.pacer.as_ref().unwrap().video_room();
    assert!(room > 0);
    let sent = h.tr.rtp.len();
    h.s.push_frame(frame(3, None, true, 2_000), &mut h.tr, now);
    assert!(h.tr.rtp.len() > sent, "video flows on");
}

#[test]
fn feedback_has_the_pacer_follow_the_path_of_a_page_beside_the_owner_it_leaves_frames_out_for() {
    // Whether the pacer follows the path after a frame and the feedback acknowledging it.
    let follows = |dd: bool, mime: &str, beside: bool, named: bool| {
        let mut h = Harness::new(dd, Some(true), true, mime);
        h.rec.0.lock().unwrap().beside = beside;
        h.tr.pacer = Some(Pacer::new(8_000_000, h.clock));
        h.tr.heard_at = 1e12;
        let mut data = vec![0, 0, 0, 1, 0x65];
        data.resize(5 + 6_000, 0x77);
        let frame = EncodedFrame {
            data: Bytes::from(data),
            timestamp: 3000,
            keyframe: true,
            dependency: named.then_some((1, None)),
            ..Default::default()
        };
        let now = h.clock;
        h.s.push_frame(frame, &mut h.tr, now);
        let sent = h.tr.attempts.len();
        assert!(sent > 0);
        let arrivals: Vec<Option<f64>> = (0..sent).map(|i| Some(1000.0 + i as f64 * 0.5)).collect();
        let feedback = RtpfbPacket::twcc(1, h.s.ssrc, pack_twcc_fci(0, &arrivals, 0));
        h.s.handle_rtcp(&RtcpPacket::Rtpfb(feedback), &mut h.tr, now + 0.05);
        h.tr.pacer.as_ref().unwrap().follows_path()
    };
    assert!(
        follows(true, "video/H264", true, true),
        "a page beside the owner"
    );
    assert!(
        follows(false, "video/H264", true, true),
        "H.264 without the descriptor, which frames are left out for by number"
    );
    assert!(
        !follows(true, "video/H264", false, true),
        "the owner, or a page alone"
    );
    assert!(
        !follows(true, "video/H264", true, false),
        "frames naming no reference, which are never left out"
    );
    assert!(
        !follows(false, "video/VP8", true, true),
        "a VP8 peer without the descriptor, whose frames are never left out"
    );
}

#[test]
fn a_receiver_pli_retires_stale_media_and_delivers_the_fresh_idr() {
    let mut h = Harness::new(true, Some(false), true, "video/H264");
    let mut pacer = Pacer::new(8_000_000, h.clock);
    pacer.set_credit(0.0, h.clock);
    h.tr.pacer = Some(pacer);
    let frame = |id: u16, reference, key, size: usize| {
        let mut data = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        data.resize(5 + size, if key { 0x77 } else { 0x66 });
        EncodedFrame {
            data: Bytes::from(data),
            timestamp: u32::from(id) * 3000,
            keyframe: key,
            dependency: Some((id, reference)),
            ..Default::default()
        }
    };
    let now = h.clock;
    h.s.push_frame(frame(1, None, true, 10_000), &mut h.tr, now);
    let mut original_key = Vec::new();
    h.tr.pacer
        .as_mut()
        .unwrap()
        .drain(now + 0.01, &mut original_key);
    assert!(!original_key.is_empty());
    h.tr.pacer
        .as_mut()
        .unwrap()
        .force_braked(super::super::pacer::MIN_PACE_BPS, now + 0.01);
    h.tr.pacer.as_mut().unwrap().set_credit(0.0, now + 0.01);
    h.clock = now + 0.01;
    h.s.push_frame(frame(2, Some(1), false, 20_000), &mut h.tr, h.clock);
    assert!(h.tr.pacer.as_ref().unwrap().bytes_queued() > 10_000);
    let transmitted_reference = h.tr.seqs()[0];
    h.s.history
        .add(payload_packet(transmitted_reference), now, Some(1));
    assert!(h.s.history.get(transmitted_reference).is_some());
    h.rec.0.lock().unwrap().events.clear();

    pli(&mut h);
    assert_eq!(
        plis(&h),
        1,
        "the original receiver request is the only request"
    );
    assert!(h.tr.pacer.as_ref().unwrap().gop_dead());
    assert_eq!(
        h.tr.pacer.as_ref().unwrap().video_room(),
        h.tr.pacer.as_ref().unwrap().video_cap()
    );
    assert!(
        h.s.history.get(transmitted_reference).is_some(),
        "transmitted reference history survives"
    );
    h.s.push_frame(frame(2, Some(1), false, 2_000), &mut h.tr, h.clock);
    assert!(
        !h.s.history.abandoned(transmitted_reference),
        "an intervening delta refusal does not abandon transmitted history"
    );
    let attempts_before_nack = h.tr.attempts.len();
    h.nack(&[transmitted_reference]);
    assert!(
        h.tr.attempts.len() > attempts_before_nack,
        "the NACK still finds its RTP history"
    );
    assert!(h.s.history.get(transmitted_reference).is_some());

    let attempted_before_idr = h.tr.rtp.len();
    h.s.push_frame(frame(3, None, true, 2_000), &mut h.tr, now + 0.01);
    assert!(!h.tr.pacer.as_ref().unwrap().gop_dead());
    assert!(
        h.s.history.abandoned(transmitted_reference),
        "only the actual replacement IDR ends the older repair epoch"
    );
    let fresh_sequence = h.tr.seqs()[attempted_before_idr];
    assert!(h.s.history.get(fresh_sequence).is_some());
    assert!(
        !h.s.history.abandoned(fresh_sequence),
        "the replacement IDR stays repairable"
    );
    h.s.push_frame(frame(4, None, true, 2_000), &mut h.tr, now + 0.02);
    assert!(
        !h.s.history.abandoned(fresh_sequence),
        "a later IDR cannot abandon the first unsent response's repair history"
    );
    let attempts_before_waiting_repair = h.tr.attempts.len();
    h.nack(&[fresh_sequence]);
    assert!(h.tr.attempts.len() > attempts_before_waiting_repair);
    h.tr.pacer
        .as_mut()
        .unwrap()
        .force_braked(8_000_000, h.clock);
    let burst = h.tr.pacer.as_ref().unwrap().burst_bytes();
    h.tr.pacer.as_mut().unwrap().set_credit(burst, now + 0.03);
    let mut completed_key = Vec::new();
    h.tr.pacer
        .as_mut()
        .unwrap()
        .drain(now + 0.03, &mut completed_key);
    let key_events = h.tr.pacer.as_mut().unwrap().take_events();
    h.s.apply_pacer_events(key_events, &mut h.tr.twcc);
    assert!(
        h.s.key_requested.is_none(),
        "the replacement was completely written"
    );
    h.s.push_frame(frame(5, None, true, 2_000), &mut h.tr, now + 0.04);
    assert!(
        !h.s.history.abandoned(fresh_sequence),
        "an unrequested natural H264 IDR preserves useful prior repair history"
    );
    let attempts_before_fresh_repair = h.tr.attempts.len();
    h.nack(&[fresh_sequence]);
    assert!(
        h.tr.attempts.len() > attempts_before_fresh_repair,
        "the replacement IDR enters the new repair epoch and can be retransmitted"
    );
    let mut wire = Vec::new();
    h.tr.pacer.as_mut().unwrap().drain(now + 0.1, &mut wire);
    let mut fresh: Vec<Vec<u8>> = h.tr.rtp[attempted_before_idr..].to_vec();
    fresh.extend(wire.into_iter().map(|packet| packet.data.to_vec()));
    assert!(!fresh.is_empty());
    let map = h.s.header_extensions().clone();
    let parsed: Vec<RtpPacket> = fresh
        .iter()
        .map(|packet| RtpPacket::parse(&Bytes::from(packet.clone()), &map).unwrap())
        .collect();
    let has_run = |byte| {
        parsed.iter().any(|packet| {
            packet.payload.pieces().iter().any(|piece| {
                piece
                    .windows(16)
                    .any(|window| window.iter().all(|b| *b == byte))
            })
        })
    };
    assert!(!has_run(0x66), "stale delta payloads stay out of recovery");
    assert!(
        has_run(0x77),
        "the reassembled fresh IDR payload reaches the wire"
    );
}

#[test]
fn an_older_queued_idr_preserves_stock_history_without_gated_recovery() {
    let mut h = Harness::new(true, Some(false), true, "video/H264");
    let mut pacer = Pacer::new(8_000_000, h.clock);
    pacer.set_credit(0.0, h.clock);
    h.tr.pacer = Some(pacer);
    let frame = |id: u16| {
        let mut data = vec![0, 0, 0, 1, 0x65];
        data.resize(2_005, 0x77);
        EncodedFrame {
            data: Bytes::from(data),
            timestamp: u32::from(id) * 3000,
            keyframe: true,
            dependency: Some((id, None)),
            ..Default::default()
        }
    };
    let now = h.clock;
    h.s.push_frame(frame(1), &mut h.tr, now);
    let old_sequence = h.tr.seqs()[0];
    h.s.history.add(payload_packet(old_sequence), now, Some(1));
    pli(&mut h);
    assert!(!h.s.response_history_pending);
    let burst = h.tr.pacer.as_ref().unwrap().burst_bytes();
    h.tr.pacer.as_mut().unwrap().set_credit(burst, now);
    let mut older_key = Vec::new();
    h.tr.pacer.as_mut().unwrap().drain(now, &mut older_key);
    let events = h.tr.pacer.as_mut().unwrap().take_events();
    h.s.apply_pacer_events(events, &mut h.tr.twcc);
    assert!(
        !h.s.response_history_pending,
        "ordinary queued IDR handling adds no gated epoch"
    );

    let previous = h.tr.rtp.len();
    h.s.push_frame(frame(2), &mut h.tr, now + 0.01);
    assert!(!h.s.history.abandoned(old_sequence));
    let response_sequence = h.tr.seqs()[previous];
    assert!(!h.s.history.abandoned(response_sequence));
}

#[test]
fn a_peer_without_room_is_left_frames_and_resynced() {
    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    assert!(h.send(2, Some(1), 20, false, false).is_some());
    h.behind(RESYNC_ROOM_FRAMES, 0.0);
    let reach = RESYNC_REACH_FRAMES as u16;
    let out: Vec<_> = (3..3 + reach - 1)
        .map(|n| h.send(n, Some(n - 1), 10 * n, false, false))
        .collect();
    assert!(out.iter().all(Option::is_none));
    assert_eq!(h.s.resync_first, Some(3));
    assert!(h.rec.events().is_empty(), "not told while it has no room");
    h.send(3 + reach - 1, Some(3 + reach - 2), 0, false, false);
    assert_eq!(h.rec.events(), vec![h.fid(3)], "at the reach it is told");
    let branch = h.send(20, Some(2), 200, false, false);
    assert_eq!(
        branch,
        Some((2, Some(1))),
        "the frame predicting past the run goes out"
    );
    assert!(h.s.resync_since.is_none());
    h.behind(0, RESYNC_LAG_S);
    assert_eq!(
        h.send(21, Some(20), 210, false, false),
        None,
        "a pacer that far behind has no room either"
    );
    assert_eq!(h.s.resync_first, Some(21));

    let mut h = Harness::new(true, Some(false), true, "video/H264");
    h.send(1, None, 10, true, false);
    h.behind(RESYNC_FAR_FRAMES, 5.0);
    assert!(
        (2..12).all(|n| h.send(n, Some(n - 1), 10 * n, false, false).is_some()),
        "the owner is sent every frame"
    );
    assert!(h.rec.events().is_empty());
}

/// An H.264 key frame: a sequence parameter set coding `frame_num` in `log2_minus4 + 4` bits
/// (none where `None`), cut to its first three bytes where `whole` is false, and an IDR slice.
fn coded_key_frame(log2_minus4: Option<u32>, whole: bool) -> Bytes {
    let mut out = Vec::new();
    if let Some(minus4) = log2_minus4 {
        let mut w = codecs::h264_skip::Writer::default();
        w.u(8, 66);
        w.u(16, 32);
        w.ue(0);
        w.ue(minus4);
        w.ue(2);
        w.ue(1);
        w.u(1, 0);
        w.ue(79);
        w.ue(44);
        w.u(1, 1);
        w.u(1, 1);
        w.u(1, 0);
        w.u(1, 0);
        w.raw(&[1]);
        let mut sps = w.nal(0x67);
        if !whole {
            sps.truncate(3);
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&sps);
    }
    out.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00]);
    Bytes::from(out)
}

#[test]
fn a_page_beside_the_owner_keeps_only_the_wraps_of_the_frame_num_range_its_stream_codes() {
    // Whether the frame `at` past a key frame coded `key` goes to a peer with no room for it.
    let kept = |beside: bool, key: &Bytes, at: u16| {
        let mut h = Harness::selective();
        h.rec.0.lock().unwrap().beside = beside;
        h.s.names_references = true;
        h.s.learn_frame_num_range(key);
        h.send(1, None, 10, true, false);
        for n in 2..=at {
            h.send(n, Some(n - 1), 10, false, false);
        }
        h.behind(RESYNC_ROOM_FRAMES, 0.0);
        h.send(at + 1, Some(at), 0, false, false).is_some()
    };
    let wrap = FRAME_NUM_WRAP as u16;
    assert!(
        kept(true, &coded_key_frame(Some(0), true), wrap),
        "a range of 16 wraps where the shortest does"
    );
    assert!(
        !kept(true, &coded_key_frame(Some(12), true), wrap),
        "a range of 65536 does not wrap there"
    );
    assert!(
        !kept(true, &coded_key_frame(Some(8), true), wrap),
        "nor does the 4096 a widened x264 stream codes"
    );
    assert!(
        kept(true, &coded_key_frame(Some(8), true), 4096),
        "which wraps 4096 frames past its key frame"
    );
    assert!(
        kept(false, &coded_key_frame(Some(12), true), wrap),
        "a peer whose pacer does not follow its path keeps the shortest range's wraps"
    );
    assert!(
        kept(true, &coded_key_frame(None, true), wrap),
        "a key frame without a sequence parameter set leaves the shortest range"
    );
    assert!(
        kept(true, &coded_key_frame(Some(12), false), wrap),
        "as does one whose set cannot be read"
    );

    // Nor is a run opened just ahead of the shortest range's wrap told at once.
    let mut h = Harness::selective();
    h.rec.0.lock().unwrap().beside = true;
    h.s.names_references = true;
    h.s.learn_frame_num_range(&coded_key_frame(Some(12), true));
    h.send(1, None, 10, true, false);
    for n in 2..wrap - 1 {
        h.send(n, Some(n - 1), 10, false, false);
    }
    h.behind(RESYNC_ROOM_FRAMES, 0.0);
    assert_eq!(h.send(wrap - 1, Some(wrap - 2), 0, false, false), None);
    assert!(h.rec.events().is_empty(), "{:?}", h.rec.events());
}

#[test]
fn a_frame_num_wrap_is_never_left_out() {
    let wrap = FRAME_NUM_WRAP as u16;
    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    for n in 2..wrap - 1 {
        h.send(n, Some(n - 1), 10 * n, false, false);
    }
    h.behind(RESYNC_ROOM_FRAMES, 0.0);
    let n = wrap - 1;
    h.send(n, Some(n - 1), 10 * n, false, false);
    assert_eq!(
        h.rec.events(),
        vec![h.fid(n)],
        "a run opened just ahead of it is reported at once"
    );
    assert!(h.send(n + 1, Some(n - 1), 0, false, false).is_some());
    assert!(h.send(n + 2, Some(n + 1), 0, false, false).is_some());

    let mut h = Harness::new(true, Some(true), true, "video/AV1");
    h.send(1, None, 10, true, false);
    for n in 2..wrap + 1 {
        h.send(n, Some(n - 1), 10 * n, false, false);
    }
    h.behind(RESYNC_ROOM_FRAMES, 0.0);
    assert_eq!(
        h.send(wrap + 1, Some(wrap), 0, false, false),
        None,
        "a codec without frame_num"
    );
    assert!(h.rec.events().is_empty());
}

#[test]
fn a_peer_far_behind_is_answered_once_it_has_room() {
    let reach = RESYNC_REACH_FRAMES as u16;
    let mut h = Harness::new(true, Some(true), false, "video/H264");
    h.send(1, None, 10, true, false);
    h.behind(RESYNC_FAR_FRAMES, 0.0);
    for n in 2..4 + reach {
        h.send(n, Some(n - 1), 10 * n, false, false);
    }
    assert!(h.rec.events().is_empty(), "not answered at the reach");
    h.behind(0, 0.0);
    let n = 4 + reach;
    h.send(n, Some(n - 1), 0, false, false);
    assert!(
        h.rec.events().is_empty(),
        "a run past the reach waits while its requests are spent"
    );
    h.rec.set_taken(true);
    h.send(n + 1, Some(n), 0, false, false);
    assert_eq!(h.rec.events(), vec!["resync 2 false"]);

    for mime in ["video/AV1", "video/H264"] {
        let mut h = Harness::new(true, Some(true), false, mime);
        h.send(1, None, 10, true, false);
        h.send(2, Some(1), 20, false, true);
        h.behind(RESYNC_FAR_FRAMES, 0.0);
        for n in 3..5 + reach {
            h.send(n, Some(n - 1), 10 * n, false, false);
        }
        h.behind(0, 0.0);
        h.send(5 + reach, Some(4 + reach), 0, false, false);
        assert_eq!(
            h.rec.events(),
            vec![h.fid(3)],
            "where anchors run, within reach: {mime}"
        );
    }

    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.tr.backlog = (0, 2.0 * RESYNC_LAG_S, RESYNC_LOSS_S / 2.0);
    for n in 2..3 + reach {
        h.send(n, Some(n - 1), 10 * n, false, false);
    }
    assert!(
        h.rec.events().is_empty(),
        "a path losing packets behind a standing queue"
    );
    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.tr.backlog = (0, 0.0, RESYNC_LOSS_S / 2.0);
    assert!(
        h.send(2, Some(1), 20, false, false).is_some(),
        "loss with no queue takes no room away"
    );
}

#[test]
fn anchors_go_without_room_and_end_a_run() {
    let reach = RESYNC_REACH_FRAMES as u16;
    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, false);
    h.behind(RESYNC_ROOM_FRAMES, 0.0);
    assert!(h.send(3, Some(2), 30, false, true).is_some() && h.s.resync_since.is_none());
    let out: Vec<_> = (4..4 + reach - 1)
        .map(|n| h.send(n, Some(n - 1), 10 * n, false, false))
        .collect();
    assert!(
        out.iter().all(Option::is_none) && h.s.resync_first == Some(4) && h.rec.events().is_empty()
    );
    assert!(
        h.send(20, Some(3), 200, false, true).is_some() && h.s.resync_since.is_none(),
        "the next anchor ends the run"
    );
    h.send(21, Some(20), 210, false, false);
    h.behind(RESYNC_FAR_FRAMES, 0.0);
    assert_eq!(
        h.send(30, Some(3), 300, false, true),
        None,
        "a peer too far behind is not sent one"
    );
    assert_eq!(h.s.resync_first, Some(30));
    h.behind(0, 0.0);
    h.send(31, Some(30), 310, false, false);
    assert_eq!(h.rec.events(), vec![h.fid(30)]);
    h.on_wire(0, None);
    h.rec.clear();
    h.on_wire(0, Some(20));
    assert_eq!(
        h.rec.events(),
        vec!["out 20 false"],
        "a frame whose last packet leaves"
    );
    h.s.frame_numbers.clear();
    for n in 100..170 {
        h.s.describe(n, (n != 100).then(|| n - 1), n == 100);
    }
    assert!(
        h.s.describe(200, Some(100), false).is_some(),
        "numbered for longer than the recent ones"
    );
}

#[test]
fn an_anchored_run_waits_longer_for_a_key_frame() {
    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.behind(RESYNC_FAR_FRAMES, 0.0);
    assert_eq!(
        h.send(2, Some(1), 20, false, false),
        None,
        "left out where far behind"
    );
    assert!(h.s.resync_since.is_some());
    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, false);
    h.behind(RESYNC_ROOM_FRAMES, 0.0);
    h.send(3, Some(2), 30, false, true);
    h.send(4, Some(3), 40, false, false);
    h.behind(RESYNC_FAR_FRAMES, 0.0);
    h.send(5, Some(4), 50, false, false);
    h.clock += RESYNC_S + 0.5;
    h.send(6, Some(5), 60, false, false);
    assert!(!h.rec.events().contains(&"pli".to_string()));
    h.clock += RESYNC_ANCHORED_S;
    h.send(7, Some(6), 70, false, false);
    assert!(h.rec.events().contains(&"pli".to_string()));
}

#[test]
fn selective_repair_redrives_share_only_a_legitimate_key_frame() {
    let mut slow = Harness::selective();
    let mut healthy = Harness::new(true, Some(false), true, "video/H264");
    let start = slow.clock;
    for h in [&mut slow, &mut healthy] {
        h.send(1, None, 10, true, false);
        h.send(2, Some(1), 20, false, true);
    }
    slow.s.key_sent_at = Some(start);
    slow.behind(RESYNC_FAR_FRAMES, 3.0);
    let mut sync_reference = 2;
    let mut reference = sync_reference;
    let mut next = 3;
    let mut key_times = Vec::new();
    let step = RESYNC_ANCHORED_S + 0.01;
    for _ in 0..3 {
        if slow.s.resync_since.is_none() {
            let blocked = next;
            next += 1;
            assert_eq!(
                slow.send(blocked, Some(sync_reference), 0, false, false),
                None,
                "blocked frame {blocked}"
            );
            reference = blocked;
        }
        slow.clock += step;
        let redrive = next;
        next += 1;
        assert_eq!(
            slow.send(redrive, Some(reference), 0, false, false),
            None,
            "redrive frame {redrive}"
        );
        reference = redrive;
        if plis(&slow) > key_times.len() {
            key_times.push(slow.clock);
            assert_eq!(
                slow.send(next, Some(reference), 0, false, false),
                None,
                "a delta still waiting on that key stays in the run"
            );
            next += 1;
            assert_eq!(
                plis(&slow),
                key_times.len(),
                "a pre-key redrive does not bypass the pending-key guard"
            );
            for h in [&mut slow, &mut healthy] {
                assert!(h.send(next, None, 0, true, false).is_some());
            }
            slow.s.key_sent_at = Some(slow.clock);
            sync_reference = next;
            reference = next;
            next += 1;
        } else {
            slow.behind(RESYNC_FAR_FRAMES, 30.0);
        }
    }
    assert_eq!(
        key_times.len(),
        1,
        "a queued key answers one redrive window, then starvation earns exactly one new key"
    );
    assert!((key_times[0] - start - 2.0 * step).abs() < 1e-9);
    slow.behind(0, 0.0);
    assert!(
        slow.send(next, Some(sync_reference), 0, false, false)
            .is_some(),
        "a frame predicting past the held run still recovers without another key"
    );
}

#[test]
fn a_held_resync_defers_only_one_repair_window() {
    let mut h = Harness::selective();
    let start = h.clock;
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, true);
    h.send(3, Some(2), 30, false, false);
    h.hold(&[1, 2]);
    h.s.held_at = start;
    h.behind(RESYNC_FAR_FRAMES, 3.0);
    let mut reference = 3;
    let mut next = 4;
    let step = RESYNC_ANCHORED_S + 0.01;
    for expected in 0..3 {
        if h.s.resync_since.is_none() {
            assert_eq!(h.send(next, Some(reference), 0, false, false), None);
            reference = next;
            next += 1;
        }
        h.clock += step;
        assert_eq!(h.send(next, Some(reference), 0, false, false), None);
        reference = next;
        next += 1;
        assert_eq!(
            plis(&h),
            usize::from(expected == 2),
            "one actual resync and one waiting window precede a legitimate key request"
        );
    }
    assert_eq!(plis(&h), 1, "held frames never defer starvation forever");
    h.behind(0, 0.0);
    assert!(h.send(next, Some(2), 0, false, false).is_some());
}

#[test]
fn quiet_feedback_advances_deferred_and_pending_key_runs() {
    for queued in [true, false] {
        for kind in 0..=2 {
            let mut h = Harness::selective();
            h.send(1, None, 10, true, false);
            h.send(2, Some(1), 20, false, true);
            h.s.key_sent_at = queued.then_some(h.clock);
            h.behind(RESYNC_FAR_FRAMES, 3.0);
            assert_eq!(h.send(3, Some(2), 0, false, false), None);
            let step = RESYNC_ANCHORED_S + 0.01;
            h.clock += step;
            assert_eq!(h.send(4, Some(3), 0, false, false), None);
            let before = usize::from(!queued);
            assert_eq!(plis(&h), before, "setup for queued={queued}, kind={kind}");
            assert!(h.s.resync_since.is_some());
            h.clock += step;
            match kind {
                2 => h.nack(&[9999]),
                _ => {
                    let packet = RtcpPacket::Psfb(PsfbPacket {
                        fmt: if kind == 0 {
                            RTCP_PSFB_PLI
                        } else {
                            RTCP_PSFB_FIR
                        },
                        ssrc: 1,
                        media_ssrc: 2,
                        fci: vec![],
                    });
                    h.s.handle_rtcp(&packet, &mut h.tr, h.clock);
                }
            }
            assert_eq!(
                plis(&h),
                before + 1,
                "quiet feedback must advance the expired run: queued={queued}, kind={kind}"
            );
            assert!(h.s.resync_since.is_some());
            match kind {
                2 => h.nack(&[9999]),
                _ => {
                    let packet = RtcpPacket::Psfb(PsfbPacket {
                        fmt: if kind == 0 {
                            RTCP_PSFB_PLI
                        } else {
                            RTCP_PSFB_FIR
                        },
                        ssrc: 1,
                        media_ssrc: 2,
                        fci: vec![],
                    });
                    h.s.handle_rtcp(&packet, &mut h.tr, h.clock);
                }
            }
            assert_eq!(
                plis(&h),
                before + 1,
                "nested repair must not duplicate the outer request: queued={queued}, kind={kind}"
            );
        }
    }
}

#[test]
fn a_page_asking_for_a_key_frame_out_of_a_dark_link_is_answered_by_the_frames_on_their_way() {
    let beside = || {
        let mut h = Harness::selective();
        h.rec.0.lock().unwrap().beside = true;
        h.s.names_references = true;
        h
    };
    let mut h = beside();
    let t = h.clock;
    let dark = t - REQUEST_DARK_S - 0.01;
    h.tr.twcc.set_link_times(dark, t);
    pli(&mut h);
    assert_eq!(plis(&h), 0, "no feedback while this sender sent");
    h.tr.twcc.set_link_times(t - 0.05, t);
    pli(&mut h);
    assert_eq!(plis(&h), 1, "its repeat once the link is back");
    h.tr.twcc.set_link_times(t - REQUEST_DARK_S + 0.05, t);
    pli(&mut h);
    assert_eq!(plis(&h), 2, "a silence shorter than the link's");
    h.tr.twcc.set_link_times(dark, dark);
    pli(&mut h);
    assert_eq!(plis(&h), 3, "nothing sent since the last report");
    h.tr.twcc.set_link_times(dark, t);
    h.s.wire_lost_at = Some(t - 0.3);
    pli(&mut h);
    assert_eq!(plis(&h), 4, "a frame lost past repair");
    h.s.wire_lost_at = None;
    h.tr.twcc.set_link_times(t - 0.01, t);
    h.tr.twcc.seed_sent(41, 1200, t - 0.1);
    h.s.link_back = Some((t - 0.01, Some(41)));
    pli(&mut h);
    assert_eq!(
        plis(&h),
        4,
        "the link back, and the frame sent through its silence still crossing it"
    );
    h.s.link_back = Some((t - 0.01, Some(99)));
    pli(&mut h);
    assert_eq!(plis(&h), 5, "the frame arrived");
    h.s.link_back = Some((t - RESYNC_S - 0.01, Some(41)));
    pli(&mut h);
    assert_eq!(plis(&h), 6, "a crossing longer than any wait it answers");

    let mut o = Harness::new(true, Some(false), true, "video/H264");
    o.tr.twcc.set_link_times(dark, t);
    pli(&mut o);
    assert_eq!(plis(&o), 1, "the owner's request");
    let mut a = Harness::selective();
    a.s.names_references = true;
    a.tr.twcc.set_link_times(dark, t);
    pli(&mut a);
    assert_eq!(plis(&a), 1, "a page alone on its stream");
    let mut b = beside();
    b.s.names_references = false;
    b.tr.twcc.set_link_times(dark, t);
    pli(&mut b);
    assert_eq!(
        plis(&b),
        1,
        "a page beside the owner its frames are not left out for"
    );
}

#[test]
fn a_loss_past_repair_is_resynced_from_the_newest_frame_held() {
    let frames = |h: &mut Harness| {
        for n in 1..6 {
            h.send(n, (n != 1).then(|| n - 1), 10 * n, n == 1, n == 3);
        }
    };
    let mut h = Harness::selective();
    frames(&mut h);
    assert!(
        !h.resync(),
        "holding no frame, with no key frame on its way"
    );
    h.s.stall_since = None;
    h.hold(&[1, 2, 3]);
    let t = h.clock;
    h.tr.twcc.set_link_times(t - RESYNC_DARK_S - 0.01, t);
    assert!(
        h.resync() && h.rec.events().is_empty() && h.s.stall_since.is_none(),
        "a dark link"
    );
    h.tr.twcc
        .set_link_times(t - RESYNC_DARK_S - 0.01, t - RESYNC_DARK_S - 0.01);
    assert!(h.resync(), "sent nothing since its last report");
    assert_eq!(h.rec.events(), vec![h.fid(4)]);
    assert!(!h.s.frame_numbers.contains(&4));
    h.tr.twcc.set_link_times(f64::INFINITY, 0.0);
    assert_eq!(
        h.send(6, Some(5), 60, false, false),
        None,
        "the frames after it are held back"
    );
    assert!(
        h.resync() && h.rec.events() == vec![h.fid(4)],
        "answered by the run"
    );
    let mut starved = false;
    for _ in 0..3 {
        h.clock += RESYNC_ANCHORED_S / 2.0;
        starved = h.resync();
    }
    assert!(starved, "requests while it holds nothing new are no stall");
    h.s.held_at = h.clock;
    h.clock += RESYNC_ANCHORED_S / 2.0;
    h.resync();
    h.s.held_at = h.clock;
    h.clock += RESYNC_ANCHORED_S / 2.0 + 0.1;
    assert!(
        !h.resync(),
        "a stall past RESYNC_ANCHORED_S while it holds what it is sent"
    );

    let mut h = Harness::selective();
    frames(&mut h);
    h.hold(&[1, 2, 3]);
    h.resync();
    h.hold(&[5]);
    h.s.close_run();
    h.rec.clear();
    assert!(
        h.resync() && h.rec.events().is_empty(),
        "a frame held after a resync let it go is passed over"
    );

    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, true);
    h.s.held.clear();
    h.s.key_sent_at = Some(h.clock);
    h.s.rtt = Some(0.8);
    h.clock += 1.5;
    assert!(
        h.resync(),
        "a key frame on its way is waited for a round trip past its queue"
    );
    h.clock += 0.2;
    assert!(!h.resync(), "and asked again past that");

    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, true);
    for (n, reference) in [(3, 2), (4, 3), (5, 1), (6, 5)] {
        h.send(n, Some(reference), 10 * n, false, false);
        h.unheld(n, Some(reference), false, &[]);
    }
    h.hold(&[1, 2]);
    assert!(h.resync());
    assert_eq!(
        h.rec.events(),
        vec![h.fid(5)],
        "the newest predicting from none of the others"
    );

    let mut h = Harness::selective();
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, true);
    h.send(3, None, 30, true, false);
    assert!(h.s.anchored, "a key frame leaves the stream anchored");
    let mut o = Harness::new(true, Some(false), true, "video/H264");
    o.send(1, None, 10, true, false);
    o.send(2, Some(1), 20, false, true);
    o.hold(&[1]);
    assert!(!o.resync(), "the display's owner always is left one");
}

#[test]
fn a_frame_is_held_once_reported_and_its_reference_is() {
    let mut h = Harness::new(true, None, true, "video/H264");
    h.unheld(1, None, true, &[(100, 1), (101, 2)]);
    h.unheld(2, Some(1), false, &[(102, 3)]);
    h.unheld(3, Some(2), false, &[(103, 4), (104, 5)]);
    let t = h.clock;
    for seq in [100, 101, 103, 104] {
        h.tr.twcc.mark_arrived(seq, t);
    }
    h.s.confirm(&mut h.tr, t);
    assert_eq!(h.rec.events(), vec!["held 1 true"]);
    assert_eq!(
        h.s.unheld.iter().map(|u| u.frame_id).collect::<Vec<_>>(),
        vec![2, 3]
    );
    h.s.rtx_twcc.insert(3, 110);
    h.tr.twcc.mark_arrived(110, t);
    h.s.confirm(&mut h.tr, t);
    assert_eq!(
        h.rec.events(),
        vec!["held 1 true", "held 2 false", "held 3 false"]
    );
    assert!(
        h.s.unheld.is_empty(),
        "a retransmission received holds the packet it repairs"
    );
    h.unheld(4, Some(3), false, &[(120, 6)]);
    h.clock += HELD_S + 0.01;
    let t = h.clock;
    h.tr.twcc.mark_arrived(120, t);
    h.s.confirm(&mut h.tr, t);
    assert!(
        h.rec.events().last().unwrap() == "held 3 false" && h.s.unheld.is_empty(),
        "never past HELD_S"
    );

    let mut h = Harness::new(true, None, true, "video/H264");
    h.unheld(1, None, true, &[(1000, 1)]);
    for n in 2..200 {
        h.unheld(n, Some(1), false, &[(1000 + n, n)]);
    }
    let t = h.clock;
    for seq in 1000..1200 {
        h.tr.twcc.mark_arrived(seq, t);
    }
    h.s.confirm(&mut h.tr, t);
    assert_eq!(
        h.rec.events().len(),
        199,
        "predicting from the key frame, however many were held since"
    );
}

#[test]
fn a_peer_without_the_descriptor_is_served_in_order() {
    assert!(
        Harness::new(false, None, true, "video/H264")
            .s
            .numbers_frames()
    );
    assert!(
        Harness::new(true, None, true, "video/VP8")
            .s
            .numbers_frames()
    );
    assert!(
        !Harness::new(false, None, true, "video/VP8")
            .s
            .numbers_frames()
    );
    let reach = RESYNC_REACH_FRAMES as u16;
    let mut h = Harness::new(false, Some(true), true, "video/H264");
    h.send(1, None, 10, true, false);
    h.send(2, Some(1), 20, false, false);
    h.behind(RESYNC_ROOM_FRAMES, 0.0);
    let out: Vec<_> = (3..3 + reach)
        .map(|n| h.send(n, Some(n - 1), 10 * n, false, false))
        .collect();
    assert!(out.iter().all(Option::is_none));
    assert_eq!(h.rec.events(), vec![h.fid(3)]);
    assert_eq!(h.send(30, Some(2), 300, false, false), Some((2, Some(1))));
    h.s.anchored = true;
    h.hold(&[1, 2]);
    assert!(!h.resync(), "its receiver decodes nothing past the hole");

    let mut h = Harness::new(false, None, true, "video/H264");
    h.unheld(1, None, true, &[(100, 1)]);
    h.unheld(2, Some(1), false, &[(101, 2)]);
    h.unheld(3, Some(1), false, &[(102, 3)]);
    let t = h.clock;
    h.tr.twcc.mark_arrived(100, t);
    h.tr.twcc.mark_arrived(102, t);
    h.s.confirm(&mut h.tr, t);
    assert_eq!(
        h.rec.events(),
        vec!["held 1 true"],
        "only once it holds every frame sent before"
    );
    h.s.unheld.push_back(Unheld {
        frame_id: 4,
        reference: Some(1),
        keyframe: false,
        sent_at: t + HELD_S,
        packets: vec![(103, 4)],
    });
    h.clock += HELD_S + 0.01;
    let t = h.clock;
    h.tr.twcc.mark_arrived(103, t);
    h.s.confirm(&mut h.tr, t);
    assert_eq!(h.rec.events(), vec!["held 1 true"]);
    assert_eq!(
        h.s.unheld.iter().map(|u| u.frame_id).collect::<Vec<_>>(),
        vec![4]
    );
    assert!(h.s.unheld_gap);
}

#[test]
fn a_nack_whose_repairs_would_overflow_the_queue_is_past_repair() {
    let mut h = Harness::selective();
    h.tr.room = Some(7);
    assert!(h.s.past_repair(&[1, 2, 3, 4], &mut h.tr));
    assert!(!h.s.past_repair(&[1, 2, 3], &mut h.tr));
    let mut o = Harness::new(true, Some(false), true, "video/H264");
    o.tr.room = Some(0);
    assert!(
        !o.s.past_repair(&[1, 2, 3, 4], &mut o.tr),
        "the owner's is repaired"
    );
}

// ---- `still_request`

struct Still(Harness);

impl Still {
    fn new() -> Self {
        let mut h = Harness::new(true, None, true, "video/H264");
        h.s.rtt = Some(0.02);
        h.rec.0.lock().unwrap().log_sent = true;
        h.s.frame_handed = Some(40);
        h.s.frame_left = Some((40, h.clock - 0.4));
        let t = h.clock;
        h.tr.twcc.seed_sent(41, 1200, t);
        Self(h)
    }

    /// Whether a request `after` seconds past the last one is answered with a key frame.
    fn ask(&mut self, fmt: u8, after: f64) -> bool {
        let h = &mut self.0;
        h.s.key_asked_at = h.clock - after;
        let before = h.rec.events().len();
        let packet = RtcpPacket::Psfb(PsfbPacket {
            fmt,
            ssrc: 1,
            media_ssrc: 2,
            fci: vec![],
        });
        h.s.handle_rtcp(&packet, &mut h.tr, h.clock);
        h.rec.events().len() > before
    }

    fn pli(&mut self) -> bool {
        self.ask(RTCP_PSFB_PLI, 0.4)
    }

    /// Frame `seq`, its encode begun at `encoded`, leaves now.
    fn left(&mut self, seq: u16, keyframe: bool, encoded: f64) {
        let h = &mut self.0;
        h.s.frame_handed = Some(seq);
        h.s.note_frame_end(
            seq,
            FrameEnd {
                keyframe,
                timing: Some(FrameTiming {
                    capture_ns: 1,
                    encode_start_ns: (encoded * 1e9) as i64,
                    encode_end_ns: 0,
                }),
                captured_ns: 5,
                size: 100,
                packets: 0,
                frame_id: None,
            },
        );
        h.s.frame_left(seq, h.clock);
    }
}

#[test]
fn a_receivers_wait_on_a_still_screen_costs_no_key_frame() {
    let mut s = Still::new();
    let t = s.0.clock;
    assert!(!s.pli(), "400 ms after an acknowledged frame");
    assert!(
        !s.ask(RTCP_PSFB_PLI, 0.375) && !s.ask(RTCP_PSFB_PLI, 0.375),
        "nor its repeats"
    );
    assert!(!s.ask(RTCP_PSFB_FIR, 0.4), "a FIR is the same wait");
    assert!(
        s.ask(RTCP_PSFB_PLI, STILL_REQUEST_S - 0.13),
        "sooner is a failed decode"
    );
    s.0.s.frame_left = Some((40, t - STILL_REQUEST_S + 0.05));
    assert!(s.pli(), "close behind the frame");
    s.0.s.rtt = Some(0.3);
    s.0.s.frame_left = Some((40, t - 0.4));
    assert!(s.pli(), "the round trip is part of the wait");
    s.0.s.frame_left = Some((40, t - 0.6));
    assert!(!s.pli(), "past it the request is the wait again");
    s.0.s.rtt = None;
    assert!(!s.pli(), "an unmeasured round trip counts as none");
    s.0.s.frame_handed = Some(42);
    assert!(s.pli(), "the newest frame still in the pacer");
    s.0.s.frame_handed = Some(41);
    s.0.s.frame_left = Some((41, t - 0.4));
    assert!(s.pli(), "a last packet the peer never acknowledged");
    s.0.s.frame_handed = Some(40);
    s.0.s.frame_left = Some((40, t - 0.4));
    s.0.s.lost_at = Some(t - 1.0);
    assert!(s.pli(), "after the peer lost a frame past repair");
    s.left(43, false, t - 1.1);
    s.0.s.frame_left = Some((43, t - 0.4));
    assert!(
        s.0.s.lost_at.is_some() && s.pli(),
        "a frame coded before the loss"
    );
    s.left(44, false, t - 0.99);
    s.0.s.frame_left = Some((44, t - 0.4));
    assert!(
        s.0.s.lost_at.is_none() && !s.pli(),
        "one coded after it predicts past the loss"
    );
    s.0.s.lost_at = Some(t);
    s.left(45, true, 0.0);
    assert!(s.0.s.lost_at.is_none(), "a key frame on the wire");
    s.0.s.lost_at = Some(t);
    s.left(47, false, 0.0);
    assert!(
        s.0.s.lost_at.is_some(),
        "a frame with no encode instant never clears a loss"
    );
    assert!(
        s.0.rec
            .events()
            .iter()
            .filter(|e| e.starts_with("sent"))
            .all(|e| e == "sent 5 100")
    );
    assert_eq!(s.0.s.frame_left, Some((47, t)));

    let mut s = Still::new();
    s.0.s.set_enabled(false);
    let t = s.0.clock;
    s.0.s.push_frame(
        EncodedFrame {
            data: h264_frame(),
            ..Default::default()
        },
        &mut s.0.tr,
        t,
    );
    assert_eq!(
        s.0.s.frame_left, None,
        "a frame this peer is not sent leaves none on the wire"
    );
    let mut s = Still::new();
    s.0.tr.heard_at = t - PEER_SILENCE_S - 1.0;
    s.0.s.push_frame(
        EncodedFrame {
            data: h264_frame(),
            ..Default::default()
        },
        &mut s.0.tr,
        t,
    );
    assert_eq!(s.0.s.frame_left, None, "nor one to a peer gone silent");
    assert!(s.0.tr.rtp.is_empty());
    s.0.tr.heard_at = t + 1.0;
    s.0.s.push_frame(
        EncodedFrame {
            data: h264_frame(),
            ..Default::default()
        },
        &mut s.0.tr,
        t + 1.0,
    );
    assert!(
        s.0.rec.events().contains(&"pli".to_string()),
        "its first packet back asks for a key frame"
    );
    assert!(!s.0.tr.rtp.is_empty());
    assert!(
        s.0.tr.twcc.acked(100) && !s.0.tr.twcc.acked(41),
        "a packet awaiting feedback is unacknowledged"
    );
}

/// A screen that stood still behind frame 40 for `left_s`, on a round trip of 100 ms, to a peer that
/// asked behind a still screen before or did not.
fn stood_still(left_s: f64, asks_while_still: bool) -> Still {
    let mut s = Still::new();
    s.0.s.rtt = Some(0.1);
    s.0.s.rtt_least = Some(0.1);
    s.0.s.frame_handed = Some(40);
    s.0.s.frame_left = Some((40, s.0.clock - left_s));
    s.0.s.asks_while_still = asks_while_still;
    s
}

/// The frame that ends it is handed over now.
fn next_frame(s: &mut Still) {
    let t = s.0.clock;
    let before = s.0.s.frame_handed;
    let frame = EncodedFrame {
        data: h264_frame(),
        ..Default::default()
    };
    s.0.s.push_frame(frame, &mut s.0.tr, t);
    assert_ne!(s.0.s.frame_handed, before, "the frame went out");
}

#[test]
fn a_request_that_crossed_the_frame_ending_a_still_screen_costs_no_key_frame() {
    let mut s = stood_still(0.5, true);
    next_frame(&mut s);
    s.0.clock += 0.05;
    assert!(!s.pli(), "sent before the peer had the frame");
    next_frame(&mut s);
    s.0.clock += 0.04;
    assert!(!s.pli(), "nor for the frames behind it");
    s.0.clock += 0.02 + KEY_MARGIN_S;
    assert!(s.pli(), "the round trip on, it can be about that frame");

    let mut s = stood_still(0.5, true);
    next_frame(&mut s);
    s.0.clock += 0.05;
    assert!(
        s.ask(RTCP_PSFB_PLI, STILL_REQUEST_S - 0.13),
        "sooner after the last than a wait repeats"
    );
    let mut s = stood_still(0.5, true);
    s.0.s.lost_at = Some(s.0.clock - 0.2);
    next_frame(&mut s);
    s.0.clock += 0.05;
    assert!(s.pli(), "after the peer lost a frame past repair");
    let mut s = stood_still(0.5, true);
    s.0.s.frame_handed = Some(41);
    s.0.s.frame_left = Some((41, s.0.clock - 0.5));
    next_frame(&mut s);
    s.0.clock += 0.05;
    assert!(s.pli(), "behind a frame the peer never acknowledged");
    let mut s = stood_still(0.1, true);
    next_frame(&mut s);
    s.0.clock += 0.05;
    assert!(s.pli(), "no still screen before it");
    let mut s = stood_still(0.5, true);
    next_frame(&mut s);
    s.0.s.frame_withheld();
    s.0.clock += 0.05;
    assert!(s.pli(), "a frame this peer was not sent since");
}

/// Nothing follows the frame until the screen changes again, so nothing tells the peer that it is
/// missing.
#[test]
fn a_crossed_request_sends_the_end_of_an_unacknowledged_frame_again() {
    let number = |packet: &Vec<u8>| [packet[2], packet[3]];
    let mut s = stood_still(0.5, true);
    next_frame(&mut s);
    s.0.clock += 0.05;
    let sent = s.0.tr.rtp.clone();
    assert!(!s.pli());
    let again: Vec<_> = s.0.tr.rtp[sent.len()..].iter().map(number).collect();
    assert_eq!(again, [number(&sent[sent.len() - 1])]);
    let last = u16::from_be_bytes(again[0]);
    assert!(
        !s.0.s.history.unrepaired(last, s.0.clock + 0.07, 0.1),
        "a NACK within a round trip of it does not say that it was lost too"
    );

    s.0.s.frame_handed = Some(40);
    s.0.s.frame_left = Some((40, s.0.clock));
    let sent = s.0.tr.rtp.len();
    assert!(!s.pli());
    assert_eq!(s.0.tr.rtp.len(), sent, "one the peer acknowledged is not");
}

/// The native client asks as a frame arrives that it cannot decode, and never behind a still
/// screen. Read as a wait, its request would go unanswered at every change.
#[test]
fn a_peer_that_asks_only_about_a_frame_gets_its_key_frame() {
    let mut s = stood_still(0.6, false);
    next_frame(&mut s);
    s.0.clock += 0.102;
    assert!(s.ask(RTCP_PSFB_PLI, 1.2), "a round trip after the frame");
    let mut s = stood_still(0.6, false);
    s.0.s.rtt = Some(0.2);
    next_frame(&mut s);
    s.0.clock += 0.102;
    assert!(s.pli(), "nor does a queue on the path make it a wait");
    let mut s = stood_still(0.6, false);
    next_frame(&mut s);
    s.0.clock += 0.085;
    assert!(!s.pli(), "too soon to be about the frame");

    let mut s = stood_still(1.0, false);
    assert!(!s.ask(RTCP_PSFB_PLI, 0.7), "the wait's first request");
    assert!(!s.0.s.asks_while_still);
    assert!(!s.ask(RTCP_PSFB_PLI, 0.375), "and its second");
    assert!(s.0.s.asks_while_still, "with no frame between them");
    next_frame(&mut s);
    s.0.clock += 0.102;
    assert!(!s.pli(), "so this one is the wait's too");
}

/// A path cut under a fast stream stops the sender well inside the silence, before the numbers
/// run half their range ahead of what the peer holds; one still heard is never held up.
#[test]
fn a_peer_unheard_for_a_quarter_of_the_sequence_range_is_sent_nothing_more() {
    let mut s = Still::new();
    let t = s.0.clock;
    let push = |s: &mut Still, at: f64| {
        let before = s.0.tr.rtp.len();
        s.0.s.push_frame(
            EncodedFrame {
                data: h264_frame(),
                ..Default::default()
            },
            &mut s.0.tr,
            at,
        );
        s.0.tr.rtp.len() - before
    };
    let quarter = PEER_SILENCE_PACKETS as u16;
    s.0.tr.heard_at = t;
    assert!(push(&mut s, t) > 0);

    // Heard all along, over a wrap of the numbers and a frame taken back.
    for i in 1..8 {
        s.0.s.sequence_number = s.0.s.sequence_number.wrapping_add(quarter - 1);
        let at = t + f64::from(i) * 0.01;
        s.0.tr.heard_at = at;
        assert!(push(&mut s, at) > 0, "heard {i}");
    }
    s.0.s.sequence_number = s.0.s.sequence_number.wrapping_sub(50);
    assert!(
        push(&mut s, t + 0.1) > 0,
        "a frame taken back is no silence"
    );

    s.0.s.sequence_number = s.0.s.heard.1.wrapping_add(quarter);
    let told = s.0.rec.events().len();
    assert_eq!(push(&mut s, t + 0.2), 0, "a cut path");
    let kept = s.0.s.sequence_number;
    assert_eq!(push(&mut s, t + 5.0), 0);
    assert_eq!(s.0.s.sequence_number, kept, "nothing numbered meanwhile");
    assert!(!s.0.rec.events()[told..].contains(&"pli".to_string()));

    s.0.tr.heard_at = t + 6.0;
    assert!(push(&mut s, t + 6.0) > 0, "back at once");
    assert!(s.0.rec.events()[told..].contains(&"pli".to_string()));
}

// ---- FlexFEC normalization and the repair density steer

const URIS: [&str; 7] = [
    MID_URI,
    ABS_SEND_TIME_URI,
    TRANSPORT_CC_URI,
    PLAYOUT_DELAY_URI,
    VIDEO_TIMING_URI,
    DEPENDENCY_DESCRIPTOR_URI,
    TRANSMISSION_OFFSET_URI,
];

fn configured(extended: bool) -> HeaderExtensionsMap {
    let mut map = HeaderExtensionsMap::new();
    let offset = if extended { 20 } else { 0 };
    map.configure(
        &URIS
            .iter()
            .enumerate()
            .map(|(i, uri)| HeaderExtensionParameters::new(i as u8 + 1 + offset, uri))
            .collect::<Vec<_>>(),
    );
    map
}

/// libwebrtc's recovery input, from the structured fields rather than the byte walk.
fn receiver_packet(packet: &RtpPacket, map: &HeaderExtensionsMap) -> Vec<u8> {
    let mut normalized = packet.clone();
    let e = &mut normalized.extensions;
    e.abs_send_time = e.abs_send_time.map(|_| 0);
    e.transport_sequence_number = e.transport_sequence_number.map(|_| 0);
    e.video_timing = e.video_timing.map(|t| (t.0, t.1, t.2, t.3, 0, 0, 0));
    normalized.serialize(map)
}

fn raw_packet(profile: u16, extensions: &[u8]) -> Vec<u8> {
    let mut out = vec![0xB2, 96];
    out.extend_from_slice(&100u16.to_be_bytes());
    out.extend_from_slice(&123456u32.to_be_bytes());
    out.extend_from_slice(&0x1234u32.to_be_bytes());
    out.extend_from_slice(&19u32.to_be_bytes());
    out.extend_from_slice(&23u32.to_be_bytes());
    out.extend_from_slice(&profile.to_be_bytes());
    out.extend_from_slice(&((extensions.len() / 4) as u16).to_be_bytes());
    out.extend_from_slice(extensions);
    out.extend_from_slice(b"media\x00\x00\x00\x04");
    out
}

fn zeroed(data: &[u8], spans: &[(usize, usize)]) -> Vec<u8> {
    let mut out = data.to_vec();
    for (start, stop) in spans {
        out[*start..*stop].fill(0);
    }
    out
}

#[test]
fn every_single_loss_comes_back_as_the_receivers_copy() {
    for extended in [false, true] {
        let map = configured(extended);
        for size in [2u16, 3, 10] {
            let mut wire = Vec::new();
            let mut expected = Vec::new();
            for i in 0..size {
                let mut packet = RtpPacket::new(96, 100 + i, 123456, 0x1234);
                let mut payload = vec![0x7c, 0x01];
                payload.extend(std::iter::repeat_n(0x55 + i as u8, 128));
                packet.payload = Payload::from(payload);
                packet.extensions = HeaderExtensions {
                    mid: Some("0".into()),
                    abs_send_time: Some(0x314159 + u32::from(i)),
                    transport_sequence_number: Some(200 + i),
                    playout_delay: Some((0, 0)),
                    dependency_descriptor: Some(Bytes::from_static(b"\x01\x00\x08")),
                    video_timing: (i == size - 1).then_some((1, 3, 5, 7, 2, 11, 13)),
                    ..Default::default()
                };
                if extended {
                    packet.csrc = vec![19, 23];
                }
                wire.push(packet.serialize(&map));
                expected.push(receiver_packet(&packet, &map));
            }
            let protected: Vec<Vec<u8>> = wire.iter().map(|d| map.for_fec(d)).collect();
            assert_eq!(protected, expected, "extended {extended} size {size}");
            assert_ne!(wire.last(), protected.last());
            let header = RepairHeader {
                first_sequence_number: 100,
                protected_ssrc: 0x1234,
                payload_type: 118,
                sequence_number: 900,
                timestamp: 123456,
                ssrc: 8,
            };
            let fec = build_flexfec_03(&protected, &header, &[]);
            for missing in 0..size {
                let mut known: HashMap<u16, Vec<u8>> = expected
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i as u16 != missing)
                    .map(|(i, d)| (100 + i as u16, d.clone()))
                    .collect();
                let got = recover(std::slice::from_ref(&fec), &mut known);
                assert_eq!(got.get(&(100 + missing)), Some(&expected[missing as usize]));
            }
            let timing =
                RtpPacket::parse(&Bytes::from(wire.last().unwrap().clone()), &map).unwrap();
            assert_eq!(
                timing.extensions.video_timing,
                Some((1, 3, 5, 7, 2, 11, 13)),
                "the packet sent keeps it whole"
            );
        }
    }
}

#[test]
fn the_walk_stops_where_libwebrtcs_parser_stops() {
    let one = raw_packet(0xBEDE, b"\x00\x22\x31\x41\x59\x71\x12\x34\x90\xab\x00\x00");
    assert_eq!(
        configured(false).for_fec(&one),
        zeroed(&one, &[(26, 29), (30, 32)])
    );
    assert_eq!(&one[one.len() - 9..], b"media\x00\x00\x00\x04");
    let two = raw_packet(
        0x100F,
        b"\x00\x16\x03\x31\x41\x59\x1b\x03\x12\x34\x56\x09\x00\x00\x00\x00",
    );
    assert_eq!(
        configured(true).for_fec(&two),
        zeroed(&two, &[(27, 30), (32, 35)])
    );
    let map = configured(false);
    let mut plain = RtpPacket::new(0, 0, 0, 0);
    plain.payload = Payload::from(&b"media"[..]);
    let truncated = raw_packet(0xBEDE, b"\x22\x31\x41\x59");
    let unchanged: Vec<Vec<u8>> = vec![
        plain.serialize(&HeaderExtensionsMap::new()),
        raw_packet(0xBEDE, b"\x90\xab\x00\x00"),
        raw_packet(0x4321, b"\x22\x31\x41\x59"),
        raw_packet(0xBEDE, b"\xf0\x22\x31\x41"),
        raw_packet(0xBEDE, b"\x01\x00\x22\x31\x41\x59\x00\x00"),
        raw_packet(0xBEDE, b""),
        b"\x80".to_vec(),
        [&b"\x90"[..], &[0u8; 11]].concat(),
        truncated[..27].to_vec(),
    ];
    for data in &unchanged {
        assert_eq!(&map.for_fec(data), data, "{data:?}");
    }
    let overrun = raw_packet(0xBEDE, b"\x22\x31\x41\x59\x3c\x00\x00\x00");
    assert_eq!(map.for_fec(&overrun), zeroed(&overrun, &[(25, 28)]));
    let orphan = raw_packet(0x1000, b"\x16\x03\x31\x41\x59\x00\x00\x16");
    assert_eq!(
        configured(true).for_fec(&orphan),
        zeroed(&orphan, &[(26, 29)])
    );
}

/// A frame the H.264 packer cuts into `packets` fragments.
fn fragmented(packets: usize) -> Bytes {
    let mut data = vec![0, 0, 0, 1, 0x65];
    data.extend((0..packets * (codecs::PACKET_MAX - 2) - 100).map(|i| (i % 251) as u8 + 1));
    Bytes::from(data)
}

#[test]
fn the_real_sender_protects_what_the_receiver_recovers() {
    for fec_enabled in [true, false] {
        let mut params = parameters("video/H264", true);
        if fec_enabled {
            params
                .codecs
                .push(CodecParameters::new("video/flexfec-03", 90000, 118));
        }
        let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
        s.start(&params).unwrap();
        s.set_ssrcs(0x1234, 2, 3);
        // Every group repaired, as a path losing packets with no queue has it.
        s.fec.full = fec_enabled;
        let mut tr = FakeTransport::new(1000.0);
        const MS: i64 = 1_000_000;
        let now_ns = (1000.0f64 * 1e9) as i64;
        let frame = EncodedFrame {
            data: fragmented(2),
            keyframe: true,
            timing: Some(FrameTiming {
                capture_ns: now_ns - 7 * MS,
                encode_start_ns: now_ns - 4 * MS,
                encode_end_ns: now_ns - 2 * MS,
            }),
            dependency: Some((5, None)),
            ..Default::default()
        };
        s.push_frame(frame, &mut tr, 1000.0);
        let map = s.header_extensions().clone();
        let media: Vec<RtpPacket> = tr
            .media(96)
            .iter()
            .map(|d| RtpPacket::parse(&Bytes::from(d.clone()), &map).unwrap())
            .collect();
        assert_eq!(media.len(), 2);
        let last = &media[1].extensions;
        assert_eq!(last.video_timing, Some((1, 3, 5, 7, 7, 0, 0)));
        assert!(last.transport_sequence_number.is_some());
        for packet in &media {
            let stored = s.history().get(packet.sequence_number).expect("kept");
            assert_eq!(
                stored.serialize(&map),
                packet.serialize(&map),
                "the history holds them as sent"
            );
        }
        let repairs = tr.media(118);
        assert_eq!(repairs.len(), usize::from(fec_enabled));
        if fec_enabled {
            let mut known = HashMap::new();
            known.insert(media[1].sequence_number, receiver_packet(&media[1], &map));
            let recovered = recover(&repairs, &mut known);
            let back = &recovered[&media[0].sequence_number];
            assert_eq!(back, &receiver_packet(&media[0], &map));
            let parsed = RtpPacket::parse(&Bytes::from(back.clone()), &map).unwrap();
            assert_eq!(parsed.payload.to_bytes(), media[0].payload.to_bytes());
            assert_eq!(&repairs[0][8..12], &3u32.to_be_bytes(), "on its own SSRC");
            assert_eq!(&repairs[0][24..28], &0x1234u32.to_be_bytes());
        }
    }
}

#[test]
fn a_frame_is_interleaved_into_groups_and_its_repairs_reach_the_history() {
    let mut params = parameters("video/H264", false);
    params
        .codecs
        .push(CodecParameters::new("video/flexfec-03", 90000, 118));
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&params).unwrap();
    s.set_ssrcs(0x1234, 2, 3);
    s.fec.full = true;
    s.fec.repair_packets = 2;
    let mut tr = FakeTransport::new(1000.0);
    s.push_frame(
        EncodedFrame {
            data: fragmented(25),
            keyframe: true,
            ..Default::default()
        },
        &mut tr,
        1000.0,
    );
    let order: Vec<u8> = tr.rtp.iter().map(|d| d[1] & 0x7F).collect();
    assert_eq!(order.iter().filter(|p| **p == 96).count(), 25);
    assert_eq!(
        order.iter().filter(|p| **p == 118).count(),
        6,
        "10 + 10 + 5, two repairs each"
    );
    assert_eq!(
        &order[..12],
        &[96, 96, 96, 96, 96, 96, 96, 96, 96, 96, 118, 118],
        "repairs follow their group"
    );
    let repairs = tr.media(118);
    let masks: Vec<u16> = repairs
        .iter()
        .map(|f| u16::from_be_bytes([f[30], f[31]]) & 0x7FFF)
        .collect();
    assert_eq!(masks[..2], [0b101010101000000, 0b010101010100000]);
    let bases: Vec<u16> = repairs
        .iter()
        .map(|f| u16::from_be_bytes([f[28], f[29]]))
        .collect();
    assert_eq!(bases[2], bases[0].wrapping_add(10));
    let seqs: Vec<u16> = repairs
        .iter()
        .map(|f| u16::from_be_bytes([f[2], f[3]]))
        .collect();
    assert!(
        seqs.windows(2).all(|w| w[1] == w[0].wrapping_add(1)),
        "the repair stream numbers its own"
    );
    assert!(
        tr.rtp
            .iter()
            .filter(|d| d[1] & 0x7F == 118)
            .all(|d| d.len() <= 12 + 20 + 1300)
    );
}

#[test]
fn a_full_paths_loss_adds_no_repairs() {
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    for _ in 0..6 {
        s.steer_fec(0.3, true);
    }
    assert_eq!(
        s.fec.repair_packets, 1,
        "a queue's overflow raised the density"
    );
    for _ in 0..6 {
        s.steer_fec(0.3, false);
    }
    assert_eq!(
        s.fec.repair_packets, 3,
        "the same loss with no queue standing"
    );
}

#[test]
fn the_repair_density_follows_the_loss_and_the_queue() {
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    let mut steps = Vec::new();
    for loss in [
        0.0, 0.0, 0.03, 0.03, 0.03, 0.03, 0.15, 0.15, 0.15, 0.15, 0.15, 0.0, 0.0, 0.0, 0.0, 0.0,
        0.0, 0.0, 0.0, 0.0, 0.0,
    ] {
        s.steer_fec(loss, false);
        steps.push(s.fec.repair_packets);
    }
    assert!(
        steps[..2] == [1, 1]
            && steps[2..6].contains(&2)
            && steps[10] == 3
            && *steps.last().unwrap() == 1,
        "{steps:?}"
    );

    let repairs = |density: usize, groups: &[usize], full: bool| -> Vec<usize> {
        let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
        s.fec.repair_packets = density;
        s.fec.full = full;
        groups.iter().map(|n| s.fec.repairs(*n)).collect()
    };
    for (density, total) in [(1, 10), (2, 20), (3, 30)] {
        assert_eq!(
            repairs(density, &[1; 100], false).iter().sum::<usize>(),
            total
        );
    }
    assert_eq!(repairs(2, &[1; 100], true).iter().sum::<usize>(), 100);
    assert_eq!(repairs(2, &[10; 5], false), vec![2; 5]);
    assert_eq!(repairs(2, &[10; 5], true), vec![2; 5]);
    let groups = [2, 1, 10, 1, 2, 2];
    let mixed = repairs(3, &groups, false);
    assert!(
        mixed.iter().zip(&groups).all(|(r, n)| r <= n) && mixed.iter().sum::<usize>() == 5,
        "{mixed:?}"
    );

    let repaired = |windows: &[(f64, bool)]| -> Vec<bool> {
        let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
        windows
            .iter()
            .map(|(l, q)| {
                s.steer_fec(*l, *q);
                s.fec.full
            })
            .collect()
    };
    let clear = repaired(&[(0.01, false); 8]);
    assert!(
        !clear[..3].iter().any(|v| *v) && clear[4..].iter().all(|v| *v),
        "{clear:?}"
    );
    let pattern = [
        (0.0, true),
        (0.05, true),
        (0.05, false),
        (0.02, false),
        (0.0, false),
        (0.0, false),
    ];
    assert!(
        !repaired(&pattern.repeat(3)).iter().any(|v| *v),
        "a queue's overflow never does"
    );
    let mut windows = vec![(0.01, false); 6];
    windows.extend([(0.01, true); 2]);
    windows.extend([(0.0, false); 14]);
    let queued = repaired(&windows);
    assert!(
        queued[4..6].iter().all(|v| *v)
            && !queued[6..8].iter().any(|v| *v)
            && !queued.last().unwrap(),
        "{queued:?}"
    );
}

// ---- a skipped H.264 frame: the sender's stand-in

fn annex_b(nals: &[&[u8]]) -> Bytes {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(h264::START_CODE);
        out.extend_from_slice(nal);
    }
    Bytes::from(out)
}

#[test]
fn a_frame_left_out_goes_as_its_stand_in() {
    use super::super::codecs::h264_skip::tests::{p_slice, pps, sps};
    let delta = annex_b(&[&p_slice(0, 2, 1, 0, 5)]);
    let mut h = Harness::new(false, Some(true), true, "video/H264");
    assert!(
        h.s.stand_in(&delta).is_none(),
        "a peer sent no key frame yet gets none"
    );
    h.s.learn_parameter_sets(&annex_b(&[&sps(2), &pps(1, 0), &[0x65, 0x88]]));
    let out = h.s.stand_in(&delta).expect("a stand-in");
    assert_eq!(h.s.stand_ins, 1);
    let mut expected = h264_skip::SkipPictures::new();
    expected.learn([sps(2).as_slice(), pps(1, 0).as_slice()]);
    let want = expected
        .stand_in([p_slice(0, 2, 1, 0, 5).as_slice()])
        .unwrap();
    let got: Vec<u8> = out
        .iter()
        .flat_map(|p| h264::depayload(&p.to_bytes()).unwrap().to_vec())
        .collect();
    assert!(
        got.ends_with(&want[0]),
        "packed as any frame, it depacks to the stand-in"
    );
    let mut vp8 = Harness::new(false, Some(true), true, "video/VP8");
    vp8.s
        .learn_parameter_sets(&annex_b(&[&sps(2), &pps(1, 0), &[0x65, 0x88]]));
    assert!(
        vp8.s.stand_in(&delta).is_none(),
        "a VP8 peer gets none: it names its pictures"
    );

    // Through the whole path: the frame's timestamp, no frame counted, the next predicting past.
    let mut h = Harness::new(false, Some(true), true, "video/H264");
    h.tr.heard_at = 1e12;
    let t = h.clock;
    h.s.push_frame(
        EncodedFrame {
            data: annex_b(&[&sps(2), &pps(1, 0), &p_slice(0, 2, 1, 0, 5)]),
            keyframe: true,
            dependency: Some((1, None)),
            ..Default::default()
        },
        &mut h.tr,
        t,
    );
    let sent = h.tr.rtp.len();
    h.behind(RESYNC_ROOM_FRAMES, 0.0);
    h.s.push_frame(
        EncodedFrame {
            data: delta.clone(),
            timestamp: 3000,
            dependency: Some((2, Some(1))),
            ..Default::default()
        },
        &mut h.tr,
        t + 0.016,
    );
    assert_eq!(h.s.stand_ins, 1);
    assert_eq!(
        h.tr.rtp.len(),
        sent + 1,
        "the stand-in goes in place of the frame"
    );
    assert!(!h.s.frame_numbers.contains(&2), "not numbered");
    assert_eq!(h.s.frame_left, None);
}

// ---- codec switch and the paced transport

#[test]
fn a_switch_sends_as_the_negotiated_codec_and_drops_what_was_coded_before() {
    let mut params = parameters("video/H264", false);
    params
        .codecs
        .push(CodecParameters::new("video/VP8", 90000, 98));
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    assert!(
        s.switch_codec("video/VP8"),
        "before the start it names the codec it starts on"
    );
    s.start(&params).unwrap();
    let mut tr = FakeTransport::new(1000.0);
    s.push_frame(
        EncodedFrame {
            data: Bytes::from_static(&[0x10, 1, 2]),
            codec: Some(Codec::Vp8),
            ..Default::default()
        },
        &mut tr,
        1000.0,
    );
    assert_eq!(tr.media(98).len(), 1);
    assert!(s.switch_codec("video/h264"));
    s.push_frame(
        EncodedFrame {
            data: Bytes::from_static(&[0x10, 1, 2]),
            codec: Some(Codec::Vp8),
            ..Default::default()
        },
        &mut tr,
        1000.1,
    );
    assert_eq!(
        tr.rtp.len(),
        1,
        "a frame coded before the switch is not this codec's to pack"
    );
    s.push_frame(
        EncodedFrame {
            data: h264_frame(),
            codec: Some(Codec::H264),
            ..Default::default()
        },
        &mut tr,
        1000.2,
    );
    assert_eq!(tr.media(96).len(), 1);
    assert!(
        !s.switch_codec("video/AV1"),
        "one the peer never took drops the frames"
    );
    s.push_frame(
        EncodedFrame {
            data: h264_frame(),
            ..Default::default()
        },
        &mut tr,
        1000.3,
    );
    assert_eq!(tr.rtp.len(), 2);
    let mut only_aux = RtpSender::new(Kind::Video, Box::new(NoHooks));
    let aux = SendParameters {
        codecs: vec![CodecParameters::new("video/rtx", 90000, 97)],
        ..Default::default()
    };
    assert!(
        only_aux.start(&aux).is_err(),
        "auxiliary entries alone send nothing"
    );
}

#[test]
fn audio_goes_as_it_is_and_red_stamps_its_blocks() {
    let mut params = SendParameters {
        codecs: vec![CodecParameters::new("audio/opus", 48000, 96)],
        header_extensions: super::super::codecs::default_header_extensions("audio"),
        mux_id: Some("1".into()),
        cname: None,
    };
    let mut s = RtpSender::new(Kind::Audio, Box::new(NoHooks));
    s.start(&params).unwrap();
    let mut tr = FakeTransport::new(1000.0);
    s.push_frame(
        EncodedFrame {
            data: Bytes::from_static(b"opus"),
            timestamp: 960,
            ..Default::default()
        },
        &mut tr,
        1000.0,
    );
    let map = s.header_extensions().clone();
    let p = RtpPacket::parse(&Bytes::from(tr.rtp[0].clone()), &map).unwrap();
    assert_eq!(p.payload.to_bytes(), Bytes::from_static(b"opus"));
    assert!(p.marker, "the frame's only packet");
    assert_eq!(p.extensions.mid.as_deref(), Some("1"));
    assert!(p.extensions.video_timing.is_none());
    let mut red = CodecParameters::new("audio/red", 48000, 63);
    red.parameters.insert("96/96".into(), String::new());
    params.codecs = vec![red];
    let mut s = RtpSender::new(Kind::Audio, Box::new(NoHooks));
    s.set_red_distance(Some(1));
    s.start(&params).unwrap();
    let mut tr = FakeTransport::new(1000.0);
    for i in 0..2 {
        s.push_frame(
            EncodedFrame {
                data: Bytes::from_static(b"opus"),
                timestamp: 960 * i,
                ..Default::default()
            },
            &mut tr,
            1000.0,
        );
    }
    let p = RtpPacket::parse(
        &Bytes::from(tr.rtp[1].clone()),
        &s.header_extensions().clone(),
    )
    .unwrap();
    assert_eq!(
        p.payload.to_bytes()[0],
        0x80 | 96,
        "a redundant block behind the F bit"
    );
}

#[derive(Default)]
struct Sink {
    rtp: Vec<Vec<u8>>,
    rtcp: Vec<Vec<u8>>,
    fail: bool,
}

impl super::super::transport::PacketSink for Sink {
    fn send_data(&mut self, _packet: &[u8]) -> Result<(), super::super::transport::SinkError> {
        Ok(())
    }

    fn send_rtp(&mut self, packet: Bytes) -> Result<(), super::super::transport::SinkError> {
        if self.fail {
            return Err(super::super::transport::SinkError("wire gone".into()));
        }
        self.rtp.push(packet.to_vec());
        Ok(())
    }

    fn send_rtcp(&mut self, compound: &[u8]) -> Result<(), super::super::transport::SinkError> {
        self.rtcp.push(compound.to_vec());
        Ok(())
    }

    fn peer_heard_at(&self) -> f64 {
        always_heard()
    }
}

#[test]
fn the_paced_transport_lets_a_frame_out_at_the_pace_and_reports_it_on_the_wire() {
    use super::super::transport::PacedTransport;
    let rec = Recorder::default();
    rec.0.lock().unwrap().log_sent = true;
    let mut s = RtpSender::new(Kind::Video, Box::new(rec.clone()));
    s.start(&parameters("video/H264", true)).unwrap();
    let mut now = 1000.0;
    let mut tr = PacedTransport::new(Sink::default(), Some(8_000_000), now);
    let timing = FrameTiming {
        capture_ns: 77,
        encode_start_ns: 78,
        encode_end_ns: 79,
    };
    now += 0.01;
    s.push_frame(
        EncodedFrame {
            data: fragmented(30),
            keyframe: true,
            timing: Some(timing),
            dependency: Some((1, None)),
            ..Default::default()
        },
        &mut tr,
        now,
    );
    let straight = tr.sink().rtp.len();
    assert!(
        straight > 0 && straight < 30,
        "{straight} of 30 within the burst"
    );
    assert!(
        !rec.events().iter().any(|e| e.starts_with("sent")),
        "not on the wire yet"
    );
    let mut guard = 0;
    while let Some(wait) = tr.drain(now) {
        let events = tr.pacer().unwrap().take_events();
        s.apply_pacer_events(events, &mut tr.twcc);
        now += wait;
        guard += 1;
        assert!(guard < 1000);
    }
    let events = tr.pacer().unwrap().take_events();
    s.apply_pacer_events(events, &mut tr.twcc);
    assert_eq!(tr.sink().rtp.len(), 30);
    assert_eq!(
        rec.events(),
        vec![
            "out 1 true".to_string(),
            format!("sent 77 {}", s.octet_count())
        ]
    );
    let seqs: Vec<u16> = tr
        .sink()
        .rtp
        .iter()
        .map(|d| u16::from_be_bytes([d[2], d[3]]))
        .collect();
    assert!(
        seqs.windows(2).all(|w| w[1] == w[0].wrapping_add(1)),
        "in order"
    );
    s.send_report(&mut tr, now);
    assert_eq!(tr.sink().rtcp.len(), 1);
    tr.sink_mut().fail = true;
    now += 1.0;
    s.push_frame(
        EncodedFrame {
            data: fragmented(30),
            timestamp: 3000,
            dependency: Some((2, Some(1))),
            ..Default::default()
        },
        &mut tr,
        now,
    );
    tr.drain(now + 0.1);
    assert!(
        tr.pacer().unwrap().gop_dead(),
        "a write that fails abandons the GOP"
    );
    assert_eq!(tr.pacer().unwrap().bytes_queued(), 0);
}

/// A video sender behind the real pacer at 8 Mbit/s, and the clock its frames are pushed by.
struct Paced {
    s: RtpSender,
    tr: super::super::transport::PacedTransport<Sink>,
    now: f64,
}

impl Paced {
    fn new() -> Self {
        let mut s = RtpSender::new(Kind::Video, Box::new(Recorder::default()));
        s.start(&parameters("video/H264", true)).unwrap();
        let now = 1000.0;
        let tr =
            super::super::transport::PacedTransport::new(Sink::default(), Some(8_000_000), now);
        Self { s, tr, now }
    }

    fn frame(&mut self, packets: usize, keyframe: bool) {
        self.now += 0.01;
        self.s.push_frame(
            EncodedFrame {
                data: fragmented(packets),
                keyframe,
                timestamp: (self.now * 90_000.0) as u32,
                ..Default::default()
            },
            &mut self.tr,
            self.now,
        );
    }

    fn drain(&mut self, seconds: f64) {
        let end = self.now + seconds;
        while self.now < end {
            self.now += 0.002;
            self.tr.drain(self.now);
            let events = self.tr.pacer().unwrap().take_events();
            self.s.apply_pacer_events(events, &mut self.tr.twcc);
        }
    }

    fn dead(&mut self) -> bool {
        self.tr.pacer().unwrap().gop_dead()
    }

    /// The numbers the video took on the wire, in the order it went out.
    fn numbers(&self) -> Vec<u16> {
        let ssrc = self.s.ssrc().to_be_bytes();
        let video = self.tr.sink().rtp.iter().filter(|d| d[8..12] == ssrc);
        video.map(|d| u16::from_be_bytes([d[2], d[3]])).collect()
    }
}

/// What a pacer reset drops leaves no gap in the numbers the peer receives: 1500 to 1960 of them
/// ahead of a key frame of 350 to 600 packets ran it past libwebrtc's window of 2048.
#[test]
fn a_key_frame_after_a_reset_goes_on_from_the_last_packet_that_left() {
    let mut h = Paced::new();
    h.frame(20, true);
    h.drain(0.1);
    while !h.dead() {
        h.frame(100, false);
    }
    // The frames until the key frame comes are refused, and take numbers as well.
    for _ in 0..10 {
        h.frame(100, false);
    }
    let left = h.numbers().len();
    h.frame(300, true);
    assert!(!h.dead());
    h.drain(2.0);
    let numbers = h.numbers();
    assert_eq!(numbers.len(), left + 300, "the key frame leaves whole");
    assert!(
        numbers.windows(2).all(|w| w[1] == w[0].wrapping_add(1)),
        "no gap and no number twice: {:?}",
        numbers.windows(2).find(|w| w[1] != w[0].wrapping_add(1))
    );
}

/// A number SRTP has used is not given out again, though its write failed; and what still waits in
/// the pacer keeps its own.
#[test]
fn a_key_frame_takes_no_number_that_was_protected_or_waits() {
    let mut h = Paced::new();
    h.frame(5, true);
    h.drain(0.1);
    let sent = *h.numbers().last().unwrap();
    h.tr.sink_mut().fail = true;
    h.frame(1, false);
    h.drain(0.01);
    assert!(h.dead(), "a write that fails abandons the GOP");
    h.tr.sink_mut().fail = false;
    h.frame(1, true);
    h.drain(0.1);
    assert_eq!(*h.numbers().last().unwrap(), sent.wrapping_add(2));

    let mut h = Paced::new();
    h.frame(200, true);
    h.frame(200, true);
    h.drain(2.0);
    let numbers = h.numbers();
    assert_eq!(numbers.len(), 400);
    assert!(numbers.windows(2).all(|w| w[1] == w[0].wrapping_add(1)));
}

/// Toward a peer that takes no RTX a repair goes under the number it had, and the last packet in
/// the pacer's queue is then an old one.
#[test]
fn a_key_frame_behind_a_waiting_repair_takes_no_number_again() {
    let mut h = Paced::new();
    assert!(h.s.rtx_payload_type.is_none());
    h.frame(10, true);
    h.drain(0.2);
    let lost = h.numbers()[2];
    h.frame(60, false);
    assert!(h.tr.pacer().unwrap().bytes_queued() > 0);
    let nack = RtpfbPacket::nack(1, h.s.ssrc(), vec![lost]);
    h.s.handle_rtcp(&RtcpPacket::Rtpfb(nack), &mut h.tr, h.now);
    h.frame(20, true);
    h.drain(1.0);
    let ssrc = h.s.ssrc().to_be_bytes();
    let (mut sent, mut again) = (HashMap::new(), Vec::new());
    for packet in h.tr.sink().rtp.iter().filter(|d| d[8..12] == ssrc) {
        let number = u16::from_be_bytes([packet[2], packet[3]]);
        if let Some(before) = sent.insert(number, packet) {
            again.push((number, before == packet));
        }
    }
    assert!(!again.is_empty(), "the repair left");
    assert!(
        again.iter().all(|&(number, same)| number == lost && same),
        "another packet under a number used: {again:?}"
    );
}

// ---- transport-cc feedback: the route, and a frame end with nothing pacing

#[test]
fn routed_feedback_reaches_the_aggregate_measurement() {
    use super::super::router::RtpRouter;
    use super::super::rtcp::pack_twcc_fci;
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&parameters("video/H264", false)).unwrap();
    let mut router = RtpRouter::new();
    router.register_sender("video", s.ssrc(), true);
    router.register_sender("audio", 5, false);
    let mut tr = FakeTransport::new(10.0);
    for i in 0..400u16 {
        tr.twcc.seed_sent(i, 1000, 10.0 + f64::from(i) * 0.00125);
    }
    let times: Vec<Option<f64>> = (0..400)
        .map(|i| Some(1000.0 + f64::from(i / 20) * 25.0 + f64::from(i % 20) * 0.25))
        .collect();
    for i in (0..400).step_by(20) {
        let fci = pack_twcc_fci(i as u16, &times[i..i + 20], 0);
        let wire = RtcpPacket::Rtpfb(RtpfbPacket::twcc(1, 0, fci)).serialize();
        for packet in RtcpPacket::parse(&wire).unwrap() {
            assert_eq!(router.route_rtcp(&packet).senders, vec!["video"]);
            s.handle_rtcp(&packet, &mut tr, 11.0);
        }
    }
    let window = tr.twcc.take_window(11.0).unwrap();
    assert_eq!((window.received, window.goodput_bps), (400, 6_653_465));
}

#[test]
fn a_transport_that_paces_nothing_reports_the_frame_once_written() {
    use super::super::transport::PacedTransport;
    let rec = Recorder::default();
    rec.0.lock().unwrap().log_sent = true;
    let mut s = RtpSender::new(Kind::Video, Box::new(rec.clone()));
    s.start(&parameters("video/H264", true)).unwrap();
    let mut tr = PacedTransport::new(Sink::default(), None, 1000.0);
    let frame = EncodedFrame {
        data: fragmented(3),
        keyframe: true,
        timing: Some(FrameTiming {
            capture_ns: 77,
            encode_start_ns: 78,
            encode_end_ns: 79,
        }),
        dependency: Some((1, None)),
        ..Default::default()
    };
    s.push_frame(frame, &mut tr, 1000.0);
    assert_eq!(tr.sink().rtp.len(), 3);
    assert_eq!(
        rec.events(),
        vec![
            "out 1 true".to_string(),
            format!("sent 77 {}", s.octet_count())
        ]
    );
    assert!(s.frame_ends.is_empty());
}

// ---- what a peer can send

/// Every datagram of a frame fits a 1280-byte IPv6 path, SRTP's tag and a TURN channel's header
/// on it: a key frame's packets, their retransmissions, and the FlexFEC repairs over them, with
/// every extension the offer carries.
#[test]
fn no_datagram_outgrows_a_1280_byte_path() {
    let mut h = Harness::selective();
    h.s = RtpSender::new(Kind::Video, Box::new(h.rec.clone()));
    let mut parameters = parameters("video/H264", true);
    parameters.codecs = codecs::default_video_codecs();
    parameters.header_extensions = codecs::default_header_extensions("video");
    parameters.mux_id = Some("12".into());
    h.s.start(&parameters).unwrap();
    h.s.steer_fec(0.1, false);
    // The slice's length varies, so some last packet is a full one and carries every extension.
    for (id, extra) in (0..1200usize).step_by(7).enumerate() {
        let mut data = h264::START_CODE.to_vec();
        data.extend_from_slice(&[0x67, 0x42, 0xE0, 0x1F]);
        data.extend_from_slice(h264::START_CODE);
        data.push(0x65);
        data.resize(data.len() + 6000 + extra, 7);
        h.clock += 1.0;
        h.tr.heard_at = h.clock;
        let frame = EncodedFrame {
            data: Bytes::from(data),
            timestamp: 90_000 * id as u32,
            keyframe: true,
            dependency: Some((id as u16, None)),
            ..EncodedFrame::default()
        };
        h.s.push_frame(frame, &mut h.tr, h.clock);
        let first = h.s.sequence_number.wrapping_sub(5);
        let nack = RtcpPacket::Rtpfb(RtpfbPacket::nack(
            1,
            h.s.ssrc(),
            (0..5).map(|i| first.wrapping_add(i)).collect(),
        ));
        h.s.handle_rtcp(&nack, &mut h.tr, h.clock);
    }
    let largest = |ssrc: u32| {
        let of = |d: &&Vec<u8>| d[8..12] == ssrc.to_be_bytes();
        h.tr.rtp.iter().filter(of).map(|d| d.len() + 16).max()
    };
    let (media, rtx) = (
        largest(h.s.ssrc()).unwrap(),
        largest(h.s.rtx_ssrc()).unwrap(),
    );
    let fec = largest(h.s.fec_ssrc()).expect("repairs");
    assert!(media.max(rtx) <= 1200, "media {media}, retransmitted {rtx}");
    assert!(media.max(rtx) > 1100, "and no smaller than it must be");
    // IPv6 40, UDP 8, a TURN channel 4.
    assert!(fec + 52 <= 1280, "repair {fec}");
}

/// Random and mutated bytes against everything that parses what a peer sends: the crate's
/// fuzz targets (`crates/selkies-rtc/fuzz`) run these same paths under coverage, this keeps
/// them from panicking in the unit tier.
#[test]
fn nothing_a_peer_sends_panics() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 32) as u32
    };
    let map = configured(false);
    let mut h = Harness::selective();
    h.s.start(&parameters("video/H264", true)).unwrap();
    let mut rx = super::super::receiver::RtpReceiver::new("video");
    rx.start(&super::super::params::ReceiveParameters {
        codecs: [
            "video/H264",
            "video/H265",
            "video/VP8",
            "video/VP9",
            "video/AV1",
        ]
        .iter()
        .enumerate()
        .map(|(i, mime)| CodecParameters::new(mime, 90000, 96 + i as u8))
        .collect(),
        ..Default::default()
    });
    let mut twcc = super::super::twcc::TwccReceiver::new();
    let seeds: Vec<Vec<u8>> = vec![
        raw_packet(0xBEDE, b"\x00\x22\x31\x41\x59\x71\x12\x34\x90\xab\x00\x00"),
        raw_packet(0x1000, b"\x16\x03\x31\x41\x59\x00\x00\x16"),
        RtcpPacket::Rtpfb(RtpfbPacket::nack(1, 2, vec![1, 2, 40])).serialize(),
        RtcpPacket::Rtpfb(RtpfbPacket::twcc(
            1,
            0,
            crate::rtp::rtcp::pack_twcc_fci(0, &[Some(1.0), None, Some(9.0)], 0),
        ))
        .serialize(),
        RtcpPacket::Xr(XrPacket {
            ssrc: 1,
            rrtr: Some(9),
            dlrr: vec![(1, 2, 3)],
        })
        .serialize(),
        RtcpPacket::Sdes {
            chunks: vec![crate::rtp::rtcp::SourceInfo {
                ssrc: 1,
                items: vec![(1, b"x".to_vec())],
            }],
        }
        .serialize(),
    ];
    let mut codec = 0;
    for round in 0..40_000u32 {
        let mut data = seeds[round as usize % seeds.len()].clone();
        if round % 3 == 0 {
            data = (0..next() % 80).map(|_| next() as u8).collect();
        } else {
            for _ in 0..1 + next() % 4 {
                let at = next() as usize % data.len().max(1);
                if let Some(b) = data.get_mut(at) {
                    *b = next() as u8;
                }
            }
            data.truncate(next() as usize % (data.len() + 1));
        }
        let t = 1000.0 + f64::from(round) * 0.001;
        if let Ok(packets) = RtcpPacket::parse(&data) {
            for packet in &packets {
                h.s.handle_rtcp(packet, &mut h.tr, t);
                rx.handle_rtcp(packet, t);
            }
        }
        h.tr.twcc.process_feedback(&data, t, 12_500.0);
        let bytes = Bytes::from(data);
        if let Ok(mut packet) = RtpPacket::parse(&bytes, &map) {
            codec = (codec + 1) % 5;
            packet.payload_type = 96 + codec;
            rx.handle_rtp(packet, i64::from(round), t, &mut twcc);
        }
        for kind in [Codec::H264, Codec::H265, Codec::Vp8, Codec::Vp9, Codec::Av1] {
            let _ = codecs::depayload(kind, &bytes);
        }
        let _ = codecs::assemble(Codec::Av1, std::slice::from_ref(&bytes));
        let mut skips = h264_skip::SkipPictures::new();
        skips.learn([&bytes[..]]);
        let _ = skips.stand_in([&bytes[..]]);
        let mut packer =
            Packetizer::for_codec(&CodecParameters::new("video/AV1", 90000, 96), None).unwrap();
        let _ = packer.pack(&bytes, 0);
        for mime in ["video/H264", "video/H265", "video/VP9"] {
            let mut packer =
                Packetizer::for_codec(&CodecParameters::new(mime, 90000, 96), None).unwrap();
            let _ = packer.pack(&bytes, 0);
        }
    }
}

// ---- the cost of a frame through the sender

/// A sink that encrypts each datagram under SRTP and, where it has a socket, writes it there:
/// what `Transport::send_rtp` does for each packet.
struct BenchSink {
    srtp: Option<crate::srtp::SrtpSession>,
    socket: Option<std::net::UdpSocket>,
}

impl super::super::transport::PacketSink for BenchSink {
    fn send_rtp(&mut self, packet: Bytes) -> Result<(), super::super::transport::SinkError> {
        if let Some(srtp) = self.srtp.as_mut() {
            let mut protected = packet
                .try_into_mut()
                .unwrap_or_else(|shared| bytes::BytesMut::from(&shared[..]));
            srtp.tx
                .protect_rtp_in_place(&mut protected)
                .expect("protects");
            if let Some(socket) = &self.socket {
                // A full socket buffer is the wire's loss, not the benchmark's concern.
                let _ = socket.send(&protected);
            }
        }
        Ok(())
    }

    fn send_rtcp(&mut self, _compound: &[u8]) -> Result<(), super::super::transport::SinkError> {
        Ok(())
    }

    fn send_data(&mut self, _packet: &[u8]) -> Result<(), super::super::transport::SinkError> {
        Ok(())
    }

    fn peer_heard_at(&self) -> f64 {
        always_heard()
    }
}

/// One row of the benchmark: frames through the real sender and `PacedTransport`, timed from
/// `push_frame` to its return. The pacer's rate covers the frame, so every packet takes the
/// fast path a stream under its pace takes.
fn bench_row(label: &str, density: usize, pacer: bool, sink: BenchSink) {
    use super::super::transport::PacedTransport;
    let mut frame = vec![0, 0, 0, 1, 0x41];
    // No start code in it: one NAL, cut into FU-A fragments, as a real slice is.
    frame.extend((0..150_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8 | 1));
    let frame = Bytes::from(frame);
    let mut params = SendParameters {
        codecs: codecs::default_video_codecs(),
        header_extensions: codecs::default_header_extensions("video"),
        mux_id: Some("0".into()),
        cname: Some("bench".into()),
    };
    params
        .codecs
        .retain(|c| (density > 0 && c.is_flexfec()) || c.mime_lower() == "video/h264");
    params.codecs.truncate(if density > 0 { 4 } else { 3 });
    let mut s = RtpSender::new(Kind::Video, Box::new(NoHooks));
    s.start(&params).unwrap();
    s.fec.full = density > 0;
    s.fec.repair_packets = density.max(1);
    let mut now = 1000.0;
    let bps = pacer.then_some(2_000_000_000);
    let mut tr = PacedTransport::new(sink, bps, now);
    const FRAMES: u32 = 2000;
    let mut samples = Vec::with_capacity(FRAMES as usize);
    for i in 0..FRAMES {
        let encoded = EncodedFrame {
            data: frame.clone(),
            timestamp: i * 1500,
            keyframe: i == 0,
            timing: Some(FrameTiming {
                capture_ns: 1,
                encode_start_ns: 2,
                encode_end_ns: 3,
            }),
            dependency: Some((i as u16, (i > 0).then(|| (i - 1) as u16))),
            ..Default::default()
        };
        now += 1.0 / 60.0;
        let started = std::time::Instant::now();
        s.push_frame(encoded, &mut tr, now);
        samples.push(started.elapsed().as_nanos() as f64 / 1e3);
        let queued = tr.pacer().map_or(0, |p| p.bytes_queued());
        assert_eq!(queued, 0, "the rate covers the frame: nothing queues");
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let media = s.packet_count() as f64 / f64::from(FRAMES);
    let datagrams = media
        + if density > 0 {
            (media / 10.0).ceil() * density as f64
        } else {
            0.0
        };
    let median = samples[samples.len() / 2];
    println!(
        "{label:>42}: {datagrams:>4.0} datagrams, frame median {median:>7.1} us, p99 {:>7.1} us, {:>5.2} us/datagram",
        samples[samples.len() * 99 / 100],
        median / datagrams
    );
}

/// A 150 KB H.264 frame into RTP with the dependency descriptor, every negotiated extension,
/// and FlexFEC repairs, then with SRTP and a socket behind it. Prints figures to quote: `cargo
/// test --release rtp_bench -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, in a release build"]
fn rtp_bench_150kb_frame() {
    use crate::srtp::{SrtpProfile, SrtpSession};
    let srtp = || {
        let profile = SrtpProfile::AeadAes128Gcm;
        let material = vec![7u8; profile.keying_material_len()];
        Some(SrtpSession::from_keying_material(profile, &material, false).expect("keys"))
    };
    let nothing = || BenchSink {
        srtp: None,
        socket: None,
    };
    bench_row("no FEC, no SRTP, no pacer", 0, false, nothing());
    for density in 1..4 {
        bench_row(
            &format!("{density} repair(s) per group, no SRTP, no pacer"),
            density,
            false,
            nothing(),
        );
    }
    bench_row("2 repairs, pacer fast path, no SRTP", 2, true, nothing());
    bench_row(
        "2 repairs, pacer, AES-128-GCM",
        2,
        true,
        BenchSink {
            srtp: srtp(),
            socket: None,
        },
    );
    let drain = std::net::UdpSocket::bind("127.0.0.1:0").expect("binds");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("binds");
    socket
        .connect(drain.local_addr().unwrap())
        .expect("connects");
    socket.set_nonblocking(true).expect("nonblocking");
    bench_row(
        "2 repairs, pacer, AES-128-GCM, UDP loopback",
        2,
        true,
        BenchSink {
            srtp: srtp(),
            socket: Some(socket),
        },
    );
}

/// A key frame of `size` bytes whose last packet left under `tag` now, unacknowledged unless
/// `acked`.
fn key_on_wire(h: &mut Harness, tag: u16, size: usize, acked: bool) {
    if !acked {
        let at = h.clock;
        h.tr.twcc.seed_sent(tag, 1200, at);
    }
    h.s.note_frame_end(
        tag,
        FrameEnd {
            keyframe: true,
            timing: None,
            captured_ns: 0,
            size,
            packets: 0,
            frame_id: None,
        },
    );
    h.s.frame_left(tag, h.clock);
}

fn plis(h: &Harness) -> usize {
    h.rec.events().iter().filter(|e| *e == "pli").count()
}

fn pli(h: &mut Harness) {
    let packet = RtcpPacket::Psfb(PsfbPacket {
        fmt: RTCP_PSFB_PLI,
        ssrc: 1,
        media_ssrc: 2,
        fci: vec![],
    });
    h.s.handle_rtcp(&packet, &mut h.tr, h.clock);
}

/// The peer's feedback: `fci`, or one that names nothing new where it is empty.
fn feedback(h: &mut Harness, fci: &[u8]) {
    let packet = RtcpPacket::Rtpfb(RtpfbPacket {
        fmt: RTCP_RTPFB_TWCC,
        ssrc: 1,
        media_ssrc: 2,
        lost: vec![],
        fci: fci.to_vec(),
    });
    h.s.handle_rtcp(&packet, &mut h.tr, h.clock);
}

#[test]
fn a_key_frame_the_peer_wiped_with_its_full_buffer_is_followed_by_another() {
    // Packet 40 alone, received: its number, a count of one, the reference time and the feedback
    // count, a run of one small delta, the delta and the padding.
    const ARRIVED: [u8; 12] = [0, 40, 0, 1, 0, 0, 1, 0, 0x20, 1, 4, 0];
    // What the path delivers, how long after the first request the second came, whether the key
    // frame had left by then, and whether a second key frame follows the first.
    for (bps, after, left, again) in [
        (60_000_000.0, 0.073, false, true),
        (60_000_000.0, 0.073, true, true),
        (60_000_000.0, 0.25, false, false),
        (10_000_000.0, 0.073, false, false),
    ] {
        let case = format!("{bps} bps, {after} s after, left {left}");
        let mut h = Harness::new(true, None, true, "video/H264");
        h.s.rtt = Some(0.04);
        h.s.set_repair_budget(Some(bps), Some(bps));
        pli(&mut h);
        assert_eq!(plis(&h), 1, "the first request asks: {case}");
        if left {
            key_on_wire(&mut h, 40, 270_000, false);
        }
        h.clock += after;
        pli(&mut h);
        assert_eq!(plis(&h), 1, "the second waits on the key frame: {case}");
        if !left {
            key_on_wire(&mut h, 40, 270_000, false);
        }
        feedback(&mut h, &[]);
        assert_eq!(plis(&h), 1, "until it arrives: {case}");
        feedback(&mut h, &ARRIVED);
        feedback(&mut h, &[]);
        assert_eq!(plis(&h), 1 + usize::from(again), "{case}");
    }
}

#[test]
fn repairs_and_key_frame_requests_wait_on_a_full_path() {
    const GONE: u16 = 9999;
    let mut h = Harness::new(true, None, true, "video/H264");
    h.s.history = RtpHistory::new();
    for seq in 1..=20u16 {
        let mut p = RtpPacket::new(96, seq, 0, 0);
        p.payload = Payload::from(&[b'x'; 1000][..]);
        h.s.history.add(p, 0.0, Some(10 + (seq - 1) / 5));
    }
    h.s.rtt = Some(0.1);
    let now = h.clock;

    assert!(
        h.s.fec.room(10_000_000, false, now),
        "unmeasured, a repair of any size fits"
    );
    for _ in 0..3 {
        h.nack(&[GONE]);
    }
    assert_eq!(
        plis(&h),
        3,
        "unmeasured, each NACK naming a packet gone asks for a key frame, as before"
    );

    h.s.set_repair_budget(Some(800_000.0), Some(1_000_000.0));
    let room = 800_000.0 * REPAIR_SHARE / 8.0 * REPAIR_WINDOW_S;
    assert!(
        h.s.fec.room(room as usize, false, now) && !h.s.fec.room(1, false, now),
        "measured, the budget holds REPAIR_WINDOW_S of REPAIR_SHARE of the steered rate"
    );
    h.s.fec.repair_at -= 0.1;
    let tick = room * 0.1 / REPAIR_WINDOW_S;
    assert!(
        h.s.fec.room((tick * 0.9) as usize, false, now)
            && !h.s.fec.room((tick * 0.2) as usize, false, now),
        "and refills at that rate"
    );

    h.tr.rtp.clear();
    h.s.fec.repair_bytes = 4500.0;
    h.s.fec.repair_at = now;
    h.nack(&[1, 2, 3, 4]);
    assert_eq!(
        h.tr.seqs(),
        vec![1, 1, 2, 2],
        "a NACK's retransmissions stop at the budget, a first repair counting twice (it is sent twice)"
    );
    h.s.fec.repair_bytes = room;
    h.nack(&[3, 4]);
    assert_eq!(
        h.tr.seqs()[4..],
        [3, 4, 4],
        "and resume once it has room again; a packet the budget refused counted its NACK, so the next sends it once"
    );
    assert!(
        h.rec.events().contains(&"lost_frame 10".to_string()),
        "and names its frame lost"
    );

    h.rec.clear();
    h.s.fec.repair_bytes = room;
    h.s.key_requested = None;
    h.nack(&[GONE]);
    h.nack(&[GONE]);
    assert_eq!(
        plis(&h),
        1,
        "measured, a NACK naming a packet gone asks once, and the next waits on the key frame asked"
    );
    h.s.key_requested = h.s.key_requested.map(|t| t - KEY_ASK_S - 0.001);
    h.nack(&[GONE]);
    assert_eq!(
        plis(&h),
        2,
        "past KEY_ASK_S with no key frame out, it asks again"
    );

    key_on_wire(&mut h, 40, 70_000, false);
    h.nack(&[GONE]);
    assert_eq!(
        plis(&h),
        2,
        "a key frame on the wire answers it: no request"
    );
    let travel = 0.1 + KEY_MARGIN_S + 70_000.0 * 8.0 / 1_000_000.0;
    h.s.key_wire = Some((40, now - travel + 0.05, 70_000));
    h.nack(&[GONE]);
    assert_eq!(
        plis(&h),
        2,
        "until its bytes' time at what the path delivers, the round trip and KEY_MARGIN_S"
    );
    h.s.key_wire = Some((40, now - travel - 0.05, 70_000));
    h.nack(&[GONE]);
    assert_eq!(plis(&h), 3, "past that it asks again");

    key_on_wire(&mut h, 41, 70_000, true);
    h.nack(&[GONE]);
    assert_eq!(
        plis(&h),
        4,
        "a key frame the peer acknowledged answers nothing new: it asks"
    );

    key_on_wire(&mut h, 42, 70_000, false);
    pli(&mut h);
    assert_eq!(
        plis(&h),
        4,
        "a peer's PLI waits on a key frame on its way too (it repeats while one crosses a slow path)"
    );

    key_on_wire(&mut h, 43, 70_000, false);
    h.s.pacer_resync(None, &mut h.tr, now);
    h.nack(&[GONE]);
    assert!(
        plis(&h) == 5 && h.s.key_wire.is_none(),
        "a pacer reset drops the key frame on its way: the next request asks"
    );
    key_on_wire(&mut h, 44, 70_000, false);
    h.s.delivery_bps = None;
    pli(&mut h);
    assert_eq!(
        plis(&h),
        6,
        "unmeasured, a peer's PLI is answered whatever is on its way, as before"
    );

    h.s.set_repair_budget(Some(800_000.0), Some(1_000_000.0));
    h.s.fec.repair_bytes = room * (FEC_RESERVE + 0.01);
    h.s.fec.repair_at = now;
    assert!(
        !h.s.fec.room((room * 0.02) as usize, true, now)
            && h.s.fec.room((room * 0.02) as usize, false, now),
        "FlexFEC leaves FEC_RESERVE of the budget to retransmissions"
    );

    h.s.set_repair_budget(None, None);
    assert!(
        h.s.fec.room(10_000_000, false, now),
        "a budget lifted lets any repair through again"
    );
}

#[test]
fn a_report_on_an_older_sender_report_measures_the_round_trip() {
    // A round trip longer than the gap between two sender reports: the receiver's report
    // echoes the one before the newest.
    let mut h = Harness::selective();
    let lsr_of = |compound: &[u8]| {
        RtcpPacket::parse(compound)
            .unwrap()
            .into_iter()
            .find_map(|p| match p {
                RtcpPacket::Sr { sender_info, .. } => {
                    Some(((sender_info.ntp_timestamp >> 16) & 0xFFFF_FFFF) as u32)
                }
                _ => None,
            })
            .unwrap()
    };
    h.s.rtp_instant_ns = 1;
    let first = lsr_of(&h.s.rtcp_report(h.clock));
    let newer = lsr_of(&h.s.rtcp_report(h.clock + 0.7));
    let ssrc = h.s.ssrc;
    let rr = |lsr: u32| RtcpPacket::Rr {
        ssrc: 99,
        reports: vec![ReceiverInfo {
            ssrc,
            fraction_lost: 0,
            packets_lost: 0,
            highest_sequence: 0,
            jitter: 0,
            lsr,
            dlsr: 6554, // 0.1 s
        }],
    };
    h.s.handle_rtcp(&rr(first), &mut h.tr, h.clock + 1.5);
    let rtt =
        h.s.rtt()
            .expect("the report on the older sender report measured nothing");
    assert!((rtt - 1.4).abs() < 0.01, "round trip {rtt}");

    h.s.handle_rtcp(&rr(newer), &mut h.tr, h.clock + 1.6);
    let least = h.s.rtt_least.unwrap();
    assert!((least - 0.8).abs() < 0.01, "the least round trip {least}");
    assert!(h.s.rtt() > Some(1.3), "which the smoothed one stands over");
}

/// A sender's reports before its first frame map no clock, so a page echoes the same zeros for any
/// of them: measured against the first, the reload of a page onto a still screen read as a round
/// trip of the seconds it had waited, and its waits after (`still_request`) as failed decodes.
#[test]
fn an_echo_of_a_report_before_any_frame_measures_no_round_trip() {
    let mut h = Harness::selective();
    h.s.rtcp_report(h.clock);
    h.s.rtcp_report(h.clock + 1.0);
    let rr = RtcpPacket::Rr {
        ssrc: 99,
        reports: vec![ReceiverInfo {
            ssrc: h.s.ssrc,
            fraction_lost: 0,
            packets_lost: 0,
            highest_sequence: 0,
            jitter: 0,
            lsr: 0,
            dlsr: 6554, // 0.1 s
        }],
    };
    h.s.handle_rtcp(&rr, &mut h.tr, h.clock + 1.1);
    assert_eq!(h.s.rtt(), None);
}

// ---- A page beside the owner on a narrow path

/// The slow-page suite's relay toward its page (`tests/lib/udprelay.ts`'s `Shaper`): a FIFO
/// draining at `rate_bps` whose departures are fixed as each datagram arrives, tail-dropped at
/// `CAP_BYTES` counted until each one's delivery `DELAY_S` after it leaves. While its process is
/// stopped, what reaches its socket waits there and nothing is delivered; once it runs again, Node
/// reads the socket (the poll phase it stopped in) before the timers that came due free the count,
/// and those deliver at once what came due meanwhile. Where `slips`, a stop holds the link as
/// well, as a stalled link does: every departure still due moves on by the stop's length.
struct Bottleneck {
    rate_bps: f64,
    free_at: f64,
    held: usize,
    /// (delivered at, bytes, transport-wide number) in delivery order.
    out: VecDeque<(f64, usize, Option<u16>)>,
    socket: VecDeque<(usize, Option<u16>)>,
    dropped: usize,
    /// The most it held once it ran again after a stop, its socket read.
    resumed_peak: usize,
    slips: bool,
    /// When the stop that holds it began.
    stopped_at: Option<f64>,
}

impl Bottleneck {
    const CAP_BYTES: usize = 250_000;
    const DELAY_S: f64 = 0.03;

    fn new(rate_bps: f64) -> Self {
        Self {
            rate_bps,
            free_at: 0.0,
            held: 0,
            out: VecDeque::new(),
            socket: VecDeque::new(),
            dropped: 0,
            resumed_peak: 0,
            slips: false,
            stopped_at: None,
        }
    }

    fn shape(&mut self, size: usize, seq: Option<u16>, now: f64) {
        if self.held + size > Self::CAP_BYTES {
            self.dropped += 1;
            return;
        }
        self.held += size;
        let depart = self.free_at.max(now) + size as f64 * 8.0 / self.rate_bps;
        self.free_at = depart;
        self.out.push_back((depart + Self::DELAY_S, size, seq));
    }

    fn arrive(&mut self, size: usize, seq: Option<u16>, stopped: bool, now: f64) {
        if stopped {
            self.stopped_at.get_or_insert(now);
            self.socket.push_back((size, seq));
        } else {
            self.shape(size, seq, now);
        }
    }

    /// Run the relay at `now`, handing what it delivers to `delivered` with when it arrived.
    fn run(&mut self, now: f64, delivered: &mut Vec<(Option<u16>, f64)>) {
        if let (true, Some(at)) = (self.slips, self.stopped_at.take()) {
            let held = now - at;
            for item in &mut self.out {
                item.0 = item.0.max(at) + held;
            }
            self.free_at = self.free_at.max(at) + held;
        }
        self.stopped_at = None;
        if !self.socket.is_empty() {
            while let Some((size, seq)) = self.socket.pop_front() {
                self.shape(size, seq, now);
            }
            self.resumed_peak = self.resumed_peak.max(self.held);
        }
        while let Some(&(at, size, seq)) = self.out.front() {
            if at > now {
                break;
            }
            self.out.pop_front();
            self.held -= size;
            delivered.push((seq, at.max(now - 0.001)));
        }
    }

    /// Seconds of its link what it holds takes.
    fn queue_s(&self) -> f64 {
        self.held as f64 * 8.0 / self.rate_bps
    }
}

/// x264's references: each frame predicts from the newest of the last `REFERENCE_FRAMES` it may,
/// and a frame told lost takes itself and every later one out; with none left, a key frame.
struct Window {
    refs: VecDeque<u16>,
    key: bool,
}

impl Window {
    const REFERENCE_FRAMES: u16 = 8;

    fn invalidate(&mut self, frame: u16) {
        self.refs
            .retain(|&id| frame.wrapping_sub(id).wrapping_sub(1) < 0x8000);
        self.key |= self.refs.is_empty();
    }

    /// Frame `id`'s reference, `None` for a key frame.
    fn code(&mut self, id: u16) -> Option<u16> {
        self.refs
            .retain(|&r| id.wrapping_sub(r) <= Self::REFERENCE_FRAMES);
        let reference = if self.key {
            None
        } else {
            self.refs.back().copied()
        };
        if reference.is_none() {
            self.refs.clear();
            self.key = false;
        }
        self.refs.push_back(id);
        reference
    }
}

/// The transport of the page's peer: the real pacer and transport-wide state in front of the
/// relay, noting the frame (by RTP timestamp) of each video packet handed over.
struct PathTransport {
    twcc: TwccSender,
    pacer: Pacer,
    relay: Bottleneck,
    stopped: bool,
    frame_of: HashMap<u16, u32>,
    frame_packets: HashMap<u32, usize>,
    origin: u32,
}

impl PathTransport {
    fn wire(&mut self, size: usize, seq: Option<u16>, now: f64) {
        if let Some(seq) = seq {
            self.twcc.released(seq, now);
        }
        self.relay.arrive(size, seq, self.stopped, now);
    }

    fn drain(&mut self, now: f64) {
        let mut out = Vec::new();
        self.pacer.drain(now, &mut out);
        for item in out {
            self.wire(item.data.len(), item.tag, now);
        }
    }
}

impl SenderTransport for PathTransport {
    fn send_rtp(
        &mut self,
        packet: Datagram<'_>,
        class: Class,
        twcc_seq: Option<u16>,
        now: f64,
    ) -> Verdict {
        let data = packet.to_vec();
        if class == Class::Video
            && let Some(seq) = twcc_seq
        {
            let ts = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            let frame = ts.wrapping_sub(self.origin) / 1500;
            self.frame_of.insert(seq, frame);
            *self.frame_packets.entry(frame).or_default() += 1;
        }
        let verdict = self.pacer.send(Bytes::from(data), class, twcc_seq, now);
        if verdict == Verdict::SendNow {
            self.wire(packet.len(), twcc_seq, now);
        }
        verdict
    }

    fn send_rtcp(&mut self, _compound: &[u8], _now: f64) {}

    fn twcc(&mut self) -> &mut TwccSender {
        &mut self.twcc
    }

    fn pacer(&mut self) -> Option<&mut Pacer> {
        Some(&mut self.pacer)
    }

    fn peer_heard_at(&self) -> f64 {
        always_heard()
    }
}

/// What a page received through `Bottleneck` once the stream settled (`through_the_relay`).
#[derive(Debug, Default)]
struct PathRun {
    /// Datagrams the relay dropped.
    dropped: usize,
    /// The most the relay held as it ran again after a stop, as a share of its cap.
    resumed_peak: f64,
    /// The deepest queue it held outside the second after each stop, and the longest the pacer
    /// held a packet back by what the sender reads of it.
    relay_s: f64,
    pacer_s: f64,
    /// Frames the page received whole, and the median of how long after its capture each did.
    frames: usize,
    lag_s: f64,
    /// Key frames the display's encoder coded, which its owner decodes too, the requests for one
    /// the sender passed on to it, and the page's own requests (`PAGE_WAIT_S`).
    keys: usize,
    plis: usize,
    waits: usize,
}

/// How long a libwebrtc page goes with no frame to decode before it asks for a key frame, and
/// again each time as long after: three times the offer's 125 ms rtx-time.
const PAGE_WAIT_S: f64 = 0.375;

/// Stops of 0.1 to 0.25 s every 5 to 10 s from `from` to `to`, as the slow-page rig's
/// relaystall.py makes them, from a fixed seed.
fn stops(from: f64, to: f64) -> Vec<(f64, f64)> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut uniform = |lo: f64, hi: f64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        lo + (hi - lo) * (state >> 11) as f64 / (1u64 << 53) as f64
    };
    let (mut t, mut out) = (from, Vec::new());
    loop {
        t += uniform(5.0, 10.0);
        let d = uniform(0.1, 0.25);
        if t + d > to {
            return out;
        }
        out.push((t, t + d));
        t += d;
    }
}

/// `run_s` seconds of the slow-page suite's WebRTC block from its page's side: x264 at 60 fps and
/// 8 Mbit/s, its `frame_num` coded in 4096 values as pixelflux widens it, the page reading the dependency descriptor through a 2.5 Mbit/s relay stopped at
/// `stops` (holding its link too where `slips`), with 128 kbit/s of audio beside the video, and
/// the page standing `beside` its display's owner or paced at a multiple of the target, measured
/// past the first 8 s. A delta frame costs 16.7 KB, and 2 % more for each frame further back it
/// predicts from, which puts a page paced at the multiple at the suite's own 480-490 frames in
/// 30 s, 19-25 frames behind its owner, through that relay unstopped. The picture pauses at
/// `holes`, where the encoder codes nothing, and the page asks for a key frame after
/// `PAGE_WAIT_S` without a whole frame, its request crossing the relay as its feedback does.
fn through_the_relay(
    beside: bool,
    stops: &[(f64, f64)],
    holes: &[(f64, f64)],
    slips: bool,
    run_s: f64,
) -> PathRun {
    const SETTLE_S: f64 = 8.0;
    const FEEDBACK_S: f64 = 0.1;
    let rec = Recorder::default();
    {
        let mut shared = rec.0.lock().unwrap();
        shared.selective = Some(true);
        shared.taken = true;
        shared.resync_wired = true;
        shared.beside = beside;
    }
    let mut s = RtpSender::new(Kind::Video, Box::new(rec.clone()));
    s.start(&parameters("video/H264", true)).unwrap();
    let mut tr = PathTransport {
        twcc: TwccSender::new(0.0),
        pacer: Pacer::new(8_000_000, 0.0),
        relay: Bottleneck {
            slips,
            ..Bottleneck::new(2.5e6)
        },
        stopped: false,
        frame_of: HashMap::new(),
        frame_packets: HashMap::new(),
        origin: s.timestamp_origin,
    };
    let mut window = Window {
        refs: VecDeque::new(),
        key: true,
    };
    let mut arrived: Vec<Option<f64>> = Vec::new();
    let mut whole: HashMap<u32, usize> = HashMap::new();
    let (mut reported, mut seen): (usize, Option<usize>) = (0, None);
    let mut feedback: VecDeque<RtcpPacket> = VecDeque::new();
    let mut run = PathRun::default();
    let (mut lags, mut delivered) = (Vec::new(), Vec::new());
    let (mut frame, mut tick, mut next_frame, mut next_audio, mut next_feedback) =
        (0u32, 0u32, 0.0, 0.0, 0.0);
    let (mut last_whole, mut last_wait) = (0.0f64, 0.0f64);
    let mut fb_count = 0u8;
    for step in 0..(run_s * 1000.0) as u32 {
        let now = f64::from(step) / 1000.0;
        let settled = now >= SETTLE_S;
        if step == (SETTLE_S * 1000.0) as u32 {
            tr.relay.dropped = 0;
        }
        tr.stopped = stops.iter().any(|&(a, b)| now >= a && now < b);
        if settled && !stops.iter().any(|&(a, _)| now >= a && now < a + 1.0) {
            run.relay_s = run.relay_s.max(tr.relay.queue_s());
        }
        if !tr.stopped {
            delivered.clear();
            tr.relay.run(now, &mut delivered);
            for &(seq, at) in &delivered {
                let Some(seq) = seq else { continue };
                if let Some(&f) = tr.frame_of.get(&seq) {
                    let got = whole.entry(f).or_default();
                    *got += 1;
                    if *got == tr.frame_packets[&f] {
                        last_whole = at;
                        if f64::from(f) / 60.0 >= SETTLE_S {
                            run.frames += 1;
                            lags.push(at - f64::from(f) / 60.0);
                        }
                    }
                }
                let seq = usize::from(seq);
                if arrived.len() <= seq {
                    arrived.resize(seq + 1, None);
                }
                arrived[seq] = Some(at);
                seen = Some(seen.map_or(seq, |s| s.max(seq)));
                // libwebrtc reports a packet arriving behind its feedback's window by moving the
                // window back to it.
                reported = reported.min(seq);
            }
        }
        if now >= next_feedback {
            next_feedback += FEEDBACK_S;
            if let Some(seen) = seen.filter(|&s| s >= reported) {
                let arrivals: Vec<Option<f64>> = (reported..=seen)
                    .map(|i| arrived[i].map(|t| 5_000_000.0 + t * 1000.0))
                    .collect();
                let fci = pack_twcc_fci(reported as u16, &arrivals, fb_count);
                fb_count = fb_count.wrapping_add(1);
                reported = seen + 1;
                feedback.push_back(RtcpPacket::Rtpfb(RtpfbPacket::twcc(1, s.ssrc, fci)));
            }
        }
        if last_whole > 0.0 && now - last_whole.max(last_wait) >= PAGE_WAIT_S {
            last_wait = now;
            run.waits += usize::from(settled);
            feedback.push_back(RtcpPacket::Psfb(PsfbPacket {
                fmt: RTCP_PSFB_PLI,
                ssrc: 1,
                media_ssrc: s.ssrc,
                fci: vec![],
            }));
        }
        // The page's feedback crosses the relay too.
        if !tr.stopped {
            while let Some(packet) = feedback.pop_front() {
                s.handle_rtcp(&packet, &mut tr, now);
            }
        }
        if now >= next_audio {
            next_audio += 0.02;
            let seq = tr.twcc.next(320, now);
            let header = [0x80u8, 111, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
            let payload = [Bytes::from(vec![0u8; 308])];
            let audio = Datagram {
                header: &header,
                payload: &payload,
            };
            tr.send_rtp(audio, Class::AUDIO, Some(seq), now);
        }
        if now >= next_frame {
            tick += 1;
            next_frame = f64::from(tick) / 60.0;
            for event in rec.events() {
                let mut words = event.split(' ');
                match (
                    words.next(),
                    words.next().and_then(|w| w.parse::<u16>().ok()),
                ) {
                    (Some("resync" | "lost_frame"), Some(id)) => window.invalidate(id),
                    (Some("pli"), _) => {
                        window.key = true;
                        run.plis += usize::from(settled);
                    }
                    _ => {}
                }
            }
            rec.clear();
            if !holes.iter().any(|&(a, b)| now >= a && now < b) {
                let id = frame as u16;
                let reference = window.code(id);
                run.keys += usize::from(settled && reference.is_none());
                let size = reference.map_or(60_000, |r| {
                    (16_700.0 * (1.0 + 0.02 * f64::from(id.wrapping_sub(r) - 1))) as usize
                });
                let mut data = match reference {
                    None => coded_key_frame(Some(8), true).to_vec(),
                    Some(_) => vec![0, 0, 0, 1, 0x41],
                };
                data.resize(data.len() + size, 0x88);
                let encoded = EncodedFrame {
                    data: Bytes::from(data),
                    timestamp: (tick - 1) * 1500,
                    keyframe: reference.is_none(),
                    dependency: Some((id, reference)),
                    ..Default::default()
                };
                s.push_frame(encoded, &mut tr, now);
                frame += 1;
            }
        }
        tr.drain(now);
        let events = tr.pacer.take_events();
        s.apply_pacer_events(events, &mut tr.twcc);
        if settled {
            run.pacer_s = run.pacer_s.max(tr.pacer.backlog_s());
        }
    }
    run.dropped = tr.relay.dropped;
    run.resumed_peak = tr.relay.resumed_peak as f64 / Bottleneck::CAP_BYTES as f64;
    lags.sort_by(f64::total_cmp);
    run.lag_s = lags.get(lags.len() / 2).copied().unwrap_or(f64::INFINITY);
    run
}

#[test]
fn a_pause_in_the_picture_before_a_stop_on_the_path_costs_the_owner_no_key_frame() {
    // Pauses in the picture, as the scene's while it replaces its buffers but longer, each running
    // into a stop of the relay late enough that the page's wait falls inside it.
    let holes: Vec<(f64, f64)> = (0..7)
        .map(|k| 9.0 + 5.2 * f64::from(k))
        .map(|a| (a, a + 0.35))
        .collect();
    let stops: Vec<(f64, f64)> = holes.iter().map(|&(a, _)| (a + 0.25, a + 0.5)).collect();
    let beside = through_the_relay(true, &stops, &holes, false, 45.0);
    assert!(
        beside.waits >= holes.len(),
        "the page went the libwebrtc wait without a frame each time: {beside:?}"
    );
    assert_eq!(
        (beside.keys, beside.plis, beside.dropped),
        (0, 0, 0),
        "the frames sent through the silence answered it: {beside:?}"
    );
}

#[test]
fn a_page_beside_the_owner_waits_in_its_pacer_and_not_on_its_path() {
    let multiple = through_the_relay(false, &[], &[], false, 30.0);
    let beside = through_the_relay(true, &[], &[], false, 30.0);
    assert!(
        multiple.relay_s > 0.4,
        "paced at a multiple of the target, the page's queue stands on its path: {multiple:?}"
    );
    assert!(
        beside.relay_s < 0.15 && beside.pacer_s < 0.4,
        "paced at what the path delivers, it waits in the pacer: {beside:?}"
    );
    assert!(
        beside.frames as f64 >= 0.99 * multiple.frames as f64
            && beside.lag_s < 0.75 * multiple.lag_s,
        "as many frames, sooner: {beside:?} {multiple:?}"
    );
    assert_eq!(
        (beside.keys, beside.plis, beside.dropped),
        (0, 0, 0),
        "{beside:?}"
    );
}

#[test]
fn a_stop_on_the_path_of_a_page_beside_the_owner_finds_room_on_it() {
    let stops = stops(8.0, 45.0);
    let multiple = through_the_relay(false, &stops, &[], false, 45.0);
    let beside = through_the_relay(true, &stops, &[], false, 45.0);
    assert!(
        multiple.resumed_peak > 0.6,
        "a stop added to the queue standing on the path nears the relay's cap: {multiple:?}"
    );
    assert!(
        beside.resumed_peak < 0.5 && beside.dropped == 0,
        "with the queue in the pacer, the stop leaves the relay room: {beside:?}"
    );
    assert_eq!((beside.keys, beside.plis), (0, 0), "{beside:?}");
    assert!(
        beside.lag_s < 0.75 * multiple.lag_s,
        "{beside:?} {multiple:?}"
    );
    // The suite's relay delivers on its return what came due while it was stopped, which only a
    // relay holding that queue has to deliver; a stop that holds the link too costs either the same.
    let multiple = through_the_relay(false, &stops, &[], true, 45.0);
    let beside = through_the_relay(true, &stops, &[], true, 45.0);
    assert!(
        beside.frames as f64 >= 0.99 * multiple.frames as f64
            && beside.lag_s < 0.75 * multiple.lag_s
            && beside.resumed_peak < 0.5,
        "{beside:?} {multiple:?}"
    );
}
