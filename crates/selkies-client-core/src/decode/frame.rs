/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Decoded video frame representation, backend identifiers, and bounds validation.
//!
//! Every video decoder backend in [`crate::decode`] outputs [`DecodedFrame`] values validated
//! against [`MAX_DECODED_DIMENSION`] so malformed or malicious bitstreams cannot trigger
//! out-of-memory allocations.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::chop::ChopMask;
use crate::decode::color::{Colors, Planes};
use crate::decode::hardware::CardPicture;
use crate::types::{ClientCoreError, Result};

/// Maximum decoded frame width or height accepted by any decoder or compositor (`8192` pixels).
///
/// Caps per-frame RGBA8 allocations at `8192 * 8192 * 4` bytes (256 MiB) to prevent OOM attacks
/// from corrupted or adversarial bitstream headers.
pub const MAX_DECODED_DIMENSION: u32 = 8192;

/// Maximum encoded video payload size accepted by a single decode call (64 MiB).
pub const MAX_ENCODED_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Decoder backend that produced a [`DecodedFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecoderBackend {
    /// Linux VA-API hardware video decode (`libva.so.2`).
    HardwareVaapi,
    /// NVIDIA NVDEC hardware video decode (`libnvcuvid.so.1`).
    HardwareNvdec,
    /// Apple macOS / iOS VideoToolbox hardware video decode (`VideoToolbox.framework`).
    HardwareVideoToolbox,
    /// Windows Media Foundation / D3D11VA hardware video decode (`mfplat.dll` / `d3d11.dll`).
    HardwareMediaFoundation,
    /// Android NDK MediaCodec hardware video decode (`libmediandk.so`).
    HardwareMediaCodec,
    /// Windows Media Foundation on the processor.
    MediaFoundation,
    /// Apple's VideoToolbox on the processor.
    VideoToolbox,
    /// Runtime-loaded system FFmpeg (`libavcodec` + `libavutil`) dynamic fallback decoder.
    FfmpegDynamic,
    /// Built-in permissive Cisco OpenH264 software H.264 decoder.
    SoftwareOpenH264,
    /// Built-in permissive `zune-jpeg` striped JPEG assembler.
    SoftwareJpeg,
}

impl DecoderBackend {
    /// Returns `true` when this backend represents a platform hardware video decoder.
    #[must_use]
    pub const fn is_hardware(self) -> bool {
        matches!(
            self,
            Self::HardwareVaapi
                | Self::HardwareNvdec
                | Self::HardwareVideoToolbox
                | Self::HardwareMediaFoundation
                | Self::HardwareMediaCodec
        )
    }

    /// What it is called by those who make it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::HardwareVaapi => "VA-API",
            Self::HardwareNvdec => "NVDEC",
            Self::HardwareVideoToolbox | Self::VideoToolbox => "VideoToolbox",
            Self::HardwareMediaFoundation | Self::MediaFoundation => "Media Foundation",
            Self::HardwareMediaCodec => "MediaCodec",
            Self::FfmpegDynamic => "FFmpeg",
            Self::SoftwareOpenH264 => "OpenH264",
            Self::SoftwareJpeg => "JPEG",
        }
    }

    /// Returns a concise, stable human-readable identifier for logs and telemetry.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HardwareVaapi => "vaapi",
            Self::HardwareNvdec => "nvdec",
            Self::HardwareVideoToolbox => "videotoolbox",
            Self::HardwareMediaFoundation => "mediafoundation",
            Self::HardwareMediaCodec => "mediacodec",
            Self::MediaFoundation => "mediafoundation-processor",
            Self::VideoToolbox => "videotoolbox-processor",
            Self::FfmpegDynamic => "ffmpeg-dynamic",
            Self::SoftwareOpenH264 => "openh264",
            Self::SoftwareJpeg => "jpeg-software",
        }
    }
}

impl fmt::Display for DecoderBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a decoder left its picture.
pub enum Picture {
    /// Tightly packed RGBA of 8 bits.
    Rgba(Vec<u8>),
    /// Planes in memory, in a buffer of the decoder's own.
    Planes(Box<dyn HeldPlanes>),
    /// A surface of the graphics card.
    Card(CardPicture),
}

/// Planes that are held as long as this is.
pub trait HeldPlanes: Send + Sync {
    fn planes(&self) -> Planes<'_>;
}

/// A decoded picture. It stays where the decoder left it: a host that draws with the graphics card
/// takes it from there ([`Self::picture`]), and [`Self::pixels`] brings it into memory for the
/// others.
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    /// Wrapping 16-bit Selkies frame identifier carried from the encoded input.
    pub frame_id: u16,
    /// Decoder backend that produced this frame.
    pub backend: DecoderBackend,
    /// Tells pictures apart, so that one that is on the graphics card already is not brought there
    /// again.
    serial: u64,
    /// What the samples of its planes stand for.
    pub colors: Colors,
    picture: Arc<Picture>,
    /// The picture in memory, once somebody asked.
    pixels: Arc<OnceLock<Vec<u8>>>,
    /// Optional Y-X banded chop mask paired atomically with this frame (`FRAME_CHOP`).
    pub chop: Option<Arc<ChopMask>>,
}

impl fmt::Debug for DecodedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &*self.picture {
            Picture::Rgba(_) => "RGBA".to_owned(),
            Picture::Planes(held) => format!("{:?}", held.planes().layout),
            Picture::Card(_) => "on the graphics card".to_owned(),
        };
        write!(
            f,
            "frame {} of {}x{} by {}, {kind}",
            self.frame_id, self.width, self.height, self.backend
        )
    }
}

impl DecodedFrame {
    /// A picture of the size, as the decoder left it.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the size is out of bounds, or packed pixels are
    /// fewer than it asks for.
    pub fn new(
        (width, height): (u32, u32),
        frame_id: u16,
        backend: DecoderBackend,
        picture: Picture,
    ) -> Result<Self> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let (_, length) = checked_rgba_buffer_len(width, height)?;
        if let Picture::Rgba(pixels) = &picture
            && pixels.len() != length
        {
            return Err(ClientCoreError::Codec(format!(
                "{} bytes for a picture of {width}x{height}",
                pixels.len()
            )));
        }
        Ok(Self {
            width,
            height,
            frame_id,
            backend,
            serial: SERIAL.fetch_add(1, Ordering::Relaxed),
            colors: Colors::default(),
            picture: Arc::new(picture),
            pixels: Arc::default(),
            chop: None,
        })
    }

    /// The same picture under another mask. It shares what it holds, and the serial.
    #[must_use]
    pub fn under(&self, chop: Option<Arc<ChopMask>>) -> Self {
        Self {
            picture: Arc::clone(&self.picture),
            pixels: Arc::clone(&self.pixels),
            chop,
            ..*self
        }
    }

    #[must_use]
    pub fn picture(&self) -> &Picture {
        &self.picture
    }

    /// A number no other picture has, but the same one under another mask.
    #[must_use]
    pub const fn serial(&self) -> u64 {
        self.serial
    }

    /// The picture as tightly packed RGBA of 8 bits, brought into memory and converted the first
    /// time. One that cannot be is black.
    pub fn pixels(&self) -> &[u8] {
        if let Picture::Rgba(pixels) = &*self.picture {
            return pixels;
        }
        self.pixels.get_or_init(|| {
            let pixels = match &*self.picture {
                Picture::Rgba(_) => Ok(Vec::new()),
                Picture::Planes(held) => held.planes().to_rgba8(self.colors),
                Picture::Card(card) => card
                    .read_back()
                    .and_then(|planes| planes.planes().to_rgba8(self.colors)),
            };
            pixels.unwrap_or_else(|err| {
                log::warn!(target: "decode", "a picture is not read: {err}");
                [0, 0, 0, 255].repeat(self.width as usize * self.height as usize)
            })
        })
    }
}

/// Validates that `width` and `height` are non-zero and within [`MAX_DECODED_DIMENSION`].
///
/// # Errors
///
/// Returns [`ClientCoreError::Codec`] if either dimension is zero or exceeds
/// [`MAX_DECODED_DIMENSION`].
pub fn validate_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(ClientCoreError::Codec(format!(
            "invalid decoded frame dimensions {width}x{height}: width and height must be non-zero"
        )));
    }
    if width > MAX_DECODED_DIMENSION || height > MAX_DECODED_DIMENSION {
        return Err(ClientCoreError::Codec(format!(
            "decoded frame dimensions {width}x{height} exceed maximum {MAX_DECODED_DIMENSION}x{MAX_DECODED_DIMENSION}"
        )));
    }
    Ok(())
}

/// Computes the byte length of a tightly packed RGBA8 buffer for `width` x `height` after
/// validating dimensions against [`MAX_DECODED_DIMENSION`].
///
/// # Errors
///
/// Returns [`ClientCoreError::Codec`] if dimensions are out of bounds or arithmetic overflows.
pub fn checked_rgba_buffer_len(width: u32, height: u32) -> Result<(u32, usize)> {
    validate_dimensions(width, height)?;
    let stride = width
        .checked_mul(4)
        .ok_or_else(|| ClientCoreError::Codec("RGBA stride overflow".to_owned()))?;
    let stride_usize = usize::try_from(stride)
        .map_err(|_| ClientCoreError::Codec("RGBA stride exceeds usize".to_owned()))?;
    let height_usize = usize::try_from(height)
        .map_err(|_| ClientCoreError::Codec("frame height exceeds usize".to_owned()))?;
    let total = stride_usize
        .checked_mul(height_usize)
        .ok_or_else(|| ClientCoreError::Codec("RGBA buffer size overflow".to_owned()))?;
    Ok((stride, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::color::{PlaneBuffer, PlaneLayout};

    #[test]
    fn a_picture_is_converted_when_it_is_asked_for() {
        let layout = PlaneLayout::default();
        let gray = Planes {
            width: 4,
            height: 2,
            layout,
            planes: [(&[126; 8], 4), (&[128; 2], 2), (&[128; 2], 2)],
        };
        let held = Picture::Planes(Box::new(PlaneBuffer::copy(&gray).expect("copied")));
        let backend = DecoderBackend::FfmpegDynamic;
        let frame = DecodedFrame::new((4, 2), 3, backend, held).expect("a picture");
        assert!(frame.pixels.get().is_none());
        assert_eq!(frame.pixels().len(), 4 * 2 * 4);
        assert!(frame.pixels()[0].abs_diff(128) <= 2);
        let next = DecodedFrame::new((1, 1), 4, backend, Picture::Rgba(vec![0; 4]));
        assert_ne!(next.expect("a picture").serial(), frame.serial());
        assert!(DecodedFrame::new((2, 1), 5, backend, Picture::Rgba(vec![0; 4])).is_err());
    }

    #[test]
    fn validate_dimensions_enforces_bounds() {
        assert!(validate_dimensions(1920, 1080).is_ok());
        assert!(validate_dimensions(MAX_DECODED_DIMENSION, MAX_DECODED_DIMENSION).is_ok());
        assert!(validate_dimensions(0, 1080).is_err());
        assert!(validate_dimensions(1920, 0).is_err());
        assert!(validate_dimensions(MAX_DECODED_DIMENSION + 1, 1080).is_err());
        assert!(validate_dimensions(1920, MAX_DECODED_DIMENSION + 1).is_err());
    }
}
