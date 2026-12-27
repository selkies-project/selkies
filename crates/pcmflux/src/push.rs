/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Synchronous push-PCM Opus encoding for applications that generate their own audio rather than
//! capturing from PulseAudio or PipeWire.
//!
//! [`PushAudioEncoder`] reuses the exact same validation, Opus setup, silence gate, lookahead
//! tail handling, RFC 2198 RED framing, optional surround-to-stereo companion, and optional Ogg
//! Opus output socket as `AudioCapture` (the `coder` both hold), but runs synchronously
//! on the caller's thread with no sound server connection and no background threads.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::coder::{FrameCoder, Sink};
use crate::{
    AudioCaptureSettings, AudioFrame, BufferPool, Error, OPUS_BITRATE_MAX, OPUS_BITRATE_MIN,
    PcmEncoder, PoolTaker, RED_PREFIX_MAX, multiopus_layout, ogg_sink,
};

/// Synchronous push-PCM Opus encoder producing [`AudioFrame`]s with optional WebSocket framing
/// and RFC 2198 RED redundancy.
///
/// Feed interleaved PCM samples of any chunk size via [`Self::push_f32`] or [`Self::push_i16`];
/// each time a full Opus frame accumulates, the encoder runs synchronously and invokes the
/// caller's closure with the encoded [`AudioFrame`]. Dropping each delivered frame returns its
/// buffer to the encoder's pool so steady-state encoding performs no heap allocations.
pub struct PushAudioEncoder {
    coder: FrameCoder,
    sample_rate: u32,
    use_silence_gate: bool,
    emit_audio_header: bool,
    bitrate: i32,
    stereo_companion: bool,
    /// Samples of the coder's frame filled so far.
    accum_fill: usize,
    pool: Arc<BufferPool>,
}

impl PushAudioEncoder {
    /// Validate `settings` and create a ready-to-use push encoder.
    ///
    /// `settings.device_name` and `settings.latency_ms` are ignored because no sound server is
    /// opened; every encoding, framing, silence-gate, RED, and `output_socket` field applies
    /// as it does to `AudioCapture`.
    ///
    /// # Errors
    ///
    /// [`Error`] for settings `AudioCapture` would refuse, an Opus encoder that does not open,
    /// or an `output_socket` that cannot be bound.
    pub fn new(settings: AudioCaptureSettings) -> Result<Self, Error> {
        let parsed = settings.validate()?;
        let mut encoder = parsed.encoder().map_err(Error::Start)?;

        let frame_size_per_channel =
            (f64::from(parsed.sample_rate) * parsed.frame_duration_ms / 1000.0) as usize;
        let channels = parsed.channels as usize;
        let pool = Arc::new(BufferPool::new(RED_PREFIX_MAX + parsed.max_packet()));

        let ogg_scale = 48_000 / u64::from(parsed.sample_rate.max(1));
        let lookahead = encoder.lookahead().max(0) as usize;
        let ogg = if parsed.output_socket.is_empty() {
            None
        } else {
            let sink = ogg_sink::OggSink::bind(
                &parsed.output_socket,
                &ogg_sink::OpusHead {
                    channels: channels as u8,
                    pre_skip: (lookahead as u64 * ogg_scale).min(u64::from(u16::MAX)) as u16,
                    input_sample_rate: parsed.sample_rate,
                    mapping: multiopus_layout(parsed.channels).map(|(streams, coupled, table)| {
                        (streams as u8, coupled as u8, table.to_vec())
                    }),
                },
            )
            .map_err(Error::Start)?;
            Some(sink)
        };

        let companion = if channels > 2 {
            let comp = PcmEncoder::new(
                parsed.sample_rate,
                2,
                parsed.use_vbr,
                parsed.opus_bitrate,
                parsed.opus_complexity,
            )
            .map_err(Error::Start)?;
            Some((comp, vec![0.0; frame_size_per_channel * 2]))
        } else {
            None
        };

        let frame_samples = frame_size_per_channel * channels;
        Ok(Self {
            coder: FrameCoder {
                encoder,
                frame_size_per_channel,
                channels,
                accum: vec![0.0; frame_samples],
                pool: PoolTaker::new(Arc::clone(&pool)),
                red_history: VecDeque::new(),
                red_spare: Vec::new(),
                red_distance: parsed.red_distance.max(0) as usize,
                sounding: false,
                tail_sounding: false,
                lookahead,
                companion,
                companion_bitrate: parsed.opus_bitrate,
                total_samples_processed: 0,
                ogg,
                ogg_scale,
            },
            sample_rate: parsed.sample_rate,
            use_silence_gate: parsed.use_silence_gate,
            emit_audio_header: !parsed.omit_audio_header,
            bitrate: parsed.opus_bitrate,
            stereo_companion: false,
            accum_fill: 0,
            pool,
        })
    }

    /// Configured input sample rate in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Configured interleaved channel count.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.coder.channels
    }

    /// Samples per channel in each encoded Opus frame.
    #[must_use]
    pub fn frame_size_per_channel(&self) -> usize {
        self.coder.frame_size_per_channel
    }

    /// Active Opus target bitrate in bits per second.
    #[must_use]
    pub fn bitrate(&self) -> i32 {
        self.bitrate
    }

    /// Retune the Opus target bitrate live (bits/s), clamped to the valid Opus range.
    ///
    /// # Errors
    ///
    /// [`Error::Start`] where the encoder refuses the rate; the previous one stays.
    pub fn set_bitrate(&mut self, bps: i32) -> Result<(), Error> {
        let clamped = bps.clamp(OPUS_BITRATE_MIN, OPUS_BITRATE_MAX);
        if clamped == self.bitrate {
            return Ok(());
        }
        self.coder
            .encoder
            .set_bitrate(clamped)
            .map_err(Error::Start)?;
        self.bitrate = clamped;
        Ok(())
    }

    /// The RFC 2198 RED distance each frame carries, 0 for plain Opus.
    #[must_use]
    pub fn red_distance(&self) -> usize {
        self.coder.red_distance
    }

    /// Frame the next packets with `distance` redundant blocks (0 for plain Opus, which every
    /// decoder takes), at most the RFC 2198 framing's four; a shorter distance drops the history
    /// it no longer carries.
    pub fn set_red_distance(&mut self, distance: usize) {
        let distance = distance.min(crate::RED_MAX_DISTANCE as usize);
        if distance < self.coder.red_distance {
            self.coder.forget_redundancy();
        }
        self.coder.red_distance = distance;
    }

    /// Enable or disable the downmixed stereo companion stream on surround (6/8 ch) encoders.
    pub fn set_stereo_companion(&mut self, enabled: bool) {
        self.stereo_companion = enabled;
    }

    /// Feed interleaved `f32` PCM samples in `[-1.0, 1.0]`, calling `on_frame` for each complete
    /// encoded frame produced.
    pub fn push_f32(&mut self, mut samples: &[f32], mut on_frame: impl FnMut(AudioFrame)) {
        while !samples.is_empty() {
            let take = self.fill(samples);
            samples = &samples[take..];
            self.emit_if_full(&mut on_frame);
        }
    }

    /// Feed interleaved signed 16-bit PCM samples, converted to `f32`, calling `on_frame` for
    /// each complete encoded frame produced.
    pub fn push_i16(&mut self, mut samples: &[i16], mut on_frame: impl FnMut(AudioFrame)) {
        const SCALE: f32 = 1.0 / 32768.0;
        while !samples.is_empty() {
            let room = &mut self.coder.accum[self.accum_fill..];
            let take = room.len().min(samples.len());
            for (dst, &src) in room.iter_mut().zip(samples) {
                *dst = f32::from(src) * SCALE;
            }
            self.accum_fill += take;
            samples = &samples[take..];
            self.emit_if_full(&mut on_frame);
        }
    }

    /// Signal an intentional stream pause (for example, when the application pauses or stops
    /// producing audio after sound): emits the bare `[0x01, WS_QUIET]` marker on header-carrying
    /// streams and clears RED history so receivers drain cleanly without treating the gap as
    /// packet loss.
    pub fn flush_quiet(&mut self, on_frame: impl FnMut(AudioFrame)) {
        self.coder.forget_redundancy();
        let pts = self.coder.total_samples_processed;
        let header = self.emit_audio_header;
        let mut sink = Self::sink(&self.pool, on_frame);
        self.coder.quiet(pts, header, &mut sink);
    }

    /// Clear buffered partial samples, silence-gate state, and RED redundancy history.
    pub fn reset(&mut self) {
        self.accum_fill = 0;
        self.coder.sounding = false;
        self.coder.tail_sounding = false;
        self.coder.forget_redundancy();
    }

    /// Copy as much of `samples` as the frame has room for; returns how many were taken.
    fn fill(&mut self, samples: &[f32]) -> usize {
        let room = self.coder.accum.len() - self.accum_fill;
        let take = room.min(samples.len());
        self.coder.accum[self.accum_fill..self.accum_fill + take].copy_from_slice(&samples[..take]);
        self.accum_fill += take;
        take
    }

    /// Code the frame once it is full and start the next.
    fn emit_if_full(&mut self, on_frame: &mut impl FnMut(AudioFrame)) {
        if self.accum_fill < self.coder.accum.len() {
            return;
        }
        self.accum_fill = 0;
        let companion = self.stereo_companion.then_some(self.bitrate);
        let mut sink = Self::sink(&self.pool, on_frame);
        self.coder.emit(
            self.use_silence_gate,
            self.emit_audio_header,
            companion,
            &mut sink,
        );
    }

    /// The coder's sink for a caller's `on_frame`: each packet as an [`AudioFrame`] whose drop
    /// returns its buffer to `pool`.
    fn sink(pool: &Arc<BufferPool>, mut on_frame: impl FnMut(AudioFrame)) -> impl Sink {
        let pool = Arc::clone(pool);
        move |data: Vec<u8>, pts: u64, channels: u8| {
            on_frame(AudioFrame {
                data,
                pts,
                channels,
                pool: Some(Arc::clone(&pool)),
            });
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WS_QUIET;

    fn sine_i16(hz: f64, frames: usize, channels: usize, sample_rate: u32) -> Vec<i16> {
        let mut out = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let v = ((2.0 * std::f64::consts::PI * hz * i as f64 / f64::from(sample_rate)).sin()
                * 16000.0) as i16;
            for _ in 0..channels {
                out.push(v);
            }
        }
        out
    }

    /// A consumer that panics on a frame, which an application may catch, leaves an encoder that
    /// takes the next samples.
    #[test]
    fn a_consumer_that_panics_leaves_the_encoder_working() {
        let mut enc = PushAudioEncoder::new(AudioCaptureSettings::default()).expect("encoder");
        let pcm = sine_i16(440.0, 960, 2, 48000);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            enc.push_i16(&pcm, |_| panic!("the consumer"));
        }));
        assert!(caught.is_err());
        let (done, pushed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut frames = 0;
            enc.push_i16(&pcm, |_| frames += 1);
            let _ = done.send(frames);
        });
        assert_eq!(
            pushed.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(1),
            "the next frame"
        );
    }

    #[test]
    fn push_i16_reassembles_arbitrary_chunks_and_encodes_opus() {
        let settings = AudioCaptureSettings {
            sample_rate: 48000,
            channels: 2,
            frame_duration_ms: 20.0,
            opus_bitrate: 96000,
            ..Default::default()
        };
        let mut enc = PushAudioEncoder::new(settings).expect("encoder");
        assert_eq!(enc.frame_size_per_channel(), 960);
        assert_eq!(enc.channels(), 2);

        // Push 2.5 frames (2400 stereo frames) in uneven 137-sample slices.
        let pcm = sine_i16(440.0, 2400, 2, 48000);
        let mut emitted = Vec::new();
        for chunk in pcm.chunks(137) {
            enc.push_i16(chunk, |frame| {
                emitted.push((frame.pts(), frame.channels(), frame.as_bytes().to_vec()));
            });
        }
        assert_eq!(
            emitted.len(),
            2,
            "2400 samples should emit 2 full 960-sample frames"
        );
        assert_eq!(emitted[0].0, 0);
        assert_eq!(emitted[1].0, 960);
        assert_eq!(emitted[0].1, 2);
        assert_eq!(&emitted[0].2[..2], &[0x01, 0x00]);
        assert!(emitted[0].2.len() > 2);
    }

    #[test]
    fn silence_gate_emits_quiet_mark_and_trailing_frame_then_drops() {
        let settings = AudioCaptureSettings {
            sample_rate: 48000,
            channels: 2,
            frame_duration_ms: 20.0,
            use_silence_gate: true,
            ..Default::default()
        };
        let mut enc = PushAudioEncoder::new(settings).expect("encoder");
        let tone = sine_i16(880.0, 960, 2, 48000);
        let silence = vec![0i16; 960 * 2];

        let mut packets = Vec::new();
        enc.push_i16(&tone, |f| packets.push(f.as_bytes().to_vec()));
        enc.push_i16(&silence, |f| packets.push(f.as_bytes().to_vec()));
        enc.push_i16(&silence, |f| packets.push(f.as_bytes().to_vec()));

        // Frame 0: sound. Frame 1 (first silent): bare [0x01, WS_QUIET] mark + trailing tail frame with WS_QUIET.
        // Frame 2 (second silent): gated out.
        assert_eq!(packets.len(), 3);
        assert_eq!(&packets[0][..2], &[0x01, 0x00]);
        assert_eq!(packets[1], vec![0x01, WS_QUIET]);
        assert_eq!(packets[2][0], 0x01);
        assert_ne!(packets[2][1] & WS_QUIET, 0);
    }

    #[test]
    fn red_and_dynamic_bitrate_work_on_push_encoder() {
        let settings = AudioCaptureSettings {
            sample_rate: 48000,
            channels: 2,
            frame_duration_ms: 20.0,
            opus_bitrate: 64000,
            red_distance: 2,
            ..Default::default()
        };
        let mut enc = PushAudioEncoder::new(settings).expect("encoder");
        let tone = sine_i16(440.0, 960 * 3, 2, 48000);
        let mut packets = Vec::new();
        enc.push_i16(&tone[..960 * 2], |f| packets.push(f.as_bytes().to_vec()));
        enc.set_bitrate(128000).expect("set_bitrate");
        assert_eq!(enc.bitrate(), 128000);
        enc.push_i16(&tone[960 * 2..], |f| packets.push(f.as_bytes().to_vec()));

        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0][1], 0, "first frame has empty RED history");
        assert_eq!(packets[1][1], 1, "second frame carries 1 redundant block");
        assert_eq!(packets[2][1], 2, "third frame carries 2 redundant blocks");

        let mut marks = Vec::new();
        enc.flush_quiet(|f| marks.push(f.as_bytes().to_vec()));
        assert_eq!(marks, vec![vec![0x01, WS_QUIET]]);
    }

    /// Raw PCM is what was pushed, bit for bit and with no lookahead, and a pause is marked as
    /// Opus's is.
    #[test]
    fn raw_pcm_is_the_samples_pushed_and_waits_for_nothing() {
        for channels in [2, 6] {
            let mut enc = PushAudioEncoder::new(AudioCaptureSettings {
                channels,
                frame_duration_ms: 5.0,
                pcm: true,
                ..Default::default()
            })
            .expect("an encoder");
            let samples = 240 * channels as usize;
            let pcm: Vec<f32> = (0..samples).map(|i| (i as f32 * 0.37).sin()).collect();
            let mut packets = Vec::new();
            enc.push_f32(&pcm, |f| packets.push(f.as_bytes().to_vec()));
            enc.push_f32(&vec![0.0; 3 * samples], |f| {
                packets.push(f.as_bytes().to_vec());
            });
            assert_eq!(packets[0][..2], [0x01, 0x40], "marked as PCM");
            let heard: Vec<f32> = packets[0][2..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            assert_eq!(heard, pcm, "bit for bit, in its own packet");
            let rest: Vec<(usize, u8)> = packets[1..].iter().map(|p| (p.len(), p[1])).collect();
            assert_eq!(
                rest,
                [(2, 0x80), (2 + 4 * samples, 0xC0)],
                "the pause mark and the frame ending the sound, then nothing"
            );
        }
    }

    /// A frame leaves with the sample that fills it, and a sound is heard in the packet of the
    /// frame it began in, later by the encoder's lookahead alone: 2.5 ms, at every duration.
    #[test]
    fn a_sound_is_heard_in_its_own_packet_a_lookahead_late() {
        const LOOKAHEAD: usize = 120;
        for frame_duration_ms in [5.0, 10.0, 20.0, 40.0] {
            let mut enc = PushAudioEncoder::new(AudioCaptureSettings {
                sample_rate: 48000,
                channels: 2,
                frame_duration_ms,
                use_silence_gate: false,
                ..Default::default()
            })
            .expect("encoder");
            let frame = enc.frame_size_per_channel();
            let onset = frame * 3 + frame / 4;
            let mut pcm = vec![0i16; frame * 5 * 2];
            pcm[onset * 2..].copy_from_slice(
                &(onset..frame * 5)
                    .flat_map(|i| {
                        [if ((i - onset) / 24).is_multiple_of(2) {
                            16000
                        } else {
                            -16000
                        }; 2]
                    })
                    .collect::<Vec<i16>>(),
            );

            let mut dec = crate::OpusPlaybackDecoder::new(48000, 2).expect("decoder");
            let mut heard: Vec<i16> = Vec::new();
            for (pushed, sample) in pcm.chunks(2).enumerate() {
                enc.push_i16(sample, |packet| {
                    assert_eq!(
                        (pushed + 1) % frame,
                        0,
                        "a packet waits for no later sample"
                    );
                    let bytes = dec.decode_to_pcm(&packet.as_bytes()[2..]).expect("decodes");
                    heard.extend(bytemuck::cast_slice::<u8, i16>(bytes).iter().step_by(2));
                });
            }
            assert_eq!(heard.len(), frame * 5);
            let first = heard
                .iter()
                .position(|v| v.abs() > 8000)
                .expect("the sound is heard");
            assert!(
                first.abs_diff(onset + LOOKAHEAD) <= 12,
                "{frame_duration_ms} ms: heard at {first}, begun at {onset}"
            );
        }
    }

    /// The same sound pushed as `f32` and as `i16`, in chunks of different sizes, codes to the
    /// same packets: both inputs fill one frame the same way.
    #[test]
    fn f32_and_i16_pushes_of_one_sound_code_alike() {
        let settings = AudioCaptureSettings {
            sample_rate: 48000,
            channels: 2,
            frame_duration_ms: 20.0,
            ..Default::default()
        };
        let pcm = sine_i16(523.0, 960 * 3, 2, 48000);
        let floats: Vec<f32> = pcm.iter().map(|&v| f32::from(v) / 32768.0).collect();
        let mut from_i16 = Vec::new();
        let mut enc = PushAudioEncoder::new(settings.clone()).expect("encoder");
        for chunk in pcm.chunks(301) {
            enc.push_i16(chunk, |f| from_i16.push(f.as_bytes().to_vec()));
        }
        let mut from_f32 = Vec::new();
        let mut enc = PushAudioEncoder::new(settings).expect("encoder");
        for chunk in floats.chunks(1000) {
            enc.push_f32(chunk, |f| from_f32.push(f.as_bytes().to_vec()));
        }
        assert_eq!(from_i16.len(), 3);
        assert_eq!(from_i16, from_f32);
    }

    /// A surround stream with its stereo companion on sends each frame and then its two-channel
    /// fold at the same timestamp; off, the surround frame goes alone.
    #[test]
    fn a_surround_frame_is_followed_by_its_stereo_companion() {
        let settings = AudioCaptureSettings {
            sample_rate: 48000,
            channels: 6,
            frame_duration_ms: 10.0,
            opus_bitrate: 256000,
            ..Default::default()
        };
        let mut enc = PushAudioEncoder::new(settings).expect("encoder");
        let pcm = sine_i16(440.0, 480, 6, 48000);
        let mut alone = Vec::new();
        enc.push_i16(&pcm, |f| alone.push((f.pts(), f.channels())));
        assert_eq!(alone, vec![(0, 6)]);
        enc.set_stereo_companion(true);
        let mut paired = Vec::new();
        enc.push_i16(&pcm, |f| paired.push((f.pts(), f.channels())));
        assert_eq!(paired, vec![(480, 6), (480, 2)]);
    }

    /// A stream turned down to plain Opus carries no redundant block from its next frame on,
    /// and turned back up takes them again.
    #[test]
    fn the_red_distance_changes_live() {
        let settings = AudioCaptureSettings {
            sample_rate: 48000,
            channels: 2,
            frame_duration_ms: 20.0,
            red_distance: 2,
            ..Default::default()
        };
        let mut enc = PushAudioEncoder::new(settings).expect("encoder");
        let tone = sine_i16(440.0, 960 * 4, 2, 48000);
        let mut packets = Vec::new();
        enc.push_i16(&tone[..960 * 4], |f| packets.push(f.as_bytes().to_vec()));
        enc.set_red_distance(0);
        assert_eq!(enc.red_distance(), 0);
        enc.push_i16(&tone[960 * 4..960 * 6], |f| {
            packets.push(f.as_bytes().to_vec())
        });
        enc.set_red_distance(9);
        assert_eq!(enc.red_distance(), crate::RED_MAX_DISTANCE as usize);
        enc.push_i16(&tone[960 * 6..], |f| packets.push(f.as_bytes().to_vec()));
        let blocks: Vec<u8> = packets.iter().map(|p| p[1] & !WS_QUIET).collect();
        assert_eq!(blocks, vec![0, 1, 0, 0]);
    }
}
