/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Android's decoders, through MediaCodec.
//!
//! The decoder draws onto the surface of an image reader, and a picture is one of the reader's
//! images: OpenGL draws from its memory, and its planes can be read where they are. It is asked
//! for low latency in the words of the system and in those that makers of chips have for it, which
//! a decoder that does not know them passes over. A decoder that all the same holds a picture back
//! until the next frame is left, since a desktop's last change would not be seen until the one
//! after it.

use std::mem::MaybeUninit;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ndk::hardware_buffer::{HardwareBuffer, HardwareBufferUsage};
use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;
use parking_lot::{Condvar, Mutex};

use super::packed;
use crate::decode::VideoDecoder;
use crate::decode::color::{Colors, Depth, PlaneBuffer, SpacedPlanes};
use crate::decode::format::KeyFrame;
use crate::decode::frame::{DecodedFrame, DecoderBackend, HeldPlanes, Picture};
use crate::types::{ClientCoreError, EncodedVideoFrame, Result, VideoCodec};

/// The images that may be held at a time: the one that is drawn, the one that waits to be, the one
/// that is made, and one more. Past them a picture goes to memory.
const HELD: usize = 4;
/// The time of a frame in microseconds, by which a picture is known to be of one.
const FRAME_TIME: u64 = 16_667;
/// How long the decoder may take over its first picture, while its engine starts, and over any
/// other.
const LONGEST_FIRST: Duration = Duration::from_millis(1500);
const LONGEST: Duration = Duration::from_millis(100);
/// The frames in a row that may stay without their picture before the decoder counts as one that
/// holds them back.
const MOST_LATE: u32 = 4;
/// `AIMAGE_FORMAT_YCBCR_P010`, of 10 bits.
const YCBCR_P010: i32 = 0x36;

/// What makers of chips call low latency.
const LOW_LATENCY: [&str; 7] = [
    "low-latency",
    "vendor.low-latency.enable",
    "vendor.qti-ext-dec-low-latency.enable",
    "vendor.qti-ext-dec-picture-order.enable",
    "vendor.rtc-ext-dec-low-latency.enable",
    "vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-req",
    "vdec-lowlatency",
];

fn unsupported(why: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Unsupported(why.to_string())
}

fn failed(what: &str) -> impl Fn(ndk::media_error::MediaError) -> ClientCoreError + '_ {
    move |err| ClientCoreError::Codec(format!("MediaCodec: {what}: {err}"))
}

/// The reader the decoder draws onto, which its images keep.
struct Reader {
    reader: ImageReader,
    /// The images drawn so far and not taken.
    waiting: Arc<(Mutex<usize>, Condvar)>,
    held: AtomicUsize,
}

// SAFETY: the reader locks itself, and what it calls back with is only counted.
unsafe impl Send for Reader {}
// SAFETY: as above.
unsafe impl Sync for Reader {}

impl Reader {
    fn new(key: &KeyFrame) -> Result<Self> {
        let side = |n: u32| i32::try_from(n).map_err(unsupported);
        let format = if key.format.ten_bit {
            ImageFormat::__Unknown(YCBCR_P010)
        } else {
            ImageFormat::YUV_420_888
        };
        let usage = HardwareBufferUsage::CPU_READ_OFTEN | HardwareBufferUsage::GPU_SAMPLED_IMAGE;
        let (width, height) = (side(key.width)?, side(key.height)?);
        let mut reader = ImageReader::new_with_usage(width, height, format, usage, HELD as i32 + 1)
            .map_err(failed("a reader of its pictures"))?;
        let waiting = Arc::new((Mutex::new(0), Condvar::new()));
        let count = Arc::clone(&waiting);
        reader
            .set_image_listener(Box::new(move |_| {
                *count.0.lock() += 1;
                count.1.notify_one();
            }))
            .map_err(failed("a listener for its pictures"))?;
        Ok(Self {
            reader,
            waiting,
            held: AtomicUsize::new(0),
        })
    }

    /// The next image, which the decoder has said it draws.
    fn next(self: &Arc<Self>, until: Instant) -> Result<Option<Drawn>> {
        let mut waiting = self.waiting.0.lock();
        while *waiting == 0 {
            if self.waiting.1.wait_until(&mut waiting, until).timed_out() {
                return Ok(None);
            }
        }
        *waiting -= 1;
        drop(waiting);
        match self
            .reader
            .acquire_next_image()
            .map_err(failed("a picture"))?
        {
            AcquireResult::Image(image) => {
                self.held.fetch_add(1, Ordering::AcqRel);
                Ok(Some(Drawn {
                    image,
                    reader: Arc::clone(self),
                }))
            }
            _ => Ok(None),
        }
    }
}

/// An image of the reader's, which gets it back as this is dropped.
struct Drawn {
    image: Image,
    reader: Arc<Reader>,
}

impl Drop for Drawn {
    fn drop(&mut self) {
        self.reader.held.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A picture in memory that the graphics chip and the processor both read.
pub struct CardPicture {
    drawn: Drawn,
    size: (u32, u32),
    depth: Depth,
}

// SAFETY: an image may be read and let go of on any thread, and nothing writes to it while it is
// held.
unsafe impl Send for CardPicture {}
// SAFETY: as above.
unsafe impl Sync for CardPicture {}

impl CardPicture {
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The memory, for a texture to be made of. It is there as long as this is.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the system does not hand it out.
    pub fn memory(&self) -> Result<HardwareBuffer> {
        let memory = self.drawn.image.hardware_buffer();
        memory.map_err(failed("a picture's memory"))
    }

    /// The part of the memory that is the picture, from its left and its top, each from 0 to 1.
    #[must_use]
    pub fn part(&self) -> [f32; 4] {
        let image = &self.drawn.image;
        let side = |n: ndk::media_error::Result<i32>| n.unwrap_or(1).max(1) as f32;
        let (across, down) = (side(image.width()), side(image.height()));
        let (left, top) = self.corner();
        let (left, top) = (left as f32 / across, top as f32 / down);
        let (width, height) = (self.size.0 as f32 / across, self.size.1 as f32 / down);
        [left, top, width.min(1.0 - left), height.min(1.0 - top)]
    }

    /// Where in the image the picture begins.
    fn corner(&self) -> (usize, usize) {
        let crop = self.drawn.image.crop_rect();
        crop.map_or((0, 0), |crop| {
            let side = |n: i32| usize::try_from(n).unwrap_or(0);
            (side(crop.left), side(crop.top))
        })
    }

    fn spaced(&self) -> Result<SpacedPlanes<'_>> {
        let image = &self.drawn.image;
        let (left, top) = self.corner();
        let mut planes = [(&[][..], 0, 0); 3];
        for (index, plane) in (0..).zip(&mut planes) {
            let odd = failed("a picture's plane");
            let side = |n: i32| usize::try_from(n).unwrap_or(0);
            let data = image.plane_data(index).map_err(&odd)?;
            let row = side(image.plane_row_stride(index).map_err(&odd)?);
            let step = side(image.plane_pixel_stride(index).map_err(&odd)?);
            let (left, top) = if index == 0 {
                (left, top)
            } else {
                (left / 2, top / 2)
            };
            let from = data.get(top * row + left * step..);
            *plane = (from.unwrap_or_default(), row, step);
        }
        Ok(SpacedPlanes {
            width: self.size.0,
            height: self.size.1,
            depth: self.depth,
            planes,
        })
    }

    fn copy(&self) -> Result<PlaneBuffer> {
        let spaced = self.spaced()?;
        match spaced.paired() {
            Some(planes) => PlaneBuffer::copy(&planes),
            None => spaced.copy(),
        }
    }

    /// The picture's planes, where they are if this program knows their layout, for who does not
    /// draw with the graphics chip.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the system does not hand them out.
    pub fn read_back(&self) -> Result<Box<dyn HeldPlanes + '_>> {
        let spaced = self.spaced()?;
        Ok(match spaced.paired() {
            Some(planes) if planes.check().is_ok() => Box::new(InPlace(planes)),
            _ => Box::new(spaced.copy()?),
        })
    }
}

/// Planes that are borrowed from a picture.
struct InPlace<'a>(crate::decode::color::Planes<'a>);

impl HeldPlanes for InPlace<'_> {
    fn planes(&self) -> crate::decode::color::Planes<'_> {
        self.0
    }
}

/// A stream's decoder.
struct Decoder {
    codec: MediaCodec,
    reader: Arc<Reader>,
    key: KeyFrame,
    name: String,
    frames: u64,
    pictures: u64,
    late: u32,
}

// SAFETY: a codec may be used from any thread, and one at a time uses this.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.codec.stop();
    }
}

/// Opens the system's decoder for the stream `key` begins.
///
/// # Errors
///
/// None does; what the device does not decode shows with the first frame.
pub(super) fn open(key: &KeyFrame) -> Result<Box<dyn VideoDecoder>> {
    Ok(Box::new(Waiting {
        key: *key,
        decoder: None,
    }))
}

/// A decoder that is made with its first key frame, whose head it is told of apart.
struct Waiting {
    key: KeyFrame,
    decoder: Option<Decoder>,
}

impl VideoDecoder for Waiting {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        let decoder = match &mut self.decoder {
            Some(decoder) => decoder,
            none => none.insert(Decoder::open(&self.key, &frame.payload)?),
        };
        decoder.decode(frame)
    }

    fn backend(&self) -> DecoderBackend {
        DecoderBackend::HardwareMediaCodec
    }

    fn decoder_label(&self) -> String {
        let name = self.decoder.as_ref().map(|decoder| decoder.name.clone());
        name.unwrap_or_else(|| "MediaCodec".to_owned())
    }

    fn is_hardware(&self) -> bool {
        // The names the system gives its own decoders for the processor.
        let name = self.decoder_label();
        !["c2.android.", "OMX.google.", "c2.google."]
            .iter()
            .any(|own| name.starts_with(own))
    }

    fn reset(&mut self) {
        self.decoder = None;
    }
}

impl Decoder {
    fn open(key: &KeyFrame, first: &[u8]) -> Result<Self> {
        let kind = match key.format.codec {
            VideoCodec::H264 => "video/avc",
            VideoCodec::H265 => "video/hevc",
            VideoCodec::Vp8 => "video/x-vnd.on2.vp8",
            VideoCodec::Vp9 => "video/x-vnd.on2.vp9",
            VideoCodec::Av1 => "video/av01",
            VideoCodec::Jpeg => return Err(unsupported("stripes are not Android's to decode")),
        };
        if key.format.full_color {
            return Err(unsupported(format!(
                "Android does not decode {}",
                key.format
            )));
        }
        let codec = MediaCodec::from_decoder_type(kind)
            .ok_or_else(|| unsupported(format!("this device does not decode {}", key.format)))?;
        let reader = Arc::new(Reader::new(key)?);
        let window = reader
            .reader
            .window()
            .map_err(failed("a surface for its pictures"))?;
        // What only newer decoders know, or only some makers', an old one may refuse.
        let odd = failed("this format");
        if codec
            .configure(
                &described(key, kind, first, true),
                Some(&window),
                MediaCodecDirection::Decoder,
            )
            .is_err()
        {
            codec
                .configure(
                    &described(key, kind, first, false),
                    Some(&window),
                    MediaCodecDirection::Decoder,
                )
                .map_err(&odd)?;
        }
        codec.start().map_err(&odd)?;
        Ok(Self {
            name: codec.name().unwrap_or_else(|_| "MediaCodec".to_owned()),
            codec,
            reader,
            key: *key,
            frames: 0,
            pictures: 0,
            late: 0,
        })
    }

    /// Hands a frame in.
    fn feed(&self, payload: &[u8], at: u64) -> Result<()> {
        let odd = failed("a frame of the stream");
        let DequeuedInputBufferResult::Buffer(mut buffer) =
            self.codec.dequeue_input_buffer(LONGEST).map_err(&odd)?
        else {
            return Err(ClientCoreError::Codec(
                "MediaCodec: it takes no more frames".to_owned(),
            ));
        };
        let room = buffer.buffer_mut();
        let Some(room) = room.get_mut(..payload.len()) else {
            return Err(ClientCoreError::Codec(
                "MediaCodec: a frame larger than it takes".to_owned(),
            ));
        };
        for (to, from) in room.iter_mut().zip(payload) {
            *to = MaybeUninit::new(*from);
        }
        self.codec
            .queue_input_buffer(buffer, 0, payload.len(), at, 0)
            .map_err(&odd)
    }

    /// The picture of the frame at `at`, or the newest there is once the time is over.
    fn take(&self, at: u64, until: Instant) -> Result<(Option<Drawn>, bool)> {
        let odd = failed("a picture");
        let mut newest = None;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.codec.dequeue_output_buffer(left).map_err(&odd)? {
                DequeuedOutputBufferInfoResult::Buffer(buffer) => {
                    let of = buffer.info().presentation_time_us();
                    self.codec
                        .release_output_buffer(buffer, true)
                        .map_err(&odd)?;
                    // The older one goes back before another is taken.
                    drop(newest.take());
                    newest = self.reader.next(until.max(Instant::now() + LONGEST))?;
                    if u64::try_from(of).is_ok_and(|of| of >= at) {
                        return Ok((newest, true));
                    }
                }
                DequeuedOutputBufferInfoResult::TryAgainLater if left.is_zero() => {
                    return Ok((newest, false));
                }
                _ => {}
            }
        }
    }

    fn decode(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        if frame.payload.is_empty() {
            return Ok(None);
        }
        let Some(drawn) = self.decode_now(&frame.payload)? else {
            return Ok(None);
        };
        self.pictures += 1;
        let size = (self.key.width, self.key.height);
        let picture = CardPicture {
            drawn,
            size,
            depth: if self.key.format.ten_bit {
                Depth::TenHigh
            } else {
                Depth::Eight
            },
        };
        // The last one is kept free for the next picture.
        let picture = if self.reader.held.load(Ordering::Acquire) < HELD {
            Picture::Card(picture)
        } else {
            Picture::Planes(Box::new(picture.copy()?))
        };
        let backend = DecoderBackend::HardwareMediaCodec;
        DecodedFrame::new(size, frame.frame_id, backend, picture).map(Some)
    }

    fn decode_now(&mut self, payload: &[u8]) -> Result<Option<Drawn>> {
        let at = self.frames * FRAME_TIME;
        self.frames += 1;
        self.feed(payload, at)?;
        let longest = if self.pictures == 0 {
            LONGEST_FIRST
        } else {
            LONGEST
        };
        let (picture, in_time) = self.take(at, Instant::now() + longest)?;
        self.late = if in_time { 0 } else { self.late + 1 };
        if self.late >= MOST_LATE {
            return Err(unsupported(format!("{} holds pictures back", self.name)));
        }
        Ok(picture)
    }
}

/// What the decoder is told of the stream; `wishes` are for low latency.
fn described(key: &KeyFrame, kind: &str, first: &[u8], wishes: bool) -> MediaFormat {
    let mut format = MediaFormat::new();
    format.set_str("mime", kind);
    let side = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
    format.set_i32("width", side(key.width));
    format.set_i32("height", side(key.height));
    // No frame is larger than its picture would be without compression.
    let most = key.width.saturating_mul(key.height).saturating_mul(3) / 2;
    format.set_i32("max-input-size", side(most.max(1 << 20)));
    let Colors { full_range, bt601 } = key.colors;
    format.set_i32("color-range", if full_range { 1 } else { 2 });
    format.set_i32("color-standard", if bt601 { 4 } else { 1 });
    format.set_i32("color-transfer", 3);
    const START: [u8; 4] = [0, 0, 0, 1];
    let head = packed::repack(key, true, first).head;
    let with_start = |set: &Vec<u8>| [&START, set.as_slice()].concat();
    match key.format.codec {
        VideoCodec::H264 => {
            for (name, set) in ["csd-0", "csd-1"].iter().zip(&head) {
                format.set_buffer(name, &with_start(set));
            }
        }
        VideoCodec::H265 => {
            let all: Vec<u8> = head.iter().flat_map(with_start).collect();
            format.set_buffer("csd-0", &all);
        }
        _ => {}
    }
    if wishes {
        for name in LOW_LATENCY {
            format.set_i32(name, 1);
        }
        // Realtime, and its engine as fast as it goes.
        format.set_i32("priority", 0);
        format.set_i32("operating-rate", i32::from(i16::MAX));
    }
    format
}
