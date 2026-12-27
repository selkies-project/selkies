/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Video decoding and lossless still-screen compositing.
//!
//! [`AutoVideoDecoder`] walks a ladder for each format of a stream:
//! 1. The graphics card, through what the system has for it ([`hardware`]).
//! 2. The system's FFmpeg, loaded at run time where there is one ([`ffmpeg_dl`]): H.264, H.265,
//!    VP8, VP9, and AV1.
//! 3. The decoders built in ([`software`]): OpenH264 for H.264 at 4:2:0 and 8 bits, and `zune-jpeg`
//!    for JPEG stripes.
//! 4. The system's own on the processor, where it has them ([`hardware`]).
//!
//! What a key frame says of itself ([`format`]) picks the rung, and [`ability`] asks the ladder
//! ahead of a session which formats it shows, so that no other is asked of the server. Where a
//! rung fails in a session the next one takes over at the next key frame, and where none is left
//! the stream's format is told as [`ClientCoreError::Undecodable`].
//!
//! Alongside live video decoding, [`StillOverlayCompositor`] handles Selkies `0x08` lossless PNG
//! still-screen tiles, clears, and resets so stationary desktop pixels render losslessly over the
//! video surface.

pub mod ability;
pub mod color;
pub mod ffmpeg_dl;
pub mod format;
pub mod frame;
pub mod hardware;
pub mod software;
pub mod still;

pub use ability::{Abilities, Shown};
pub use ffmpeg_dl::{FfmpegDynamicDecoder, FfmpegLibrary, FfmpegProbeInfo, probe_ffmpeg};
pub use format::{KeyFrame, StreamFormat, read_key_frame};
pub use frame::{
    DecodedFrame, DecoderBackend, HeldPlanes, MAX_DECODED_DIMENSION, MAX_ENCODED_PAYLOAD_BYTES,
    Picture, checked_rgba_buffer_len, validate_dimensions,
};
pub use hardware::Way;
pub use software::{JpegStripeAssembler, OpenH264Decoder};
pub use still::StillOverlayCompositor;

use parking_lot::Mutex;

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

    /// Returns a human-readable label identifying the active decoder (for example `"h264"`,
    /// `"openh264"`, or `"jpeg-software"`).
    fn decoder_label(&self) -> String {
        self.backend().as_str().to_owned()
    }

    /// Returns `true` when this decoder instance is using GPU hardware acceleration.
    fn is_hardware(&self) -> bool {
        self.backend().is_hardware()
    }

    /// Whether the system took the decoder away, as a phone does from a program in the background,
    /// which says nothing against it.
    fn was_taken(&self) -> bool {
        false
    }

    /// Flushes internal reference buffers and resets decoder state.
    fn reset(&mut self);
}

/// A rung of the ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// A graphics card, by one of the system's ways to it ([`hardware`]).
    Hardware(Way),
    /// The system's FFmpeg ([`ffmpeg_dl`]).
    Ffmpeg,
    /// What is built in ([`software`]).
    BuiltIn,
    /// The system's decoder on the processor ([`hardware`]).
    System,
}

/// The whole ladder.
fn ladder() -> Vec<Tier> {
    let cards = hardware::ways().iter().map(|way| Tier::Hardware(*way));
    cards
        .chain([Tier::Ffmpeg, Tier::BuiltIn, Tier::System])
        .collect()
}

/// The variable that names the rungs to use, to find a fault in one of them:
/// `SELKIES_DECODERS=ffmpeg,builtin`. `hardware` is every way to a graphics card, and `vaapi` and
/// `nvidia` are one each.
const RUNGS: &str = "SELKIES_DECODERS";

/// The rungs `RUNGS` leaves.
fn rungs(named: Option<&str>) -> Vec<Tier> {
    let Some(named) = named.filter(|named| !named.trim().is_empty()) else {
        return ladder();
    };
    let named: Vec<&str> = named.split(',').map(str::trim).collect();
    let is_named = |tier: &Tier| match tier {
        Tier::Hardware(way) => {
            let way = format!("{way:?}").to_lowercase();
            named.contains(&"hardware") || named.contains(&way.as_str())
        }
        Tier::Ffmpeg => named.contains(&"ffmpeg"),
        Tier::BuiltIn => named.contains(&"builtin"),
        Tier::System => named.contains(&"system"),
    };
    ladder().into_iter().filter(is_named).collect()
}

/// The rungs this program uses.
fn rungs_here() -> Vec<Tier> {
    rungs(std::env::var(RUNGS).ok().as_deref())
}

/// The formats a rung takes and does not show as they are.
static SHUNNED: Mutex<Vec<(Tier, StreamFormat)>> = Mutex::new(Vec::new());

/// Leaves a rung out for a format from now on.
fn shun(rung: Tier, format: StreamFormat) {
    SHUNNED.lock().push((rung, format));
}

/// The frames a decoder may take in a row without a picture before it counts as failed: a stream
/// may hold some that are not to be shown, and none of the server's encoders sends this many.
const SILENT_FRAMES: u32 = 8;
/// How often a rung may fail within [`FORGIVEN_AFTER`] pictures before the next one takes over.
const STRIKES: u32 = 2;
/// The pictures after which earlier failures no longer count.
const FORGIVEN_AFTER: u32 = 600;

/// What a decoder that `open` gives makes of the key frame a stream begins with. One that
/// `is_shared` with every other program is opened once more where it fails: such a failure may be
/// of the moment, and the rungs below are slower for as long as the stream keeps its size.
fn first_picture(
    frame: &EncodedVideoFrame,
    is_shared: bool,
    open: impl Fn() -> Result<Box<dyn VideoDecoder>>,
) -> Result<(Box<dyn VideoDecoder>, Option<DecodedFrame>)> {
    let mut decoder = open()?;
    match decoder.decode_video(frame) {
        Ok(picture) => return Ok((decoder, picture)),
        Err(err) => {
            let is_final = matches!(err, ClientCoreError::Unsupported(_)) || decoder.was_taken();
            if !is_shared || is_final {
                return Err(err);
            }
            let label = decoder.decoder_label();
            log::info!(target: "decode", "{label} failed on a first frame ({err}); it is opened again");
        }
    }
    drop(decoder);
    let mut decoder = open()?;
    let picture = decoder.decode_video(frame)?;
    Ok((decoder, picture))
}

/// A decoder at work.
struct Active {
    decoder: Box<dyn VideoDecoder>,
    tier: usize,
    key: KeyFrame,
    /// Frames taken since the last picture.
    silent: u32,
    /// Pictures since it was opened.
    pictures: u32,
}

/// The decoder of a stream: the first rung of the ladder that shows its format, changed at a key
/// frame where the format changes or the rung fails.
pub struct AutoVideoDecoder {
    ladder: Vec<Tier>,
    active: Option<Active>,
    /// The rung the next key frame starts from, and the format it was left for.
    left: Option<(StreamFormat, usize)>,
    strikes: u32,
    /// Key frames in a row that no rung showed.
    refused: u32,
    /// What the decoder that was left last said.
    fault: Option<String>,
    /// Why each rung did not take the last key frame, down to the one that did.
    refusals: Vec<String>,
    /// Whether the last picture was a JPEG.
    jpeg: bool,
    jpeg_assembler: JpegStripeAssembler,
}

impl std::fmt::Debug for AutoVideoDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoVideoDecoder")
            .field("ladder", &self.ladder)
            .field(
                "format",
                &self.active.as_ref().map(|active| active.key.format),
            )
            .field("backend", &self.backend())
            .field("fault", &self.fault)
            .field("refusals", &self.refusals)
            .finish()
    }
}

impl Default for AutoVideoDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoVideoDecoder {
    /// A decoder on the whole ladder, or on the rungs `SELKIES_DECODERS` names.
    #[must_use]
    pub fn new() -> Self {
        Self::on(rungs_here())
    }

    /// A decoder on some of the rungs.
    #[must_use]
    pub fn on(ladder: Vec<Tier>) -> Self {
        Self {
            ladder,
            active: None,
            left: None,
            strikes: 0,
            refused: 0,
            fault: None,
            refusals: Vec::new(),
            jpeg: false,
            jpeg_assembler: JpegStripeAssembler::new(),
        }
    }

    /// Decodes a stripe of a JPEG into the picture they make ([`Self::jpeg_picture`]).
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] if the JPEG stripe is corrupt or out of bounds.
    pub fn draw_jpeg_stripe(&mut self, stripe: &EncodedJpegStripe) -> Result<()> {
        self.jpeg = true;
        self.active = None;
        self.jpeg_assembler.draw_stripe(stripe)
    }

    /// The picture of the JPEG stripes so far.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where none has come yet.
    pub fn jpeg_picture(&self) -> Result<DecodedFrame> {
        self.jpeg_assembler.picture()
    }

    /// Why each rung did not take the last key frame, down to the one that did.
    #[must_use]
    pub fn refusals(&self) -> &[String] {
        &self.refusals
    }

    fn open(tier: Tier, key: &KeyFrame) -> Result<Box<dyn VideoDecoder>> {
        match tier {
            Tier::Hardware(way) => hardware::open(way, key),
            Tier::System => hardware::open_on_processor(key),
            Tier::Ffmpeg => Ok(Box::new(FfmpegDynamicDecoder::new(key.format.codec)?)),
            Tier::BuiltIn if key.format == StreamFormat::plain(VideoCodec::H264) => {
                Ok(Box::new(OpenH264Decoder::new()?))
            }
            Tier::BuiltIn => Err(ClientCoreError::Unsupported(format!(
                "nothing built in decodes {}",
                key.format
            ))),
        }
    }

    /// Shows a key frame on the first rung from `from` that takes it.
    fn begin(
        &mut self,
        key: &KeyFrame,
        from: usize,
        frame: &EncodedVideoFrame,
    ) -> Result<Option<DecodedFrame>> {
        self.active = None;
        self.refusals.clear();
        let mut why = None;
        for (tier, rung) in self.ladder.clone().iter().enumerate().skip(from) {
            if SHUNNED.lock().contains(&(*rung, key.format)) {
                self.refusals
                    .push(format!("{rung:?}: it shows {} wrong", key.format));
                continue;
            }
            let is_shared = matches!(rung, Tier::Hardware(_) | Tier::System);
            let opened = first_picture(frame, is_shared, || Self::open(*rung, key));
            let opened = opened.map(|(decoder, mut picture)| {
                if let Some(picture) = &mut picture {
                    picture.colors = key.colors;
                }
                (decoder, picture)
            });
            match opened {
                Ok((decoder, picture)) => {
                    log::info!(
                        target: "decode",
                        "{} at {}x{} is decoded by {}",
                        key.format, key.width, key.height, decoder.decoder_label()
                    );
                    self.refused = 0;
                    self.active = Some(Active {
                        decoder,
                        tier,
                        key: *key,
                        silent: u32::from(picture.is_none()),
                        pictures: u32::from(picture.is_some()),
                    });
                    return Ok(picture);
                }
                Err(err) => {
                    log::debug!(target: "decode", "{rung:?} does not take {}: {err}", key.format);
                    self.refusals.push(format!("{rung:?}: {err}"));
                    // Of a rung that is not there and one that fails, the latter says more.
                    if why.is_none() || !matches!(err, ClientCoreError::Unsupported(_)) {
                        why = Some(err);
                    }
                }
            }
        }
        self.left = None;
        self.refused += 1;
        // A broken key frame is no reason to give a format up, unless there is nothing to try.
        match why {
            Some(err) if self.refused < 2 && !matches!(err, ClientCoreError::Unsupported(_)) => {
                Err(err)
            }
            _ => Err(ClientCoreError::Undecodable(key.format)),
        }
    }

    /// Leaves the decoder at work after a failure; the next key frame starts on the same rung, or
    /// on the one below after a few.
    fn leave(&mut self, err: &ClientCoreError) {
        let Some(active) = self.active.take() else {
            return;
        };
        if active.decoder.was_taken() {
            self.left = None;
            return;
        }
        self.strikes = if active.pictures >= FORGIVEN_AFTER {
            1
        } else {
            self.strikes + 1
        };
        self.fault = Some(format!("{}: {err}", active.decoder.decoder_label()));
        let below = self.strikes >= STRIKES && active.tier + 1 < self.ladder.len();
        log::warn!(
            target: "decode",
            "{} failed on {} ({err}); {}",
            active.decoder.decoder_label(),
            active.key.format,
            if below { "the next decoder takes over" } else { "it starts again" }
        );
        if below {
            self.strikes = 0;
        }
        self.left = Some((active.key.format, active.tier + usize::from(below)));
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
                chop: frame.chop.clone(),
            };
            self.draw_jpeg_stripe(&stripe)?;
            return self.jpeg_picture().map(Some);
        }
        self.jpeg = false;

        let key = if frame.is_keyframe {
            read_key_frame(frame.codec, &frame.payload)
        } else {
            None
        };
        if let Some(key) = &key {
            validate_dimensions(key.width, key.height)?;
        }
        // The system's decoders are opened for one size, on the processor too; the others follow.
        let is_for_one = |active: &Active| {
            matches!(
                self.ladder.get(active.tier),
                Some(Tier::Hardware(_) | Tier::System)
            ) || active.decoder.is_hardware()
        };
        let fits = |active: &Active| {
            key.map_or(active.key.format.codec == frame.codec, |key| {
                active.key == key || (active.key.format == key.format && !is_for_one(active))
            })
        };
        if !self.active.as_ref().is_some_and(fits) {
            let Some(key) = key else {
                self.active = None;
                return Err(ClientCoreError::Codec("no key frame yet".to_owned()));
            };
            let from = self.left.filter(|(format, _)| *format == key.format);
            return self.begin(&key, from.map_or(0, |(_, tier)| tier), frame);
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(None);
        };
        if let Some(key) = key {
            active.key = key;
        }
        match active.decoder.decode_video(frame) {
            Ok(Some(mut picture)) => {
                picture.colors = active.key.colors;
                active.silent = 0;
                active.pictures = active.pictures.saturating_add(1);
                Ok(Some(picture))
            }
            Ok(None) if active.silent < SILENT_FRAMES => {
                active.silent += 1;
                Ok(None)
            }
            Ok(None) => {
                let err = ClientCoreError::Codec("it takes frames and gives none".to_owned());
                self.leave(&err);
                Err(err)
            }
            Err(err) => {
                self.leave(&err);
                match (key, self.left) {
                    // The frame at hand is one to go on from.
                    (Some(key), Some((_, tier))) => self.begin(&key, tier, frame),
                    _ => Err(err),
                }
            }
        }
    }

    fn backend(&self) -> DecoderBackend {
        match &self.active {
            Some(active) => active.decoder.backend(),
            None if self.jpeg => DecoderBackend::SoftwareJpeg,
            None => DecoderBackend::SoftwareOpenH264,
        }
    }

    fn decoder_label(&self) -> String {
        match &self.active {
            Some(active) => active.decoder.decoder_label(),
            None if self.jpeg => DecoderBackend::SoftwareJpeg.as_str().to_owned(),
            None => "uninitialized".to_owned(),
        }
    }

    fn is_hardware(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.decoder.is_hardware())
    }

    fn reset(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.decoder.reset();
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
                chop: None,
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
        assert_eq!(decoded.pixels().len(), 96 * 64 * 4);
        assert!(decoded.frame_id >= 7 && decoded.frame_id < 11);
        assert!(!auto.decoder_label().is_empty());

        // Software-only preference forces built-in OpenH264 explicitly.
        let mut sw = AutoVideoDecoder::on(vec![Tier::BuiltIn]);
        let decoded_sw = decode_h264_until_output(&mut sw, 96, 64, 7, &payloads);
        assert_eq!(decoded_sw.width, 96);
        assert_eq!(decoded_sw.height, 64);
        assert_eq!(decoded_sw.backend, DecoderBackend::SoftwareOpenH264);
        assert_eq!(sw.backend(), DecoderBackend::SoftwareOpenH264);
        assert_eq!(sw.decoder_label(), "openh264");
        assert!(!sw.is_hardware());
    }

    /// Each rung that is there by itself, with sizes as a phone's window goes through them.
    #[test]
    fn a_picture_of_another_size_is_shown_without_a_failure() {
        let sizes = [(1280, 800), (1078, 2398), (540, 800), (320, 240)];
        let streams = sizes.map(|(width, height)| {
            let payloads = encode_h264_test_sequence(width.into(), height.into(), 200, 200, 200, 4);
            (width, height, payloads)
        });
        for rung in ladder() {
            let mut decoder = AutoVideoDecoder::on(vec![rung]);
            let mut held: Vec<DecodedFrame> = Vec::new();
            for (id, (width, height, payloads)) in (0..).step_by(100).zip(&streams) {
                let first = EncodedVideoFrame {
                    codec: VideoCodec::H264,
                    is_keyframe: true,
                    is_anchor: true,
                    frame_id: id,
                    stripe_y: 0,
                    width: *width,
                    height: *height,
                    reference_frame_id: id,
                    payload: payloads[0].clone(),
                    chop: None,
                };
                let shown = match decoder.decode_video(&first) {
                    Ok(shown) => shown,
                    Err(_) if held.is_empty() => break,
                    Err(err) => panic!("{rung:?} at {width}x{height}: {err}; {decoder:?}"),
                };
                assert!(
                    decoder.left.is_none(),
                    "{rung:?} failed at {width}x{height}: {decoder:?}"
                );
                let shown = shown.unwrap_or_else(|| {
                    assert!(!matches!(rung, Tier::Hardware(_)), "{rung:?} holds it back");
                    decode_h264_until_output(&mut decoder, *width, *height, id, payloads)
                });
                let size = (u32::from(*width), u32::from(*height));
                assert_eq!((shown.width, shown.height), size, "{rung:?}");
                held.push(shown);
            }
            // The pictures of a decoder that is gone are still whole.
            for picture in &held {
                let pixels = picture.pixels();
                // Near the last corner: the encoder makes up what fills its last blocks.
                let (width, height) = (picture.width as usize, picture.height as usize);
                let last = &pixels[((height - 20) * width + width - 20) * 4..][..4];
                assert!(
                    last[..3].iter().all(|part| part.abs_diff(200) < 6),
                    "{rung:?}: {last:?}"
                );
            }
        }
    }

    /// Counts what it is given.
    struct Counting(std::sync::Arc<Mutex<u32>>);

    impl VideoDecoder for Counting {
        fn decode_video(&mut self, _: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
            *self.0.lock() += 1;
            Ok(None)
        }

        fn backend(&self) -> DecoderBackend {
            DecoderBackend::VideoToolbox
        }

        fn reset(&mut self) {}
    }

    #[test]
    fn the_systems_decoder_on_the_processor_is_opened_for_one_size_too() {
        let streams = [(64, 48), (96, 64)].map(|(width, height)| {
            let payload = encode_h264_test_sequence(width, height, 40, 180, 220, 1).remove(0);
            let key = read_key_frame(VideoCodec::H264, &payload).expect("a key frame");
            (payload, key)
        });
        // Whether each kind of rung is given the frame of another size.
        let rungs = [
            (Tier::Hardware(Way::Only), 0),
            (Tier::System, 0),
            (Tier::Ffmpeg, 1),
            (Tier::BuiltIn, 1),
        ];
        for (rung, follows) in rungs {
            let count = std::sync::Arc::new(Mutex::new(0));
            let mut decoder = AutoVideoDecoder::on(vec![rung]);
            decoder.active = Some(Active {
                decoder: Box::new(Counting(std::sync::Arc::clone(&count))),
                tier: 0,
                key: streams[0].1,
                silent: 0,
                pictures: 1,
            });
            let _ = decoder.decode_video(&EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: true,
                frame_id: 1,
                stripe_y: 0,
                width: 96,
                height: 64,
                reference_frame_id: 1,
                payload: streams[1].0.clone(),
                chop: None,
            });
            assert_eq!(*count.lock(), follows, "{rung:?}");
        }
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
                chop: None,
            })
            .expect("decode jpeg")
            .expect("jpeg output");
        assert_eq!((d2.width, d2.height), (32, 16));
        assert_eq!(d2.backend, DecoderBackend::SoftwareJpeg);
        assert_eq!(decoder.backend(), DecoderBackend::SoftwareJpeg);
        assert_eq!(decoder.decoder_label(), "jpeg-software");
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
            chop: None,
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
        let mut sw = AutoVideoDecoder::on(vec![Tier::BuiltIn]);
        let av1 = EncodedVideoFrame {
            codec: VideoCodec::Av1,
            is_keyframe: true,
            is_anchor: false,
            frame_id: 52,
            stripe_y: 0,
            width: 64,
            height: 48,
            reference_frame_id: 0,
            payload: Bytes::from_static(
                ability::sample(StreamFormat::plain(VideoCodec::Av1)).expect("a sample"),
            ),
            chop: None,
        };
        assert!(matches!(
            sw.decode_video(&av1),
            Err(ClientCoreError::Undecodable(format)) if format.codec == VideoCodec::Av1
        ));
    }

    /// Takes frames as it was told to: a picture, nothing, or a failure.
    struct Scripted(Vec<Result<bool>>);

    impl VideoDecoder for Scripted {
        fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
            let next = if self.0.is_empty() {
                Ok(false)
            } else {
                self.0.remove(0)
            };
            let pixel = Picture::Rgba(vec![0; 4]);
            let picture = DecodedFrame::new((1, 1), frame.frame_id, self.backend(), pixel)?;
            next.map(|shown| shown.then_some(picture))
        }

        fn backend(&self) -> DecoderBackend {
            DecoderBackend::HardwareVaapi
        }

        fn reset(&mut self) {}
    }

    fn scripted(says: Vec<Result<bool>>) -> AutoVideoDecoder {
        let mut decoder = AutoVideoDecoder::new();
        decoder.active = Some(Active {
            decoder: Box::new(Scripted(says)),
            tier: 0,
            key: KeyFrame {
                format: StreamFormat::plain(VideoCodec::H264),
                width: 320,
                height: 240,
                colors: color::Colors::default(),
            },
            silent: 0,
            pictures: 0,
        });
        decoder
    }

    fn h264(is_keyframe: bool) -> EncodedVideoFrame {
        let sample = ability::sample(StreamFormat::plain(VideoCodec::H264)).expect("a sample");
        EncodedVideoFrame {
            codec: VideoCodec::H264,
            is_keyframe,
            is_anchor: false,
            frame_id: 1,
            stripe_y: 0,
            width: 0,
            height: 0,
            reference_frame_id: 0,
            payload: Bytes::from_static(sample),
            chop: None,
        }
    }

    #[test]
    fn a_decoder_that_shows_nothing_is_left_for_the_next() {
        let mut decoder = scripted(Vec::new());
        for _ in 0..SILENT_FRAMES {
            assert!(decoder.decode_video(&h264(false)).expect("taken").is_none());
        }
        assert!(
            decoder.decode_video(&h264(false)).is_err(),
            "asks a key frame"
        );
        assert!(
            decoder.decode_video(&h264(false)).is_err(),
            "still no key frame"
        );
        assert_eq!(
            decoder.left.map(|(_, tier)| tier),
            Some(0),
            "once is forgiven"
        );
        decoder.active = scripted(vec![Err(ClientCoreError::Codec(String::new()))]).active;
        assert!(decoder.decode_video(&h264(false)).is_err());
        assert_eq!(decoder.left.map(|(_, tier)| tier), Some(1), "twice is not");
        let _ = decoder
            .decode_video(&h264(true))
            .expect("the next one takes it");
        assert_ne!(decoder.backend(), DecoderBackend::HardwareVaapi);
    }

    #[test]
    fn a_key_frame_a_decoder_fails_on_is_shown_by_another() {
        let failed = || Err(ClientCoreError::Codec(String::new()));
        let mut decoder = scripted(vec![Ok(true), failed()]);
        assert!(decoder.decode_video(&h264(false)).expect("taken").is_some());
        let _ = decoder
            .decode_video(&h264(true))
            .expect("taken over at once");
        assert!(decoder.active.is_some());
    }

    #[test]
    fn a_shared_decoder_that_fails_on_a_first_frame_is_opened_once_more() {
        let failed = || ClientCoreError::Codec(String::new());
        let unsupported = || ClientCoreError::Unsupported(String::new());
        // What the first one opened says and what the second, who has it, and how that ends.
        let cases = [
            (vec![failed()], true, 2, true),
            (vec![failed(), failed()], true, 2, false),
            (vec![failed()], false, 1, false),
            (vec![unsupported()], true, 1, false),
        ];
        for (nth, (failures, is_shared, opened, is_shown)) in cases.into_iter().enumerate() {
            let failures = Mutex::new(failures.into_iter());
            let count = std::cell::Cell::new(0);
            let shown = first_picture(&h264(true), is_shared, || {
                count.set(count.get() + 1);
                let says = failures.lock().next().map_or(Ok(true), Err);
                Ok(Box::new(Scripted(vec![says])))
            });
            let is_there = matches!(shown, Ok((_, Some(_))));
            assert_eq!((count.get(), is_there), (opened, is_shown), "case {nth}");
        }
    }

    #[test]
    fn rungs_are_named_to_find_a_fault() {
        assert_eq!(rungs(None), ladder());
        assert_eq!(rungs(Some(" ")), ladder());
        assert_eq!(
            rungs(Some("builtin, ffmpeg")),
            [Tier::Ffmpeg, Tier::BuiltIn]
        );
    }

    #[test]
    fn a_format_nothing_shows_is_named() {
        let mut decoder = AutoVideoDecoder::on(vec![Tier::BuiltIn]);
        let ten_bit = StreamFormat {
            ten_bit: true,
            ..StreamFormat::plain(VideoCodec::H264)
        };
        let frame = EncodedVideoFrame {
            payload: Bytes::from_static(ability::sample(ten_bit).expect("a sample")),
            ..h264(true)
        };
        assert!(matches!(
            decoder.decode_video(&frame),
            Err(ClientCoreError::Undecodable(format)) if format == ten_bit
        ));
        assert!(
            decoder.decode_video(&h264(true)).is_ok(),
            "another is shown"
        );
    }
}
