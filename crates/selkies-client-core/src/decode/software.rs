/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Built-in permissive software video decoders: Cisco OpenH264 for H.264 Annex-B streams and
//! `zune-jpeg` for Selkies `0x03` striped JPEG frames.
//!
//! These backends carry zero GPL or LGPL dependencies and form the guaranteed baseline fallback
//! when neither platform hardware acceleration nor runtime-loaded system FFmpeg is available.

use openh264::decoder::{DecodeOptions, Decoder, DecoderConfig, Flush};
use openh264::formats::YUVSource;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::decode::VideoDecoder;
use crate::decode::frame::{
    DecodedFrame, DecoderBackend, MAX_DECODED_DIMENSION, MAX_ENCODED_PAYLOAD_BYTES, PixelFormat,
    checked_rgba_buffer_len, i420_to_rgba8, validate_dimensions,
};
use crate::types::{ClientCoreError, EncodedJpegStripe, EncodedVideoFrame, Result, VideoCodec};

/// Permissive BSD-2-Clause software H.264 decoder powered by Cisco OpenH264.
///
/// Decodes H.264 Annex-B access units (including combined SPS/PPS + IDR keyframes as well as
/// standalone NAL units and P-frames) into I420 and converts them to RGBA8 through the SIMD
/// [`i420_to_rgba8`] pipeline.
pub struct OpenH264Decoder {
    decoder: Decoder,
}

impl std::fmt::Debug for OpenH264Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenH264Decoder")
            .field("backend", &DecoderBackend::SoftwareOpenH264)
            .finish()
    }
}

impl OpenH264Decoder {
    /// Creates a new OpenH264 software decoder instance.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] if the underlying OpenH264 decoder fails to initialize.
    pub fn new() -> Result<Self> {
        let api = openh264::OpenH264API::from_source();
        let config = DecoderConfig::new().flush_after_decode(Flush::Flush);
        let decoder = Decoder::with_api_config(api, config)
            .map_err(|err| ClientCoreError::Codec(format!("OpenH264 init failed: {err}")))?;
        Ok(Self { decoder })
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        if frame.codec != VideoCodec::H264 {
            return Err(ClientCoreError::Unsupported(format!(
                "OpenH264 only decodes H.264, got {:?}",
                frame.codec
            )));
        }
        if frame.payload.is_empty() {
            return Ok(None);
        }
        if frame.payload.len() > MAX_ENCODED_PAYLOAD_BYTES
            || frame.payload.len() > i32::MAX as usize
        {
            return Err(ClientCoreError::Codec(format!(
                "H.264 payload length {} exceeds safety ceiling",
                frame.payload.len()
            )));
        }
        if frame.width > 0 && frame.height > 0 {
            validate_dimensions(u32::from(frame.width), u32::from(frame.height))?;
        }

        let decoded = self
            .decoder
            .decode_with_options(&frame.payload, DecodeOptions::new())
            .map_err(|err| ClientCoreError::Codec(format!("OpenH264 decode error: {err}")))?;

        let Some(yuv) = decoded else {
            return Ok(None);
        };

        let (dim_w, dim_h) = yuv.dimensions();
        let width = u32::try_from(dim_w)
            .map_err(|_| ClientCoreError::Codec("OpenH264 width exceeds u32".to_owned()))?;
        let height = u32::try_from(dim_h)
            .map_err(|_| ClientCoreError::Codec("OpenH264 height exceeds u32".to_owned()))?;
        validate_dimensions(width, height)?;

        let (y_stride_usize, u_stride_usize, v_stride_usize) = yuv.strides();
        let y_stride = u32::try_from(y_stride_usize)
            .map_err(|_| ClientCoreError::Codec("OpenH264 Y stride exceeds u32".to_owned()))?;
        let u_stride = u32::try_from(u_stride_usize)
            .map_err(|_| ClientCoreError::Codec("OpenH264 U stride exceeds u32".to_owned()))?;
        let v_stride = u32::try_from(v_stride_usize)
            .map_err(|_| ClientCoreError::Codec("OpenH264 V stride exceeds u32".to_owned()))?;

        let pixels = i420_to_rgba8(
            yuv.y(),
            y_stride,
            yuv.u(),
            u_stride,
            yuv.v(),
            v_stride,
            width,
            height,
        )?;
        let (stride, _) = checked_rgba_buffer_len(width, height)?;
        let pts_us = yuv.timestamp().as_millis().saturating_mul(1000);

        Ok(Some(DecodedFrame {
            width,
            height,
            stride,
            format: PixelFormat::Rgba8,
            pixels,
            frame_id: frame.frame_id,
            pts_us,
            backend: DecoderBackend::SoftwareOpenH264,
        }))
    }

    fn backend(&self) -> DecoderBackend {
        DecoderBackend::SoftwareOpenH264
    }

    fn reset(&mut self) {
        if let Ok(fresh) = Self::new() {
            self.decoder = fresh.decoder;
        }
    }
}

/// Striped JPEG decoder and RGBA8 canvas assembler for Selkies `0x03` [`EncodedJpegStripe`] units.
///
/// Selkies splits JPEG frames horizontally into independent stripes carrying a starting vertical
/// offset (`stripe_y`). Each incoming stripe is decoded via `zune-jpeg` directly into RGBA8 and
/// blitted at `stripe_y` onto a persistent full-frame canvas that resizes safely when the stream
/// geometry changes.
#[derive(Clone, Debug, Default)]
pub struct JpegStripeAssembler {
    width: u32,
    height: u32,
    canvas: Vec<u8>,
    last_frame_id: u16,
}

impl JpegStripeAssembler {
    /// Creates an empty striped JPEG assembler.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current assembled canvas dimensions `(width, height)` in pixels.
    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns the current RGBA8 canvas slice.
    #[must_use]
    pub fn canvas_pixels(&self) -> &[u8] {
        &self.canvas
    }

    /// Explicitly resizes and clears the canvas to `width` x `height`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] if `width` or `height` exceed [`MAX_DECODED_DIMENSION`].
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let (_, total_bytes) = checked_rgba_buffer_len(width, height)?;
        self.width = width;
        self.height = height;
        self.canvas.clear();
        self.canvas.resize(total_bytes, 0);
        Ok(())
    }

    /// Decodes one [`EncodedJpegStripe`] and blits it onto the persistent RGBA8 canvas at
    /// `stripe.stripe_y`, returning the updated full-frame [`DecodedFrame`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] if the payload is empty, corrupt, truncated, or if
    /// `stripe_y + stripe_height` exceeds [`MAX_DECODED_DIMENSION`].
    pub fn decode_stripe(&mut self, stripe: &EncodedJpegStripe) -> Result<DecodedFrame> {
        if stripe.payload.is_empty() {
            return Err(ClientCoreError::Codec(
                "empty JPEG stripe payload".to_owned(),
            ));
        }
        if stripe.payload.len() > MAX_ENCODED_PAYLOAD_BYTES {
            return Err(ClientCoreError::Codec(format!(
                "JPEG stripe payload {} exceeds safety ceiling",
                stripe.payload.len()
            )));
        }

        let max_dim = usize::try_from(MAX_DECODED_DIMENSION)
            .map_err(|_| ClientCoreError::Codec("max dimension exceeds usize".to_owned()))?;
        let options = DecoderOptions::default()
            .jpeg_set_out_colorspace(ColorSpace::RGBA)
            .set_max_width(max_dim)
            .set_max_height(max_dim);

        let mut decoder =
            JpegDecoder::new_with_options(ZCursor::new(stripe.payload.as_ref()), options);
        let stripe_pixels = decoder
            .decode()
            .map_err(|err| ClientCoreError::Codec(format!("JPEG stripe decode failed: {err}")))?;
        let (sw_usize, sh_usize) = decoder.dimensions().ok_or_else(|| {
            ClientCoreError::Codec("JPEG decoder reported no dimensions after decode".to_owned())
        })?;

        let stripe_w = u32::try_from(sw_usize)
            .map_err(|_| ClientCoreError::Codec("JPEG stripe width exceeds u32".to_owned()))?;
        let stripe_h = u32::try_from(sh_usize)
            .map_err(|_| ClientCoreError::Codec("JPEG stripe height exceeds u32".to_owned()))?;
        let (stripe_stride, expected_stripe_len) = checked_rgba_buffer_len(stripe_w, stripe_h)?;
        if stripe_pixels.len() != expected_stripe_len {
            return Err(ClientCoreError::Codec(format!(
                "JPEG stripe RGBA length mismatch: got {}, expected {expected_stripe_len}",
                stripe_pixels.len()
            )));
        }

        let y_offset = u32::from(stripe.stripe_y);
        let needed_height = y_offset.checked_add(stripe_h).ok_or_else(|| {
            ClientCoreError::Codec("JPEG stripe_y + stripe_height overflow".to_owned())
        })?;
        validate_dimensions(stripe_w, needed_height)?;

        if self.width != stripe_w {
            let (_, total_bytes) = checked_rgba_buffer_len(stripe_w, needed_height)?;
            self.width = stripe_w;
            self.height = needed_height;
            self.canvas.clear();
            self.canvas.resize(total_bytes, 0);
        } else if needed_height > self.height {
            let (_, total_bytes) = checked_rgba_buffer_len(self.width, needed_height)?;
            self.height = needed_height;
            self.canvas.resize(total_bytes, 0);
        }

        let row_bytes = usize::try_from(stripe_stride)
            .map_err(|_| ClientCoreError::Codec("JPEG stride exceeds usize".to_owned()))?;
        let y_offset_usize = usize::try_from(y_offset)
            .map_err(|_| ClientCoreError::Codec("JPEG y offset exceeds usize".to_owned()))?;
        let dst_start = y_offset_usize
            .checked_mul(row_bytes)
            .ok_or_else(|| ClientCoreError::Codec("JPEG destination offset overflow".to_owned()))?;
        let dst_end = dst_start
            .checked_add(expected_stripe_len)
            .ok_or_else(|| ClientCoreError::Codec("JPEG destination end overflow".to_owned()))?;
        if dst_end > self.canvas.len() {
            return Err(ClientCoreError::Codec(
                "JPEG stripe blit exceeds canvas buffer bounds".to_owned(),
            ));
        }

        self.canvas[dst_start..dst_end].copy_from_slice(&stripe_pixels);
        self.last_frame_id = stripe.frame_id;

        let (canvas_stride, _) = checked_rgba_buffer_len(self.width, self.height)?;
        Ok(DecodedFrame {
            width: self.width,
            height: self.height,
            stride: canvas_stride,
            format: PixelFormat::Rgba8,
            pixels: self.canvas.clone(),
            frame_id: stripe.frame_id,
            pts_us: 0,
            backend: DecoderBackend::SoftwareJpeg,
        })
    }
}

impl VideoDecoder for JpegStripeAssembler {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        if frame.codec != VideoCodec::Jpeg {
            return Err(ClientCoreError::Unsupported(format!(
                "JpegStripeAssembler only decodes JPEG, got {:?}",
                frame.codec
            )));
        }
        let stripe = EncodedJpegStripe {
            frame_id: frame.frame_id,
            stripe_y: frame.stripe_y,
            payload: frame.payload.clone(),
        };
        self.decode_stripe(&stripe).map(Some)
    }

    fn backend(&self) -> DecoderBackend {
        DecoderBackend::SoftwareJpeg
    }

    fn reset(&mut self) {
        self.width = 0;
        self.height = 0;
        self.canvas.clear();
        self.last_frame_id = 0;
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use bytes::Bytes;

    /// Minimal ITU-T T.81 baseline JPEG encoder for solid-color YCbCr 4:4:4 images whose width
    /// and height are non-zero multiples of 8. Used by unit tests to synthesize real JPEG stripes
    /// without adding extra encoder crate dependencies.
    pub(crate) fn encode_solid_jpeg(width: u16, height: u16, y: u8, cb: u8, cr: u8) -> Bytes {
        assert!(width > 0 && width.is_multiple_of(8));
        assert!(height > 0 && height.is_multiple_of(8));

        let mut out = Vec::with_capacity(512);
        // SOI
        out.extend_from_slice(&[0xFF, 0xD8]);
        // APP0 (JFIF 1.01)
        out.extend_from_slice(&[
            0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
            0x00, 0x01, 0x00, 0x00,
        ]);
        // DQT table 0: all 1s for exact DC reconstruction.
        out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
        out.extend_from_slice(&[1u8; 64]);

        // SOF0: 8-bit baseline DCT, 3 components (Y, Cb, Cr), 1x1 sampling (4:4:4), DQT 0.
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[
            0x03, // 3 components
            0x01, 0x11, 0x00, // Y
            0x02, 0x11, 0x00, // Cb
            0x03, 0x11, 0x00, // Cr
        ]);

        // DHT: standard Annex K DC luminance table (class 0, id 0).
        let dc_bits: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
        let dc_vals: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        let dc_len = u16::try_from(2 + 1 + dc_bits.len() + dc_vals.len()).expect("dc len");
        out.extend_from_slice(&[0xFF, 0xC4]);
        out.extend_from_slice(&dc_len.to_be_bytes());
        out.push(0x00);
        out.extend_from_slice(&dc_bits);
        out.extend_from_slice(&dc_vals);

        // DHT: minimal AC table (class 1, id 0) containing only EOB (0x00) at code 0 (1 bit).
        let ac_bits: [u8; 16] = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let ac_vals: [u8; 1] = [0x00];
        let ac_len = u16::try_from(2 + 1 + ac_bits.len() + ac_vals.len()).expect("ac len");
        out.extend_from_slice(&[0xFF, 0xC4]);
        out.extend_from_slice(&ac_len.to_be_bytes());
        out.push(0x10);
        out.extend_from_slice(&ac_bits);
        out.extend_from_slice(&ac_vals);

        // SOS: all 3 components use DC table 0 and AC table 0.
        out.extend_from_slice(&[
            0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x00, 0x3F, 0x00,
        ]);

        // Precompute canonical Huffman codes for DC symbols 0..=11 from `dc_bits`.
        let mut dc_codes = [(0u16, 0u8); 12];
        let mut code = 0u16;
        let mut idx = 0usize;
        for (len_minus_1, &count) in dc_bits.iter().enumerate() {
            let bit_len = u8::try_from(len_minus_1 + 1).expect("bit len");
            for _ in 0..count {
                let sym = usize::from(dc_vals[idx]);
                dc_codes[sym] = (code, bit_len);
                code += 1;
                idx += 1;
            }
            code <<= 1;
        }

        let mut writer = JpegBitWriter::default();
        let blocks_x = usize::from(width) / 8;
        let blocks_y = usize::from(height) / 8;
        let dc_targets = [
            (i32::from(y) - 128) * 8,
            (i32::from(cb) - 128) * 8,
            (i32::from(cr) - 128) * 8,
        ];
        let mut prev_dc = [0i32; 3];

        for _ in 0..(blocks_x * blocks_y) {
            for comp in 0..3 {
                let diff = dc_targets[comp] - prev_dc[comp];
                prev_dc[comp] = dc_targets[comp];
                write_dc(&mut writer, &dc_codes, diff);
                // AC EOB is 1-bit code `0`.
                writer.write_bits(0, 1);
            }
        }
        writer.flush_to(&mut out);

        // EOI
        out.extend_from_slice(&[0xFF, 0xD9]);
        Bytes::from(out)
    }

    fn write_dc(writer: &mut JpegBitWriter, dc_codes: &[(u16, u8); 12], diff: i32) {
        if diff == 0 {
            let (code, bits) = dc_codes[0];
            writer.write_bits(code, bits);
            return;
        }
        let abs = diff.unsigned_abs();
        let category = usize::try_from(32 - abs.leading_zeros()).expect("category");
        let (code, bits) = dc_codes[category];
        writer.write_bits(code, bits);
        let cat_bits = u8::try_from(category).expect("cat bits");
        let encoded = if diff > 0 {
            u16::try_from(diff).expect("positive diff")
        } else {
            let mask = (1i32 << category) - 1;
            u16::try_from(diff + mask).expect("negative diff")
        };
        writer.write_bits(encoded, cat_bits);
    }

    #[derive(Default)]
    struct JpegBitWriter {
        buf: Vec<u8>,
        acc: u32,
        bits: u8,
    }

    impl JpegBitWriter {
        fn write_bits(&mut self, value: u16, count: u8) {
            self.acc = (self.acc << count) | u32::from(value);
            self.bits += count;
            while self.bits >= 8 {
                self.bits -= 8;
                let byte = ((self.acc >> self.bits) & 0xFF) as u8;
                self.buf.push(byte);
                if byte == 0xFF {
                    self.buf.push(0x00);
                }
            }
        }

        fn flush_to(mut self, out: &mut Vec<u8>) {
            if self.bits > 0 {
                let pad = 8 - self.bits;
                let pad_val = (1u16 << pad) - 1;
                self.write_bits(pad_val, pad);
            }
            out.extend_from_slice(&self.buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use openh264::encoder::Encoder;
    use openh264::formats::{RgbSliceU8, YUVBuffer};

    use super::test_helpers::encode_solid_jpeg;
    use super::*;

    #[test]
    fn openh264_round_trips_encoded_idr_and_p_frame() {
        let (w, h) = (64usize, 48usize);
        let mut encoder = Encoder::new().expect("create openh264 encoder");
        let mut decoder = OpenH264Decoder::new().expect("create openh264 decoder");

        let mut rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                rgb.push(((x * 4) & 0xFF) as u8);
                rgb.push(((y * 5) & 0xFF) as u8);
                rgb.push(180);
            }
        }
        let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (w, h)));
        let bs0 = encoder.encode(&yuv).expect("encode IDR").to_vec();
        let frame0 = EncodedVideoFrame {
            codec: VideoCodec::H264,
            is_keyframe: true,
            is_anchor: true,
            frame_id: 1,
            stripe_y: 0,
            width: u16::try_from(w).expect("w"),
            height: u16::try_from(h).expect("h"),
            reference_frame_id: 0,
            payload: Bytes::from(bs0),
        };
        let decoded0 = decoder
            .decode_video(&frame0)
            .expect("decode IDR")
            .expect("expected RGBA8 output for IDR");
        assert_eq!(decoded0.width, 64);
        assert_eq!(decoded0.height, 48);
        assert_eq!(decoded0.stride, 64 * 4);
        assert_eq!(decoded0.format, PixelFormat::Rgba8);
        assert_eq!(decoded0.pixels.len(), 64 * 48 * 4);
        assert_eq!(decoded0.frame_id, 1);
        assert_eq!(decoded0.backend, DecoderBackend::SoftwareOpenH264);

        // Encode a second frame (P-frame) and verify continuous decoding.
        let bs1 = encoder.encode(&yuv).expect("encode P-frame").to_vec();
        let frame1 = EncodedVideoFrame {
            codec: VideoCodec::H264,
            is_keyframe: false,
            is_anchor: false,
            frame_id: 2,
            stripe_y: 0,
            width: u16::try_from(w).expect("w"),
            height: u16::try_from(h).expect("h"),
            reference_frame_id: 1,
            payload: Bytes::from(bs1),
        };
        let decoded1 = decoder
            .decode_video(&frame1)
            .expect("decode P-frame")
            .expect("expected RGBA8 output for P-frame");
        assert_eq!(decoded1.width, 64);
        assert_eq!(decoded1.height, 48);
        assert_eq!(decoded1.frame_id, 2);
    }

    #[test]
    fn jpeg_stripe_assembler_places_two_real_stripes_at_stripe_y() {
        let mut assembler = JpegStripeAssembler::new();

        // Top stripe: 32x16 red (Y=76, Cb=85, Cr=255) at stripe_y=0.
        let top_jpeg = encode_solid_jpeg(32, 16, 76, 85, 255);
        let first = assembler
            .decode_stripe(&EncodedJpegStripe {
                frame_id: 10,
                stripe_y: 0,
                payload: top_jpeg,
            })
            .expect("decode top stripe");
        assert_eq!(first.width, 32);
        assert_eq!(first.height, 16);
        assert_eq!(first.backend, DecoderBackend::SoftwareJpeg);

        // Bottom stripe: 32x16 blue (Y=29, Cb=255, Cr=107) at stripe_y=16.
        let bottom_jpeg = encode_solid_jpeg(32, 16, 29, 255, 107);
        let full = assembler
            .decode_stripe(&EncodedJpegStripe {
                frame_id: 10,
                stripe_y: 16,
                payload: bottom_jpeg,
            })
            .expect("decode bottom stripe");
        assert_eq!(full.width, 32);
        assert_eq!(full.height, 32);
        assert_eq!(full.stride, 32 * 4);
        assert_eq!(full.pixels.len(), 32 * 32 * 4);

        // Verify top stripe rows (0..16) remain strongly red.
        let top_px = &full.pixels[(8 * 32 + 16) * 4..(8 * 32 + 16) * 4 + 4];
        assert!(top_px[0] > 200, "top R should be high: {top_px:?}");
        assert!(top_px[2] < 40, "top B should be low: {top_px:?}");
        assert_eq!(top_px[3], 255);

        // Verify bottom stripe rows (16..32) are strongly blue.
        let bot_px = &full.pixels[(24 * 32 + 16) * 4..(24 * 32 + 16) * 4 + 4];
        assert!(bot_px[0] < 40, "bottom R should be low: {bot_px:?}");
        assert!(bot_px[2] > 200, "bottom B should be high: {bot_px:?}");
        assert_eq!(bot_px[3], 255);
    }

    #[test]
    fn software_decoders_reject_corrupt_truncated_and_out_of_bounds_inputs_without_panicking() {
        let mut h264 = OpenH264Decoder::new().expect("openh264");
        for payload in [
            Bytes::new(),
            Bytes::from_static(&[0x00, 0x00, 0x01]),
            Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x67, 0xFF, 0xFF]),
            Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF, 0x42, 0x99]),
        ] {
            let frame = EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: false,
                frame_id: 99,
                stripe_y: 0,
                width: 64,
                height: 64,
                reference_frame_id: 0,
                payload,
            };
            // Must return Ok(None) or Err, never panic.
            let _ = h264.decode_video(&frame);
        }

        // Oversized declared frame header must fail closed.
        let oversized = EncodedVideoFrame {
            codec: VideoCodec::H264,
            is_keyframe: true,
            is_anchor: false,
            frame_id: 100,
            stripe_y: 0,
            width: 16384,
            height: 16384,
            reference_frame_id: 0,
            payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65]),
        };
        assert!(h264.decode_video(&oversized).is_err());

        let mut jpeg = JpegStripeAssembler::new();
        assert!(
            jpeg.decode_stripe(&EncodedJpegStripe {
                frame_id: 1,
                stripe_y: 0,
                payload: Bytes::new(),
            })
            .is_err()
        );
        assert!(
            jpeg.decode_stripe(&EncodedJpegStripe {
                frame_id: 1,
                stripe_y: 0,
                payload: Bytes::from_static(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00]),
            })
            .is_err()
        );

        // Valid JPEG placed at an out-of-bounds stripe_y must fail cleanly.
        let valid_stripe = encode_solid_jpeg(16, 16, 128, 128, 128);
        assert!(
            jpeg.decode_stripe(&EncodedJpegStripe {
                frame_id: 2,
                stripe_y: u16::try_from(MAX_DECODED_DIMENSION).expect("max dim"),
                payload: valid_stripe,
            })
            .is_err()
        );
    }

    #[test]
    fn jpeg_stripe_assembler_resizes_canvas_cleanly_on_width_change_and_reset() {
        let mut assembler = JpegStripeAssembler::new();
        let wide = encode_solid_jpeg(32, 16, 200, 128, 128);
        let d1 = assembler
            .decode_stripe(&EncodedJpegStripe {
                frame_id: 1,
                stripe_y: 0,
                payload: wide,
            })
            .expect("wide stripe");
        assert_eq!((d1.width, d1.height), (32, 16));

        let narrow = encode_solid_jpeg(16, 8, 50, 128, 128);
        let d2 = assembler
            .decode_stripe(&EncodedJpegStripe {
                frame_id: 2,
                stripe_y: 0,
                payload: narrow,
            })
            .expect("narrow stripe");
        assert_eq!((d2.width, d2.height), (16, 8));
        assert_eq!(d2.pixels.len(), 16 * 8 * 4);

        assembler.reset();
        assert_eq!(assembler.dimensions(), (0, 0));
        assert!(assembler.canvas_pixels().is_empty());
    }

    #[test]
    fn openh264_handles_split_nal_units_sequentially() {
        let (w, h) = (64usize, 48usize);
        let mut encoder = Encoder::new().expect("encoder");
        let rgb = vec![100u8; w * h * 3];
        let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (w, h)));
        let bs = encoder.encode(&yuv).expect("encode").to_vec();

        let mut decoder = OpenH264Decoder::new().expect("decoder");
        let mut produced = None;
        for nal in openh264::nal_units(&bs) {
            let frame = EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: false,
                frame_id: 5,
                stripe_y: 0,
                width: 64,
                height: 48,
                reference_frame_id: 0,
                payload: Bytes::copy_from_slice(nal),
            };
            if let Some(decoded) = decoder.decode_video(&frame).expect("decode nal") {
                produced = Some(decoded);
            }
        }
        let decoded = produced.expect("IDR NAL unit must yield a decoded RGBA8 frame");
        assert_eq!((decoded.width, decoded.height), (64, 48));
        assert_eq!(decoded.pixels.len(), 64 * 48 * 4);
    }
}
