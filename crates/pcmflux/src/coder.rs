/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The encode half every pcmflux stream shares: one reassembled frame of PCM in, the packets
//! it makes out.
//!
//! A capture run (`RunState`, fed by the sound server on its own thread) and a push encoder
//! ([`crate::PushAudioEncoder`], fed by an application on the caller's thread) differ only in
//! where the PCM comes from and where a packet goes, so both hold a [`FrameCoder`] and hand it
//! a sink: the capture run's delivery ring, the push encoder's caller. What a frame becomes is
//! decided here once, for both:
//!
//! 1. **Timestamp**: `pts` is the running sample count per channel before the frame, then
//!    advanced by a frame, a monotonic timestamp for RED offsets and client-side ordering.
//! 2. **Silence gate**: when on, a frame with no sample at or above the floor is dropped (no
//!    Opus is sent), so silence costs no bandwidth. The first one after sound can carry the
//!    end of that sound, the part the encoder held back (its lookahead). A header stream always
//!    sends it: the bare `WS_QUIET` mark goes first, then that frame with `WS_QUIET` set. A raw
//!    Opus stream sends it only when the sound reached into that lookahead (`tail_sounding`): a
//!    WebRTC receiver's jitter buffer fades the sound after a pause in from what it concealed,
//!    and concealing from a frame of silence faded more short sounds than concealing from the
//!    sound itself, while a frame that ends a sound loses nothing of it. A gated frame also
//!    empties the RED history, so the first packet after a long quiet stretch does not carry
//!    minutes-old audio as its redundancy.
//! 3. **Encode in place**: the RFC 2198 framing prefix (which depends only on `pts` and the
//!    history) is written into a pooled buffer and the Opus packet encoded directly after it,
//!    so there is no assembly copy and the steady state allocates nothing. A PCM stream's
//!    samples are copied there instead of encoded, and its header says so (`WS_PCM`).
//! 4. **Retain redundancy**: with a RED distance, the packet just encoded is copied onto the
//!    bounded history, into the buffer the retiring entry hands back.
//! 5. **Hand off**: the packet goes to the sink, and for a surround stream asked for it, its
//!    stereo companion right after it with the same `pts`.

use std::collections::VecDeque;

use crate::{
    PcmEncoder, PoolTaker, WS_PCM, WS_QUIET, downmix_stereo, ogg_sink, sounds, write_ws_prefix_into,
};

/// Where a coded packet goes: `(packet, pts, channels)`. A sink that does not keep the
/// packet hands its buffer back, and the coder returns it to the pool.
pub(crate) trait Sink: FnMut(Vec<u8>, u64, u8) -> Option<Vec<u8>> {}

impl<F: FnMut(Vec<u8>, u64, u8) -> Option<Vec<u8>>> Sink for F {}

/// What became of one frame handed to [`FrameCoder::emit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Coded {
    /// The silence gate dropped it.
    Gated,
    /// It went to the sink as this many bytes of Opus.
    Sent(usize),
    /// The encoder made nothing of it, or failed (which is logged).
    Dropped,
}

/// One stream's encoder, its reassembly buffer, and the state its packets carry from frame
/// to frame (RED history, the silence gate's memory, the running timestamp).
pub(crate) struct FrameCoder {
    pub(crate) encoder: PcmEncoder,
    pub(crate) frame_size_per_channel: usize,
    pub(crate) channels: usize,
    /// Exactly one frame of interleaved `f32` samples, filled by the caller.
    pub(crate) accum: Vec<f32>,
    /// Outgoing-buffer recycler, shared with delivered packets whose drop refills it.
    pub(crate) pool: PoolTaker,
    /// The last `red_distance` packets sent, as `(opus, pts)`, oldest first.
    pub(crate) red_history: VecDeque<(Vec<u8>, u64)>,
    /// Retired history buffers, reused for the next entry so a silence gap allocates nothing.
    pub(crate) red_spare: Vec<Vec<u8>>,
    pub(crate) red_distance: usize,
    /// Whether the last frame went out as sound.
    pub(crate) sounding: bool,
    /// Whether that frame held sound in its last `lookahead` samples, the part the encoder
    /// holds back until the next frame.
    pub(crate) tail_sounding: bool,
    /// The encoder's lookahead in samples per channel.
    pub(crate) lookahead: usize,
    /// A surround stream's stereo encoder and its downmix scratch.
    pub(crate) companion: Option<(PcmEncoder, Vec<f32>)>,
    /// The bitrate the companion encoder was last given; follows the stream's.
    pub(crate) companion_bitrate: i32,
    pub(crate) total_samples_processed: u64,
    /// The Ogg Opus stream on the output socket, and the 48 kHz samples one input sample is
    /// worth for its granule positions.
    pub(crate) ogg: Option<ogg_sink::OggSink>,
    pub(crate) ogg_scale: u64,
}

impl FrameCoder {
    /// Code the frame in `accum` (see the module documentation) and hand what it makes to
    /// `sink`. `gate` turns the silence gate on, `header` the two-byte WebSocket header, and
    /// `companion` (the stream's bitrate) the stereo companion of a surround stream.
    pub(crate) fn emit(
        &mut self,
        gate: bool,
        header: bool,
        companion: Option<i32>,
        sink: &mut impl Sink,
    ) -> Coded {
        let pts = self.total_samples_processed;
        self.total_samples_processed += self.frame_size_per_channel as u64;

        let silent = gate && !self.accum.iter().copied().any(sounds);
        if silent && !(self.sounding && (header || self.tail_sounding)) {
            self.sounding = false;
            self.forget_redundancy();
            return Coded::Gated;
        }

        let n = self.frame_size_per_channel * self.channels;
        let mut data = self.pool.take();
        let prefix =
            write_ws_prefix_into(&mut data, pts, &self.red_history, self.red_distance, header);
        let encoded = match self.encoder.encode(
            &self.accum[..n],
            self.frame_size_per_channel,
            &mut data[prefix..],
        ) {
            Ok(b) if b > 0 => b,
            Ok(_) => {
                self.pool.put(data);
                return Coded::Dropped;
            }
            Err(e) => {
                elog!("[pcmflux] ERROR: {e}");
                self.pool.put(data);
                return Coded::Dropped;
            }
        };
        self.sounding = !silent;
        let held = self.lookahead.min(self.frame_size_per_channel) * self.channels;
        self.tail_sounding = !silent && self.accum[n - held..n].iter().copied().any(sounds);
        if let Some(ogg) = self.ogg.as_mut() {
            ogg.write_packet(
                &data[prefix..prefix + encoded],
                self.total_samples_processed * self.ogg_scale,
            );
        }
        if self.red_distance > 0 {
            let mut slot = if self.red_history.len() >= self.red_distance {
                self.red_history
                    .pop_front()
                    .map(|(v, _)| v)
                    .unwrap_or_default()
            } else {
                self.red_spare.pop().unwrap_or_default()
            };
            slot.clear();
            slot.extend_from_slice(&data[prefix..prefix + encoded]);
            self.red_history.push_back((slot, pts));
        }
        data.truncate(prefix + encoded);
        if header && matches!(self.encoder, PcmEncoder::Raw) {
            data[1] |= WS_PCM;
        }
        let ending = silent && header;
        if ending {
            self.mark(pts, sink);
            data[1] |= WS_QUIET;
        }
        self.hand(data, pts, self.channels as u8, sink);
        if let Some(bitrate) = companion {
            self.emit_companion(pts, header, ending, bitrate, sink);
        }
        Coded::Sent(encoded)
    }

    /// Tell the sink the stream pauses after a frame of sound: a header stream gets the bare
    /// `[0x01, WS_QUIET]` stamped `pts`, since no frame is left to carry the mark, so a player
    /// plays out what it holds rather than waiting for more. A raw Opus stream has nothing to
    /// frame it with, and its RTP timestamps carry the pause already.
    pub(crate) fn quiet(&mut self, pts: u64, header: bool, sink: &mut impl Sink) {
        if std::mem::take(&mut self.sounding) && header {
            self.mark(pts, sink);
        }
    }

    /// Empty the RED history into the spare buffers.
    pub(crate) fn forget_redundancy(&mut self) {
        self.red_spare
            .extend(self.red_history.drain(..).map(|(v, _)| v));
    }

    /// Hand the bare `[0x01, WS_QUIET]` stamped `pts` to the sink.
    fn mark(&mut self, pts: u64, sink: &mut impl Sink) {
        let mut data = self.pool.take();
        data[0] = 0x01;
        data[1] = WS_QUIET;
        data.truncate(2);
        self.hand(data, pts, self.channels as u8, sink);
    }

    /// Give `data` to the sink, and its buffer back to the pool where the sink refused it.
    fn hand(&mut self, data: Vec<u8>, pts: u64, channels: u8, sink: &mut impl Sink) {
        if let Some(refused) = sink(data, pts, channels) {
            self.pool.put(refused);
        }
    }

    /// The frame just sent, downmixed to stereo (`downmix_stereo`) and coded by the
    /// companion's own encoder at `bitrate`, handed to the sink right after it with the same
    /// `pts` and two channels. It carries the plain two-byte header, never RED, which the
    /// surround stream's history serves, with `WS_QUIET` set when `ending`.
    fn emit_companion(
        &mut self,
        pts: u64,
        header: bool,
        ending: bool,
        bitrate: i32,
        sink: &mut impl Sink,
    ) {
        let fpc = self.frame_size_per_channel;
        let channels = self.channels;
        let Some((encoder, pcm)) = self.companion.as_mut() else {
            return;
        };
        if self.companion_bitrate != bitrate && encoder.set_bitrate(bitrate).is_ok() {
            self.companion_bitrate = bitrate;
        }
        downmix_stereo(&self.accum[..fpc * channels], channels, pcm);
        let mut data = self.pool.take();
        let prefix = write_ws_prefix_into(&mut data, pts, &VecDeque::new(), 0, header);
        match encoder.encode(pcm, fpc, &mut data[prefix..]) {
            Ok(n) if n > 0 => {
                data.truncate(prefix + n);
                if ending {
                    data[1] |= WS_QUIET;
                }
                self.hand(data, pts, 2, sink);
            }
            Ok(_) => self.pool.put(data),
            Err(e) => {
                elog!("[pcmflux] ERROR: stereo companion: {e}");
                self.pool.put(data);
            }
        }
    }
}
