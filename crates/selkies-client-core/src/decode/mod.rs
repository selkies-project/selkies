/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cross-platform hardware and software video decoding and lossless still-screen compositing.
//!
//! [`AutoVideoDecoder`] implements a zero-GPL-static-link fallback ladder:
//! 1. Platform-native hardware video decoders probed dynamically via `libloading` ([`hardware`]:
//!    VA-API / NVDEC on Linux, VideoToolbox on macOS/iOS, D3D11VA/Media Foundation on Windows,
//!    MediaCodec NDK on Android).
//! 2. Runtime-loaded system FFmpeg (`libavcodec` + `libavutil` via [`ffmpeg_dl`]) supporting
//!    H.264, H.265, VP8, VP9, and AV1 with zero link-time dependency.
//! 3. Built-in permissive software decoders ([`software`]): Cisco OpenH264 (`H264` -> SIMD RGBA8)
//!    and `zune-jpeg` striped JPEG assembly (`0x03`).
//!
//! Alongside live video decoding, [`StillOverlayCompositor`] handles Selkies `0x08` lossless PNG
//! still-screen tiles, clears, and resets so stationary desktop pixels render losslessly over the
//! video surface.

pub mod ffmpeg_dl;
pub mod frame;
pub mod hardware;
pub mod software;
pub mod still;

pub use ffmpeg_dl::{FfmpegDynamicDecoder, FfmpegLibrary, FfmpegProbeInfo, probe_ffmpeg};
pub use frame::{
    DecodedFrame, DecoderBackend, MAX_DECODED_DIMENSION, MAX_ENCODED_PAYLOAD_BYTES, PixelFormat,
    checked_rgba_buffer_len, i420_to_rgba8, i420_to_rgba8_with_color, i444_to_rgba8_with_color,
    nv12_to_rgba8, validate_dimensions,
};
pub use hardware::{
    HardwareProbeResult, HardwareSurfaceKind, HardwareVideoDecoder, probe_hardware_decoders,
};
pub use software::{JpegStripeAssembler, OpenH264Decoder};
pub use still::StillOverlayCompositor;

use crate::types::{ClientCoreError, EncodedJpegStripe, EncodedVideoFrame, Result, VideoCodec};

/// Common interface implemented by every Selkies video decoder backend.
pub trait VideoDecoder: Send {
    /// Decodes one [`EncodedVideoFrame`] into an optional [`DecodedFrame`].
    ///
    /// Returns `Ok(None)` when the packet contained only parameter sets (such as standalone SPS/PPS
    /// NAL units) or is buffered awaiting more bitstream data.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] on malformed bitstreams or out-of-bounds dimensions, or
    /// [`ClientCoreError::Unsupported`] when this backend cannot handle the frame's codec or
    /// lacks a required runtime dependency.
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>>;

    /// Returns the backend identifier for this decoder instance.
    fn backend(&self) -> DecoderBackend;

    /// Returns a human-readable label identifying the active decoder (for example `"h264_cuvid"`,
    /// `"h264"`, `"openh264"`, or `"jpeg-software"`).
    fn decoder_label(&self) -> String {
        self.backend().as_str().to_owned()
    }

    /// Returns `true` when this decoder instance is using GPU hardware acceleration.
    fn is_hardware(&self) -> bool {
        self.backend().is_hardware()
    }

    /// Flushes internal reference buffers and resets decoder state.
    fn reset(&mut self);
}

/// Backend selection policy for [`AutoVideoDecoder`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DecoderPreference {
    /// Try platform hardware decoders first, then dynamic system FFmpeg, then built-in software.
    #[default]
    Auto,
    /// Skip hardware probing and prefer dynamic system FFmpeg, falling back to built-in software.
    PreferFfmpeg,
    /// Use only built-in permissive software decoders (OpenH264 and `zune-jpeg`).
    SoftwareOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LadderTier {
    Hardware,
    FfmpegDynamic,
    SoftwareOpenH264,
    SoftwareJpeg,
}

/// Automatic multi-tier video decoder implementing the hardware -> dynamic FFmpeg -> built-in
/// software fallback ladder with codec-change reinitialization and error-driven demotion.
pub struct AutoVideoDecoder {
    preference: DecoderPreference,
    active_codec: Option<VideoCodec>,
    active_tier_index: usize,
    active_decoder: Option<Box<dyn VideoDecoder>>,
    jpeg_assembler: JpegStripeAssembler,
}

impl std::fmt::Debug for AutoVideoDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoVideoDecoder")
            .field("preference", &self.preference)
            .field("active_codec", &self.active_codec)
            .field("active_backend", &self.active_backend())
            .finish()
    }
}

impl Default for AutoVideoDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoVideoDecoder {
    /// Creates an [`AutoVideoDecoder`] using the default [`DecoderPreference::Auto`] ladder.
    #[must_use]
    pub fn new() -> Self {
        Self::with_preference(DecoderPreference::Auto)
    }

    /// Creates an [`AutoVideoDecoder`] with an explicit [`DecoderPreference`].
    #[must_use]
    pub fn with_preference(preference: DecoderPreference) -> Self {
        Self {
            preference,
            active_codec: None,
            active_tier_index: 0,
            active_decoder: None,
            jpeg_assembler: JpegStripeAssembler::new(),
        }
    }

    /// Returns the currently active [`DecoderBackend`], if a decoder has been initialized.
    #[must_use]
    pub fn active_backend(&self) -> Option<DecoderBackend> {
        self.active_decoder.as_ref().map(|dec| dec.backend())
    }

    /// Returns the active [`VideoCodec`], if any frame has been decoded yet.
    #[must_use]
    pub const fn active_codec(&self) -> Option<VideoCodec> {
        self.active_codec
    }

    /// Returns a human-readable label for the currently active decoder (for example
    /// `"h264_cuvid"`, `"h264"`, `"openh264"`, or `"jpeg-software"`).
    #[must_use]
    pub fn active_decoder_label(&self) -> String {
        if self.active_codec == Some(VideoCodec::Jpeg) {
            return DecoderBackend::SoftwareJpeg.as_str().to_owned();
        }
        self.active_decoder
            .as_ref()
            .map_or_else(|| "uninitialized".to_owned(), |dec| dec.decoder_label())
    }

    /// Returns `true` when the currently active decoder is using GPU hardware acceleration.
    #[must_use]
    pub fn is_hardware(&self) -> bool {
        if self.active_codec == Some(VideoCodec::Jpeg) {
            return false;
        }
        self.active_decoder
            .as_ref()
            .is_some_and(|dec| dec.is_hardware())
    }

    /// Decodes a `0x03` [`EncodedJpegStripe`] directly through the persistent
    /// [`JpegStripeAssembler`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] if the JPEG stripe is corrupt or out of bounds.
    pub fn decode_jpeg_stripe(&mut self, stripe: &EncodedJpegStripe) -> Result<DecodedFrame> {
        self.active_codec = Some(VideoCodec::Jpeg);
        self.jpeg_assembler.decode_stripe(stripe)
    }

    fn ladder_for(&self, codec: VideoCodec) -> &'static [LadderTier] {
        if codec == VideoCodec::Jpeg {
            return &[LadderTier::SoftwareJpeg];
        }
        match (self.preference, codec) {
            (DecoderPreference::Auto, VideoCodec::H264) => &[
                LadderTier::Hardware,
                LadderTier::FfmpegDynamic,
                LadderTier::SoftwareOpenH264,
            ],
            (DecoderPreference::Auto, _) => &[LadderTier::Hardware, LadderTier::FfmpegDynamic],
            (DecoderPreference::PreferFfmpeg, VideoCodec::H264) => {
                &[LadderTier::FfmpegDynamic, LadderTier::SoftwareOpenH264]
            }
            (DecoderPreference::PreferFfmpeg, _) => &[LadderTier::FfmpegDynamic],
            (DecoderPreference::SoftwareOnly, VideoCodec::H264) => &[LadderTier::SoftwareOpenH264],
            (DecoderPreference::SoftwareOnly, _) => &[],
        }
    }

    fn open_tier(tier: LadderTier, codec: VideoCodec) -> Result<Box<dyn VideoDecoder>> {
        match tier {
            LadderTier::Hardware => Ok(Box::new(HardwareVideoDecoder::new(codec)?)),
            LadderTier::FfmpegDynamic => Ok(Box::new(FfmpegDynamicDecoder::new(codec)?)),
            LadderTier::SoftwareOpenH264 => Ok(Box::new(OpenH264Decoder::new()?)),
            LadderTier::SoftwareJpeg => Ok(Box::new(JpegStripeAssembler::new())),
        }
    }

    fn init_from_tier(&mut self, codec: VideoCodec, start_index: usize) -> Result<()> {
        let ladder = self.ladder_for(codec);
        let mut last_err = ClientCoreError::Unsupported(format!(
            "no video decoder backend available for {codec:?} under {:?}",
            self.preference
        ));
        for (offset, &tier) in ladder.iter().enumerate().skip(start_index) {
            match Self::open_tier(tier, codec) {
                Ok(decoder) => {
                    log::debug!(
                        target: "decode",
                        "selected {} backend for {codec:?}",
                        decoder.backend()
                    );
                    self.active_codec = Some(codec);
                    self.active_tier_index = offset;
                    self.active_decoder = Some(decoder);
                    return Ok(());
                }
                Err(err) => {
                    log::debug!(
                        target: "decode",
                        "skipping tier {tier:?} for {codec:?}: {err}"
                    );
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }
}

impl VideoDecoder for AutoVideoDecoder {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        if frame.payload.len() > MAX_ENCODED_PAYLOAD_BYTES {
            return Err(ClientCoreError::Codec(format!(
                "encoded video payload {} exceeds safety ceiling {MAX_ENCODED_PAYLOAD_BYTES}",
                frame.payload.len()
            )));
        }
        if frame.width > 0 && frame.height > 0 {
            validate_dimensions(u32::from(frame.width), u32::from(frame.height))?;
        }

        if frame.codec == VideoCodec::Jpeg {
            let stripe = EncodedJpegStripe {
                frame_id: frame.frame_id,
                stripe_y: frame.stripe_y,
                payload: frame.payload.clone(),
            };
            return self.decode_jpeg_stripe(&stripe).map(Some);
        }

        if self.active_codec != Some(frame.codec) || self.active_decoder.is_none() {
            self.active_decoder = None;
            self.active_codec = None;
            self.active_tier_index = 0;
            self.init_from_tier(frame.codec, 0)?;
        }

        loop {
            let Some(decoder) = self.active_decoder.as_mut() else {
                return Err(ClientCoreError::Unsupported(format!(
                    "no active decoder available for {:?}",
                    frame.codec
                )));
            };

            match decoder.decode_video(frame) {
                Ok(output) => return Ok(output),
                Err(err) => {
                    let failed_backend = decoder.backend();
                    let next_index = self.active_tier_index + 1;
                    let ladder_len = self.ladder_for(frame.codec).len();
                    if next_index < ladder_len {
                        log::warn!(
                            target: "decode",
                            "backend {failed_backend} failed for {:?} ({err}); falling back to next tier",
                            frame.codec
                        );
                        if self.init_from_tier(frame.codec, next_index).is_ok() {
                            continue;
                        }
                    }
                    return Err(err);
                }
            }
        }
    }

    fn backend(&self) -> DecoderBackend {
        if self.active_codec == Some(VideoCodec::Jpeg) {
            return DecoderBackend::SoftwareJpeg;
        }
        self.active_decoder
            .as_ref()
            .map_or(DecoderBackend::SoftwareOpenH264, |dec| dec.backend())
    }

    fn decoder_label(&self) -> String {
        self.active_decoder_label()
    }

    fn is_hardware(&self) -> bool {
        Self::is_hardware(self)
    }

    fn reset(&mut self) {
        if let Some(dec) = self.active_decoder.as_mut() {
            dec.reset();
        }
        self.jpeg_assembler.reset();
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use openh264::encoder::Encoder;
    use openh264::formats::{RgbSliceU8, YUVBuffer};

    use super::software::test_helpers::encode_solid_jpeg;
    use super::*;

    fn encode_h264_test_sequence(
        width: usize,
        height: usize,
        r: u8,
        g: u8,
        b: u8,
        count: usize,
    ) -> Vec<Bytes> {
        let mut encoder = Encoder::new().expect("create openh264 encoder");
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let delta = u8::try_from(i * 4).unwrap_or(0);
            let rgb: Vec<u8> = [r.saturating_add(delta), g.saturating_sub(delta), b]
                .iter()
                .copied()
                .cycle()
                .take(width * height * 3)
                .collect();
            let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (width, height)));
            let bs = encoder.encode(&yuv).expect("encode h264 test frame");
            out.push(Bytes::from(bs.to_vec()));
        }
        out
    }

    fn decode_h264_until_output(
        decoder: &mut AutoVideoDecoder,
        width: u16,
        height: u16,
        first_frame_id: u16,
        payloads: &[Bytes],
    ) -> DecodedFrame {
        for (idx, payload) in payloads.iter().enumerate() {
            let frame_id = first_frame_id.wrapping_add(u16::try_from(idx).unwrap_or(0));
            let frame = EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: idx == 0,
                is_anchor: idx == 0,
                frame_id,
                stripe_y: 0,
                width,
                height,
                reference_frame_id: 0,
                payload: payload.clone(),
            };
            if let Some(decoded) = decoder.decode_video(&frame).expect("decode h264 sequence") {
                return decoded;
            }
        }
        panic!("expected at least one decoded H.264 frame from sequence");
    }

    #[test]
    fn auto_video_decoder_round_trips_real_h264_to_rgba8() {
        let payloads = encode_h264_test_sequence(96, 64, 40, 180, 220, 4);

        // Default Auto ladder (HW -> FFmpeg dynamic -> OpenH264).
        let mut auto = AutoVideoDecoder::new();
        let decoded = decode_h264_until_output(&mut auto, 96, 64, 7, &payloads);
        assert_eq!(decoded.width, 96);
        assert_eq!(decoded.height, 64);
        assert_eq!(decoded.stride, 96 * 4);
        assert_eq!(decoded.format, PixelFormat::Rgba8);
        assert_eq!(decoded.pixels.len(), 96 * 64 * 4);
        assert!(decoded.frame_id >= 7 && decoded.frame_id < 11);
        assert!(matches!(
            decoded.backend,
            DecoderBackend::FfmpegDynamic | DecoderBackend::SoftwareOpenH264
        ));
        assert!(!auto.active_decoder_label().is_empty());

        // Software-only preference forces built-in OpenH264 explicitly.
        let mut sw = AutoVideoDecoder::with_preference(DecoderPreference::SoftwareOnly);
        let decoded_sw = decode_h264_until_output(&mut sw, 96, 64, 7, &payloads);
        assert_eq!(decoded_sw.width, 96);
        assert_eq!(decoded_sw.height, 64);
        assert_eq!(decoded_sw.backend, DecoderBackend::SoftwareOpenH264);
        assert_eq!(sw.backend(), DecoderBackend::SoftwareOpenH264);
        assert_eq!(sw.active_decoder_label(), "openh264");
        assert!(!sw.is_hardware());
    }

    #[test]
    fn auto_video_decoder_switches_between_h264_and_jpeg_cleanly() {
        let mut decoder = AutoVideoDecoder::new();

        let h264_payloads = encode_h264_test_sequence(64, 48, 200, 100, 50, 4);
        let d1 = decode_h264_until_output(&mut decoder, 64, 48, 1, &h264_payloads);
        assert_eq!((d1.width, d1.height), (64, 48));

        // Switch seamlessly to striped JPEG.
        let jpeg_top = encode_solid_jpeg(32, 16, 200, 128, 128);
        let d2 = decoder
            .decode_video(&EncodedVideoFrame {
                codec: VideoCodec::Jpeg,
                is_keyframe: true,
                is_anchor: false,
                frame_id: 2,
                stripe_y: 0,
                width: 32,
                height: 16,
                reference_frame_id: 0,
                payload: jpeg_top,
            })
            .expect("decode jpeg")
            .expect("jpeg output");
        assert_eq!((d2.width, d2.height), (32, 16));
        assert_eq!(d2.backend, DecoderBackend::SoftwareJpeg);
        assert_eq!(decoder.backend(), DecoderBackend::SoftwareJpeg);
        assert_eq!(decoder.active_decoder_label(), "jpeg-software");
        assert!(!decoder.is_hardware());

        // Switch back to H.264 cleanly.
        let d3 = decode_h264_until_output(&mut decoder, 64, 48, 10, &h264_payloads);
        assert_eq!((d3.width, d3.height), (64, 48));
    }

    #[test]
    fn auto_video_decoder_handles_malformed_and_oversized_frames_safely() {
        let mut decoder = AutoVideoDecoder::new();
        let corrupt = EncodedVideoFrame {
            codec: VideoCodec::H264,
            is_keyframe: true,
            is_anchor: false,
            frame_id: 50,
            stripe_y: 0,
            width: 64,
            height: 64,
            reference_frame_id: 0,
            payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x00, 0xFF]),
        };
        let _ = decoder.decode_video(&corrupt);

        let oversized = EncodedVideoFrame {
            width: 10000,
            height: 10000,
            ..corrupt
        };
        assert!(decoder.decode_video(&oversized).is_err());

        // Decoder remains usable after error.
        let valid_payloads = encode_h264_test_sequence(64, 48, 80, 160, 240, 4);
        let recovered = decode_h264_until_output(&mut decoder, 64, 48, 51, &valid_payloads);
        assert_eq!((recovered.width, recovered.height), (64, 48));

        // Software-only mode rejects non-H.264/non-JPEG codecs cleanly as Unsupported.
        let mut sw = AutoVideoDecoder::with_preference(DecoderPreference::SoftwareOnly);
        let av1 = EncodedVideoFrame {
            codec: VideoCodec::Av1,
            is_keyframe: true,
            is_anchor: false,
            frame_id: 52,
            stripe_y: 0,
            width: 64,
            height: 48,
            reference_frame_id: 0,
            payload: Bytes::from_static(&[0x12, 0x00]),
        };
        assert!(matches!(
            sw.decode_video(&av1),
            Err(ClientCoreError::Unsupported(_))
        ));
    }
}
