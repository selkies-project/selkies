/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Decoded video frame representation, backend identifiers, bounds validation, and SIMD YUV-to-RGBA
//! color-space conversion helpers.
//!
//! Every video decoder backend in [`crate::decode`] outputs [`DecodedFrame`] values validated
//! against [`MAX_DECODED_DIMENSION`] so malformed or malicious bitstreams cannot trigger
//! out-of-memory allocations. Planar I420 and semi-planar NV12 surfaces are converted to packed
//! RGBA8 through the SIMD-accelerated `yuv` crate using BT.709 limited-range matrices by default.

use std::fmt;

use yuv::{
    YuvBiPlanarImage, YuvConversionMode, YuvPlanarImage, YuvRange, YuvStandardMatrix,
    yuv_nv12_to_rgba, yuv420_to_rgba, yuv444_to_rgba,
};

use crate::types::{ClientCoreError, Result};

/// Maximum decoded frame width or height accepted by any decoder or compositor (`8192` pixels).
///
/// Caps per-frame RGBA8 allocations at `8192 * 8192 * 4` bytes (256 MiB) to prevent OOM attacks
/// from corrupted or adversarial bitstream headers.
pub const MAX_DECODED_DIMENSION: u32 = 8192;

/// Maximum encoded video payload size accepted by a single decode call (64 MiB).
pub const MAX_ENCODED_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Pixel layout of a [`DecodedFrame`]'s byte buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// Packed 8-bit red, green, blue, alpha (`4` bytes per pixel).
    Rgba8,
    /// Packed 8-bit blue, green, red, alpha (`4` bytes per pixel).
    Bgra8,
    /// Semi-planar 4:2:0 YUV with full-resolution Y plane followed by interleaved UV plane.
    Nv12,
    /// Planar 4:2:0 YUV with separate Y, U, and V planes.
    I420,
}

impl PixelFormat {
    /// Returns the bytes per pixel for packed 4-channel formats, or `None` for planar YUV formats.
    #[must_use]
    pub const fn packed_bytes_per_pixel(self) -> Option<usize> {
        match self {
            Self::Rgba8 | Self::Bgra8 => Some(4),
            Self::Nv12 | Self::I420 => None,
        }
    }
}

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

    /// Returns a concise, stable human-readable identifier for logs and telemetry.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HardwareVaapi => "vaapi",
            Self::HardwareNvdec => "nvdec",
            Self::HardwareVideoToolbox => "videotoolbox",
            Self::HardwareMediaFoundation => "mediafoundation",
            Self::HardwareMediaCodec => "mediacodec",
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

/// Decoded video frame ready for GPU upload, software presentation, or still-screen compositing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Row stride in bytes for the primary plane (for packed `Rgba8`, `width * 4`).
    pub stride: u32,
    /// Pixel format of [`Self::pixels`].
    pub format: PixelFormat,
    /// Raw pixel bytes laid out according to [`Self::format`] and [`Self::stride`].
    pub pixels: Vec<u8>,
    /// Wrapping 16-bit Selkies frame identifier carried from the encoded input.
    pub frame_id: u16,
    /// Presentation timestamp in microseconds (`0` when unspecified by the wire header).
    pub pts_us: u64,
    /// Decoder backend that produced this frame.
    pub backend: DecoderBackend,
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

fn validate_plane(name: &str, plane: &[u8], stride: u32, row_bytes: u32, rows: u32) -> Result<()> {
    if stride < row_bytes {
        return Err(ClientCoreError::Codec(format!(
            "{name} plane stride {stride} is smaller than row width {row_bytes}"
        )));
    }
    let stride_usize = usize::try_from(stride)
        .map_err(|_| ClientCoreError::Codec(format!("{name} stride exceeds usize")))?;
    let row_bytes_usize = usize::try_from(row_bytes)
        .map_err(|_| ClientCoreError::Codec(format!("{name} row bytes exceed usize")))?;
    let rows_usize = usize::try_from(rows)
        .map_err(|_| ClientCoreError::Codec(format!("{name} row count exceeds usize")))?;
    let required = if rows_usize == 0 {
        0
    } else {
        stride_usize
            .checked_mul(rows_usize - 1)
            .and_then(|n| n.checked_add(row_bytes_usize))
            .ok_or_else(|| ClientCoreError::Codec(format!("{name} plane byte length overflow")))?
    };
    if plane.len() < required {
        return Err(ClientCoreError::Codec(format!(
            "{name} plane too short: got {} bytes, need at least {required}",
            plane.len()
        )));
    }
    Ok(())
}

/// Converts a planar I420 (YUV 4:2:0) image into tightly packed RGBA8 using SIMD acceleration
/// (`YuvRange::Limited`, `YuvStandardMatrix::Bt709`).
///
/// # Errors
///
/// Returns [`ClientCoreError::Codec`] when dimensions exceed [`MAX_DECODED_DIMENSION`], plane
/// strides are narrower than the image width, any plane slice is truncated, or the underlying
/// SIMD converter rejects the geometry.
#[expect(
    clippy::too_many_arguments,
    reason = "planar YUV conversion requires three plane slices, three strides, and width/height"
)]
pub fn i420_to_rgba8(
    y: &[u8],
    y_stride: u32,
    u: &[u8],
    u_stride: u32,
    v: &[u8],
    v_stride: u32,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    i420_to_rgba8_with_color(
        y,
        y_stride,
        u,
        u_stride,
        v,
        v_stride,
        width,
        height,
        YuvRange::Limited,
        YuvStandardMatrix::Bt709,
    )
}

/// Converts a planar I420 (YUV 4:2:0) image into tightly packed RGBA8 with an explicit YUV range
/// and color matrix.
///
/// # Errors
///
/// Returns [`ClientCoreError::Codec`] if dimensions or plane bounds are invalid.
#[expect(
    clippy::too_many_arguments,
    reason = "planar YUV conversion requires three plane slices, three strides, dimensions, and color metadata"
)]
pub fn i420_to_rgba8_with_color(
    y: &[u8],
    y_stride: u32,
    u: &[u8],
    u_stride: u32,
    v: &[u8],
    v_stride: u32,
    width: u32,
    height: u32,
    range: YuvRange,
    matrix: YuvStandardMatrix,
) -> Result<Vec<u8>> {
    let (rgba_stride, total_bytes) = checked_rgba_buffer_len(width, height)?;
    let chroma_w = width.div_ceil(2);
    let chroma_h = height.div_ceil(2);

    validate_plane("Y", y, y_stride, width, height)?;
    validate_plane("U", u, u_stride, chroma_w, chroma_h)?;
    validate_plane("V", v, v_stride, chroma_w, chroma_h)?;

    let mut rgba = vec![0u8; total_bytes];
    let image = YuvPlanarImage {
        y_plane: y,
        y_stride,
        u_plane: u,
        u_stride,
        v_plane: v,
        v_stride,
        width,
        height,
    };

    yuv420_to_rgba(&image, &mut rgba, rgba_stride, range, matrix)
        .map_err(|err| ClientCoreError::Codec(format!("I420 to RGBA8 conversion failed: {err}")))?;
    Ok(rgba)
}

/// Converts a planar YUV 4:4:4 image into tightly packed RGBA8 with an explicit YUV range and
/// color matrix.
///
/// # Errors
///
/// Returns [`ClientCoreError::Codec`] if dimensions or plane bounds are invalid.
#[expect(
    clippy::too_many_arguments,
    reason = "planar YUV conversion requires three plane slices, three strides, dimensions, and color metadata"
)]
pub fn i444_to_rgba8_with_color(
    y: &[u8],
    y_stride: u32,
    u: &[u8],
    u_stride: u32,
    v: &[u8],
    v_stride: u32,
    width: u32,
    height: u32,
    range: YuvRange,
    matrix: YuvStandardMatrix,
) -> Result<Vec<u8>> {
    let (rgba_stride, total_bytes) = checked_rgba_buffer_len(width, height)?;

    validate_plane("Y", y, y_stride, width, height)?;
    validate_plane("U", u, u_stride, width, height)?;
    validate_plane("V", v, v_stride, width, height)?;

    let mut rgba = vec![0u8; total_bytes];
    let image = YuvPlanarImage {
        y_plane: y,
        y_stride,
        u_plane: u,
        u_stride,
        v_plane: v,
        v_stride,
        width,
        height,
    };

    yuv444_to_rgba(&image, &mut rgba, rgba_stride, range, matrix)
        .map_err(|err| ClientCoreError::Codec(format!("I444 to RGBA8 conversion failed: {err}")))?;
    Ok(rgba)
}

/// Converts a semi-planar NV12 (YUV 4:2:0) image into tightly packed RGBA8 using SIMD fast mode
/// (`YuvRange::Limited`, `YuvStandardMatrix::Bt709`, `YuvConversionMode::Fast`).
///
/// # Errors
///
/// Returns [`ClientCoreError::Codec`] when dimensions exceed [`MAX_DECODED_DIMENSION`], plane
/// strides are too small, either plane slice is truncated, or conversion fails.
pub fn nv12_to_rgba8(
    y: &[u8],
    y_stride: u32,
    uv: &[u8],
    uv_stride: u32,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let (rgba_stride, total_bytes) = checked_rgba_buffer_len(width, height)?;
    let uv_row_bytes = width
        .div_ceil(2)
        .checked_mul(2)
        .ok_or_else(|| ClientCoreError::Codec("NV12 UV row byte width overflow".to_owned()))?;
    let chroma_h = height.div_ceil(2);

    validate_plane("Y", y, y_stride, width, height)?;
    validate_plane("UV", uv, uv_stride, uv_row_bytes, chroma_h)?;

    let mut rgba = vec![0u8; total_bytes];
    let image = YuvBiPlanarImage {
        y_plane: y,
        y_stride,
        uv_plane: uv,
        uv_stride,
        width,
        height,
    };

    yuv_nv12_to_rgba(
        &image,
        &mut rgba,
        rgba_stride,
        YuvRange::Limited,
        YuvStandardMatrix::Bt709,
        YuvConversionMode::Fast,
    )
    .map_err(|err| ClientCoreError::Codec(format!("NV12 to RGBA8 conversion failed: {err}")))?;
    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_dimensions_enforces_bounds() {
        assert!(validate_dimensions(1920, 1080).is_ok());
        assert!(validate_dimensions(MAX_DECODED_DIMENSION, MAX_DECODED_DIMENSION).is_ok());
        assert!(validate_dimensions(0, 1080).is_err());
        assert!(validate_dimensions(1920, 0).is_err());
        assert!(validate_dimensions(MAX_DECODED_DIMENSION + 1, 1080).is_err());
        assert!(validate_dimensions(1920, MAX_DECODED_DIMENSION + 1).is_err());
    }

    #[test]
    fn i420_to_rgba8_converts_neutral_gray_and_validates_bounds() {
        let (w, h) = (16u32, 16u32);
        let y = vec![128u8; (w * h) as usize];
        let u = vec![128u8; ((w / 2) * (h / 2)) as usize];
        let v = vec![128u8; ((w / 2) * (h / 2)) as usize];

        let rgba = i420_to_rgba8(&y, w, &u, w / 2, &v, w / 2, w, h).expect("convert i420");
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        for px in rgba.as_chunks::<4>().0 {
            assert!((125..=135).contains(&px[0]), "unexpected R: {}", px[0]);
            assert!((125..=135).contains(&px[1]), "unexpected G: {}", px[1]);
            assert!((125..=135).contains(&px[2]), "unexpected B: {}", px[2]);
            assert_eq!(px[3], 255);
        }

        // Truncated plane must return Err rather than panicking.
        assert!(i420_to_rgba8(&y[..10], w, &u, w / 2, &v, w / 2, w, h).is_err());
        // Oversized dimensions must be rejected cleanly.
        assert!(i420_to_rgba8(&y, 9000, &u, 4500, &v, 4500, 9000, 9000).is_err());
    }

    #[test]
    fn nv12_to_rgba8_converts_white_and_rejects_short_uv() {
        let (w, h) = (16u32, 16u32);
        let y = vec![235u8; (w * h) as usize];
        let uv = vec![128u8; (w * (h / 2)) as usize];

        let rgba = nv12_to_rgba8(&y, w, &uv, w, w, h).expect("convert nv12");
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        for px in rgba.as_chunks::<4>().0 {
            assert!(px[0] >= 250 && px[1] >= 250 && px[2] >= 250);
            assert_eq!(px[3], 255);
        }

        assert!(nv12_to_rgba8(&y, w, &uv[..4], w, w, h).is_err());
    }

    #[test]
    fn i420_and_nv12_support_padded_strides_and_i444_converts_cleanly() {
        let (w, h) = (16u32, 16u32);
        let y_stride = 32u32;
        let uv_stride = 16u32;
        let y = vec![128u8; (y_stride * h) as usize];
        let u = vec![128u8; (uv_stride * (h / 2)) as usize];
        let v = vec![128u8; (uv_stride * (h / 2)) as usize];
        let rgba =
            i420_to_rgba8(&y, y_stride, &u, uv_stride, &v, uv_stride, w, h).expect("padded i420");
        assert_eq!(rgba.len(), (w * h * 4) as usize);

        let uv_interleaved = vec![128u8; (y_stride * (h / 2)) as usize];
        let rgba_nv12 =
            nv12_to_rgba8(&y, y_stride, &uv_interleaved, y_stride, w, h).expect("padded nv12");
        assert_eq!(rgba_nv12.len(), (w * h * 4) as usize);

        let y444 = vec![235u8; (w * h) as usize];
        let u444 = vec![128u8; (w * h) as usize];
        let v444 = vec![128u8; (w * h) as usize];
        let rgba_444 = i444_to_rgba8_with_color(
            &y444,
            w,
            &u444,
            w,
            &v444,
            w,
            w,
            h,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
        )
        .expect("i444 convert");
        assert_eq!(rgba_444.len(), (w * h * 4) as usize);
        assert!(rgba_444[0] >= 250 && rgba_444[3] == 255);
    }
}
