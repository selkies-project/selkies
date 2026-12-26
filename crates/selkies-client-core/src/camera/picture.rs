/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pictures cameras hand over, and their conversion to limited-range BT.601 I420.
//!
//! What already has those samples is only laid out anew. Anything else, a JPEG with its full range
//! or a camera of high definition with the matrix of BT.709, takes the way over RGB, where the
//! matrix and the range it came with are undone. A picture with an odd side loses its last column
//! or row, which 4:2:0 has no half sample for.

use yuv::{
    BufferStoreMut, YuvBiPlanarImage, YuvConversionMode, YuvPackedImage, YuvPlanarImage,
    YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::types::{ClientCoreError, Result};

/// The largest picture that is taken, which is the largest the H.264 encoder takes.
pub const MAX_LONG_SIDE: u32 = 3840;
/// The other side of [`MAX_LONG_SIDE`].
pub const MAX_SHORT_SIDE: u32 = 2160;

/// How a camera lays out its samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RawFormat {
    /// One JPEG a picture, which may leave out the usual Huffman tables.
    Mjpeg,
    /// 4:2:2, two pixels in four bytes: Y, U, Y, V.
    Yuyv,
    /// 4:2:0, a plane of Y and one of U and V in turn, as wide in bytes.
    Nv12,
    /// 4:2:0 in three planes, those of U and V half as wide.
    I420,
    /// Four bytes a pixel: blue, green, red, and one that says nothing.
    Bgra,
}

/// The matrix a camera's samples were made with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Matrix {
    #[default]
    Bt601,
    Bt709,
}

/// A picture as the camera has it in memory.
#[derive(Clone, Copy, Debug)]
pub struct RawPicture<'a> {
    pub format: RawFormat,
    pub width: u32,
    pub height: u32,
    /// The bytes from one row to the next, of the first plane where there are several. A JPEG has
    /// none, and says its own size.
    pub stride: u32,
    pub matrix: Matrix,
    /// Whether the samples use all of 0 to 255.
    pub full_range: bool,
    pub data: &'a [u8],
}

/// A picture in three planes of limited-range BT.601 samples, whose memory is used again.
#[derive(Clone, Debug, Default)]
pub struct I420Picture {
    width: usize,
    height: usize,
    samples: Vec<u8>,
    rgb: Vec<u8>,
}

fn unread(why: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Codec(format!("a camera's picture: {why}"))
}

/// The size a picture of this one keeps: no odd side, and one the encoder takes.
fn kept(width: u32, height: u32) -> Result<(u32, u32)> {
    let (long, short) = (width.max(height), width.min(height));
    if short < 2 || long > MAX_LONG_SIDE || short > MAX_SHORT_SIDE {
        return Err(unread(format_args!("{width}x{height} is no size for one")));
    }
    Ok((width & !1, height & !1))
}

/// The rows of a plane at `from` of `data`, no more than there are and none shorter than `width`.
fn plane(data: &[u8], from: usize, stride: usize, width: usize, rows: usize) -> Result<&[u8]> {
    let needs = stride
        .checked_mul(rows - 1)
        .and_then(|n| n.checked_add(width));
    let end = needs.and_then(|n| n.checked_add(from));
    match end {
        Some(end) if stride >= width && end <= data.len() => {
            let whole = from.saturating_add(stride.saturating_mul(rows));
            Ok(&data[from..whole.min(data.len())])
        }
        _ => Err(unread("it is shorter than its size says")),
    }
}

fn copy_rows(to: &mut [u8], from: &[u8], stride: usize, width: usize) {
    for (to, from) in to.chunks_exact_mut(width).zip(from.chunks(stride)) {
        to.copy_from_slice(&from[..width]);
    }
}

impl I420Picture {
    #[must_use]
    pub const fn width(&self) -> usize {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> usize {
        self.height
    }

    /// The planes of Y, U and V, whose rows follow each other without a gap.
    #[must_use]
    pub fn planes(&self) -> (&[u8], &[u8], &[u8]) {
        let (y, chroma) = self.samples.split_at(self.width * self.height);
        let (u, v) = chroma.split_at(chroma.len() / 2);
        (y, u, v)
    }

    fn planes_mut(&mut self, width: usize, height: usize) -> (&mut [u8], &mut [u8], &mut [u8]) {
        (self.width, self.height) = (width, height);
        self.samples.resize(width * height * 3 / 2, 0);
        let (y, chroma) = self.samples.split_at_mut(width * height);
        let (u, v) = chroma.split_at_mut(width * height / 4);
        (y, u, v)
    }

    /// Takes the samples of `raw`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] for a picture that is not what it says, or larger than
    /// any that is sent.
    pub fn take(&mut self, raw: &RawPicture<'_>) -> Result<()> {
        if raw.format == RawFormat::Mjpeg {
            return self.take_jpeg(raw.data);
        }
        let (width, height) = kept(raw.width, raw.height)?;
        let (w, h, stride) = (width as usize, height as usize, raw.stride as usize);
        // The chroma of an odd height begins after all of its rows.
        let below = stride.saturating_mul(raw.height as usize);
        let as_is = !raw.full_range && raw.matrix == Matrix::Bt601;
        let range = if raw.full_range {
            YuvRange::Full
        } else {
            YuvRange::Limited
        };
        let matrix = match raw.matrix {
            Matrix::Bt601 => YuvStandardMatrix::Bt601,
            Matrix::Bt709 => YuvStandardMatrix::Bt709,
        };
        let rgb_stride = width * 4;
        if !as_is && raw.format != RawFormat::Bgra {
            self.rgb.resize(rgb_stride as usize * h, 0);
        }
        let read = match raw.format {
            RawFormat::Mjpeg => return Ok(()),
            RawFormat::Bgra => {
                let from = plane(raw.data, 0, stride, w * 4, h)?;
                return self.take_rgb(from, raw.stride, width, height, true);
            }
            RawFormat::Yuyv => {
                let packed = YuvPackedImage {
                    yuy: plane(raw.data, 0, stride, w * 2, h)?,
                    yuy_stride: raw.stride,
                    width,
                    height,
                };
                if as_is {
                    let (y, u, v) = self.planes_mut(w, h);
                    let mut planar = planar(y, u, v, width, height);
                    return yuv::yuyv422_to_yuv420(&mut planar, &packed).map_err(unread);
                }
                yuv::yuyv422_to_rgba(&packed, &mut self.rgb, rgb_stride, range, matrix)
            }
            RawFormat::Nv12 => {
                let luma = plane(raw.data, 0, stride, w, h)?;
                let chroma = plane(raw.data, below, stride, w, h / 2)?;
                if as_is {
                    let (y, u, v) = self.planes_mut(w, h);
                    copy_rows(y, luma, stride, w);
                    let rows = u.chunks_exact_mut(w / 2).zip(v.chunks_exact_mut(w / 2));
                    for ((u, v), from) in rows.zip(chroma.chunks(stride)) {
                        let pairs = from.as_chunks::<2>().0;
                        for ((u, v), [cb, cr]) in u.iter_mut().zip(v).zip(pairs) {
                            (*u, *v) = (*cb, *cr);
                        }
                    }
                    return Ok(());
                }
                let planes = YuvBiPlanarImage {
                    y_plane: luma,
                    y_stride: raw.stride,
                    uv_plane: chroma,
                    uv_stride: raw.stride,
                    width,
                    height,
                };
                let mode = YuvConversionMode::Balanced;
                yuv::yuv_nv12_to_rgba(&planes, &mut self.rgb, rgb_stride, range, matrix, mode)
            }
            RawFormat::I420 => {
                let half = stride / 2;
                let chroma_rows = (raw.height as usize).div_ceil(2);
                let luma = plane(raw.data, 0, stride, w, h)?;
                let cb = plane(raw.data, below, half, w / 2, h / 2)?;
                let cr = plane(raw.data, below + half * chroma_rows, half, w / 2, h / 2)?;
                if as_is {
                    let (y, u, v) = self.planes_mut(w, h);
                    copy_rows(y, luma, stride, w);
                    copy_rows(u, cb, half, w / 2);
                    copy_rows(v, cr, half, w / 2);
                    return Ok(());
                }
                let planes = YuvPlanarImage {
                    y_plane: luma,
                    y_stride: raw.stride,
                    u_plane: cb,
                    u_stride: raw.stride / 2,
                    v_plane: cr,
                    v_stride: raw.stride / 2,
                    width,
                    height,
                };
                yuv::yuv420_to_rgba(&planes, &mut self.rgb, rgb_stride, range, matrix)
            }
        };
        read.map_err(unread)?;
        let rgb = std::mem::take(&mut self.rgb);
        let taken = self.take_rgb(&rgb, rgb_stride, width, height, false);
        self.rgb = rgb;
        taken
    }

    /// Takes four bytes a pixel, with blue ahead where `bgra` says so.
    fn take_rgb(
        &mut self,
        from: &[u8],
        stride: u32,
        width: u32,
        height: u32,
        bgra: bool,
    ) -> Result<()> {
        let convert = if bgra {
            yuv::bgra_to_yuv420
        } else {
            yuv::rgba_to_yuv420
        };
        let (y, u, v) = self.planes_mut(width as usize, height as usize);
        convert(
            &mut planar(y, u, v, width, height),
            from,
            stride,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )
        .map_err(unread)
    }

    fn take_jpeg(&mut self, jpeg: &[u8]) -> Result<()> {
        let options = DecoderOptions::default()
            .set_max_width(MAX_LONG_SIDE as usize)
            .set_max_height(MAX_LONG_SIDE as usize)
            .jpeg_set_out_colorspace(ColorSpace::RGBA);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
        decoder.decode_headers().map_err(unread)?;
        let (width, height) = decoder.dimensions().ok_or_else(|| unread("no size"))?;
        let (width, height) = (
            u32::try_from(width).map_err(unread)?,
            u32::try_from(height).map_err(unread)?,
        );
        let (even_width, even_height) = kept(width, height)?;
        let mut rgb = std::mem::take(&mut self.rgb);
        rgb.resize(width as usize * height as usize * 4, 0);
        let taken = decoder
            .decode_into(&mut rgb)
            .map_err(unread)
            .and_then(|()| self.take_rgb(&rgb, width * 4, even_width, even_height, false));
        self.rgb = rgb;
        taken
    }
}

fn planar<'a>(
    y: &'a mut [u8],
    u: &'a mut [u8],
    v: &'a mut [u8],
    width: u32,
    height: u32,
) -> YuvPlanarImageMut<'a, u8> {
    YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y),
        y_stride: width,
        u_plane: BufferStoreMut::Borrowed(u),
        u_stride: width / 2,
        v_plane: BufferStoreMut::Borrowed(v),
        v_stride: width / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::software::test_helpers::encode_solid_jpeg;

    /// Red over blue, as limited-range samples of each matrix (ITU-R BT.601 and BT.709, 8 bits).
    const RED_601: [u8; 3] = [81, 90, 240];
    const BLUE_601: [u8; 3] = [41, 240, 110];
    const RED_709: [u8; 3] = [63, 102, 240];
    const BLUE_709: [u8; 3] = [32, 240, 118];

    const W: usize = 34;
    const H: usize = 18;
    /// More than a row needs, as drivers have it.
    const STRIDE: usize = 80;

    /// A picture whose upper half has one color and whose lower the other.
    fn halves(format: RawFormat, [above, below]: [[u8; 3]; 2]) -> Vec<u8> {
        let at = |row: usize, rows: usize| if row < rows / 2 { above } else { below };
        let mut out = Vec::new();
        let row = |out: &mut Vec<u8>, stride: usize, bytes: &[u8], times: usize| {
            let end = out.len() + stride;
            out.extend_from_slice(&bytes.repeat(times));
            out.resize(end, 0xee);
        };
        match format {
            RawFormat::Yuyv => {
                for r in 0..H {
                    let [y, u, v] = at(r, H);
                    row(&mut out, STRIDE, &[y, u, y, v], W / 2);
                }
            }
            RawFormat::Nv12 | RawFormat::I420 => {
                for r in 0..H {
                    row(&mut out, STRIDE, &at(r, H)[..1], W);
                }
                if format == RawFormat::Nv12 {
                    for r in 0..H / 2 {
                        row(&mut out, STRIDE, &at(r * 2, H)[1..], W / 2);
                    }
                } else {
                    for part in 1..3 {
                        for r in 0..H / 2 {
                            row(&mut out, STRIDE / 2, &[at(r * 2, H)[part]], W / 2);
                        }
                    }
                }
            }
            RawFormat::Bgra => {
                for r in 0..H {
                    let [b, g, r] = at(r, H);
                    row(&mut out, W * 4 + 8, &[b, g, r, 0], W);
                }
            }
            RawFormat::Mjpeg => unreachable!("a JPEG has no rows"),
        }
        out
    }

    fn raw(format: RawFormat, data: &[u8]) -> RawPicture<'_> {
        RawPicture {
            format,
            width: W as u32,
            height: H as u32,
            stride: if format == RawFormat::Bgra {
                W as u32 * 4 + 8
            } else {
                STRIDE as u32
            },
            matrix: Matrix::Bt601,
            full_range: false,
            data,
        }
    }

    /// Whether the picture is red above and blue below, in limited-range BT.601, within `off`.
    fn assert_halves(picture: &I420Picture, off: u8, what: &str) {
        let (y, u, v) = picture.planes();
        let (w, h) = (picture.width(), picture.height());
        for (row, wanted) in [(1, RED_601), (h - 2, BLUE_601)] {
            for column in [0, w / 2, w - 1] {
                let chroma = row / 2 * (w / 2) + column / 2;
                let got = [y[row * w + column], u[chroma], v[chroma]];
                let near = got.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) <= off);
                assert!(near, "{what}: row {row} is {got:?}, not {wanted:?}");
            }
        }
    }

    #[test]
    fn every_layout_gives_the_same_colors_the_right_way_up() {
        let mut picture = I420Picture::default();
        for format in [RawFormat::Yuyv, RawFormat::Nv12, RawFormat::I420] {
            let data = halves(format, [RED_601, BLUE_601]);
            picture.take(&raw(format, &data)).expect("taken");
            assert_eq!((picture.width(), picture.height()), (W, H));
            assert_halves(&picture, 0, &format!("{format:?}"));
        }
        let data = halves(RawFormat::Bgra, [[0, 0, 255], [255, 0, 0]]);
        picture.take(&raw(RawFormat::Bgra, &data)).expect("taken");
        assert_halves(&picture, 2, "BGRA");
    }

    #[test]
    fn a_camera_of_another_matrix_or_range_keeps_its_colors() {
        let mut picture = I420Picture::default();
        for format in [RawFormat::Yuyv, RawFormat::Nv12, RawFormat::I420] {
            let data = halves(format, [RED_709, BLUE_709]);
            let mut said = raw(format, &data);
            said.matrix = Matrix::Bt709;
            picture.take(&said).expect("taken");
            assert_halves(&picture, 3, &format!("{format:?} of BT.709"));

            let data = halves(format, [[76, 85, 255], [29, 255, 107]]);
            let mut said = raw(format, &data);
            said.full_range = true;
            picture.take(&said).expect("taken");
            assert_halves(&picture, 3, &format!("{format:?} at full range"));
        }
    }

    #[test]
    fn a_jpeg_is_brought_to_the_limited_range() {
        let mut picture = I420Picture::default();
        let jpeg = encode_solid_jpeg(32, 16, 76, 85, 255);
        let mut said = raw(RawFormat::Mjpeg, &jpeg);
        // What the driver says of the size is not asked.
        said.width = 640;
        picture.take(&said).expect("taken");
        assert_eq!((picture.width(), picture.height()), (32, 16));
        let (y, u, v) = picture.planes();
        let near = |plane: &[u8], wanted: u8| plane.iter().all(|s| s.abs_diff(wanted) <= 3);
        assert!(near(y, RED_601[0]) && near(u, RED_601[1]) && near(v, RED_601[2]));
    }

    #[test]
    fn a_picture_that_is_not_what_it_says_is_refused() {
        let mut picture = I420Picture::default();
        for format in [RawFormat::Yuyv, RawFormat::Nv12, RawFormat::I420] {
            let data = halves(format, [RED_601, BLUE_601]);
            let short = &data[..data.len() - STRIDE];
            assert!(picture.take(&raw(format, short)).is_err(), "{format:?}");
            let mut narrow = raw(format, &data);
            narrow.stride = 8;
            assert!(picture.take(&narrow).is_err(), "{format:?}, narrow");
            for (width, height) in [(0, 0), (1, 1), (u32::MAX, 2), (3840, 3840)] {
                let mut said = raw(format, &data);
                (said.width, said.height) = (width, height);
                assert!(picture.take(&said).is_err(), "{format:?} {width}x{height}");
            }
        }
        for jpeg in [&[][..], &[0xff, 0xd8], &[0xff; 64]] {
            assert!(picture.take(&raw(RawFormat::Mjpeg, jpeg)).is_err());
        }
    }

    #[test]
    fn an_odd_side_loses_its_last_row_and_column() {
        let mut picture = I420Picture::default();
        for format in [RawFormat::Yuyv, RawFormat::Nv12] {
            let data = halves(format, [RED_601, BLUE_601]);
            let mut said = raw(format, &data);
            said.width -= 1;
            picture.take(&said).expect("taken");
            assert_eq!((picture.width(), picture.height()), (W - 2, H));
            assert_halves(&picture, 0, &format!("{format:?}"));
        }
    }
}
