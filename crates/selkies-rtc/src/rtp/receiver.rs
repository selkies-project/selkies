/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 *
 * This file incorporates work covered by the following copyright and
 * permission notice:
 *
 *   Copyright (c) Jeremy Lainé.
 *   All rights reserved.
 *
 *   Redistribution and use in source and binary forms, with or without
 *   modification, are permitted provided that the following conditions are met:
 *
 *       * Redistributions of source code must retain the above copyright notice,
 *       this list of conditions and the following disclaimer.
 *       * Redistributions in binary form must reproduce the above copyright notice,
 *       this list of conditions and the following disclaimer in the documentation
 *       and/or other materials provided with the distribution.
 *       * Neither the name of aiortc nor the names of its contributors may
 *       be used to endorse or promote products derived from this software without
 *       specific prior written permission.
 *
 *   THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
 *   ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
 *   WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
 *   DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
 *   FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
 *   DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
 *   SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
 *   CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
 *   OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
 *   OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
 */

//! The receive side of a browser's uplink tracks: microphone Opus or RED, and webcam video.
//!
//! Nothing received is decoded here. `RtpReceiver::handle_rtp` answers transport-cc, feeds
//! the REMB estimator from abs-send-time where transport-cc does not answer the packet (as
//! libwebrtc's receive side does: a sender that numbers its packets transport-wide rates itself
//! from that feedback, and a REMB beside it would cap it under its own estimate), unwraps RTX,
//! generates NACKs for what is missing,
//! depayloads, and reassembles frames in a `JitterBuffer`: the frame it returns is Annex-B
//! H.264 or H.265, VP8 or VP9, or an AV1 temporal unit for pixelflux's decoder, or an Opus or
//! RED payload with its RTP timestamp for pcmflux, which de-frames RED and recovers losses
//! itself. A FlexFEC repair stream numbers its own packets: fed to the NACK generator it
//! would name holes the media stream never had, and nothing here recovers from it, so it
//! counts in the statistics and stops. RTCP it must send (NACK, PLI, REMB, receiver reports,
//! transport-cc feedback) gathers for `take_rtcp`, and the driver sends it.
//!
//! An SSRC is the peer's to invent, so the per-source tables are bounded (`SOURCES_MAX`), and
//! the NACK generator walks at most its reach for a jump in the numbering, whatever the jump.

use std::collections::{BTreeMap, HashMap, VecDeque};

use bytes::Bytes;

use super::codecs::{self, Codec};
use super::packet::{
    Described, HeaderExtensionsMap, RTP_HISTORY_SIZE, RtpPacket, read_dependency_descriptor,
    uint16_add, uint16_gt, uint32_add, uint32_gt, unwrap_rtx,
};
use super::params::{CodecParameters, ReceiveParameters};
use super::rate::RemoteBitrateEstimator;
use super::rtcp::{
    PsfbPacket, RTCP_PSFB_APP, RTCP_PSFB_PLI, ReceiverInfo, RtcpPacket, RtpfbPacket,
    clamp_packets_lost, pack_remb_fci,
};
use super::twcc::TwccReceiver;

const MAX_MISORDER: u16 = 100;
/// Sources tracked at most; a packet from another past these is dropped.
pub const SOURCES_MAX: usize = 64;
/// The audio jitter buffer lets a packet out as the one this many after it arrives, but for a
/// receiver that is [`RtpReceiver::prompt`].
const AUDIO_CAPACITY: u16 = 16;
const AUDIO_PREFETCH: u16 = 4;
/// The video one holds as many as a NACK reaches back: a frame of more packets than it holds can
/// never be whole.
const VIDEO_CAPACITY: u16 = RTP_HISTORY_SIZE;
/// How long a missing video packet is asked for and waited for, and how often it is asked for:
/// the NACK or the retransmission can be lost too (RFC 4588 6.3).
const VIDEO_WAIT_S: f64 = 1.0;
const NACK_RETRY_S: f64 = 0.1;
/// The least it is asked again after, and how far past the time an answer takes: this share of it,
/// or this many times what the answers stray by where that is more. The server gives up a frame of
/// which a packet is asked for a second time, so a path whose queue comes and goes is given longer.
const NACK_RETRY_LEAST_S: f64 = 0.02;
const NACK_RETRY_PAST: f64 = 0.25;
const NACK_RETRY_STRAY: f64 = 4.0;
/// The least time between two key-frame requests over lost frames: each answer is large.
const PLI_INTERVAL_S: f64 = 0.2;
/// `VIDEO_WAIT_S` on the clock every video codec's RTP timestamps run on.
const VIDEO_WAIT_TICKS: i64 = 90_000;
/// How far back the frames let out are known by their numbers: as far as a descriptor names one, since
/// a frame may predict from one a server keeps for its slowest viewer.
const LET_OUT: usize = 4096;

/// Deduces the packets missing from what arrives, and when to ask for each.
#[derive(Default)]
pub struct NackGenerator {
    pub max_seq: Option<u16>,
    /// The missing packets.
    missing: BTreeMap<u16, Missing>,
    /// How long a packet asked for takes to come, and how far the answers stray from it, smoothed.
    answer_s: Option<(f64, f64)>,
}

/// A missing packet: when it was found missing, and when it was first and last asked for.
struct Missing {
    since: f64,
    asked: Option<(f64, f64)>,
}

impl NackGenerator {
    /// Mark a new packet as received at `now`, and those it shows missing.
    pub fn add(&mut self, sequence_number: u16, now: f64) {
        let Some(max_seq) = self.max_seq else {
            self.max_seq = Some(sequence_number);
            return;
        };
        if uint16_gt(sequence_number, max_seq) {
            // Only the last RTP_HISTORY_SIZE are ever kept, so nothing older is walked.
            let gap = sequence_number.wrapping_sub(max_seq);
            let mut seq = if gap > RTP_HISTORY_SIZE {
                sequence_number.wrapping_sub(RTP_HISTORY_SIZE)
            } else {
                max_seq.wrapping_add(1)
            };
            while seq != sequence_number {
                let missing = Missing {
                    since: now,
                    asked: None,
                };
                self.missing.insert(seq, missing);
                seq = seq.wrapping_add(1);
            }
            self.max_seq = Some(sequence_number);
        } else {
            self.missing.remove(&sequence_number);
        }
    }

    /// Time the answer that a retransmitted packet is, before it is added. Counted from the first
    /// time it was asked for: from the last, an answer slower than the retry would read as fast.
    fn answered(&mut self, sequence_number: u16, now: f64) {
        let missing = self.missing.get(&sequence_number);
        if let Some((first, _)) = missing.and_then(|m| m.asked) {
            let took = now - first;
            self.answer_s = Some(self.answer_s.map_or((took, took / 2.0), |(s, stray)| {
                let off = took - s;
                (s + off / 8.0, stray + (off.abs() - stray) / 4.0)
            }));
        }
    }

    /// The missing packets to ask for at `now`, oldest first across the sequence wrap: those not
    /// asked for yet, and those whose answer is late: past the time answers take on this path, and
    /// `NACK_RETRY_S` at most.
    pub fn due(&mut self, now: f64) -> Vec<u16> {
        self.truncate(now);
        let retry = self.answer_s.map_or(NACK_RETRY_S, |(s, stray)| {
            (s + (s * NACK_RETRY_PAST).max(stray * NACK_RETRY_STRAY))
                .clamp(NACK_RETRY_LEAST_S, NACK_RETRY_S)
        });
        let mut due = Vec::new();
        for (seq, missing) in &mut self.missing {
            if missing.asked.is_none_or(|(_, last)| now - last >= retry) {
                missing.asked = Some((missing.asked.map_or(now, |(first, _)| first), now));
                due.push(*seq);
            }
        }
        self.sort(&mut due);
        due
    }

    /// Forget the packets missing before `sequence_number`.
    fn passed(&mut self, sequence_number: u16) {
        self.missing
            .retain(|seq, _| !uint16_gt(sequence_number, *seq));
    }

    /// Limit the missing packets tracked, or the RTCP feedback grows indefinitely: to the last
    /// RTP_HISTORY_SIZE, and to those the jitter buffer still waits for.
    fn truncate(&mut self, now: f64) {
        if let Some(max_seq) = self.max_seq {
            let min_seq = uint16_add(max_seq, -i32::from(RTP_HISTORY_SIZE));
            self.missing
                .retain(|seq, m| !uint16_gt(min_seq, *seq) && now - m.since < VIDEO_WAIT_S);
        }
    }

    fn sort(&self, seqs: &mut [u16]) {
        let origin = self.max_seq.map_or(0, |m| m.wrapping_sub(RTP_HISTORY_SIZE));
        seqs.sort_by_key(|seq| seq.wrapping_sub(origin));
    }

    /// What is missing, oldest first across the sequence wrap.
    #[cfg(test)]
    fn missing_sorted(&self) -> Vec<u16> {
        let mut lost: Vec<u16> = self.missing.keys().copied().collect();
        self.sort(&mut lost);
        lost
    }
}

/// What RFC 3550 counts of one received source.
pub struct StreamStatistics {
    base_seq: Option<u16>,
    max_seq: Option<u16>,
    cycles: i64,
    packets_received: i64,
    clockrate: u32,
    jitter_q4: i64,
    last_arrival: Option<i64>,
    last_timestamp: Option<u32>,
    expected_prior: i64,
    received_prior: i64,
}

impl StreamStatistics {
    pub fn new(clockrate: u32) -> Self {
        Self {
            base_seq: None,
            max_seq: None,
            cycles: 0,
            packets_received: 0,
            clockrate,
            jitter_q4: 0,
            last_arrival: None,
            last_timestamp: None,
            expected_prior: 0,
            received_prior: 0,
        }
    }

    pub fn add(&mut self, sequence_number: u16, timestamp: u32, now: f64) {
        let in_order = self.max_seq.is_none_or(|m| uint16_gt(sequence_number, m));
        self.packets_received += 1;
        if self.base_seq.is_none() {
            self.base_seq = Some(sequence_number);
        }
        if in_order {
            let arrival = (now * f64::from(self.clockrate)) as i64;
            if self.max_seq.is_some_and(|m| sequence_number < m) {
                self.cycles += 1 << 16;
            }
            self.max_seq = Some(sequence_number);
            if let (Some(last_ts), Some(last_arrival)) = (self.last_timestamp, self.last_arrival)
                && timestamp != last_ts
            {
                let spread = i64::from(timestamp.wrapping_sub(last_ts) as i32);
                let diff = ((arrival - last_arrival) - spread).abs();
                self.jitter_q4 += diff - ((self.jitter_q4 + 8) >> 4);
            }
            self.last_arrival = Some(arrival);
            self.last_timestamp = Some(timestamp);
        }
    }

    /// The fraction lost since the last call, in 1/256.
    pub fn fraction_lost(&mut self) -> u8 {
        let expected = self.packets_expected();
        let expected_interval = expected - self.expected_prior;
        self.expected_prior = expected;
        let received_interval = self.packets_received - self.received_prior;
        self.received_prior = self.packets_received;
        let lost_interval = expected_interval - received_interval;
        if expected_interval == 0 || lost_interval <= 0 {
            0
        } else {
            ((lost_interval << 8) / expected_interval).min(255) as u8
        }
    }

    pub fn jitter(&self) -> u32 {
        (self.jitter_q4 >> 4) as u32
    }

    pub fn packets_expected(&self) -> i64 {
        match (self.max_seq, self.base_seq) {
            (Some(max), Some(base)) => self.cycles + i64::from(max) - i64::from(base) + 1,
            _ => 0,
        }
    }

    pub fn packets_lost(&self) -> i32 {
        let lost = self.packets_expected() - self.packets_received;
        clamp_packets_lost(lost.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
    }

    /// The extended highest sequence number received (RFC 3550 6.4.1).
    pub fn highest_sequence(&self) -> u32 {
        (self.cycles + i64::from(self.max_seq.unwrap_or(0))) as u32
    }

    pub fn packets_received(&self) -> i64 {
        self.packets_received
    }
}

/// Maps RTP timestamps to a clock starting at zero and rising across their wrap.
#[derive(Default)]
pub struct TimestampMapper {
    last: Option<u32>,
    origin: Option<i64>,
}

impl TimestampMapper {
    pub fn map(&mut self, timestamp: u32) -> i64 {
        let origin = match (self.origin, self.last) {
            (None, _) => i64::from(timestamp),
            (Some(origin), Some(last)) if timestamp < last => origin - (1 << 32),
            (Some(origin), _) => origin,
        };
        self.origin = Some(origin);
        self.last = Some(timestamp);
        i64::from(timestamp) - origin
    }
}

#[derive(Clone)]
struct Buffered {
    sequence_number: u16,
    timestamp: u32,
    marker: bool,
    data: Bytes,
    codec: Codec,
    /// It came on the RTX stream.
    retransmitted: bool,
    /// What it says of its frame, to a receiver that goes by it ([`RtpReceiver::selective`]).
    described: Option<Described>,
}

/// A frame the jitter buffer completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JitterFrame {
    pub codec: Codec,
    pub data: Bytes,
    pub timestamp: u32,
    /// Frames before it were dropped, so it may predict from one the decoder never saw.
    after_loss: bool,
    /// Whether the decoder has what it predicts from, where its packets say what that is.
    decodable: Option<bool>,
}

/// Holds packets by sequence number until a frame is whole: every packet of it is in, the last
/// told by its marker bit on a video track (RFC 6184 5.1, RFC 7741 4.1) or by a packet of the
/// next frame. On an audio track every packet is a frame, let out as the one `prefetch` after it
/// arrives: a hole is passed over in its turn, since nothing repairs it but the packets behind it
/// (RED), and waiting on longer would only silence them and leave the track that much later. With a
/// `prefetch` of none a packet is let out as it arrives, and one that comes behind a later one is not.
///
/// A video frame waits for the packets missing before it, as it may predict from their frames. Where
/// the packets say what their frame predicts from, a whole one that predicts from none, or from one
/// let out already, waits for nothing: the sender has gone on past the frames before it, and may send
/// nothing of them any more.
pub struct JitterBuffer {
    capacity: u16,
    origin: Option<u16>,
    packets: Vec<Option<Buffered>>,
    prefetch: u16,
    is_video: bool,
    /// Frames of a video track were dropped since the last one let out.
    dropped: bool,
    /// The numbers of the frames let out that the decoder could take, each in the place that it is
    /// the remainder for; empty before the first.
    let_out: Vec<Option<u16>>,
    /// The newest packet held.
    newest: u16,
}

impl JitterBuffer {
    /// `capacity` is a power of two.
    pub fn new(capacity: u16, prefetch: u16, is_video: bool) -> Self {
        debug_assert!(capacity.is_power_of_two());
        Self {
            capacity,
            origin: None,
            packets: vec![None; capacity as usize],
            prefetch,
            is_video,
            dropped: false,
            let_out: Vec::new(),
            newest: 0,
        }
    }

    /// Whether the decoder has what the frame described predicts from.
    fn decodable(&self, frame: Described) -> bool {
        frame.back.is_none_or(|back| {
            let number = frame.number.wrapping_sub(back);
            self.let_out.get(usize::from(number) % LET_OUT) == Some(&Some(number))
        })
    }

    /// The place, counted from the origin, of the first whole frame behind a hole that waits for
    /// nothing before it.
    fn past_the_hole(&self) -> Option<u16> {
        let origin = self.origin?;
        let mut start: Option<(u16, u32)> = None;
        let mut holes = false;
        for count in 0..=self.newest.wrapping_sub(origin).min(self.capacity - 1) {
            let Some(packet) = self.slot(origin.wrapping_add(count)) else {
                (start, holes) = (None, true);
                continue;
            };
            if start.is_some_and(|(_, timestamp)| timestamp != packet.timestamp) {
                start = None;
            }
            if let Some(frame) = packet.described.filter(|frame| holes && frame.first)
                && self.decodable(frame)
            {
                start = Some((count, packet.timestamp));
            }
            if let Some((place, _)) = start.filter(|_| packet.marker) {
                return Some(place);
            }
        }
        None
    }

    /// Take a packet; whether it dropped frames, and those let out, oldest first.
    fn add(&mut self, packet: Buffered) -> (bool, Vec<JitterFrame>) {
        let mut dropped = false;
        let seq = packet.sequence_number;
        let (mut delta, misorder) = match self.origin {
            None => {
                self.origin = Some(seq);
                (0, 0)
            }
            Some(origin) => (seq.wrapping_sub(origin), origin.wrapping_sub(seq)),
        };
        if misorder < delta {
            // One far behind is a sender that restarted its numbering, but on the RTX stream it
            // is a copy the page probes the path with or that came too late (RFC 4588 4).
            if misorder >= MAX_MISORDER && !packet.retransmitted {
                self.remove(self.capacity);
                self.origin = Some(seq);
                delta = 0;
                dropped = self.is_video;
            } else {
                return (dropped, Vec::new());
            }
        }
        if !self.is_video {
            let ahead = self.play_out((delta + 1).saturating_sub(self.prefetch));
            if self.prefetch == 0 {
                return (dropped, sounds([packet]));
            }
            self.packets[(seq % self.capacity) as usize] = Some(packet);
            return (dropped, ahead);
        }
        if delta >= self.capacity {
            // Remove just enough frames to fit the received packets.
            let excess = delta - self.capacity + 1;
            if self.smart_remove(excess) {
                self.origin = Some(seq);
            }
            dropped = true;
        }
        let pos = (seq % self.capacity) as usize;
        let newest = packet.timestamp;
        self.packets[pos] = Some(packet);
        if delta == 0 || uint16_gt(seq, self.newest) {
            self.newest = seq;
        }
        self.dropped |= dropped;
        let mut frames = self.remove_frames();
        if frames.is_empty()
            && let Some(place) = self.past_the_hole()
        {
            self.remove(place);
            frames = self.remove_frames();
        }
        // A video frame a second behind is not coming whole any more.
        while let Some(missing) = self.overdue(newest) {
            self.smart_remove(missing + 1);
            dropped = true;
            self.dropped = true;
            frames.extend(self.remove_frames());
        }
        (dropped, frames)
    }

    /// Where the first packet missing is, counted from the origin, once the oldest packet held
    /// is `VIDEO_WAIT_TICKS` behind `newest` and one is held behind the hole.
    fn overdue(&self, newest: u32) -> Option<u16> {
        let origin = self.origin?;
        let (mut missing, mut oldest) = (None, None);
        for count in 0..self.capacity {
            let Some(packet) = self.slot(origin.wrapping_add(count)) else {
                missing = missing.or(Some(count));
                continue;
            };
            let oldest = *oldest.get_or_insert(packet.timestamp);
            if !uint32_gt(newest, uint32_add(oldest, VIDEO_WAIT_TICKS)) {
                return None;
            }
            if missing.is_some() {
                return missing;
            }
        }
        None
    }

    /// Let out the packets held in the first `count` places of an audio track.
    fn play_out(&mut self, count: u16) -> Vec<JitterFrame> {
        let Some(origin) = self.origin else {
            return Vec::new();
        };
        self.origin = Some(origin.wrapping_add(count));
        sounds(
            (0..count.min(self.capacity)).filter_map(|i| {
                self.packets[(origin.wrapping_add(i) % self.capacity) as usize].take()
            }),
        )
    }

    fn remove_frames(&mut self) -> Vec<JitterFrame> {
        let mut frames = Vec::new();
        while let Some(mut frame) = self.remove_frame() {
            // Padding sent after a frame's marked packet makes a frame of nothing.
            if !frame.data.is_empty() {
                frame.after_loss = std::mem::take(&mut self.dropped);
                frames.push(frame);
            }
        }
        frames
    }

    fn remove_frame(&mut self) -> Option<JitterFrame> {
        let origin = self.origin?;
        let (mut end, mut timestamp) = (None, None);
        for count in 0..self.capacity {
            let packet = self.slot(origin.wrapping_add(count))?;
            if timestamp.is_some_and(|ts| ts != packet.timestamp) {
                end = Some(count);
                break;
            }
            timestamp = Some(packet.timestamp);
            if packet.marker {
                end = Some(count + 1);
                break;
            }
        }
        let end = end?;
        let first = self.slot(origin)?;
        let (codec, timestamp) = (first.codec, first.timestamp);
        let described = first.described;
        let parts: Vec<Bytes> = (0..end)
            .filter_map(|count| Some(self.slot(origin.wrapping_add(count))?.data.clone()))
            .collect();
        let data = if parts.iter().all(Bytes::is_empty) {
            Bytes::new()
        } else {
            codecs::assemble(codec, &parts)
        };
        self.remove(end);
        // What is left of a frame whose first packets were given up is none for the decoder.
        let decodable = described.map(|frame| frame.first && self.decodable(frame));
        if let Some(frame) = described.filter(|_| decodable == Some(true)) {
            self.let_out.resize(LET_OUT, None);
            self.let_out[usize::from(frame.number) % LET_OUT] = Some(frame.number);
        }
        Some(JitterFrame {
            codec,
            data,
            timestamp,
            after_loss: false,
            decodable,
        })
    }

    fn slot(&self, sequence_number: u16) -> Option<&Buffered> {
        self.packets[(sequence_number % self.capacity) as usize].as_ref()
    }

    fn remove(&mut self, count: u16) {
        let Some(mut origin) = self.origin else {
            return;
        };
        for _ in 0..count {
            self.packets[(origin % self.capacity) as usize] = None;
            origin = origin.wrapping_add(1);
        }
        self.origin = Some(origin);
    }

    /// Remove at least `count` slots, keeping a frame whole so no corrupt one reaches the
    /// decoder; whether the buffer emptied.
    fn smart_remove(&mut self, count: u16) -> bool {
        let Some(mut origin) = self.origin else {
            return false;
        };
        let mut timestamp = None;
        for i in 0..self.capacity {
            let pos = (origin % self.capacity) as usize;
            if let Some(packet) = &self.packets[pos] {
                if i >= count && timestamp != Some(packet.timestamp) {
                    break;
                }
                timestamp = Some(packet.timestamp);
            }
            self.packets[pos] = None;
            origin = origin.wrapping_add(1);
            self.origin = Some(origin);
            if i == self.capacity - 1 {
                return true;
            }
        }
        self.origin = Some(origin);
        false
    }
}

/// The packets of an audio track as the frames they are.
fn sounds(packets: impl IntoIterator<Item = Buffered>) -> Vec<JitterFrame> {
    packets
        .into_iter()
        .filter(|packet| !packet.data.is_empty())
        .map(|packet| JitterFrame {
            codec: packet.codec,
            data: packet.data,
            timestamp: packet.timestamp,
            after_loss: false,
            decodable: None,
        })
        .collect()
}

/// A complete encoded frame of an uplink, undecoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceivedFrame {
    pub codec: Codec,
    pub data: Bytes,
    /// The RTP timestamp, which anchors RED's redundant blocks.
    pub rtp_timestamp: u32,
    /// The timestamp on a clock starting at zero and rising across its wrap.
    pub timestamp: i64,
    pub ssrc: u32,
}

/// One received track.
pub struct RtpReceiver {
    is_audio: bool,
    enabled: bool,
    selective: bool,
    codecs: HashMap<u8, CodecParameters>,
    jitter: JitterBuffer,
    /// Frames were dropped and no key frame came since: those that come predict from pictures
    /// the decoder lacks, and would show as smears where they decode at all.
    needs_key: bool,
    last_pli: Option<f64>,
    nack: Option<NackGenerator>,
    estimator: Option<RemoteBitrateEstimator>,
    rtx_ssrc: HashMap<u32, u32>,
    mapper: TimestampMapper,
    active: HashMap<u32, f64>,
    lsr: HashMap<u32, (u32, f64)>,
    streams: HashMap<u32, StreamStatistics>,
    rtcp_ssrc: Option<u32>,
    map: HeaderExtensionsMap,
    rtcp: VecDeque<Vec<u8>>,
}

impl RtpReceiver {
    /// A receiver of `kind` (`audio` or anything else for video).
    pub fn new(kind: &str) -> Self {
        let is_audio = kind == "audio";
        Self {
            is_audio,
            enabled: true,
            selective: false,
            codecs: HashMap::new(),
            jitter: if is_audio {
                JitterBuffer::new(AUDIO_CAPACITY, AUDIO_PREFETCH, false)
            } else {
                JitterBuffer::new(VIDEO_CAPACITY, 0, true)
            },
            needs_key: false,
            last_pli: None,
            nack: (!is_audio).then(NackGenerator::default),
            estimator: (!is_audio).then(RemoteBitrateEstimator::new),
            rtx_ssrc: HashMap::new(),
            mapper: TimestampMapper::default(),
            active: HashMap::new(),
            lsr: HashMap::new(),
            streams: HashMap::new(),
            rtcp_ssrc: None,
            map: HeaderExtensionsMap::new(),
            rtcp: VecDeque::new(),
        }
    }

    /// Lets every audio packet out as it arrives, for a player that keeps its own reserve.
    #[must_use]
    pub fn prompt(mut self) -> Self {
        if self.is_audio {
            self.jitter = JitterBuffer::new(AUDIO_CAPACITY, 0, false);
        }
        self
    }

    /// Goes by what the packets say of their frames ([`JitterBuffer`]), for the video of a sender of
    /// this crate, which goes on past a frame it holds for lost where it negotiated to say so.
    #[must_use]
    pub fn selective(mut self) -> Self {
        self.selective = true;
        self
    }

    /// Start receiving with the negotiated parameters.
    pub fn start(&mut self, parameters: &ReceiveParameters) {
        for codec in &parameters.codecs {
            self.codecs.insert(codec.payload_type, codec.clone());
        }
        for encoding in &parameters.encodings {
            if let Some(rtx) = encoding.rtx_ssrc {
                self.rtx_ssrc.insert(rtx, encoding.ssrc);
            }
        }
        self.map.configure(&parameters.header_extensions);
    }

    /// The extension map a transport parses this track's packets with.
    pub fn header_extensions(&self) -> &HeaderExtensionsMap {
        &self.map
    }

    /// The SSRC this receiver's RTCP goes out under; none is sent before it is known.
    pub fn set_rtcp_ssrc(&mut self, ssrc: u32) {
        self.rtcp_ssrc = Some(ssrc);
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// What is due to go out as RTCP; the driver sends each.
    pub fn take_rtcp(&mut self) -> impl Iterator<Item = Vec<u8>> + '_ {
        self.rtcp.drain(..)
    }

    /// Ask the sender for a key frame on every SSRC delivering to this receiver: an
    /// encoded-frame sink whose decoder lost its reference.
    pub fn request_keyframe(&mut self) {
        let ssrcs: Vec<u32> = self.active.keys().copied().collect();
        for ssrc in ssrcs {
            self.send_pli(ssrc);
        }
    }

    fn send_pli(&mut self, media_ssrc: u32) {
        if let Some(ssrc) = self.rtcp_ssrc {
            self.rtcp.push_back(
                RtcpPacket::Psfb(PsfbPacket {
                    fmt: RTCP_PSFB_PLI,
                    ssrc,
                    media_ssrc,
                    fci: Vec::new(),
                })
                .serialize(),
            );
        }
    }

    /// Handle one parsed RTP packet: `arrival_ms` is its arrival on this host's clock in
    /// milliseconds, `now` the layer's monotonic seconds, `twcc` the transport's receive
    /// state. Returns the frames it completed, oldest first. On a video track a packet that
    /// fills a hole, or a hole given up on, completes every frame queued behind it at once; one
    /// left queued would keep the buffer that deep for good where a frame is one packet, since
    /// each packet that arrives lets one frame out.
    pub fn handle_rtp(
        &mut self,
        packet: RtpPacket,
        arrival_ms: i64,
        now: f64,
        twcc: &mut TwccReceiver,
    ) -> Vec<ReceivedFrame> {
        self.receive(packet, arrival_ms, now, twcc)
            .unwrap_or_default()
    }

    /// `handle_rtp`; `None` for a packet that reaches no buffer.
    fn receive(
        &mut self,
        packet: RtpPacket,
        arrival_ms: i64,
        now: f64,
        twcc: &mut TwccReceiver,
    ) -> Option<Vec<ReceivedFrame>> {
        if !self.enabled {
            return None;
        }
        // A sender that negotiates transport-cc runs its bandwidth estimation on this
        // feedback alone and starves at its floor bitrate without it.
        let transport_wide = packet.extensions.transport_sequence_number;
        if let Some(seq) = transport_wide
            && let Some(fci) = twcc.received(seq, arrival_ms as f64, now)
        {
            let ssrc = self.rtcp_ssrc.unwrap_or(1);
            self.rtcp.push_back(
                RtcpPacket::Rtpfb(RtpfbPacket::twcc(ssrc, packet.ssrc, fci)).serialize(),
            );
        }
        if !self.active.contains_key(&packet.ssrc) && self.active.len() >= SOURCES_MAX {
            return None;
        }
        if let (None, Some(estimator), Some(abs_send_time)) = (
            transport_wide,
            self.estimator.as_mut(),
            packet.extensions.abs_send_time,
        ) {
            let size = packet.payload.len() + packet.padding_size as usize;
            if let Some((bitrate, ssrcs)) =
                estimator.add(arrival_ms, abs_send_time, size, packet.ssrc)
                && let Some(ssrc) = self.rtcp_ssrc
            {
                self.rtcp.push_back(
                    RtcpPacket::Psfb(PsfbPacket {
                        fmt: RTCP_PSFB_APP,
                        ssrc,
                        media_ssrc: 0,
                        fci: pack_remb_fci(bitrate.max(0) as u64, &ssrcs),
                    })
                    .serialize(),
                );
            }
        }
        self.active.insert(packet.ssrc, now);
        let mut codec = self.codecs.get(&packet.payload_type)?.clone();
        self.streams
            .entry(packet.ssrc)
            .or_insert_with(|| StreamStatistics::new(codec.clock_rate))
            .add(packet.sequence_number, packet.timestamp, now);
        if codec.is_flexfec() {
            return None;
        }
        let mut packet = packet;
        let retransmitted = codec.is_rtx();
        if retransmitted {
            let original_ssrc = *self.rtx_ssrc.get(&packet.ssrc)?;
            let apt = codec.apt()?;
            let media = self.codecs.get(&apt)?.clone();
            if packet.payload.len() < 2 {
                return None;
            }
            packet = unwrap_rtx(&packet, apt, original_ssrc);
            codec = media;
            if let Some(nack) = self.nack.as_mut() {
                nack.answered(packet.sequence_number, now);
            }
        }
        if let Some(nack) = self.nack.as_mut() {
            nack.add(packet.sequence_number, now);
            let lost = nack.due(now);
            if let Some(ssrc) = self.rtcp_ssrc.filter(|_| !lost.is_empty()) {
                self.rtcp.push_back(
                    RtcpPacket::Rtpfb(RtpfbPacket::nack(ssrc, packet.ssrc, lost)).serialize(),
                );
            }
        }
        let kind = Codec::from_mime(&codec.mime_type)?;
        let payload = packet.payload.to_bytes();
        // A payload that does not parse adds nothing to its frame, but has come: left out, it would
        // hold the frames behind it back as a lost packet does, and nothing sends it again.
        let data = if payload.is_empty() {
            Bytes::new()
        } else {
            codecs::depayload(kind, &payload).unwrap_or_else(|e| {
                log::debug!(target: "webrtc", "RTP payload parsing failed: {e}");
                Bytes::new()
            })
        };
        let described = packet.extensions.dependency_descriptor.as_ref();
        let described = described.filter(|_| self.selective);
        let described = described.and_then(|raw| read_dependency_descriptor(raw));
        let (dropped, mut frames) = self.jitter.add(Buffered {
            sequence_number: packet.sequence_number,
            timestamp: packet.timestamp,
            marker: packet.marker,
            data,
            codec: kind,
            retransmitted,
            described,
        });
        // What was missing before the frames let out is waited for no more.
        if let (Some(nack), Some(origin)) = (self.nack.as_mut(), self.jitter.origin) {
            nack.passed(origin);
        }
        let let_out = frames.len();
        frames.retain(|frame| {
            if let Some(decodable) = frame.decodable {
                self.needs_key = !decodable;
                return decodable;
            }
            self.needs_key |= frame.after_loss;
            self.needs_key &= !codecs::is_keyframe(frame.codec, &frame.data);
            !self.needs_key
        });
        // Asked for again with each frame that comes without one, as the request can be lost too,
        // but not while the packets of one long frame come in.
        let ask = dropped || frames.len() < let_out;
        if ask
            && (self.needs_key || self.jitter.dropped)
            && self.last_pli.is_none_or(|at| now - at >= PLI_INTERVAL_S)
        {
            self.last_pli = Some(now);
            self.send_pli(packet.ssrc);
        }
        Some(
            frames
                .into_iter()
                .map(|frame| ReceivedFrame {
                    codec: frame.codec,
                    timestamp: self.mapper.map(frame.timestamp),
                    rtp_timestamp: frame.timestamp,
                    data: frame.data,
                    ssrc: packet.ssrc,
                })
                .collect(),
        )
    }

    /// Handle one RTCP packet routed to this receiver: a sender report's time is echoed in
    /// the next receiver report.
    pub fn handle_rtcp(&mut self, packet: &RtcpPacket, now: f64) {
        if let RtcpPacket::Sr {
            ssrc, sender_info, ..
        } = packet
            && (self.lsr.contains_key(ssrc) || self.lsr.len() < SOURCES_MAX)
        {
            self.lsr.insert(
                *ssrc,
                (
                    ((sender_info.ntp_timestamp >> 16) & 0xFFFF_FFFF) as u32,
                    now,
                ),
            );
        }
    }

    /// The receiver report due every 0.5 to 1.5 s, `None` with nothing to report or no SSRC
    /// to send it under.
    pub fn rtcp_report(&mut self, now: f64) -> Option<Vec<u8>> {
        let ssrc = self.rtcp_ssrc?;
        let mut reports = Vec::with_capacity(self.streams.len());
        for (source, stream) in self.streams.iter_mut() {
            let (mut lsr, mut dlsr) = (0, 0);
            if let Some((last, at)) = self.lsr.get(source) {
                lsr = *last;
                let delay = now - at;
                if delay > 0.0 && delay < 65536.0 {
                    dlsr = (delay * 65536.0) as u32;
                }
            }
            reports.push(ReceiverInfo {
                ssrc: *source,
                fraction_lost: stream.fraction_lost(),
                packets_lost: stream.packets_lost(),
                highest_sequence: stream.highest_sequence(),
                jitter: stream.jitter(),
                lsr,
                dlsr,
            });
        }
        if reports.is_empty() {
            return None;
        }
        // RFC 3550 caps a report at 31 blocks; SOURCES_MAX can pass that for a hostile peer.
        reports.truncate(31);
        Some(RtcpPacket::Rr { ssrc, reports }.serialize())
    }

    /// Whether this track is audio.
    pub fn is_audio(&self) -> bool {
        self.is_audio
    }

    /// The statistics of a source received.
    pub fn stream(&self, ssrc: u32) -> Option<&StreamStatistics> {
        self.streams.get(&ssrc)
    }
}

#[cfg(test)]
mod tests {
    use super::super::codecs::{av1, h264, vp8, vp9};
    use super::super::packet::{Payload, RtpPacket};
    use super::super::params::ReceiveEncoding;
    use super::super::rtcp::RTCP_RTPFB_NACK;
    use super::*;

    fn params(mime: &str, pt: u8, rate: u32) -> ReceiveParameters {
        let mut rtx = CodecParameters::new("video/rtx", 90000, 120);
        rtx.parameters.insert("apt".into(), pt.to_string());
        ReceiveParameters {
            codecs: vec![
                CodecParameters::new(mime, rate, pt),
                rtx,
                CodecParameters::new("video/flexfec-03", 90000, 121),
            ],
            header_extensions: vec![],
            encodings: vec![ReceiveEncoding {
                ssrc: 7,
                rtx_ssrc: Some(8),
            }],
            mux_id: None,
        }
    }

    fn packet(pt: u8, seq: u16, ts: u32, payload: Bytes) -> RtpPacket {
        let mut p = RtpPacket::new(pt, seq, ts, 7);
        p.payload = Payload::one(payload);
        p
    }

    fn receiver(mime: &str, pt: u8, rate: u32, kind: &str) -> RtpReceiver {
        let mut r = RtpReceiver::new(kind);
        r.start(&params(mime, pt, rate));
        r.set_rtcp_ssrc(99);
        r
    }

    /// Hand the payloads of each frame to a receiver, then a packet of the next frame, which
    /// is what completes one; the frames that came out.
    fn run(r: &mut RtpReceiver, pt: u8, frames: &[Vec<Bytes>]) -> Vec<ReceivedFrame> {
        let mut twcc = TwccReceiver::new();
        let mut seq = 65530u16;
        let mut out = Vec::new();
        for (i, payloads) in frames.iter().enumerate() {
            for p in payloads {
                let got = r.handle_rtp(
                    packet(pt, seq, 3000 * i as u32, p.clone()),
                    0,
                    0.0,
                    &mut twcc,
                );
                out.extend(got);
                seq = seq.wrapping_add(1);
            }
        }
        out
    }

    /// The REMBs a webcam receiver sends for 8 s of 1200-byte packets at 2 Mbit/s (the estimator
    /// names a rate once it has measured 5 s of them), each carrying abs-send-time and, where
    /// `transport_wide`, a transport-wide sequence number.
    fn rembs_for(transport_wide: bool) -> usize {
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        let mut rembs = 0;
        for i in 0..1700u32 {
            let ms = i64::from(i) * 48 / 10;
            let mut p = packet(96, i as u16, i * 432, Bytes::from(vec![0u8; 1200]));
            p.extensions.abs_send_time =
                Some(((ms as u64) << 18).div_ceil(1000) as u32 & 0xff_ffff);
            if transport_wide {
                p.extensions.transport_sequence_number = Some(i as u16);
            }
            r.handle_rtp(p, ms, ms as f64 / 1000.0, &mut twcc);
            rembs += r
                .take_rtcp()
                .filter(|b| b.len() > 1 && b[1] == 206 && b[0] & 0x1f == RTCP_PSFB_APP)
                .count();
        }
        rembs
    }

    #[test]
    fn a_packet_transport_cc_answers_gets_no_remb_and_one_it_does_not_still_does() {
        let (plain, wide) = (rembs_for(false), rembs_for(true));
        assert!(
            plain > 0 && wide == 0,
            "REMBs: {plain} without, {wide} with transport-cc"
        );
    }

    fn next_frame() -> Vec<Bytes> {
        vec![Bytes::from_static(&[0x41, 1, 2])]
    }

    #[test]
    fn webcam_h264_comes_back_annex_b_across_the_sequence_wrap() {
        let idr: Vec<u8> = std::iter::once(0x65)
            .chain((0..3000).map(|i| i as u8))
            .collect();
        let sps = [0x67, 0x64, 0x00, 0x1f];
        let mut au = h264::START_CODE.to_vec();
        au.extend_from_slice(&sps);
        au.extend_from_slice(h264::START_CODE);
        au.extend_from_slice(&idr);
        let au = Bytes::from(au);
        let payloads: Vec<Bytes> = h264::packetize(&h264::split_bitstream(&au))
            .iter()
            .map(|p| p.to_bytes())
            .collect();
        let mut r = receiver("video/H264", 96, 90000, "video");
        let out = run(&mut r, 96, &[payloads, next_frame()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, au);
        assert_eq!((out[0].codec, out[0].timestamp), (Codec::H264, 0));
    }

    #[test]
    fn webcam_vp8_vp9_and_av1_come_back_whole() {
        let frame = Bytes::from((0..4000u32).map(|i| i as u8).collect::<Vec<_>>());
        let payloads: Vec<Bytes> = vp8::packetize(&frame, 5)
            .iter()
            .map(|p| p.to_bytes())
            .collect();
        let delta: Vec<Bytes> = vp8::packetize(&Bytes::from_static(&[1, 2]), 6)
            .iter()
            .map(|p| p.to_bytes())
            .collect();
        let mut r = receiver("video/VP8", 96, 90000, "video");
        assert_eq!(run(&mut r, 96, &[payloads, delta])[0].data, frame);

        let mut key = vp9::tests::key_header(640, 360);
        key.extend((0..4000u32).map(|i| i as u8));
        let key = Bytes::from(key);
        let payloads: Vec<Bytes> = vp9::packetize(&key, 1, true)
            .iter()
            .map(|p| p.to_bytes())
            .collect();
        let delta: Vec<Bytes> = vp9::packetize(&Bytes::from_static(&[0x84, 1]), 2, false)
            .iter()
            .map(|p| p.to_bytes())
            .collect();
        let mut r = receiver("video/VP9", 96, 90000, "video");
        assert_eq!(run(&mut r, 96, &[payloads, delta])[0].data, key);

        let td = av1::tests::obu(2, &[]);
        let seq = av1::tests::obu(1, &[0, 0, 0, 4, 0x3e, 0x7f, 0xff, 0xe8]);
        let mut body = vec![0x10u8];
        body.extend((0..4000u32).map(|i| i as u8));
        let key_obu = av1::tests::obu(6, &body);
        let tu = Bytes::from([td.clone(), seq, key_obu].concat());
        let payloads: Vec<Bytes> = av1::packetize(&av1::obus(&tu).unwrap(), true)
            .iter()
            .map(|p| p.to_bytes())
            .collect();
        let delta = Bytes::from([td, av1::tests::obu(6, &[0x30, 1, 2])].concat());
        let delta: Vec<Bytes> = av1::packetize(&av1::obus(&delta).unwrap(), false)
            .iter()
            .map(|p| p.to_bytes())
            .collect();
        let mut r = receiver("video/AV1", 96, 90000, "video");
        assert_eq!(run(&mut r, 96, &[payloads, delta])[0].data, tu);
    }

    #[test]
    fn microphone_payloads_pass_through_with_their_timestamps() {
        for mime in ["audio/opus", "audio/red"] {
            let mut r = receiver(mime, 96, 48000, "audio");
            let frames: Vec<Vec<Bytes>> =
                (0..8u8).map(|i| vec![Bytes::from(vec![i; 40])]).collect();
            let out = run(&mut r, 96, &frames);
            assert!(!out.is_empty(), "{mime}");
            assert_eq!(out[0].data, frames[0][0], "undecoded, undeframed");
            assert_eq!(out[0].rtp_timestamp, 0);
            assert_eq!(out[1].rtp_timestamp, 3000);
            assert_eq!(
                out.len(),
                frames.len() - usize::from(AUDIO_PREFETCH),
                "the buffer prefetches"
            );
        }
    }

    #[test]
    fn a_gap_is_nacked_rtx_fills_it_and_fec_names_no_holes() {
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        let p = |seq, ts| packet(96, seq, ts, Bytes::from_static(&[0x90, 1, 2]));
        assert!(r.handle_rtp(p(100, 0), 0, 0.0, &mut twcc).is_empty());
        assert_eq!(r.take_rtcp().count(), 0);
        r.handle_rtp(p(103, 3000), 0, 0.0, &mut twcc);
        let rtcp: Vec<Vec<u8>> = r.take_rtcp().collect();
        match &RtcpPacket::parse(&rtcp[0]).unwrap()[0] {
            RtcpPacket::Rtpfb(fb) => {
                assert_eq!((fb.fmt, fb.ssrc, fb.media_ssrc), (RTCP_RTPFB_NACK, 99, 7));
                assert_eq!(fb.lost, vec![101, 102]);
            }
            other => panic!("{other:?}"),
        }
        // An RTX packet from the paired SSRC is the original under its own numbering.
        let mut rtx = RtpPacket::new(120, 5000, 0, 8);
        rtx.payload = Payload::one(Bytes::from_static(&[0, 101, 0x90, 1, 2]));
        r.handle_rtp(rtx, 0, 0.0, &mut twcc);
        assert_eq!(r.nack.as_ref().unwrap().missing_sorted(), vec![102]);
        let mut unknown = RtpPacket::new(120, 5001, 0, 55);
        unknown.payload = Payload::one(Bytes::from_static(&[0, 102, 0x90, 1, 2]));
        r.handle_rtp(unknown, 0, 0.0, &mut twcc);
        assert_eq!(
            r.nack.as_ref().unwrap().missing_sorted(),
            vec![102],
            "an RTX SSRC never paired"
        );
        let mut short = RtpPacket::new(120, 5002, 0, 8);
        short.payload = Payload::one(Bytes::from_static(&[1]));
        r.handle_rtp(short, 0, 0.0, &mut twcc);
        r.take_rtcp().count();
        let mut fec = RtpPacket::new(121, 9000, 0, 44);
        fec.payload = Payload::one(Bytes::from_static(&[0; 32]));
        r.handle_rtp(fec, 0, 0.0, &mut twcc);
        assert_eq!(
            r.nack.as_ref().unwrap().max_seq,
            Some(103),
            "the repair stream numbers its own"
        );
        assert_eq!(r.take_rtcp().count(), 0);
    }

    #[test]
    fn a_filled_hole_lets_every_frame_queued_behind_it_out_at_once() {
        // One packet a frame, as a camera sends at a low rate.
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        let p = |seq: u16| {
            packet(
                96,
                seq,
                3000 * u32::from(seq),
                Bytes::from_static(&[0x90, 1, 2]),
            )
        };
        let early: usize = (0..10u16)
            .filter(|seq| *seq != 3)
            .map(|seq| r.handle_rtp(p(seq), 0, 0.0, &mut twcc).len())
            .sum();
        assert_eq!(
            early, 2,
            "frames 0 and 1; those behind the hole wait for it"
        );
        let stamps: Vec<u32> = r
            .handle_rtp(p(3), 0, 0.0, &mut twcc)
            .iter()
            .map(|f| f.rtp_timestamp)
            .collect();
        assert_eq!(
            stamps,
            (2..9u32).map(|frame| 3000 * frame).collect::<Vec<_>>(),
            "frames 2 to 8 at once, frame 9 waiting for the next frame's packet"
        );
    }

    #[test]
    fn a_marked_packet_completes_its_frame_and_padding_after_it_makes_none() {
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        let mut send = |seq: u16, ts, marker, payload: &'static [u8]| {
            let mut p = packet(96, seq, ts, Bytes::from_static(payload));
            p.marker = marker;
            r.handle_rtp(p, 0, 0.0, &mut twcc)
        };
        assert!(send(1, 0, false, &[0x90, 0, 1, 2]).is_empty());
        let frame = send(2, 0, true, &[0x80, 0, 3]);
        assert_eq!(frame.len(), 1, "whole without a packet of the next frame");
        assert_eq!(&frame[0].data[..], &[1, 2, 3]);
        assert!(send(3, 0, false, &[]).is_empty(), "padding on the stream");
        let next = send(4, 3000, true, &[0x90, 0, 4]);
        assert_eq!(next.len(), 1);
        assert_eq!((next[0].rtp_timestamp, &next[0].data[..]), (3000, &[4][..]));
    }

    #[test]
    fn a_retransmission_far_behind_does_not_reset_the_buffer() {
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        let frame = |seq: u16| {
            let payload = Bytes::from_static(&[0x90, 0, 1]);
            let mut p = packet(96, seq, 3000 * u32::from(seq), payload);
            p.marker = true;
            p
        };
        for seq in 0..300 {
            assert_eq!(r.handle_rtp(frame(seq), 0, 0.0, &mut twcc).len(), 1);
        }
        let mut rtx = RtpPacket::new(120, 5000, 300, 8);
        rtx.payload = Payload::one(Bytes::from_static(&[0, 100, 0x90, 0, 1]));
        assert!(r.handle_rtp(rtx, 0, 0.0, &mut twcc).is_empty());
        assert_eq!(r.take_rtcp().count(), 0, "no key frame is asked for");
        assert_eq!(r.handle_rtp(frame(300), 0, 0.0, &mut twcc).len(), 1);
        assert_eq!(r.take_rtcp().count(), 0);
    }

    #[test]
    fn a_key_frame_of_three_hundred_packets_comes_out_whole() {
        let frame = Bytes::from((0..350_000u32).map(|i| i as u8).collect::<Vec<_>>());
        let payloads = vp8::packetize(&frame, 5);
        assert!(payloads.len() > 290);
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        let mut out = Vec::new();
        for (i, payload) in payloads.iter().enumerate() {
            let mut p = packet(96, 65400u16.wrapping_add(i as u16), 0, payload.to_bytes());
            p.marker = i + 1 == payloads.len();
            out.extend(r.handle_rtp(p, 0, 0.0, &mut twcc));
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, frame);
        assert_eq!(r.take_rtcp().count(), 0);
    }

    #[test]
    fn a_frame_is_named_after_its_own_codec_not_the_one_that_let_it_out() {
        let mut r = RtpReceiver::new("audio");
        r.start(&ReceiveParameters {
            codecs: vec![
                CodecParameters::new("audio/red", 48000, 62),
                CodecParameters::new("audio/opus", 48000, 61),
            ],
            ..Default::default()
        });
        let mut twcc = TwccReceiver::new();
        let mut out = Vec::new();
        // A page sends the frames too long for RED as plain Opus.
        for (seq, pt) in [62, 61, 62, 62, 62, 62, 61].into_iter().enumerate() {
            let p = packet(pt, seq as u16, 960 * seq as u32, Bytes::from_static(&[1]));
            out.extend(r.handle_rtp(p, 0, 0.0, &mut twcc));
        }
        let codecs: Vec<Codec> = out.iter().map(|f| f.codec).collect();
        assert_eq!(codecs, [Codec::Red, Codec::Opus, Codec::Red]);
    }

    #[test]
    fn a_prompt_receiver_lets_each_sound_out_as_it_arrives_and_none_twice() {
        let mut r = RtpReceiver::new("audio").prompt();
        r.start(&params("audio/opus", 96, 48000));
        let mut twcc = TwccReceiver::new();
        let mut out = Vec::new();
        // Two that come behind a later one, one twice, and one after a hole longer than the buffer.
        for seq in [0u16, 1, 3, 2, 3, 4, 60, 59, 61] {
            let start = 65533u16;
            let payload = Bytes::from_static(&[1]);
            let p = packet(96, start.wrapping_add(seq), 480 * u32::from(seq), payload);
            let came = r.handle_rtp(p, 0, 0.0, &mut twcc);
            out.extend(came.iter().map(|f| (f.rtp_timestamp / 480, seq)));
        }
        assert_eq!(out, [(0, 0), (1, 1), (3, 3), (4, 4), (60, 60), (61, 61)]);
    }

    #[test]
    fn a_lost_microphone_packet_delays_none_behind_it() {
        let mut r = receiver("audio/red", 96, 48000, "audio");
        let mut twcc = TwccReceiver::new();
        // The packet that lets each frame out, with 10 and 11 lost, 30 late, and 41 to 80 lost.
        let mut let_out = Vec::new();
        for seq in (0..100u16).filter(|s| ![10, 11, 30].contains(s) && !(41..=80).contains(s)) {
            let mut arrive = |seq: u16| {
                let start = 65500u16;
                let payload = Bytes::from_static(&[1]);
                let p = packet(96, start.wrapping_add(seq), 960 * u32::from(seq), payload);
                for f in r.handle_rtp(p, 0, 0.0, &mut twcc) {
                    let_out.push((f.rtp_timestamp / 960, u32::from(seq)));
                }
            };
            arrive(seq);
            if seq == 32 {
                arrive(30);
            }
        }
        for (frame, by) in &let_out {
            let due = match frame + 4 {
                10 | 11 => 12,
                30 => 31,
                41..=80 => 81,
                seq => seq,
            };
            assert_eq!(*by, due, "frame {frame}");
        }
        let frames: Vec<u32> = let_out.iter().map(|(frame, _)| *frame).collect();
        let expect: Vec<u32> = (0..96)
            .filter(|f| ![10, 11].contains(f) && !(41..=80).contains(f))
            .collect();
        assert_eq!(frames, expect, "in order, and none but the lost missing");
    }

    #[test]
    fn a_payload_that_does_not_parse_holds_no_frame_back() {
        let mut r = receiver("video/H264", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        // A slice, an end of stream NAL unit (its header alone), and the next frame.
        let payloads: [&[u8]; 3] = [&[0x65, 1, 2], &[0x0B], &[0x41, 3]];
        let mut out = Vec::new();
        for (i, payload) in payloads.into_iter().enumerate() {
            let ts = 3000 * (i as u32 / 2);
            let mut p = packet(96, i as u16, ts, Bytes::from_static(payload));
            p.marker = i > 0;
            out.extend(r.handle_rtp(p, 0, 0.0, &mut twcc));
        }
        let data: Vec<&[u8]> = out.iter().map(|f| &f.data[..]).collect();
        assert_eq!(
            data,
            [&[0, 0, 0, 1, 0x65, 1, 2][..], &[0, 0, 0, 1, 0x41, 3]]
        );
    }

    #[test]
    fn nack_generator_tracks_its_reach_across_the_wrap() {
        let mut n = NackGenerator::default();
        n.add(65534, 0.0);
        assert!(n.due(0.0).is_empty());
        n.add(1, 0.0);
        assert_eq!(n.due(0.0), vec![65535, 0]);
        n.add(0, 0.0);
        assert_eq!(n.missing_sorted(), vec![65535]);
        n.add(30000, 0.0);
        let lost = n.due(0.0);
        assert_eq!(
            lost.len(),
            RTP_HISTORY_SIZE as usize,
            "a jump keeps the reach only"
        );
        assert!(lost.windows(2).all(|w| w[1] == w[0].wrapping_add(1)));
    }

    /// A frame one packet long, numbered as the packet is, predicting from the one `back` before it.
    fn described(number: u16, back: Option<u16>) -> RtpPacket {
        let mut p = packet(
            96,
            number,
            3000 * u32::from(number),
            Bytes::from_static(&[0x90, 1, 2]),
        );
        p.marker = true;
        let raw =
            super::super::packet::dependency_descriptor(true, true, number, back, back.is_none());
        p.extensions.dependency_descriptor = Some(raw);
        p
    }

    /// The numbers of the frames let out of `packets`, a packet each hundredth of a second, and
    /// what was asked for: packets, and key frames.
    fn numbers(r: &mut RtpReceiver, packets: Vec<RtpPacket>) -> (Vec<u32>, Vec<u16>, usize) {
        let mut twcc = TwccReceiver::new();
        let (mut out, mut asked, mut plis) = (Vec::new(), Vec::new(), 0);
        for (i, p) in packets.into_iter().enumerate() {
            let frames = r.handle_rtp(p, 0, i as f64 * 0.01, &mut twcc);
            out.extend(frames.iter().map(|f| f.rtp_timestamp / 3000));
            for c in r.take_rtcp() {
                match &RtcpPacket::parse(&c).unwrap()[0] {
                    RtcpPacket::Rtpfb(fb) => asked.extend(&fb.lost),
                    _ => plis += 1,
                }
            }
        }
        (out, asked, plis)
    }

    /// The sender holds frame 2 for lost and predicts the fifth from the first: it and what follows
    /// are let out at once, and nothing is asked for again of what came between.
    #[test]
    fn a_frame_the_sender_predicts_past_is_not_waited_for() {
        let one = Some(1);
        let sent = || {
            let backs = [None, one, one, one, one, Some(4), one, one];
            let frames = (0..).zip(backs).filter(|(number, _)| *number != 2);
            frames
                .map(|(n, back)| described(n, back))
                .collect::<Vec<_>>()
        };
        let mut r = receiver("video/VP8", 96, 90000, "video").selective();
        assert_eq!(numbers(&mut r, sent()), (vec![0, 1, 5, 6, 7], vec![2], 0));
        assert!(r.nack.as_ref().unwrap().missing_sorted().is_empty());
        // The answer that comes after all is a frame passed, and disturbs nothing.
        let mut late = RtpPacket::new(120, 5000, 6000, 8);
        late.payload = Payload::one(Bytes::from_static(&[0, 2, 0x90, 1, 2]));
        let more = vec![late, described(8, one)];
        assert_eq!(numbers(&mut r, more), (vec![8], vec![], 0));
        let mut waits = receiver("video/VP8", 96, 90000, "video");
        assert_eq!(
            numbers(&mut waits, sent()).0,
            [0, 1],
            "one that does not go by it"
        );
    }

    #[test]
    fn a_key_frame_waits_for_nothing_and_a_frame_not_whole_is_waited_for() {
        let one = Some(1);
        let mut r = receiver("video/VP8", 96, 90000, "video").selective();
        let sent = vec![
            described(0, None),
            described(2, one),
            described(3, None),
            described(4, one),
        ];
        assert_eq!(numbers(&mut r, sent), (vec![0, 3, 4], vec![1], 0));
        // Two packets of one frame past the hole, the first of which says that it can be taken.
        let mut open = described(7, Some(3));
        open.marker = false;
        assert!(numbers(&mut r, vec![described(6, one), open]).0.is_empty());
        let mut end = described(8, one);
        end.timestamp = 3000 * 7;
        let raw = super::super::packet::dependency_descriptor(false, true, 7, Some(3), false);
        end.extensions.dependency_descriptor = Some(raw);
        assert_eq!(numbers(&mut r, vec![end]).0, [7]);
        // What the lost frame was needed for after all comes in its turn.
        assert!(numbers(&mut r, vec![described(10, one)]).0.is_empty());
        assert_eq!(numbers(&mut r, vec![described(9, Some(2))]).0, [9, 10]);
    }

    /// What is left of a frame whose first packet never came says what the frame predicts from as
    /// its first did, and is no frame for the decoder.
    #[test]
    fn what_is_left_of_a_frame_without_its_first_packet_is_not_let_out() {
        for lost in [Some(1), None] {
            let half = |seq: u16| {
                let number = seq / 2;
                let back = [None, lost].get(usize::from(number)).copied();
                let mut p = described(number, None);
                (p.sequence_number, p.marker) = (seq, seq % 2 == 1);
                p.extensions.dependency_descriptor =
                    Some(super::super::packet::dependency_descriptor(
                        seq.is_multiple_of(2),
                        true,
                        number,
                        back.unwrap_or(Some(1)),
                        false,
                    ));
                p
            };
            let mut r = receiver("video/VP8", 96, 90000, "video").selective();
            let sent = (0..80).filter(|seq| *seq != 2).map(half).collect();
            let (out, _, plis) = numbers(&mut r, sent);
            assert_eq!((out, plis > 0), (vec![0], true), "{lost:?}");
        }
    }

    /// A server predicts past what one of its viewers lost from a frame that all of them have, which
    /// may be hundreds of frames back for one that lost nothing.
    #[test]
    fn a_frame_that_predicts_from_far_back_is_let_out() {
        let mut r = receiver("video/VP8", 96, 90000, "video").selective();
        let mut sent: Vec<_> = (0..400)
            .map(|n| described(n, (n > 0).then_some(1)))
            .collect();
        sent.extend([described(400, Some(384)), described(401, Some(1))]);
        assert_eq!(numbers(&mut r, sent), ((0..402).collect(), vec![], 0));
    }

    /// Asked for again a little past the time an answer takes on the path, neither with every
    /// packet that comes on a near one nor later on a far one than where nothing is known of it.
    #[test]
    fn what_is_asked_for_again_waits_for_the_paths_answer() {
        for (answer, again) in [(0.001, 0.02), (0.05, 0.0625), (0.4, NACK_RETRY_S)] {
            let mut nack = NackGenerator::default();
            nack.add(0, 0.0);
            let lose = |nack: &mut NackGenerator, seq: u16, now: f64| {
                nack.add(seq + 1, now);
                assert_eq!(nack.due(now), [seq]);
            };
            lose(&mut nack, 1, 0.0);
            assert!(nack.due(0.099).is_empty(), "nothing is known of the path");
            nack.answered(1, answer);
            nack.add(1, answer);
            for seq in (3..43).step_by(2) {
                let now = f64::from(seq);
                lose(&mut nack, seq, now);
                nack.answered(seq, now + answer);
                nack.add(seq, now + answer);
            }
            lose(&mut nack, 43, 50.0);
            assert!(nack.due(50.0 + again - 0.001).is_empty(), "{answer}");
            assert_eq!(nack.due(50.0 + again + 0.001), [43], "{answer}");
            // The answer to the first of the two: the path has not become faster.
            nack.answered(43, 50.0 + answer.max(again) + 0.002);
            assert!(nack.answer_s.is_some_and(|(s, _)| s >= answer - 1e-9));
        }
    }

    /// Behind a queue that fills and drains, answers of 50 to 90 ms: next to none is asked for again
    /// before its answer is due, and once the queue is gone the retry is short again.
    #[test]
    fn a_queue_that_comes_and_goes_has_little_asked_for_twice() {
        let mut nack = NackGenerator::default();
        nack.add(0, 0.0);
        let mut lose = |seq: u16, answer: f64| {
            let now = f64::from(seq);
            nack.add(seq + 1, now);
            assert_eq!(nack.due(now), [seq]);
            let early = !nack.due(now + answer - 0.001).is_empty();
            nack.answered(seq, now + answer);
            nack.add(seq, now + answer);
            early
        };
        let queue = |i: u16| 0.05 + 0.04 * (f64::from(i) * 0.5).sin().max(0.0);
        let twice = (0..100).filter(|i| lose(1 + 2 * i, queue(*i))).count();
        assert!(twice <= 1, "{twice} of 100");
        for i in 100..140 {
            lose(1 + 2 * i, 0.05);
        }
        nack.add(300, 300.0);
        nack.due(300.0);
        assert!(!nack.due(300.0 + 0.07).is_empty(), "short again");
    }

    #[test]
    fn a_packet_that_does_not_come_is_asked_for_again_and_given_up_after_a_second() {
        // 30 fps, two packets a frame, the second packet of frame 5 lost with its answers, a key
        // frame at 45.
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        let (mut asked, mut plis, mut frames) = (Vec::new(), Vec::new(), Vec::new());
        for i in (0..120u16).filter(|i| *i != 11) {
            let (frame, now) = (u32::from(i / 2), f64::from(i / 2) / 30.0);
            let payload: &[u8] = match i {
                90 => &[0x90, 0, 0, 0, 0, 0x9D, 1, 0x2A],
                _ => &[0x90, 0, 1],
            };
            let mut p = packet(96, i, 3000 * frame, Bytes::from_static(payload));
            p.marker = i % 2 == 1;
            let out = r.handle_rtp(p, 0, now, &mut twcc);
            frames.extend(out.iter().map(|f| f.rtp_timestamp / 3000));
            for c in r.take_rtcp() {
                match &RtcpPacket::parse(&c).unwrap()[0] {
                    RtcpPacket::Rtpfb(fb) => {
                        assert_eq!(fb.lost, vec![11]);
                        asked.push(now);
                    }
                    RtcpPacket::Psfb(_) => plis.push(now),
                    other => panic!("{other:?}"),
                }
            }
        }
        assert!((8..=11).contains(&asked.len()), "{asked:?}");
        assert!(asked.windows(2).all(|w| w[1] - w[0] >= 0.0999), "{asked:?}");
        assert!((1.1..1.3).contains(&plis[0]), "a second after it: {plis:?}");
        assert!(plis.len() == 2 && plis[1] - plis[0] >= 0.2, "{plis:?}");
        let expect: Vec<u32> = (0..5).chain(45..60).collect();
        assert_eq!(frames, expect, "none between the loss and the key frame");
    }

    #[test]
    fn statistics_count_the_wrap_and_the_loss() {
        let mut s = StreamStatistics::new(90000);
        s.add(65534, 0, 0.0);
        s.add(65535, 0, 0.0);
        s.add(2, 3000, 0.0333);
        assert_eq!(s.packets_expected(), 5);
        assert_eq!(s.packets_lost(), 2);
        assert_eq!(s.fraction_lost(), (2u32 << 8).div_euclid(5) as u8);
        assert_eq!(s.fraction_lost(), 0, "the interval was consumed");
        assert_eq!(s.highest_sequence(), (1 << 16) + 2);
    }

    #[test]
    fn timestamps_map_from_zero_across_the_wrap() {
        let mut m = TimestampMapper::default();
        assert_eq!(m.map(0xFFFF_FF00), 0);
        assert_eq!(m.map(0xFFFF_FFF0), 0xF0);
        assert_eq!(m.map(0x10), 0x110);
    }

    #[test]
    fn a_large_misorder_resets_the_buffer_and_asks_for_a_key_frame() {
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        let p = |seq, ts| packet(96, seq, ts, Bytes::from_static(&[0x90, 1, 2]));
        r.handle_rtp(p(1000, 0), 0, 0.0, &mut twcc);
        r.take_rtcp().count();
        r.handle_rtp(p(800, 3000), 0, 0.0, &mut twcc);
        let rtcp: Vec<Vec<u8>> = r.take_rtcp().collect();
        assert!(rtcp.iter().any(|c| matches!(&RtcpPacket::parse(c).unwrap()[0], RtcpPacket::Psfb(f) if f.fmt == RTCP_PSFB_PLI)));
        r.handle_rtp(p(1400, 6000), 0, 1.0, &mut twcc);
        let rtcp: Vec<Vec<u8>> = r.take_rtcp().collect();
        assert!(rtcp.iter().any(|c| matches!(&RtcpPacket::parse(c).unwrap()[0], RtcpPacket::Psfb(f) if f.fmt == RTCP_PSFB_PLI)), "past the capacity too");
    }

    #[test]
    fn reports_echo_the_sender_report_and_a_keyframe_request_names_each_source() {
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        assert!(r.rtcp_report(0.0).is_none(), "nothing to report");
        r.handle_rtp(
            packet(96, 1, 0, Bytes::from_static(&[0x90, 1])),
            0,
            10.0,
            &mut twcc,
        );
        r.handle_rtcp(
            &RtcpPacket::Sr {
                ssrc: 7,
                sender_info: crate::rtp::rtcp::SenderInfo {
                    ntp_timestamp: 0x1234_5678_9ABC_0000,
                    rtp_timestamp: 0,
                    packet_count: 0,
                    octet_count: 0,
                },
                reports: vec![],
            },
            10.0,
        );
        let rr = r.rtcp_report(10.5).unwrap();
        match &RtcpPacket::parse(&rr).unwrap()[0] {
            RtcpPacket::Rr { ssrc, reports } => {
                assert_eq!(*ssrc, 99);
                assert_eq!((reports[0].ssrc, reports[0].lsr), (7, 0x5678_9ABC));
                assert_eq!(reports[0].dlsr, 32768);
            }
            other => panic!("{other:?}"),
        }
        r.request_keyframe();
        let rtcp: Vec<Vec<u8>> = r.take_rtcp().collect();
        assert_eq!(rtcp.len(), 1);
        assert!(
            matches!(&RtcpPacket::parse(&rtcp[0]).unwrap()[0], RtcpPacket::Psfb(f) if f.fmt == RTCP_PSFB_PLI && f.media_ssrc == 7)
        );
    }

    #[test]
    fn a_peer_inventing_sources_is_bounded() {
        let mut r = receiver("video/VP8", 96, 90000, "video");
        let mut twcc = TwccReceiver::new();
        for ssrc in 0..1000u32 {
            let mut p = packet(96, ssrc as u16, 0, Bytes::from_static(&[0x90, 1]));
            p.ssrc = ssrc;
            r.handle_rtp(p, 0, 0.0, &mut twcc);
        }
        assert!(r.streams.len() <= SOURCES_MAX && r.active.len() <= SOURCES_MAX);
        let rr = r.rtcp_report(1.0).unwrap();
        assert!(
            RtcpPacket::parse(&rr).is_ok(),
            "a report stays within its 31 blocks"
        );
    }
}
