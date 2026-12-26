/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Tight (the community's protocol document, "Tight Encoding"): a rectangle as one color, as a JPEG,
//! or as pixels that went through a filter and one of four zlib streams.
//!
//! A rectangle opens with a byte whose low bits say which of the streams start over and whose
//! high ones name its form. The filters are none, a palette of up to 256 colors with an index of 1
//! or 8 bits a pixel, and a gradient, which sends what a pixel differs by from a guess made of its
//! neighbors. Filtered data of less than [`UNPACKED`] bytes comes as it is. A color is three bytes
//! here, red first, whatever order the client's pixel format has.
//!
//! The rectangle's size, which the framebuffer admitted, says how many plain bytes there are, so
//! compressed data is held to that and inflated a piece of a row at a time. The document bounds a
//! rectangle's width at 2048 pixels; nothing here depends on it, and servers send wider ones.
//!
//! A JPEG has to state the very size of its rectangle, checked before a pixel of it is decoded, and
//! its decoder refuses one cut short or of endless scans.

use std::array;
use std::io::Read;

use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::{JpegDecoder, SampleRatios};

use super::framebuffer::{Framebuffer, PIXEL, Pixel, Rect};
use super::inflate::{Buffers, Plain, Stream, room_for};
use super::wire;

/// Bytes of a color.
const COLOR: usize = 3;
/// Filtered data shorter than this is not compressed.
const UNPACKED: usize = 12;
/// The most pixels of a row decoded at a time, whole bytes of them in every filter.
const PIECE: usize = 4096;
/// The most pixels of a JPEG rectangle, whose decoder holds all of them at once: the document's
/// widest rectangle, as high as an 8K display is wide.
const MAX_JPEG: u32 = 1 << 24;
/// The most scans of a JPEG, each of which has the decoder go over every pixel.
const MAX_SCANS: usize = 16;

/// The connection's zlib streams and the buffers its rectangles are decoded through.
pub struct Tight {
    streams: [Stream; 4],
    buffers: Buffers,
    /// The row above the one a gradient is decoded in.
    above: Vec<[u8; COLOR]>,
    /// A JPEG came that carries the color at less than the resolution of its pixels, since this was
    /// last taken.
    pub coarse_color: bool,
}

impl Default for Tight {
    fn default() -> Self {
        Self {
            streams: array::from_fn(|_| Stream::new("Tight")),
            buffers: Buffers::default(),
            above: Vec::new(),
            coarse_color: false,
        }
    }
}

impl Tight {
    /// Decode one rectangle's data into `rect`, which the framebuffer admitted.
    pub fn decode(
        &mut self,
        from: &mut impl Read,
        fb: &mut Framebuffer,
        rect: Rect,
    ) -> Result<(), String> {
        let control = wire::u8(from)?;
        for (bit, stream) in self.streams.iter_mut().enumerate() {
            if control >> bit & 1 != 0 {
                stream.reset();
            }
        }
        match control >> 4 {
            0b1000 => {
                fb.fill(rect, pixel(wire::array(from)?));
                Ok(())
            }
            0b1001 => {
                self.coarse_color |= jpeg(from, fb, rect)?;
                Ok(())
            }
            form @ 0..=0b0111 => {
                let filter = if form & 0b0100 == 0 {
                    Filter::Copy
                } else {
                    Filter::read(from)?
                };
                self.filtered(from, fb, rect, usize::from(form & 0b0011), &filter)
            }
            form => Err(format!("Tight: a rectangle of the unknown form {form}")),
        }
    }

    /// Decode pixels that went through `filter` and, unless they are few, the zlib stream `stream`.
    fn filtered(
        &mut self,
        from: &mut impl Read,
        fb: &mut Framebuffer,
        rect: Rect,
        stream: usize,
        filter: &Filter,
    ) -> Result<(), String> {
        let plain = filter.bytes(usize::from(rect.w)) * usize::from(rect.h);
        let mut data = if plain < UNPACKED {
            let mut bytes = [0; UNPACKED];
            wire::fill(from, &mut bytes[..plain])?;
            Data::Sent { bytes, at: 0 }
        } else {
            let length = length(from)?;
            if length as u64 > room_for(plain as u64) {
                return Err(format!(
                    "Tight: {length} compressed bytes for a {}x{} rectangle",
                    rect.w, rect.h
                ));
            }
            let stream = &mut self.streams[stream];
            Data::Packed(Plain::new(from, length, stream, &mut self.buffers))
        };
        self.above.clear();
        if matches!(filter, Filter::Gradient) {
            self.above.resize(usize::from(rect.w), [0; COLOR]);
        }
        let columns = rect.columns();
        for y in rect.rows() {
            let row = fb.row_mut(&columns, y).as_chunks_mut::<PIXEL>().0;
            let (mut left, mut corner) = ([0; COLOR], [0; COLOR]);
            for (i, onto) in row.chunks_mut(PIECE).enumerate() {
                let bytes = data.bytes(filter.bytes(onto.len()))?;
                match filter {
                    Filter::Copy => {
                        for (onto, &color) in onto.iter_mut().zip(bytes.as_chunks().0) {
                            *onto = pixel(color);
                        }
                    }
                    Filter::Palette(colors) if colors.len() == 2 => {
                        for (x, onto) in onto.iter_mut().enumerate() {
                            // The leftmost pixel is a byte's highest bit.
                            *onto = colors[usize::from(bytes[x / 8] >> (7 - x % 8) & 1)];
                        }
                    }
                    Filter::Palette(colors) => {
                        for (onto, &index) in onto.iter_mut().zip(bytes) {
                            *onto = *colors.get(usize::from(index)).ok_or_else(|| {
                                format!("Tight: color {index} of a palette of {}", colors.len())
                            })?;
                        }
                    }
                    Filter::Gradient => {
                        let above = &mut self.above[i * PIECE..];
                        let differences = bytes.as_chunks::<COLOR>().0;
                        for ((onto, above), difference) in
                            onto.iter_mut().zip(above).zip(differences)
                        {
                            let color = array::from_fn(|c| {
                                let guess =
                                    i16::from(left[c]) + i16::from(above[c]) - i16::from(corner[c]);
                                (guess.clamp(0, 255) as u8).wrapping_add(difference[c])
                            });
                            corner = *above;
                            *above = color;
                            left = color;
                            *onto = pixel(color);
                        }
                    }
                }
            }
        }
        match data {
            Data::Sent { .. } => Ok(()),
            Data::Packed(plain) => plain.finish(),
        }
    }
}

/// What pixels went through before they were compressed.
enum Filter {
    Copy,
    /// The colors the indices name, 2 to 256 of them.
    Palette(Vec<Pixel>),
    Gradient,
}

impl Filter {
    /// Read a filter's number, and a palette's colors.
    fn read(from: &mut impl Read) -> Result<Self, String> {
        match wire::u8(from)? {
            0 => Ok(Self::Copy),
            1 => {
                let last = wire::u8(from)?;
                if last == 0 {
                    return Err("Tight: a palette of one color".to_string());
                }
                let colors = (0..=last).map(|_| wire::array(from).map(pixel));
                colors.collect::<Result<_, _>>().map(Self::Palette)
            }
            2 => Ok(Self::Gradient),
            other => Err(format!("Tight: the unknown filter {other}")),
        }
    }

    /// The bytes a row of `pixels` takes.
    fn bytes(&self, pixels: usize) -> usize {
        match self {
            Self::Copy | Self::Gradient => pixels * COLOR,
            Self::Palette(colors) if colors.len() == 2 => pixels.div_ceil(8),
            Self::Palette(_) => pixels,
        }
    }
}

/// A rectangle's filtered data.
enum Data<'a, R> {
    /// Few enough to have come as they are.
    Sent {
        bytes: [u8; UNPACKED],
        at: usize,
    },
    Packed(Plain<'a, R>),
}

impl<R: Read> Data<'_, R> {
    /// The next `count` bytes of the data.
    fn bytes(&mut self, count: usize) -> Result<&[u8], String> {
        match self {
            Self::Sent { bytes, at } => {
                *at += count;
                Ok(&bytes[*at - count..*at])
            }
            Self::Packed(plain) => plain.bytes(count),
        }
    }
}

/// A color as the framebuffer holds it.
fn pixel([r, g, b]: [u8; COLOR]) -> Pixel {
    [b, g, r, 0]
}

/// Read a length in the one to three bytes it is written in, the lowest seven bits first and a
/// byte's highest saying whether another follows; the third has eight, so none passes 4 MiB.
fn length(from: &mut impl Read) -> Result<usize, String> {
    let mut length = 0;
    for shift in [0, 7] {
        let byte = usize::from(wire::u8(from)?);
        length |= (byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(length);
        }
    }
    Ok(length | usize::from(wire::u8(from)?) << 14)
}

/// Decode a JPEG into `rect`.
fn jpeg(from: &mut impl Read, fb: &mut Framebuffer, rect: Rect) -> Result<bool, String> {
    if rect.is_empty() || rect.area() > MAX_JPEG {
        return Err(format!("Tight: a JPEG for {}x{} pixels", rect.w, rect.h));
    }
    let mut packed = vec![0; length(from)?];
    wire::fill(from, &mut packed)?;
    // The decoder's own limit is for progressive ones alone. Coded data has no such pair of bytes.
    let scans = packed.windows(2).filter(|pair| *pair == [0xff, 0xda]);
    if scans.count() > MAX_SCANS {
        return Err(format!("Tight: a JPEG of more than {MAX_SCANS} scans"));
    }
    let (width, height) = (usize::from(rect.w), usize::from(rect.h));
    let options = DecoderOptions::default()
        .set_max_width(width)
        .set_max_height(height)
        .set_strict_mode(true)
        .jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(&packed), options);
    let broken = |e| format!("Tight: a JPEG that cannot be decoded: {e}");
    decoder.decode_headers().map_err(broken)?;
    if decoder.info().map(|info| (info.width, info.height)) != Some((rect.w, rect.h)) {
        return Err(format!(
            "Tight: a JPEG of another size than its {width}x{height} rectangle"
        ));
    }
    let coarse_color = decoder
        .info()
        .is_some_and(|info| info.sample_ratio != SampleRatios::None);
    let mut pixels = vec![0; width * height * PIXEL];
    decoder.decode_into(&mut pixels).map_err(broken)?;
    let columns = rect.columns();
    for (y, row) in rect.rows().zip(pixels.chunks_exact(width * PIXEL)) {
        fb.row_mut(&columns, y).copy_from_slice(row);
    }
    Ok(coarse_color)
}

#[cfg(test)]
mod tests {
    use flate2::{Compress, Compression, FlushCompress};

    use super::*;

    const AT: Rect = Rect::new(3, 2, 5, 3);

    /// The pixels of `rect` as red, green, and blue, row after row.
    fn colors(fb: &Framebuffer, rect: Rect) -> Vec<[u8; COLOR]> {
        let width = usize::from(fb.width());
        let pixels = fb.pixels().as_chunks::<PIXEL>().0;
        rect.rows()
            .flat_map(|y| rect.columns().map(move |x| y * width + x))
            .map(|at| pixels[at])
            .map(|[b, g, r, _]| [r, g, b])
            .collect()
    }

    /// Decode `wire` as one rectangle at `rect` of a 20x20 framebuffer, which takes all of it.
    fn decode(tight: &mut Tight, rect: Rect, wire: &[u8]) -> Result<Vec<[u8; COLOR]>, String> {
        let mut fb = Framebuffer::new(20, 20).unwrap();
        let mut from = wire;
        tight.decode(&mut from, &mut fb, rect)?;
        assert!(from.is_empty(), "the rectangle's bytes were all read");
        Ok(colors(&fb, rect))
    }

    fn once(rect: Rect, wire: &[u8]) -> Result<Vec<[u8; COLOR]>, String> {
        decode(&mut Tight::default(), rect, wire)
    }

    /// `data` as a zlib stream begins with it: one stored block, flushed, and its length.
    fn stored(data: &[u8]) -> Vec<u8> {
        let length = data.len() as u8;
        let head = [length + 12, 0x78, 0x01, 0, length, 0, !length, 0xff];
        [&head[..], data, &[0, 0, 0, 0xff, 0xff]].concat()
    }

    /// The server's end of one of the streams.
    struct Packer(Compress);

    impl Packer {
        fn new() -> Self {
            Self(Compress::new(Compression::default(), true))
        }

        fn pack(&mut self, plain: &[u8]) -> Vec<u8> {
            let mut packed = Vec::with_capacity(plain.len() + 1024);
            self.0
                .compress_vec(plain, &mut packed, FlushCompress::Sync)
                .unwrap();
            let length = packed.len();
            let head = [
                length as u8 | 0x80,
                (length >> 7) as u8 | 0x80,
                (length >> 14) as u8,
            ];
            [&head[..], &packed].concat()
        }
    }

    #[test]
    fn a_length_takes_one_to_three_bytes() {
        for (bytes, expected) in [
            (&[0][..], 0),
            (&[127], 127),
            (&[0x80, 1], 128),
            // The document's own example.
            (&[0x90, 0x4e], 10_000),
            (&[0xff, 0x7f], 16_383),
            (&[0x80, 0x80, 1], 16_384),
            (&[0xff, 0xff, 0xff], 4_194_303),
        ] {
            let mut from = bytes;
            assert_eq!(length(&mut from).unwrap(), expected);
            assert!(from.is_empty());
        }
        assert!(length(&mut &[0x80][..]).is_err());
    }

    #[test]
    fn a_filled_rectangle_is_one_color_with_red_first() {
        let mut fb = Framebuffer::new(20, 20).unwrap();
        Tight::default()
            .decode(&mut &[0x80, 1, 2, 3][..], &mut fb, AT)
            .unwrap();
        assert_eq!(colors(&fb, AT), [[1, 2, 3]; 15]);
        let first = (2 * 20 + 3) * PIXEL;
        assert_eq!(fb.pixels()[first - 4..first + 4], [0, 0, 0, 0, 3, 2, 1, 0]);
    }

    #[test]
    fn data_of_less_than_twelve_bytes_comes_as_it_is() {
        let rect = Rect::new(4, 4, 3, 1);
        let pixels = [[1, 2, 3], [4, 5, 6], [7, 8, 9]];
        let wire = |head: &[u8]| [head, pixels.as_flattened()].concat();
        assert_eq!(once(rect, &wire(&[0x00])).unwrap(), pixels);
        assert_eq!(once(rect, &wire(&[0x70, 0])).unwrap(), pixels);
        // Twelve are compressed.
        let four = [pixels.as_flattened(), &[10, 11, 12]].concat();
        let wire = [&[0x00][..], &stored(&four)].concat();
        let decoded = once(Rect::new(0, 0, 2, 2), &wire).unwrap();
        assert_eq!(decoded.as_flattened(), four);
        assert!(once(rect, &[0x00, 1, 2]).is_err());
    }

    #[test]
    fn a_palette_of_two_takes_a_bit_and_a_larger_one_a_byte() {
        let (a, b, c) = ([1, 1, 1], [2, 2, 2], [3, 3, 3]);
        let head = |last: u8| [&[0x40, 1, last][..], &a, &b].concat();
        let rect = Rect::new(0, 0, 9, 2);
        let wire = [&head(1)[..], &[0b0100_0001, 0b1000_0000, 0, 0x7f]].concat();
        let mut expected = [a; 18];
        (expected[1], expected[7], expected[8]) = (b, b, b);
        assert_eq!(once(rect, &wire).unwrap(), expected);

        let indices = [0, 1, 2, 2, 1, 0, 0, 0, 0, 1, 1, 1, 2, 2, 2];
        let wire = [&head(2)[..], &c, &stored(&indices)].concat();
        let expected = indices.map(|i| [a, b, c][usize::from(i)]);
        assert_eq!(once(AT, &wire).unwrap(), expected);

        let past = [&head(2)[..], &c, &[0, 3]].concat();
        let refused = once(Rect::new(0, 0, 2, 1), &past).unwrap_err();
        assert!(refused.contains("color 3 of a palette of 3"), "{refused}");
        assert!(once(rect, &[0x40, 1, 0, 1, 1, 1]).is_err(), "one color");
    }

    /// Worked by hand from the document's formula, the last pixel's guess past both ends of a
    /// color's range.
    #[test]
    fn a_gradient_adds_to_a_guess_from_the_pixels_around() {
        let pixels = [[100, 0, 255], [200, 10, 0], [0, 250, 0], [50, 0, 100]];
        let differences = [100, 0, 255, 100, 10, 1, 156, 250, 1, 206, 1, 100];
        let wire = [&[0x40, 2][..], &stored(&differences)].concat();
        assert_eq!(once(Rect::new(7, 7, 2, 2), &wire).unwrap(), pixels);
    }

    /// Packed by another program, whose bytes another client decodes to the same picture.
    #[test]
    fn a_gradient_packed_elsewhere_gives_its_picture() {
        #[rustfmt::skip]
        let wire = [
            0x60, 0x02, 0x1e, 0x78, 0xda, 0x62, 0x60, 0xf8, 0xcf, 0xc9, 0xc8, 0x40,
            0x12, 0x62, 0x90, 0xff, 0xcb, 0x40, 0x2a, 0x18, 0xd5, 0x42, 0x2d, 0x2d,
            0x8c, 0x38, 0x75, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff,
        ];
        let rect = Rect::new(0, 0, 17, 9);
        let expected: Vec<_> = rect
            .rows()
            .flat_map(|y| {
                rect.columns()
                    .map(move |x| [x * 9, y * 31 + x, 255 - y * 3])
            })
            .map(|color| color.map(|c| c as u8))
            .collect();
        assert_eq!(once(rect, &wire).unwrap(), expected);
    }

    #[test]
    fn each_stream_goes_on_until_a_rectangle_resets_it() {
        let rect = Rect::new(0, 0, 20, 20);
        let picture = |seed: u8| {
            (0..1200)
                .map(|i| (i * 7 % 251) as u8 ^ seed)
                .collect::<Vec<_>>()
        };
        let mut packers: [Packer; 4] = array::from_fn(|_| Packer::new());
        let mut tight = Tight::default();
        for round in 0..12 {
            let stream = usize::from(round % 4);
            let wire = [
                &[(round % 4) << 4][..],
                &packers[stream].pack(&picture(round)),
            ]
            .concat();
            let decoded = decode(&mut tight, rect, &wire).unwrap();
            assert_eq!(decoded.as_flattened(), picture(round), "round {round}");
        }
        // A fill resets the second and the fourth. The others go on.
        decode(&mut tight, rect, &[0b1000_1010, 0, 0, 0]).unwrap();
        (packers[1], packers[3]) = (Packer::new(), Packer::new());
        for stream in 0..4_u8 {
            let packed = packers[usize::from(stream)].pack(&picture(stream));
            let decoded = decode(&mut tight, rect, &[&[stream << 4][..], &packed].concat());
            assert_eq!(decoded.unwrap().as_flattened(), picture(stream));
        }
        // One that starts over untold is no longer the stream the client has.
        let packed = Packer::new().pack(&picture(0));
        assert!(decode(&mut tight, rect, &[&[0][..], &packed].concat()).is_err());
    }

    #[test]
    fn a_row_wider_than_a_piece_is_decoded_whole() {
        let width = PIECE as u16 * 2 + 5;
        let rect = Rect::new(0, 1, width, 2);
        let mut fb = Framebuffer::new(width, 3).unwrap();
        let bits = usize::from(width).div_ceil(8) * 2;
        let packed = Packer::new().pack(&vec![0x55; bits]);
        let wire = [&[0x40, 1, 1, 1, 1, 1, 2, 2, 2][..], &packed].concat();
        Tight::default()
            .decode(&mut &wire[..], &mut fb, rect)
            .unwrap();
        for (i, color) in colors(&fb, rect).into_iter().enumerate() {
            let x = i % usize::from(width);
            assert_eq!(color, [1 + (x % 2) as u8; 3], "{x}");
        }
        // Each pixel a step past the one before it, in every row.
        let ramp = [vec![1; rect.w.into()], vec![0; rect.w.into()]].concat();
        let ramp: Vec<u8> = ramp.into_iter().flat_map(|step| [step; 3]).collect();
        let wire = [&[0x40, 2][..], &Packer::new().pack(&ramp)].concat();
        Tight::default()
            .decode(&mut &wire[..], &mut fb, rect)
            .unwrap();
        for (i, color) in colors(&fb, rect).into_iter().enumerate() {
            let x = i % usize::from(width);
            assert_eq!(color, [(x + 1) as u8; 3], "{x}");
        }
    }

    #[test]
    fn forms_and_filters_the_document_does_not_have_are_refused() {
        for form in 0b1010..=0b1111 {
            let refused = once(AT, &[form << 4; 64]).unwrap_err();
            assert!(refused.contains("unknown form"), "{form}: {refused}");
        }
        assert!(once(AT, &[0x40, 3, 0, 0]).unwrap_err().contains("filter 3"));
    }

    #[test]
    fn data_of_another_length_than_its_pixels_is_refused() {
        let pixels = [7; 45];
        let wire = [&[0][..], &stored(&pixels)].concat();
        assert_eq!(once(AT, &wire).unwrap(), [[7; 3]; 15]);
        let short = [&[0][..], &stored(&pixels[..44])].concat();
        assert!(once(AT, &short).unwrap_err().contains("ends within"));
        assert!(once(AT, &wire[..30]).is_err(), "the connection ended");
        assert!(once(AT, &[0, 20, 9, 9, 9]).is_err(), "no zlib stream");
        // The length alone is too much for 15 pixels.
        let refused = once(AT, &[0, 0xff, 0xff, 0xff]).unwrap_err();
        assert!(refused.contains("4194303 compressed bytes"), "{refused}");
    }

    #[test]
    fn a_rectangle_that_inflates_past_its_pixels_is_refused_early() {
        let mut tight = Tight::default();
        let bomb = Packer::new().pack(&vec![0; 8 << 20]);
        let refused = decode(&mut tight, AT, &[&[0][..], &bomb].concat()).unwrap_err();
        assert!(refused.contains("goes on"), "{refused}");
        assert!(tight.streams[0].given() < 256 * 1024);
    }

    /// 16x8 pixels, the left half of one color and the right of another, by libjpeg-turbo.
    const JPEG: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x02, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x02, 0x01, 0x01, 0x01, 0x02, 0x02, 0x02, 0x02, 0x02, 0x04, 0x03, 0x02, 0x02, 0x02,
        0x02, 0x05, 0x04, 0x04, 0x03, 0x04, 0x06, 0x05, 0x06, 0x06, 0x06, 0x05, 0x06, 0x06, 0x06,
        0x07, 0x09, 0x08, 0x06, 0x07, 0x09, 0x07, 0x06, 0x06, 0x08, 0x0b, 0x08, 0x09, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x06, 0x08, 0x0b, 0x0c, 0x0b, 0x0a, 0x0c, 0x09, 0x0a, 0x0a, 0x0a, 0xff,
        0xdb, 0x00, 0x43, 0x01, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x05, 0x03, 0x03, 0x05, 0x0a,
        0x07, 0x06, 0x07, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x08,
        0x00, 0x10, 0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xff, 0xc4, 0x00,
        0x15, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x07, 0x08, 0xff, 0xc4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xc4, 0x00,
        0x17, 0x01, 0x00, 0x03, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x04, 0x07, 0x09, 0x0a, 0xff, 0xc4, 0x00, 0x14, 0x11, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff,
        0xda, 0x00, 0x0c, 0x03, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00, 0x9d, 0xc3,
        0xa9, 0x81, 0x80, 0x83, 0x66, 0xdd, 0xff, 0xd9,
    ];

    fn with_jpeg(jpeg: &[u8]) -> Vec<u8> {
        let length = [jpeg.len() as u8 | 0x80, (jpeg.len() >> 7) as u8];
        [&[0x90][..], &length, jpeg].concat()
    }

    #[test]
    fn a_jpeg_fills_its_rectangle_and_nothing_beside() {
        let rect = Rect::new(2, 3, 16, 8);
        let mut tight = Tight::default();
        let decoded = decode(&mut tight, rect, &with_jpeg(JPEG)).unwrap();
        assert!(!tight.coarse_color, "a sample of the color for each pixel");
        for (i, color) in decoded.into_iter().enumerate() {
            let painted = if i % 16 < 8 {
                [200, 40, 90]
            } else {
                [20, 180, 60]
            };
            let near = color.iter().zip(painted).all(|(a, b)| a.abs_diff(b) < 6);
            assert!(near, "{i}: {color:?}");
        }
    }

    #[test]
    fn a_jpeg_that_is_cut_short_or_of_another_size_is_refused() {
        let rect = Rect::new(0, 0, 16, 8);
        for cut in [0, 2, 100, JPEG.len() - 40, JPEG.len() - 6] {
            assert!(once(rect, &with_jpeg(&JPEG[..cut])).is_err(), "{cut}");
        }
        for (w, h) in [(15, 8), (16, 7), (17, 8), (16, 9), (8, 16), (0, 8), (16, 0)] {
            let refused = once(Rect::new(0, 0, w, h), &with_jpeg(JPEG));
            assert!(refused.is_err(), "{w}x{h}");
        }
        // One that says it is 65535 pixels high and wide is not given room for them.
        let size = JPEG.windows(2).position(|two| two == [0xff, 0xc0]).unwrap() + 5;
        let mut huge = JPEG.to_vec();
        huge[size..size + 4].fill(0xff);
        assert!(once(rect, &with_jpeg(&huge)).is_err());
    }

    /// Each has the decoder go over the picture again, and tens of thousands fit into a rectangle.
    #[test]
    fn a_jpeg_of_many_scans_is_refused() {
        let start = JPEG.windows(2).position(|two| two == [0xff, 0xda]);
        let (head, scan) = JPEG[..JPEG.len() - 2].split_at(start.unwrap());
        let many = [head, &scan.repeat(MAX_SCANS + 1), &[0xff, 0xd9]].concat();
        let refused = once(Rect::new(0, 0, 16, 8), &with_jpeg(&many)).unwrap_err();
        assert!(refused.contains("more than 16 scans"), "{refused}");
    }

    #[test]
    fn a_jpeg_for_more_pixels_than_its_decoder_may_hold_is_refused_unread() {
        let mut fb = Framebuffer::new(8192, 4096).unwrap();
        let mut from = &with_jpeg(JPEG)[..];
        let refused = Tight::default().decode(&mut from, &mut fb, Rect::new(0, 0, 8192, 4096));
        assert!(refused.unwrap_err().contains("8192x4096"));
        assert_eq!(from.len(), JPEG.len() + 2);
    }
}
