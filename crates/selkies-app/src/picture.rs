/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pictures on their way between a clipboard, which holds pixels, and a session, which takes files.
//!
//! Whoever copied a picture says how large it is: that is looked at before memory is taken for it.

use std::io::Cursor;

use image::{ImageFormat, ImageReader};
use png::{BitDepth, ColorType, Compression, Decoder, Encoder, Limits, Transformations};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// The longest side, and the most pixels, which is more than a screen of 8K has.
const LONGEST: usize = 16_384;
const MOST: usize = 40_000_000;

/// The pixels of a picture, red, green, blue, and alpha of each in turn, a row at a time.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Picture {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Picture({}x{})", self.width, self.height)
    }
}

/// The bytes the pixels of a picture take, for one that is taken.
fn room(width: usize, height: usize) -> Result<usize, String> {
    let all = width.saturating_mul(height);
    if all == 0 || all > MOST || width.max(height) > LONGEST {
        return Err(format!("a picture of {width}x{height} is not taken"));
    }
    Ok(all * 4)
}

impl Picture {
    /// The picture `pixels` are, where they are one of that size.
    pub fn new(width: usize, height: usize, pixels: Vec<u8>) -> Result<Picture, String> {
        if room(width, height)? != pixels.len() {
            return Err(format!("{} bytes are no {width}x{height}", pixels.len()));
        }
        Ok(Picture {
            width,
            height,
            pixels,
        })
    }

    /// Its width and its height.
    #[must_use]
    pub const fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Its pixels.
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// The picture as a PNG.
    pub fn png(&self) -> Result<Vec<u8>, String> {
        let side = |side: usize| u32::try_from(side).map_err(|e| e.to_string());
        let mut file = Vec::new();
        let mut encoder = Encoder::new(&mut file, side(self.width)?, side(self.height)?);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        encoder.set_compression(Compression::Fast);
        let written = encoder.write_header().and_then(|mut writer| {
            writer.write_image_data(&self.pixels)?;
            writer.finish()
        });
        written.map_err(|e| e.to_string())?;
        Ok(file)
    }
}

/// Reads a PNG or a JPEG, whichever its first bytes say it is.
pub fn read(file: &[u8]) -> Result<Picture, String> {
    if file.starts_with(b"\x89PNG\r\n\x1a\n") {
        read_png(file)
    } else if file.starts_with(&[0xff, 0xd8]) {
        read_jpeg(file)
    } else if file.starts_with(b"BM") {
        read_as(file, ImageFormat::Bmp)
    } else if file.starts_with(b"RIFF") && file.get(8..12) == Some(b"WEBP") {
        read_as(file, ImageFormat::WebP)
    } else {
        Err("a picture of an unknown kind".to_owned())
    }
}

fn read_as(file: &[u8], format: ImageFormat) -> Result<Picture, String> {
    let reader = || ImageReader::with_format(Cursor::new(file), format);
    let size = reader().into_dimensions().map_err(|e| e.to_string())?;
    let side = |side: u32| usize::try_from(side).unwrap_or(usize::MAX);
    let (width, height) = (side(size.0), side(size.1));
    let all = room(width, height)?;
    let mut limits = image::Limits::default();
    // Its own pixels, and those it is made of.
    limits.max_alloc = u64::try_from(all).ok().map(|all| 3 * all);
    let mut reader = reader();
    reader.limits(limits);
    let picture = reader.decode().map_err(|e| e.to_string())?;
    Picture::new(width, height, picture.into_rgba8().into_raw())
}

fn read_png(file: &[u8]) -> Result<Picture, String> {
    let limits = Limits { bytes: MOST * 4 };
    let mut decoder = Decoder::new_with_limits(Cursor::new(file), limits);
    decoder.set_transformations(Transformations::normalize_to_color8() | Transformations::ALPHA);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let size = |side: u32| usize::try_from(side).unwrap_or(usize::MAX);
    let (width, height) = (size(reader.info().width), size(reader.info().height));
    let mut pixels = vec![0; room(width, height)?];
    let frame = reader.next_frame(&mut pixels).map_err(|e| e.to_string())?;
    match frame.color_type {
        ColorType::Rgba => {}
        ColorType::GrayscaleAlpha => {
            // Spread from the end, where nothing is that is still to be read.
            for at in (0..width * height).rev() {
                let (gray, alpha) = (pixels[at * 2], pixels[at * 2 + 1]);
                pixels[at * 4..at * 4 + 4].copy_from_slice(&[gray, gray, gray, alpha]);
            }
        }
        other => return Err(format!("a PNG read as {other:?}")),
    }
    Picture::new(width, height, pixels)
}

fn read_jpeg(file: &[u8]) -> Result<Picture, String> {
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(LONGEST)
        .set_max_height(LONGEST);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(file), options);
    decoder.decode_headers().map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions().unwrap_or_default();
    room(width, height)?;
    let pixels = decoder.decode().map_err(|e| e.to_string())?;
    Picture::new(width, height, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(color: ColorType, depth: BitDepth, size: (u32, u32), data: &[u8]) -> Vec<u8> {
        let mut file = Vec::new();
        let mut encoder = Encoder::new(&mut file, size.0, size.1);
        encoder.set_color(color);
        encoder.set_depth(depth);
        if color == ColorType::Indexed {
            encoder.set_palette(vec![1, 2, 3, 4, 5, 6]);
        }
        let mut writer = encoder.write_header().expect("a header");
        writer.write_image_data(data).expect("pixels");
        writer.finish().expect("a file");
        file
    }

    #[test]
    fn a_picture_is_the_same_after_it_was_a_file() {
        let pixels: Vec<u8> = (0..48).collect();
        let picture = Picture::new(4, 3, pixels).expect("a picture");
        let file = picture.png().expect("packed");
        assert_eq!(read(&file).expect("read"), picture);
    }

    #[test]
    fn every_kind_of_png_is_read_as_the_pixels_it_shows() {
        use BitDepth::{Eight, One, Sixteen};
        let read = |color, depth, data: &[u8]| {
            let file = packed(color, depth, (2, 1), data);
            read(&file).expect("read").pixels().to_vec()
        };
        let gray = [7, 7, 7, 255, 9, 9, 9, 255];
        assert_eq!(read(ColorType::Grayscale, Eight, &[7, 9]), gray);
        assert_eq!(read(ColorType::Grayscale, Sixteen, &[7, 0, 9, 0]), gray);
        let faint = [7, 7, 7, 1, 9, 9, 9, 2];
        assert_eq!(read(ColorType::GrayscaleAlpha, Eight, &[7, 1, 9, 2]), faint);
        let color = [1, 2, 3, 255, 4, 5, 6, 255];
        assert_eq!(read(ColorType::Rgb, Eight, &[1, 2, 3, 4, 5, 6]), color);
        assert_eq!(read(ColorType::Indexed, One, &[0b0100_0000]), color);
    }

    #[test]
    fn the_pictures_of_older_and_newer_programs_are_read_too() {
        let pixels = [255, 0, 0, 255, 0, 0, 255, 128, 9, 8, 7, 0];
        for (format, seen) in [(ImageFormat::Bmp, 12), (ImageFormat::WebP, 12)] {
            let picture = image::RgbaImage::from_raw(3, 1, pixels.to_vec()).expect("a picture");
            let mut file = Cursor::new(Vec::new());
            picture.write_to(&mut file, format).expect("packed");
            let file = file.into_inner();
            let picture = read(&file).expect("read");
            assert_eq!(picture.size(), (3, 1));
            assert_eq!(picture.pixels()[..seen], pixels[..seen], "{format:?}");
            for end in 0..file.len() {
                // Cut short anywhere it is refused or shown in part, and nothing breaks.
                let _ = read(&file[..end]);
            }
        }
        // One that says it is 60,000 pixels wide and high.
        let mut large = b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
        for side in [60_000i32, 60_000] {
            large.extend(side.to_le_bytes());
        }
        large.extend([1, 0, 24, 0]);
        large.resize(200, 0);
        assert!(read(&large).expect_err("refused").contains("60000x60000"));
    }

    #[test]
    fn a_picture_that_says_it_is_enormous_takes_no_memory() {
        let mut file = Vec::new();
        let encoder = Encoder::new(&mut file, 65_535, 65_535);
        let mut writer = encoder.write_header().expect("a header");
        writer
            .write_chunk(png::chunk::IDAT, &[0; 9])
            .expect("begun");
        drop(writer);
        assert!(read(&file).expect_err("refused").contains("65535x65535"));
        assert!(Picture::new(0, 5, Vec::new()).is_err());
        assert!(Picture::new(2, 2, vec![0; 15]).is_err());
        assert!(read(b"GIF89a").is_err());
    }
}
