/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The PNG offered beside a client's picture in another format, and how much of a client's picture
//! is decoded at all ([`decoder_of`]).

use std::io::Cursor;

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::metadata::Orientation;
use image::{ColorType, DynamicImage, ImageDecoder, ImageReader, ImageResult, Limits};
use log::debug;

/// A PNG of an image a client sent in another format, to offer beside it.
///
/// Chromium pastes no image type but PNG from either selection, and neither do most other
/// applications, while a picture uploaded from disk arrives as the JPEG or WebP it was saved
/// as. The pixels are decoded as the browser that sent them showed them, EXIF orientation
/// included, and deflated at the fastest level, since a clipboard copy is read once, nearby;
/// a format the decoder cannot read is offered only as it came.
///
/// Returns the PNG, or None for anything but a decodable non-PNG image.
pub fn png_beside(mime: &str, data: &[u8]) -> Option<Vec<u8>> {
    if !mime.starts_with("image/") || mime == "image/png" {
        return None;
    }
    match convert(data) {
        Ok(png) => Some(png),
        Err(e) => {
            debug!(target: "input", "clipboard {mime} offered without a PNG beside it: {e}");
            None
        }
    }
}

/// The decoder of the picture `data`, its header read, refused where the pixels that header claims
/// take more than [`Limits::default`] allows: a client says what it likes there, and a decode sizes
/// its buffer from it before it reads a pixel. `ImageReader::decode` asks the same, which a decoder
/// taken out of the reader does not.
pub fn decoder_of(data: &[u8]) -> ImageResult<impl ImageDecoder> {
    let reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    let decoder = reader.into_decoder()?;
    Limits::default().reserve(decoder.total_bytes())?;
    Ok(decoder)
}

/// Decode `data`, apply its orientation, and encode it as a PNG.
fn convert(data: &[u8]) -> ImageResult<Vec<u8>> {
    let mut decoder = decoder_of(data)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut frame = DynamicImage::from_decoder(decoder)?;
    frame.apply_orientation(orientation);
    let frame = match frame.color() {
        ColorType::L8
        | ColorType::La8
        | ColorType::Rgb8
        | ColorType::Rgba8
        | ColorType::L16
        | ColorType::La16
        | ColorType::Rgb16
        | ColorType::Rgba16 => frame,
        other if other.has_alpha() => DynamicImage::ImageRgba8(frame.to_rgba8()),
        _ => DynamicImage::ImageRgb8(frame.to_rgb8()),
    };
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive);
    frame.write_with_encoder(encoder)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of a few dozen bytes whose header claims 1.2 GB of pixels.
    #[test]
    fn a_picture_claiming_too_much_is_refused_by_its_header() {
        let mut picture = Cursor::new(Vec::new());
        image::RgbImage::new(1, 1)
            .write_to(&mut picture, image::ImageFormat::Bmp)
            .unwrap();
        let mut picture = picture.into_inner();
        assert!(convert(&picture).is_ok());
        for side in [18..22, 22..26] {
            picture[side].copy_from_slice(&20_000i32.to_le_bytes());
        }
        let refused = convert(&picture).map(|png| png.len());
        assert!(
            matches!(refused, Err(image::ImageError::Limits(_))),
            "{refused:?}"
        );
    }
}
