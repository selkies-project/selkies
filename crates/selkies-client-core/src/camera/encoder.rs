/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The H.264 encoder of a camera's pictures, on the OpenH264 this crate decodes with.
//!
//! Each picture goes in and its frame comes out in the same call, so none waits in here. The
//! encoder leaves out a picture rather than pass its bitrate. A key frame comes when one is asked
//! for and every [`KEYFRAME_EVERY`] without, which bounds how long a decoder that lost its way
//! without knowing stays lost.

use std::ffi::c_int;
use std::time::{Duration, Instant};

use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, RateControlMode, UsageType, VuiConfig,
};
use openh264::formats::YUVSource;
use openh264::{OpenH264API, Timestamp};

use super::picture::{I420Picture, RawFormat, RawPicture};
use crate::types::{ClientCoreError, Result, VideoCodec};

/// The bitrate of a server that names none, in bits a second.
pub const DEFAULT_BITRATE: u32 = 2_500_000;
/// The longest between two key frames.
const KEYFRAME_EVERY: Duration = Duration::from_secs(4);
/// What the bitrate is held to: too little is no picture, and more is no camera's.
const BITRATES: std::ops::RangeInclusive<u32> = 100_000..=50_000_000;

/// The options of OpenH264's `SetOption` for the bitrate and for its limit, and all of the stream
/// and its one layer as `SBitrateInfo` names them.
const OPTION_BITRATE: c_int = 5;
const OPTION_MAX_BITRATE: c_int = 6;
const WHOLE: c_int = 4;
const LAYER: c_int = 0;

/// OpenH264's `SBitrateInfo`.
#[repr(C)]
struct BitrateInfo {
    layer: c_int,
    bitrate: c_int,
}

/// A frame as it is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coded {
    pub codec: VideoCodec,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

impl Coded {
    /// A JPEG of the camera's own, as it came.
    #[must_use]
    pub fn passed(raw: &RawPicture<'_>) -> Option<Self> {
        (raw.format == RawFormat::Mjpeg && raw.data.starts_with(&[0xff, 0xd8])).then(|| Self {
            codec: VideoCodec::Jpeg,
            keyframe: true,
            data: raw.data.to_vec(),
        })
    }

    /// The codec and the flags a frame is sent under.
    #[must_use]
    pub const fn head(&self) -> (u8, u8) {
        (self.codec.to_wire_nibble(), self.keyframe as u8)
    }
}

impl YUVSource for I420Picture {
    fn dimensions(&self) -> (usize, usize) {
        (self.width(), self.height())
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width(), self.width() / 2, self.width() / 2)
    }

    fn y(&self) -> &[u8] {
        self.planes().0
    }

    fn u(&self) -> &[u8] {
        self.planes().1
    }

    fn v(&self) -> &[u8] {
        self.planes().2
    }
}

/// An H.264 encoder that takes pictures as cameras have them.
pub struct CameraEncoder {
    encoder: Encoder,
    rate: f32,
    bitrate: u32,
    /// The size of the pictures `encoder` has had.
    size: Option<(usize, usize)>,
    picture: I420Picture,
    began: Instant,
    key_at: Option<Instant>,
}

impl std::fmt::Debug for CameraEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size = (self.picture.width(), self.picture.height());
        f.debug_struct("CameraEncoder")
            .field("size", &size)
            .finish()
    }
}

fn failed(e: openh264::Error) -> ClientCoreError {
    ClientCoreError::Codec(format!("the camera's encoder: {e}"))
}

impl CameraEncoder {
    /// An encoder for `rate` pictures a second within `bitrate` bits a second.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where OpenH264 does not start.
    pub fn new(bitrate: u32, rate: f32) -> Result<Self> {
        let bitrate = bitrate.clamp(*BITRATES.start(), *BITRATES.end());
        Ok(Self {
            encoder: Self::begin(bitrate, rate)?,
            rate,
            bitrate,
            size: None,
            picture: I420Picture::default(),
            began: Instant::now(),
            key_at: None,
        })
    }

    fn begin(bitrate: u32, rate: f32) -> Result<Encoder> {
        let config = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(rate.clamp(1.0, 60.0)))
            .num_threads(1)
            .vui(VuiConfig::bt601());
        Encoder::with_api_config(OpenH264API::from_source(), config).map_err(failed)
    }

    /// Holds the frames from here on to `bitrate` bits a second. They go on from those before, so a
    /// path that got narrower is not given a key frame on top.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where OpenH264 does not take it.
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        let bitrate = bitrate.clamp(*BITRATES.start(), *BITRATES.end());
        // OpenH264 has no layers to set before the first picture.
        if bitrate == self.bitrate || self.key_at.is_none() {
            return Ok(());
        }
        let mut options = [(OPTION_MAX_BITRATE, LAYER), (OPTION_BITRATE, WHOLE)];
        // The limit is never below the bitrate.
        if bitrate < self.bitrate {
            options.reverse();
        }
        for (option, layer) in options {
            let mut info = BitrateInfo {
                layer,
                bitrate: bitrate as c_int,
            };
            // SAFETY: the encoder began with its first picture, and reads for either option a
            // structure of this shape before it returns.
            let answer = unsafe {
                let raw = self.encoder.raw_api();
                raw.set_option(option, (&raw mut info).cast())
            };
            if answer != 0 {
                let why = format!("the camera's encoder takes no bitrate: {answer}");
                return Err(ClientCoreError::Codec(why));
            }
        }
        self.bitrate = bitrate;
        Ok(())
    }

    /// Encodes a picture, as a key frame where `keyframe` asks for one; `None` for a picture the
    /// encoder leaves out to keep its bitrate, which leaves a key frame still to be asked for.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] for a picture that cannot be read or encoded.
    pub fn encode(&mut self, raw: &RawPicture<'_>, keyframe: bool) -> Result<Option<Coded>> {
        self.picture.take(raw)?;
        // For pictures of another size, as a phone that is turned gives them, OpenH264 begins anew
        // with the bitrate it was made with, whatever it was told since.
        let size = self.picture.dimensions();
        if self.size.replace(size).is_some_and(|before| before != size) {
            self.encoder = Self::begin(self.bitrate, self.rate)?;
            self.key_at = None;
        }
        let now = Instant::now();
        let due = self.key_at.is_none_or(|at| now - at >= KEYFRAME_EVERY);
        // The first picture is a key frame by itself, and nothing can be asked before it.
        if self.key_at.is_some() && (keyframe || due) {
            self.encoder.force_intra_frame();
        }
        let at = u64::try_from((now - self.began).as_millis()).unwrap_or(u64::MAX);
        let coded = self
            .encoder
            .encode_at(&self.picture, Timestamp::from_millis(at))
            .map_err(failed)?;
        let is_key = matches!(coded.frame_type(), FrameType::IDR);
        let data = coded.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        if is_key {
            self.key_at = Some(now);
        }
        Ok(Some(Coded {
            codec: VideoCodec::H264,
            keyframe: is_key,
            data,
        }))
    }
}

#[cfg(test)]
mod tests {
    use openh264::decoder::Decoder;

    use super::super::picture::Matrix;
    use super::*;

    const W: usize = 320;
    const H: usize = 240;

    /// Red above and blue below, with a grain that moves so that every picture differs.
    fn scene(phase: usize) -> Vec<u8> {
        let mut data = vec![0; W * H * 3 / 2];
        let (luma, chroma) = data.split_at_mut(W * H);
        for (i, y) in luma.iter_mut().enumerate() {
            let base = if i / W < H / 2 { 81 } else { 41 };
            *y = base + ((i * 7 + phase * 3) % 5) as u8;
        }
        for (i, c) in chroma.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *c = if i / (W / 2) < H / 4 {
                [90, 240]
            } else {
                [240, 110]
            };
        }
        data
    }

    fn raw(data: &[u8]) -> RawPicture<'_> {
        RawPicture {
            format: RawFormat::Nv12,
            width: W as u32,
            height: H as u32,
            stride: W as u32,
            matrix: Matrix::Bt601,
            full_range: false,
            data,
        }
    }

    #[test]
    fn what_is_encoded_decodes_to_the_picture() {
        let mut encoder = CameraEncoder::new(DEFAULT_BITRATE, 30.0).expect("an encoder");
        let mut decoder = Decoder::new().expect("a decoder");
        for phase in 0..10 {
            let coded = encoder.encode(&raw(&scene(phase)), false).expect("encoded");
            let coded = coded.expect("a frame");
            assert_eq!(coded.head(), (1, u8::from(phase == 0)), "picture {phase}");
            // No frame waits: each picture comes out of the decoder with its own.
            let picture = decoder.decode(&coded.data).expect("decoded");
            let picture = picture.expect("a picture");
            assert_eq!(picture.dimensions(), (W, H));
            let (y_stride, u_stride, v_stride) = picture.strides();
            for (row, wanted) in [(20, [83, 90, 240]), (H - 20, [43, 240, 110])] {
                let got = [
                    picture.y()[row * y_stride + 100],
                    picture.u()[row / 2 * u_stride + 50],
                    picture.v()[row / 2 * v_stride + 50],
                ];
                let near = got.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) <= 8);
                assert!(near, "picture {phase}, row {row}: {got:?}, not {wanted:?}");
            }
        }
    }

    #[test]
    fn a_key_frame_comes_when_asked_for() {
        let mut encoder = CameraEncoder::new(DEFAULT_BITRATE, 30.0).expect("an encoder");
        let mut keys = Vec::new();
        for phase in 0..12 {
            let coded = encoder.encode(&raw(&scene(phase)), phase == 7);
            keys.push(coded.expect("encoded").expect("a frame").keyframe);
        }
        let keys = keys.iter().enumerate().filter(|(_, key)| **key);
        assert_eq!(keys.map(|(at, _)| at).collect::<Vec<_>>(), [0, 7]);
    }

    #[test]
    fn another_bitrate_brings_no_key_frame() {
        let mut encoder = CameraEncoder::new(DEFAULT_BITRATE, 30.0).expect("an encoder");
        for phase in 0..30 {
            match phase {
                10 => encoder.set_bitrate(300_000).expect("taken"),
                20 => encoder.set_bitrate(5_000_000).expect("taken"),
                _ => {}
            }
            let coded = encoder.encode(&raw(&scene(phase)), false).expect("encoded");
            let key = coded.is_some_and(|frame| frame.keyframe);
            assert_eq!(key, phase == 0, "picture {phase}");
        }
    }

    #[test]
    fn frames_are_held_to_the_bitrate_as_it_is_now() {
        let mut encoder = CameraEncoder::new(2_000_000, 30.0).expect("an encoder");
        // Noise, which takes all the bits there are.
        let mut seed = 1u32;
        let mut noise = || {
            let mut data = vec![128; W * H * 3 / 2];
            for y in &mut data[..W * H] {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                *y = 64 + (seed >> 24) as u8 / 2;
            }
            data
        };
        let mut takes = |encoder: &mut CameraEncoder| {
            let mut bytes = 0;
            for _ in 0..60 {
                let coded = encoder.encode(&raw(&noise()), false).expect("encoded");
                bytes += coded.map_or(0, |frame| frame.data.len());
            }
            bytes
        };
        let _ = takes(&mut encoder);
        let wide = takes(&mut encoder);
        encoder.set_bitrate(300_000).expect("taken");
        let _ = takes(&mut encoder);
        let narrow = takes(&mut encoder);
        encoder.set_bitrate(3_000_000).expect("taken");
        let _ = takes(&mut encoder);
        let wider = takes(&mut encoder);
        assert!(narrow * 2 < wide && wide < wider, "{wide} {narrow} {wider}");
    }

    #[test]
    fn a_picture_that_is_turned_keeps_to_the_bitrate() {
        let mut encoder = CameraEncoder::new(5_000_000, 30.0).expect("an encoder");
        let mut seed = 1u32;
        let mut takes = |encoder: &mut CameraEncoder, (width, height): (usize, usize)| {
            let (mut bytes, mut keys) = (0, 0);
            for _ in 0..60 {
                let mut data = vec![128; W * H * 3 / 2];
                for y in &mut data[..W * H] {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    *y = 64 + (seed >> 24) as u8 / 2;
                }
                let turned = RawPicture {
                    width: width as u32,
                    height: height as u32,
                    stride: width as u32,
                    ..raw(&data)
                };
                let coded = encoder.encode(&turned, false).expect("encoded");
                bytes += coded.as_ref().map_or(0, |frame| frame.data.len());
                keys += u32::from(coded.is_some_and(|frame| frame.keyframe));
            }
            (bytes, keys)
        };
        let _ = takes(&mut encoder, (W, H));
        encoder.set_bitrate(300_000).expect("taken");
        let _ = takes(&mut encoder, (W, H));
        let (lying, _) = takes(&mut encoder, (W, H));
        let (began, keys) = takes(&mut encoder, (H, W));
        let (standing, _) = takes(&mut encoder, (H, W));
        assert_eq!(keys, 1, "the first of another size can be read by itself");
        assert!(
            standing < lying * 2 && began < lying * 3,
            "{lying} {began} {standing}"
        );
    }

    #[test]
    fn only_a_jpeg_is_passed_as_it_is() {
        let mut said = raw(&[0xff, 0xd8, 1, 2]);
        assert_eq!(Coded::passed(&said), None, "samples are no JPEG");
        said.format = RawFormat::Mjpeg;
        let passed = Coded::passed(&said).expect("a JPEG");
        assert_eq!((passed.head(), passed.data.len()), ((0, 1), 4));
        said.data = &[0, 0, 0];
        assert_eq!(Coded::passed(&said), None);
    }
}
