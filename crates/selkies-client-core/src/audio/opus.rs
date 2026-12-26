/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Safe Opus audio decoder and microphone encoder wrapping `opusic-sys` (libopus).
//!
//! Both [`OpusAudioDecoder`] and [`OpusMicEncoder`] operate on 48 kHz mono or stereo PCM
//! (as well as the other standard Opus sample rates: 8, 12, 16, and 24 kHz) with 20 ms
//! (960 samples per channel at 48 kHz) as the default streaming frame size. Packet-loss
//! concealment (PLC) is exposed explicitly via [`OpusAudioDecoder::decode_plc_f32`] and
//! [`OpusAudioDecoder::decode_plc_i16`] so that [`super::Ear`] can make up for packets
//! that never came.

use bytes::Bytes;

use crate::types::{ClientCoreError, Result};

/// Default Opus streaming sample rate in Hz (48 kHz).
pub const OPUS_SAMPLE_RATE: u32 = 48_000;

/// Default 20 ms Opus frame size per channel at 48 kHz (960 samples).
pub const OPUS_FRAME_SAMPLES_20MS: usize = 960;

/// Maximum samples per channel an Opus packet can decode to at 48 kHz (120 ms).
pub const OPUS_MAX_FRAME_SAMPLES: usize = 5_760;

/// Maximum encoded Opus packet size in bytes for single-stream mono/stereo audio.
pub const OPUS_MAX_PACKET_BYTES: usize = 4_000;

/// Minimum Opus target bitrate in bits per second accepted by libopus.
pub const OPUS_BITRATE_MIN: i32 = 6_000;

/// Maximum Opus target bitrate in bits per second accepted by libopus.
pub const OPUS_BITRATE_MAX: i32 = 510_000;

/// Default microphone uplink bitrate in bits per second (64 kbps).
pub const OPUS_DEFAULT_MIC_BITRATE: i32 = 64_000;

/// Validates that `sample_rate` and `channels` are supported by the single-stream Opus API.
fn validate_format(sample_rate: u32, channels: u8) -> Result<()> {
    if !matches!(sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000) {
        return Err(ClientCoreError::Codec(format!(
            "unsupported Opus sample rate: {sample_rate} Hz (expected 8000, 12000, 16000, 24000, or 48000)"
        )));
    }
    if !matches!(channels, 1 | 2) {
        return Err(ClientCoreError::Codec(format!(
            "unsupported Opus channel count: {channels} (expected 1 or 2)"
        )));
    }
    Ok(())
}

/// The streams of a sound with more than two channels, how many of them are pairs, and which of
/// their channels each of the sound's is, as the server codes them.
fn surround(channels: u8) -> Option<(i32, i32, &'static [u8])> {
    match channels {
        6 => Some((4, 2, &[0, 4, 1, 2, 3, 5])),
        8 => Some((5, 3, &[0, 6, 1, 2, 3, 4, 5, 7])),
        _ => None,
    }
}

/// A decoder of the library's: of one stream, or of the several of a surround sound.
#[derive(Clone, Copy)]
enum Raw {
    One(*mut opusic_sys::OpusDecoder),
    Several(*mut opusic_sys::OpusMSDecoder),
}

impl Raw {
    fn new(rate: i32, channels: u8) -> Result<Self> {
        let mut err: i32 = 0;
        let (raw, is_null) = if let Some((streams, pairs, table)) = surround(channels) {
            let channels = i32::from(channels);
            // SAFETY: the table has an entry for each channel, none past the streams' channels,
            // and `&mut err` is valid storage.
            let raw = unsafe {
                opusic_sys::opus_multistream_decoder_create(
                    rate,
                    channels,
                    streams,
                    pairs,
                    table.as_ptr(),
                    &mut err,
                )
            };
            (Self::Several(raw), raw.is_null())
        } else {
            // SAFETY: the caller checked the rate and the channels, and `&mut err` is valid storage.
            let raw =
                unsafe { opusic_sys::opus_decoder_create(rate, i32::from(channels), &mut err) };
            (Self::One(raw), raw.is_null())
        };
        if is_null || err != 0 {
            // SAFETY: it is null, which is left alone, or was made above and is used no more.
            unsafe { raw.destroy() };
            return Err(ClientCoreError::Codec(format!(
                "no Opus decoder for {channels} channels at {rate} Hz: code {err}"
            )));
        }
        Ok(raw)
    }

    /// # Safety
    ///
    /// The decoder is not used after this.
    unsafe fn destroy(self) {
        // SAFETY: as the caller says; the library takes null.
        unsafe {
            match self {
                Self::One(raw) => opusic_sys::opus_decoder_destroy(raw),
                Self::Several(raw) => opusic_sys::opus_multistream_decoder_destroy(raw),
            }
        }
    }

    /// # Safety
    ///
    /// The decoder is live and in no other hands.
    unsafe fn reset(self) -> i32 {
        let what = opusic_sys::OPUS_RESET_STATE;
        // SAFETY: as the caller says; the request takes no argument.
        unsafe {
            match self {
                Self::One(raw) => opusic_sys::opus_decoder_ctl(raw, what),
                Self::Several(raw) => opusic_sys::opus_multistream_decoder_ctl(raw, what),
            }
        }
    }

    /// # Safety
    ///
    /// The decoder is live and in no other hands, `data` is null or has `len` bytes, and `pcm` has
    /// room for `samples` of each channel.
    unsafe fn decode_f32(self, data: *const u8, len: i32, pcm: *mut f32, samples: i32) -> i32 {
        // SAFETY: as the caller says.
        unsafe {
            match self {
                Self::One(raw) => opusic_sys::opus_decode_float(raw, data, len, pcm, samples, 0),
                Self::Several(raw) => {
                    opusic_sys::opus_multistream_decode_float(raw, data, len, pcm, samples, 0)
                }
            }
        }
    }

    /// # Safety
    ///
    /// As for [`Self::decode_f32`].
    unsafe fn decode_i16(self, data: *const u8, len: i32, pcm: *mut i16, samples: i32) -> i32 {
        // SAFETY: as the caller says.
        unsafe {
            match self {
                Self::One(raw) => opusic_sys::opus_decode(raw, data, len, pcm, samples, 0),
                Self::Several(raw) => {
                    opusic_sys::opus_multistream_decode(raw, data, len, pcm, samples, 0)
                }
            }
        }
    }
}

/// Validates that `frame_samples` matches one of the legal Opus frame durations for `sample_rate`
/// (2.5, 5, 10, 20, 40, or 60 ms).
fn validate_encode_frame_samples(sample_rate: u32, frame_samples: usize) -> Result<()> {
    let rate = usize::try_from(sample_rate)
        .map_err(|_| ClientCoreError::Codec(format!("invalid sample rate: {sample_rate}")))?;
    let legal = [
        rate / 400,      // 2.5 ms
        rate / 200,      // 5 ms
        rate / 100,      // 10 ms
        rate / 50,       // 20 ms
        rate / 25,       // 40 ms
        (rate * 3) / 50, // 60 ms
    ];
    if legal.contains(&frame_samples) {
        Ok(())
    } else {
        Err(ClientCoreError::Codec(format!(
            "invalid Opus frame size {frame_samples} samples/ch for {sample_rate} Hz (allowed: {legal:?})"
        )))
    }
}

/// Safe Opus audio decoder of one stream (mono or stereo) or of a surround sound's (5.1 or 7.1).
///
/// Decodes raw Opus packets into interleaved `f32` or `i16` PCM samples and generates
/// packet-loss concealment (PLC) frames on missing packets.
pub struct OpusAudioDecoder {
    raw: Raw,
    sample_rate: u32,
    channels: u8,
}

// SAFETY: `OpusAudioDecoder` exclusively owns the library's decoder behind its pointer,
// never aliases it across threads, and requires `&mut self` for all mutating libopus calls.
unsafe impl Send for OpusAudioDecoder {}

impl Drop for OpusAudioDecoder {
    fn drop(&mut self) {
        // SAFETY: it was made in `new` and goes with this.
        unsafe { self.raw.destroy() };
    }
}

impl OpusAudioDecoder {
    /// Creates a new Opus decoder for `sample_rate` (8/12/16/24/48 kHz) and `channels` (1, 2, 6 or 8).
    pub fn new(sample_rate: u32, channels: u8) -> Result<Self> {
        validate_format(
            sample_rate,
            if surround(channels).is_some() {
                2
            } else {
                channels
            },
        )?;
        let rate = i32::try_from(sample_rate).map_err(|_| {
            ClientCoreError::Codec(format!("sample rate out of range: {sample_rate}"))
        })?;
        Ok(Self {
            raw: Raw::new(rate, channels)?,
            sample_rate,
            channels,
        })
    }

    /// Creates a 48 kHz stereo Opus decoder matching Selkies' default playback stream.
    pub fn new_48k_stereo() -> Result<Self> {
        Self::new(OPUS_SAMPLE_RATE, 2)
    }

    /// Creates a 48 kHz mono Opus decoder.
    pub fn new_48k_mono() -> Result<Self> {
        Self::new(OPUS_SAMPLE_RATE, 1)
    }

    /// Returns the configured sample rate in Hz.
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the configured channel count.
    #[must_use]
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// Returns the default 20 ms frame length in samples per channel for this sample rate.
    #[must_use]
    pub const fn default_frame_samples(&self) -> usize {
        (self.sample_rate / 50) as usize
    }

    /// Resets the internal Opus decoder state, clearing PLC history between discontinuous streams.
    pub fn reset(&mut self) -> Result<()> {
        // SAFETY: the decoder is live and this one's own.
        let ret = unsafe { self.raw.reset() };
        if ret != 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_decoder_ctl(OPUS_RESET_STATE) failed with code {ret}"
            )));
        }
        Ok(())
    }

    /// Decodes one Opus packet into interleaved `f32` PCM in `out`, returning samples per channel.
    ///
    /// `out` must have room for at least one frame (`frame_samples * channels`). For packet-loss
    /// concealment when a packet is missing, call [`Self::decode_plc_f32`] instead.
    pub fn decode_f32(&mut self, packet: &[u8], out: &mut [f32]) -> Result<usize> {
        if packet.is_empty() {
            return Err(ClientCoreError::Codec(
                "cannot decode empty Opus packet; use decode_plc_f32 for packet-loss concealment"
                    .to_owned(),
            ));
        }
        let ch = usize::from(self.channels);
        let max_frame_samples = out.len() / ch;
        if max_frame_samples == 0 {
            return Err(ClientCoreError::Codec(
                "output PCM buffer too small for Opus decode".to_owned(),
            ));
        }
        let pkt_len = i32::try_from(packet.len()).map_err(|_| {
            ClientCoreError::Codec("Opus packet length exceeds i32::MAX".to_owned())
        })?;
        let frame_cap = i32::try_from(max_frame_samples.min(OPUS_MAX_FRAME_SAMPLES))
            .map_err(|_| ClientCoreError::Codec("frame capacity exceeds i32::MAX".to_owned()))?;
        // SAFETY: `self.raw` is valid and exclusively owned; `packet` has `pkt_len` readable bytes
        // and `out` has at least `frame_cap * channels` writable `f32` elements.
        let decoded = unsafe {
            self.raw
                .decode_f32(packet.as_ptr(), pkt_len, out.as_mut_ptr(), frame_cap)
        };
        if decoded < 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_decode_float failed with code {decoded}"
            )));
        }
        usize::try_from(decoded)
            .map_err(|_| ClientCoreError::Codec(format!("negative sample count {decoded}")))
    }

    /// Decodes one Opus packet into interleaved `i16` PCM in `out`, returning samples per channel.
    pub fn decode_i16(&mut self, packet: &[u8], out: &mut [i16]) -> Result<usize> {
        if packet.is_empty() {
            return Err(ClientCoreError::Codec(
                "cannot decode empty Opus packet; use decode_plc_i16 for packet-loss concealment"
                    .to_owned(),
            ));
        }
        let ch = usize::from(self.channels);
        let max_frame_samples = out.len() / ch;
        if max_frame_samples == 0 {
            return Err(ClientCoreError::Codec(
                "output PCM buffer too small for Opus decode".to_owned(),
            ));
        }
        let pkt_len = i32::try_from(packet.len()).map_err(|_| {
            ClientCoreError::Codec("Opus packet length exceeds i32::MAX".to_owned())
        })?;
        let frame_cap = i32::try_from(max_frame_samples.min(OPUS_MAX_FRAME_SAMPLES))
            .map_err(|_| ClientCoreError::Codec("frame capacity exceeds i32::MAX".to_owned()))?;
        // SAFETY: `self.raw` is valid and exclusively owned; `packet` has `pkt_len` readable bytes
        // and `out` has at least `frame_cap * channels` writable `i16` elements.
        let decoded = unsafe {
            self.raw
                .decode_i16(packet.as_ptr(), pkt_len, out.as_mut_ptr(), frame_cap)
        };
        if decoded < 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_decode failed with code {decoded}"
            )));
        }
        usize::try_from(decoded)
            .map_err(|_| ClientCoreError::Codec(format!("negative sample count {decoded}")))
    }

    /// Generates `frame_samples` per channel of packet-loss concealment (PLC) audio into `out`.
    pub fn decode_plc_f32(&mut self, frame_samples: usize, out: &mut [f32]) -> Result<usize> {
        let ch = usize::from(self.channels);
        if frame_samples == 0 || frame_samples > OPUS_MAX_FRAME_SAMPLES {
            return Err(ClientCoreError::Codec(format!(
                "invalid PLC frame_samples {frame_samples} (expected 1..={OPUS_MAX_FRAME_SAMPLES})"
            )));
        }
        let required = frame_samples
            .checked_mul(ch)
            .ok_or_else(|| ClientCoreError::Codec("PLC buffer size overflow".to_owned()))?;
        if out.len() < required {
            return Err(ClientCoreError::Codec(format!(
                "PLC output buffer too small: need {required} samples, got {}",
                out.len()
            )));
        }
        let frame_i32 = i32::try_from(frame_samples)
            .map_err(|_| ClientCoreError::Codec("PLC frame_samples exceeds i32::MAX".to_owned()))?;
        // SAFETY: Passing a null packet pointer and length 0 invokes libopus PLC; `out` has at
        // least `frame_samples * channels` writable `f32` elements.
        let decoded = unsafe {
            self.raw
                .decode_f32(std::ptr::null(), 0, out.as_mut_ptr(), frame_i32)
        };
        if decoded < 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_decode_float PLC failed with code {decoded}"
            )));
        }
        usize::try_from(decoded)
            .map_err(|_| ClientCoreError::Codec(format!("negative PLC sample count {decoded}")))
    }

    /// Generates `frame_samples` per channel of packet-loss concealment (PLC) `i16` PCM into `out`.
    pub fn decode_plc_i16(&mut self, frame_samples: usize, out: &mut [i16]) -> Result<usize> {
        let ch = usize::from(self.channels);
        if frame_samples == 0 || frame_samples > OPUS_MAX_FRAME_SAMPLES {
            return Err(ClientCoreError::Codec(format!(
                "invalid PLC frame_samples {frame_samples} (expected 1..={OPUS_MAX_FRAME_SAMPLES})"
            )));
        }
        let required = frame_samples
            .checked_mul(ch)
            .ok_or_else(|| ClientCoreError::Codec("PLC buffer size overflow".to_owned()))?;
        if out.len() < required {
            return Err(ClientCoreError::Codec(format!(
                "PLC output buffer too small: need {required} samples, got {}",
                out.len()
            )));
        }
        let frame_i32 = i32::try_from(frame_samples)
            .map_err(|_| ClientCoreError::Codec("PLC frame_samples exceeds i32::MAX".to_owned()))?;
        // SAFETY: Passing a null packet pointer and length 0 invokes libopus PLC; `out` has at
        // least `frame_samples * channels` writable `i16` elements.
        let decoded = unsafe {
            self.raw
                .decode_i16(std::ptr::null(), 0, out.as_mut_ptr(), frame_i32)
        };
        if decoded < 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_decode PLC failed with code {decoded}"
            )));
        }
        usize::try_from(decoded)
            .map_err(|_| ClientCoreError::Codec(format!("negative PLC sample count {decoded}")))
    }

    /// Convenience helper decoding one Opus packet into a newly allocated interleaved `Vec<f32>`.
    pub fn decode_to_vec_f32(&mut self, packet: &[u8]) -> Result<Vec<f32>> {
        let ch = usize::from(self.channels);
        let mut buf = vec![0.0f32; OPUS_MAX_FRAME_SAMPLES * ch];
        let samples = self.decode_f32(packet, &mut buf)?;
        buf.truncate(samples * ch);
        Ok(buf)
    }

    /// Convenience helper decoding one Opus packet into a newly allocated interleaved `Vec<i16>`.
    pub fn decode_to_vec_i16(&mut self, packet: &[u8]) -> Result<Vec<i16>> {
        let ch = usize::from(self.channels);
        let mut buf = vec![0i16; OPUS_MAX_FRAME_SAMPLES * ch];
        let samples = self.decode_i16(packet, &mut buf)?;
        buf.truncate(samples * ch);
        Ok(buf)
    }
}

/// Safe single-stream Opus microphone encoder wrapping `opusic_sys::OpusEncoder`.
///
/// Configured in `OPUS_APPLICATION_RESTRICTED_LOWDELAY` mode for low-latency microphone uplink
/// over Selkies `0x02` frames.
pub struct OpusMicEncoder {
    raw: *mut opusic_sys::OpusEncoder,
    sample_rate: u32,
    channels: u8,
    bitrate: i32,
}

// SAFETY: `OpusMicEncoder` exclusively owns the underlying `opusic_sys::OpusEncoder` pointer,
// never aliases it across threads, and requires `&mut self` for all mutating libopus calls.
unsafe impl Send for OpusMicEncoder {}

impl Drop for OpusMicEncoder {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was created by `opus_encoder_create` and is non-null for the
        // entire lifetime of `Self`; `Drop` runs exactly once.
        unsafe {
            opusic_sys::opus_encoder_destroy(self.raw);
        }
    }
}

impl OpusMicEncoder {
    /// Creates a new Opus microphone encoder with `sample_rate`, `channels` (`1` or `2`), and
    /// target `bitrate` in bits per second (clamped to `6_000..=510_000`).
    pub fn new(sample_rate: u32, channels: u8, bitrate: i32) -> Result<Self> {
        validate_format(sample_rate, channels)?;
        let rate_i32 = i32::try_from(sample_rate).map_err(|_| {
            ClientCoreError::Codec(format!("sample rate out of range: {sample_rate}"))
        })?;
        let mut err: i32 = 0;
        // SAFETY: Arguments are validated against libopus requirements and `&mut err` points to
        // valid stack storage.
        let raw = unsafe {
            opusic_sys::opus_encoder_create(
                rate_i32,
                i32::from(channels),
                opusic_sys::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut err,
            )
        };
        if raw.is_null() || err != 0 {
            if !raw.is_null() {
                // SAFETY: Clean up partially initialized encoder if libopus returned non-null with error.
                unsafe { opusic_sys::opus_encoder_destroy(raw) };
            }
            return Err(ClientCoreError::Codec(format!(
                "opus_encoder_create({sample_rate}, {channels}) failed with code {err}"
            )));
        }
        let mut enc = Self {
            raw,
            sample_rate,
            channels,
            bitrate: bitrate.clamp(OPUS_BITRATE_MIN, OPUS_BITRATE_MAX),
        };
        enc.set_bitrate(enc.bitrate)?;
        enc.set_vbr(true)?;
        Ok(enc)
    }

    /// Creates a 48 kHz mono Opus microphone encoder.
    pub fn new_48k_mono(bitrate: i32) -> Result<Self> {
        Self::new(OPUS_SAMPLE_RATE, 1, bitrate)
    }

    /// Creates a 48 kHz stereo Opus microphone encoder.
    pub fn new_48k_stereo(bitrate: i32) -> Result<Self> {
        Self::new(OPUS_SAMPLE_RATE, 2, bitrate)
    }

    /// Returns the configured sample rate in Hz.
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the configured channel count (`1` for mono, `2` for stereo).
    #[must_use]
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// Returns the current target bitrate in bits per second.
    #[must_use]
    pub const fn bitrate(&self) -> i32 {
        self.bitrate
    }

    /// Updates the encoder's target bitrate in bits per second (clamped to `6_000..=510_000`).
    pub fn set_bitrate(&mut self, bitrate: i32) -> Result<()> {
        let clamped = bitrate.clamp(OPUS_BITRATE_MIN, OPUS_BITRATE_MAX);
        // SAFETY: `self.raw` is exclusively owned and `OPUS_SET_BITRATE_REQUEST` expects one `i32`.
        let ret = unsafe {
            opusic_sys::opus_encoder_ctl(self.raw, opusic_sys::OPUS_SET_BITRATE_REQUEST, clamped)
        };
        if ret != 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_encoder_ctl(OPUS_SET_BITRATE_REQUEST, {clamped}) failed with code {ret}"
            )));
        }
        self.bitrate = clamped;
        Ok(())
    }

    /// Enables or disables variable bitrate (VBR) encoding.
    pub fn set_vbr(&mut self, vbr: bool) -> Result<()> {
        // SAFETY: `self.raw` is exclusively owned and `OPUS_SET_VBR_REQUEST` expects one `i32`.
        let ret = unsafe {
            opusic_sys::opus_encoder_ctl(self.raw, opusic_sys::OPUS_SET_VBR_REQUEST, i32::from(vbr))
        };
        if ret != 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_encoder_ctl(OPUS_SET_VBR_REQUEST) failed with code {ret}"
            )));
        }
        Ok(())
    }

    /// Sets the encoder algorithmic complexity (`0..=10`).
    pub fn set_complexity(&mut self, complexity: i32) -> Result<()> {
        let clamped = complexity.clamp(0, 10);
        // SAFETY: `self.raw` is exclusively owned and `OPUS_SET_COMPLEXITY_REQUEST` expects one `i32`.
        let ret = unsafe {
            opusic_sys::opus_encoder_ctl(self.raw, opusic_sys::OPUS_SET_COMPLEXITY_REQUEST, clamped)
        };
        if ret != 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_encoder_ctl(OPUS_SET_COMPLEXITY_REQUEST) failed with code {ret}"
            )));
        }
        Ok(())
    }

    /// Returns the encoder's algorithmic lookahead in samples per channel.
    pub fn lookahead(&mut self) -> usize {
        let mut value: i32 = 0;
        // SAFETY: `self.raw` is exclusively owned and `&mut value` is valid writable storage for
        // `OPUS_GET_LOOKAHEAD_REQUEST`.
        let ret = unsafe {
            opusic_sys::opus_encoder_ctl(
                self.raw,
                opusic_sys::OPUS_GET_LOOKAHEAD_REQUEST,
                &mut value as *mut i32,
            )
        };
        if ret == 0 {
            usize::try_from(value).unwrap_or(0)
        } else {
            0
        }
    }

    /// Resets the internal Opus encoder state.
    pub fn reset(&mut self) -> Result<()> {
        // SAFETY: `self.raw` is exclusively owned and `OPUS_RESET_STATE` takes no extra args.
        let ret = unsafe { opusic_sys::opus_encoder_ctl(self.raw, opusic_sys::OPUS_RESET_STATE) };
        if ret != 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_encoder_ctl(OPUS_RESET_STATE) failed with code {ret}"
            )));
        }
        Ok(())
    }

    /// Encodes one interleaved `f32` PCM frame into `out`, returning the encoded packet byte length.
    pub fn encode_f32(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize> {
        let ch = usize::from(self.channels);
        if pcm.is_empty() || !pcm.len().is_multiple_of(ch) {
            return Err(ClientCoreError::Codec(format!(
                "PCM slice length {} is not a non-empty multiple of {ch} channels",
                pcm.len()
            )));
        }
        let frame_samples = pcm.len() / ch;
        validate_encode_frame_samples(self.sample_rate, frame_samples)?;
        if out.is_empty() {
            return Err(ClientCoreError::Codec(
                "output packet buffer must not be empty".to_owned(),
            ));
        }
        let frame_i32 = i32::try_from(frame_samples)
            .map_err(|_| ClientCoreError::Codec("frame size exceeds i32::MAX".to_owned()))?;
        let max_out = i32::try_from(out.len().min(OPUS_MAX_PACKET_BYTES))
            .map_err(|_| ClientCoreError::Codec("output buffer exceeds i32::MAX".to_owned()))?;
        // SAFETY: `self.raw` is valid and exclusively owned; `pcm` contains `frame_samples * ch`
        // readable floats and `out` contains at least `max_out` writable bytes.
        let encoded = unsafe {
            opusic_sys::opus_encode_float(
                self.raw,
                pcm.as_ptr(),
                frame_i32,
                out.as_mut_ptr(),
                max_out,
            )
        };
        if encoded < 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_encode_float failed with code {encoded}"
            )));
        }
        usize::try_from(encoded)
            .map_err(|_| ClientCoreError::Codec(format!("negative encoded size {encoded}")))
    }

    /// Encodes one interleaved `i16` PCM frame into `out`, returning the encoded packet byte length.
    pub fn encode_i16(&mut self, pcm: &[i16], out: &mut [u8]) -> Result<usize> {
        let ch = usize::from(self.channels);
        if pcm.is_empty() || !pcm.len().is_multiple_of(ch) {
            return Err(ClientCoreError::Codec(format!(
                "PCM slice length {} is not a non-empty multiple of {ch} channels",
                pcm.len()
            )));
        }
        let frame_samples = pcm.len() / ch;
        validate_encode_frame_samples(self.sample_rate, frame_samples)?;
        if out.is_empty() {
            return Err(ClientCoreError::Codec(
                "output packet buffer must not be empty".to_owned(),
            ));
        }
        let frame_i32 = i32::try_from(frame_samples)
            .map_err(|_| ClientCoreError::Codec("frame size exceeds i32::MAX".to_owned()))?;
        let max_out = i32::try_from(out.len().min(OPUS_MAX_PACKET_BYTES))
            .map_err(|_| ClientCoreError::Codec("output buffer exceeds i32::MAX".to_owned()))?;
        // SAFETY: `self.raw` is valid and exclusively owned; `pcm` contains `frame_samples * ch`
        // readable `i16` samples and `out` contains at least `max_out` writable bytes.
        let encoded = unsafe {
            opusic_sys::opus_encode(self.raw, pcm.as_ptr(), frame_i32, out.as_mut_ptr(), max_out)
        };
        if encoded < 0 {
            return Err(ClientCoreError::Codec(format!(
                "opus_encode failed with code {encoded}"
            )));
        }
        usize::try_from(encoded)
            .map_err(|_| ClientCoreError::Codec(format!("negative encoded size {encoded}")))
    }

    /// Encodes one interleaved `f32` PCM frame and returns the Opus packet as [`Bytes`].
    pub fn encode_f32_to_bytes(&mut self, pcm: &[f32]) -> Result<Bytes> {
        let mut buf = vec![0u8; OPUS_MAX_PACKET_BYTES];
        let len = self.encode_f32(pcm, &mut buf)?;
        buf.truncate(len);
        Ok(Bytes::from(buf))
    }

    /// Encodes one interleaved `i16` PCM frame and returns the Opus packet as [`Bytes`].
    pub fn encode_i16_to_bytes(&mut self, pcm: &[i16]) -> Result<Bytes> {
        let mut buf = vec![0u8; OPUS_MAX_PACKET_BYTES];
        let len = self.encode_i16(pcm, &mut buf)?;
        buf.truncate(len);
        Ok(Bytes::from(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn sine_wave_stereo(freq_hz: f32, sample_offset: usize, frames: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = ((sample_offset + i) as f32) / (OPUS_SAMPLE_RATE as f32);
            let sample = (TAU * freq_hz * t).sin() * 0.6;
            out.push(sample);
            out.push(sample);
        }
        out
    }

    fn rms(samples: &[f32]) -> f32 {
        let sum: f32 = samples.iter().map(|s| s * s).sum();
        (sum / (samples.len().max(1) as f32)).sqrt()
    }

    #[test]
    fn opus_encoder_and_decoder_round_trip_stereo_sine_wave() {
        let mut enc = OpusMicEncoder::new_48k_stereo(128_000).expect("create stereo encoder");
        let mut dec = OpusAudioDecoder::new_48k_stereo().expect("create stereo decoder");
        assert_eq!(enc.sample_rate(), OPUS_SAMPLE_RATE);
        assert_eq!(enc.channels(), 2);
        assert_eq!(dec.default_frame_samples(), OPUS_FRAME_SAMPLES_20MS);

        let mut decoded_all = Vec::new();
        for frame_idx in 0..10 {
            let pcm = sine_wave_stereo(
                440.0,
                frame_idx * OPUS_FRAME_SAMPLES_20MS,
                OPUS_FRAME_SAMPLES_20MS,
            );
            let packet = enc
                .encode_f32_to_bytes(&pcm)
                .expect("encode 20ms stereo frame");
            assert!(!packet.is_empty());

            let decoded = dec
                .decode_to_vec_f32(&packet)
                .expect("decode 20ms stereo frame");
            assert_eq!(decoded.len(), OPUS_FRAME_SAMPLES_20MS * 2);
            decoded_all.extend_from_slice(&decoded);
        }

        // Skip encoder lookahead settle on the very first frame and verify strong sine energy
        // matching the input amplitude (0.6 / sqrt(2) ~= 0.424).
        let steady = &decoded_all[OPUS_FRAME_SAMPLES_20MS * 2 * 2..];
        let level = rms(steady);
        assert!(
            level > 0.30 && level < 0.55,
            "expected decoded 440 Hz sine RMS near 0.424, got {level}"
        );
    }

    /// A packet as the server codes one, with a tone on `loud` alone.
    fn surround_packets(channels: u8, loud: usize) -> Vec<Vec<u8>> {
        let (streams, pairs, table) = surround(channels).expect("a layout");
        let mut err = 0;
        // SAFETY: the table has an entry for each channel, and `err` is valid storage.
        let encoder = unsafe {
            opusic_sys::opus_multistream_encoder_create(
                48_000,
                i32::from(channels),
                streams,
                pairs,
                table.as_ptr(),
                opusic_sys::OPUS_APPLICATION_AUDIO,
                &mut err,
            )
        };
        assert!(!encoder.is_null() && err == 0);
        let count = usize::from(channels);
        let packets = (0..6).map(|n| {
            let mut pcm = vec![0.0f32; 480 * count];
            for (i, frame) in pcm.chunks_mut(count).enumerate() {
                frame[loud] = (((n * 480 + i) as f32) * 0.01).sin() * 0.5;
            }
            let mut out = vec![0; 8000];
            // SAFETY: the encoder is live, and both buffers are as long as is said.
            let written = unsafe {
                opusic_sys::opus_multistream_encode_float(
                    encoder,
                    pcm.as_ptr(),
                    480,
                    out.as_mut_ptr(),
                    8000,
                )
            };
            out.truncate(usize::try_from(written).expect("it is coded"));
            out
        });
        let packets = packets.collect();
        // SAFETY: it is used no more.
        unsafe { opusic_sys::opus_multistream_encoder_destroy(encoder) };
        packets
    }

    #[test]
    fn each_channel_of_a_surround_sound_comes_out_where_it_went_in() {
        for channels in [6, 8] {
            let count = usize::from(channels);
            for loud in 0..count {
                let mut decoder = OpusAudioDecoder::new(48_000, channels).expect("a decoder");
                let mut heard = Vec::new();
                for packet in surround_packets(channels, loud) {
                    heard.extend(decoder.decode_to_vec_f32(&packet).expect("it decodes"));
                }
                let level = |at: usize| {
                    let own: Vec<f32> = heard.iter().skip(at).step_by(count).copied().collect();
                    rms(&own)
                };
                assert!(level(loud) > 0.2, "{channels}: {loud} is {}", level(loud));
                let others = (0..count).filter(|at| *at != loud).map(level);
                assert!(others.fold(0.0, f32::max) < 0.05, "{channels}: {loud}");
            }
        }
    }

    #[test]
    fn opus_decoder_generates_plc_audio_on_missing_frame() {
        let mut enc =
            OpusMicEncoder::new_48k_mono(OPUS_DEFAULT_MIC_BITRATE).expect("create mono encoder");
        let mut dec = OpusAudioDecoder::new_48k_mono().expect("create mono decoder");

        // Prime decoder with 5 frames of 440 Hz tone so PLC has real pitch history.
        let mut pcm_out = vec![0.0f32; OPUS_FRAME_SAMPLES_20MS];
        for frame_idx in 0..5 {
            let mut pcm_in = Vec::with_capacity(OPUS_FRAME_SAMPLES_20MS);
            for i in 0..OPUS_FRAME_SAMPLES_20MS {
                let t =
                    ((frame_idx * OPUS_FRAME_SAMPLES_20MS + i) as f32) / (OPUS_SAMPLE_RATE as f32);
                pcm_in.push((TAU * 440.0 * t).sin() * 0.5);
            }
            let packet = enc.encode_f32_to_bytes(&pcm_in).expect("encode mono frame");
            let samples = dec
                .decode_f32(&packet, &mut pcm_out)
                .expect("decode mono frame");
            assert_eq!(samples, OPUS_FRAME_SAMPLES_20MS);
        }

        // Conceal one dropped 20 ms frame and verify finite, non-silent continuation.
        let mut plc_out = vec![0.0f32; OPUS_FRAME_SAMPLES_20MS];
        let plc_samples = dec
            .decode_plc_f32(OPUS_FRAME_SAMPLES_20MS, &mut plc_out)
            .expect("generate PLC frame");
        assert_eq!(plc_samples, OPUS_FRAME_SAMPLES_20MS);
        assert!(plc_out.iter().all(|s| s.is_finite()));
        let plc_rms = rms(&plc_out);
        assert!(
            plc_rms > 0.05,
            "expected PLC frame to conceal active tone instead of hard silence, got RMS {plc_rms}"
        );
    }

    #[test]
    fn opus_i16_round_trip_and_invalid_inputs_rejected() {
        let mut enc = OpusMicEncoder::new_48k_mono(64_000).expect("create mono encoder");
        let mut dec = OpusAudioDecoder::new_48k_mono().expect("create mono decoder");

        let pcm_in: Vec<i16> = (0..OPUS_FRAME_SAMPLES_20MS)
            .map(|i| {
                let t = (i as f32) / (OPUS_SAMPLE_RATE as f32);
                ((TAU * 880.0 * t).sin() * 12_000.0) as i16
            })
            .collect();
        let packet = enc.encode_i16_to_bytes(&pcm_in).expect("encode i16");
        let decoded = dec.decode_to_vec_i16(&packet).expect("decode i16");
        assert_eq!(decoded.len(), OPUS_FRAME_SAMPLES_20MS);

        assert!(OpusAudioDecoder::new(44_100, 2).is_err());
        assert!(OpusAudioDecoder::new(48_000, 3).is_err());
        assert!(OpusMicEncoder::new(48_000, 0, 64_000).is_err());
        assert!(dec.decode_f32(&[], &mut vec![0.0; 960]).is_err());
        assert!(enc.encode_f32(&vec![0.0; 123], &mut [0u8; 512]).is_err());
    }
}
