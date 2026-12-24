/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! ZRLE (RFC 6143, section 7.7.6): a rectangle as 64x64 tiles, each in the cheapest of a few
//! forms, the whole compressed by one zlib stream that lasts as long as the connection.
//!
//! A tile opens with a byte naming its form: raw pixels, one color, a palette with an index of
//! 1, 2, or 4 bits a pixel, runs of a color, or runs of a palette index. Its colors are three
//! bytes ([`Plain::color`]), since the pixel format the client asks for keeps its unused byte
//! last. The form's own numbers are checked against the tile before they are used: a run may not
//! pass the tile's end, which also bounds the bytes its length is written in, and an index has to
//! be one of the palette's.
//!
//! Nothing is inflated ahead of the tile that asks for it. The rectangle's compressed length is
//! held to what its tiles could need, at most [`WINDOW`] bytes of plain data exist at a time, and
//! a rectangle whose data goes on past its last tile is refused after [`TRAILING`] bytes, so a
//! few bytes that inflate to gigabytes cost neither memory nor time. The compressed bytes behind
//! the last tile still go through the stream, which the next rectangle continues.

use std::io::Read;

use flate2::{Decompress, FlushDecompress};

use super::framebuffer::{Framebuffer, PIXEL, Pixel, Rect};
use super::wire;

/// The edge of a tile.
const TILE: u16 = 64;
/// The pixels of a whole tile.
const TILE_PIXELS: usize = 64 * 64;
/// Bytes of a color within a tile.
const COLOR: usize = 3;
/// The most colors a palette of runs has.
const MAX_PALETTE: usize = 127;
/// The most plain bytes held at once. Every read of a tile fits many times over.
const WINDOW: usize = 32 * 1024;
/// The compressed bytes taken from the connection at a time.
const CHUNK: usize = 16 * 1024;
/// The plain bytes read past behind a rectangle's last tile before it is refused.
const TRAILING: usize = 16 * 1024;

/// The connection's zlib stream and the buffers its rectangles are decoded through.
pub struct Zrle {
    stream: Decompress,
    packed: Box<[u8]>,
    plain: Box<[u8]>,
    tile: Box<[Pixel]>,
}

impl Default for Zrle {
    fn default() -> Self {
        Self {
            stream: Decompress::new(true),
            packed: vec![0; CHUNK].into(),
            plain: vec![0; WINDOW].into(),
            tile: vec![[0; PIXEL]; TILE_PIXELS].into(),
        }
    }
}

impl Zrle {
    /// Decode one rectangle's data into `rect`, which the framebuffer admitted.
    pub fn decode(
        &mut self,
        from: &mut impl Read,
        fb: &mut Framebuffer,
        rect: Rect,
    ) -> Result<(), String> {
        let length = wire::u32(from)?;
        if u64::from(length) > most_packed(rect) {
            return Err(format!(
                "ZRLE: {length} compressed bytes for a {}x{} rectangle",
                rect.w, rect.h
            ));
        }
        let mut plain = Plain {
            from,
            left: length as usize,
            stream: &mut self.stream,
            packed: &mut self.packed,
            packed_at: 0,
            packed_end: 0,
            plain: &mut self.plain,
            at: 0,
            end: 0,
        };
        for y in (0..rect.h).step_by(usize::from(TILE)) {
            for x in (0..rect.w).step_by(usize::from(TILE)) {
                let tile = Rect::new(
                    rect.x + x,
                    rect.y + y,
                    TILE.min(rect.w - x),
                    TILE.min(rect.h - y),
                );
                decode_tile(&mut plain, fb, tile, &mut self.tile)?;
            }
        }
        plain.finish()
    }
}

/// The most compressed bytes `rect` may take: every pixel a run of its own beside a full palette
/// in every tile, and room for a compressor that makes such data larger.
fn most_packed(rect: Rect) -> u64 {
    let tiles = u64::from(rect.w.div_ceil(TILE)) * u64::from(rect.h.div_ceil(TILE));
    let plain =
        u64::from(rect.area()) * (COLOR as u64 + 1) + tiles * (1 + (MAX_PALETTE * COLOR) as u64);
    plain + plain / 8 + CHUNK as u64
}

/// Decode one tile. `scratch` holds the pixels of a tile written as runs, which cross its rows.
fn decode_tile(
    plain: &mut Plain<'_, impl Read>,
    fb: &mut Framebuffer,
    tile: Rect,
    scratch: &mut [Pixel],
) -> Result<(), String> {
    let columns = tile.columns();
    let form = plain.byte()?;
    match form {
        0 => {
            for y in tile.rows() {
                let row = plain.bytes(columns.len() * COLOR)?;
                let onto = fb.row_mut(&columns, y).as_chunks_mut::<PIXEL>().0;
                for (pixel, &[b, g, r]) in onto.iter_mut().zip(row.as_chunks::<COLOR>().0) {
                    *pixel = [b, g, r, 0];
                }
            }
        }
        1 => fb.fill(tile, plain.color()?),
        2..=16 => {
            let palette = Palette::read(plain, usize::from(form))?;
            let bits = match form {
                2 => 1,
                3 | 4 => 2,
                _ => 4,
            };
            for y in tile.rows() {
                let row = plain.bytes((columns.len() * bits).div_ceil(8))?;
                let onto = fb.row_mut(&columns, y).as_chunks_mut::<PIXEL>().0;
                for (x, pixel) in onto.iter_mut().enumerate() {
                    // The leftmost pixel is in a byte's highest bits.
                    let shift = 8 - bits - (x * bits) % 8;
                    let index = (row[x * bits / 8] >> shift) & ((1 << bits) - 1);
                    *pixel = palette.color(index)?;
                }
            }
        }
        128 => {
            let pixels = &mut scratch[..tile.area() as usize];
            let mut at = 0;
            while at < pixels.len() {
                let color = plain.color()?;
                let run = plain.run(pixels.len() - at)?;
                pixels[at..at + run].fill(color);
                at += run;
            }
            place(fb, tile, pixels);
        }
        130..=255 => {
            let palette = Palette::read(plain, usize::from(form - 128))?;
            let pixels = &mut scratch[..tile.area() as usize];
            let mut at = 0;
            while at < pixels.len() {
                let entry = plain.byte()?;
                let color = palette.color(entry & 0x7f)?;
                let run = if entry & 0x80 == 0 {
                    1
                } else {
                    plain.run(pixels.len() - at)?
                };
                pixels[at..at + run].fill(color);
                at += run;
            }
            place(fb, tile, pixels);
        }
        17..=127 | 129 => {
            return Err(format!("ZRLE: a tile of the unknown form {form}"));
        }
    }
    Ok(())
}

/// Write the pixels of a tile, row after row, into the framebuffer.
fn place(fb: &mut Framebuffer, tile: Rect, pixels: &[Pixel]) {
    let columns = tile.columns();
    for (y, row) in tile.rows().zip(pixels.chunks_exact(columns.len())) {
        fb.row_mut(&columns, y).copy_from_slice(row.as_flattened());
    }
}

/// The colors a tile's indices name.
struct Palette {
    colors: [Pixel; MAX_PALETTE],
    len: usize,
}

impl Palette {
    /// The next `len` colors, at most [`MAX_PALETTE`].
    fn read(plain: &mut Plain<'_, impl Read>, len: usize) -> Result<Self, String> {
        let mut colors = [[0; PIXEL]; MAX_PALETTE];
        let bytes = plain.bytes(len * COLOR)?.as_chunks::<COLOR>().0;
        for (color, &[b, g, r]) in colors.iter_mut().zip(bytes) {
            *color = [b, g, r, 0];
        }
        Ok(Self { colors, len })
    }

    fn color(&self, index: u8) -> Result<Pixel, String> {
        self.colors[..self.len]
            .get(usize::from(index))
            .copied()
            .ok_or_else(|| format!("ZRLE: color {index} of a palette of {}", self.len))
    }
}

/// The plain data of one rectangle, inflated as its tiles ask for it.
struct Plain<'a, R> {
    from: &'a mut R,
    /// The rectangle's compressed bytes still on the connection.
    left: usize,
    stream: &'a mut Decompress,
    /// Compressed bytes taken from the connection, unread from `packed_at` to `packed_end`.
    packed: &'a mut [u8],
    packed_at: usize,
    packed_end: usize,
    /// Plain bytes, unread from `at` to `end`.
    plain: &'a mut [u8],
    at: usize,
    end: usize,
}

impl<R: Read> Plain<'_, R> {
    fn byte(&mut self) -> Result<u8, String> {
        self.bytes(1).map(|bytes| bytes[0])
    }

    /// The next color: blue, green, and red, the three low bytes of a pixel.
    fn color(&mut self) -> Result<Pixel, String> {
        let bytes = self.bytes(COLOR)?;
        Ok([bytes[0], bytes[1], bytes[2], 0])
    }

    /// The next run's length, one more than the sum of its bytes, the last of which is the first
    /// that is not 255. One that passes `room`, the pixels left in the tile, is refused at the
    /// byte that passes it.
    fn run(&mut self, room: usize) -> Result<usize, String> {
        let mut run = 1;
        loop {
            let byte = self.byte()?;
            run += usize::from(byte);
            if run > room {
                return Err("ZRLE: a run past the end of its tile".to_string());
            }
            if byte != 255 {
                return Ok(run);
            }
        }
    }

    /// The next `count` bytes, a small part of the window.
    #[inline]
    fn bytes(&mut self, count: usize) -> Result<&[u8], String> {
        if self.end - self.at < count {
            self.plain.copy_within(self.at..self.end, 0);
            self.end -= self.at;
            self.at = 0;
            while self.end < count {
                if !self.inflate()? {
                    return Err("ZRLE: a rectangle's data ends within a tile".to_string());
                }
            }
        }
        self.at += count;
        Ok(&self.plain[self.at - count..self.at])
    }

    /// Inflate more plain bytes behind the ones held, which leave room for some; false once the
    /// rectangle's data gives no more.
    fn inflate(&mut self) -> Result<bool, String> {
        loop {
            if self.packed_at == self.packed_end && self.left > 0 {
                let room = self.left.min(self.packed.len());
                let read = self
                    .from
                    .read(&mut self.packed[..room])
                    .map_err(|e| format!("read: {e}"))?;
                if read == 0 {
                    return Err("the server closed the connection".to_string());
                }
                self.left -= read;
                (self.packed_at, self.packed_end) = (0, read);
            }
            let (taken, given) = (self.stream.total_in(), self.stream.total_out());
            self.stream
                .decompress(
                    &self.packed[self.packed_at..self.packed_end],
                    &mut self.plain[self.end..],
                    FlushDecompress::None,
                )
                .map_err(|e| format!("ZRLE: {e}"))?;
            let taken = (self.stream.total_in() - taken) as usize;
            let given = (self.stream.total_out() - given) as usize;
            self.packed_at += taken;
            self.end += given;
            if given > 0 {
                return Ok(true);
            }
            if self.packed_at < self.packed_end {
                if taken == 0 {
                    return Err("ZRLE: data behind the end of the zlib stream".to_string());
                }
            } else if self.left == 0 {
                return Ok(false);
            }
        }
    }

    /// Take the rest of the rectangle's compressed bytes through the stream.
    fn finish(mut self) -> Result<(), String> {
        let mut trailing = self.end - self.at;
        loop {
            (self.at, self.end) = (0, 0);
            if !self.inflate()? {
                return Ok(());
            }
            trailing += self.end;
            if trailing > TRAILING {
                return Err("ZRLE: a rectangle's data goes on past its last tile".to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use flate2::{Compress, Compression, FlushCompress};

    use super::*;

    /// The server's end of the stream: plain tile data to a rectangle's wire form, flushed to a
    /// byte boundary at the rectangle's end as the protocol has it.
    struct Packer(Compress);

    impl Packer {
        fn new() -> Self {
            Self(Compress::new(Compression::default(), true))
        }

        fn pack(&mut self, plain: &[u8]) -> Vec<u8> {
            let mut packed = Vec::with_capacity(plain.len() + 1024);
            let read = self.0.total_in();
            loop {
                let at = (self.0.total_in() - read) as usize;
                self.0
                    .compress_vec(&plain[at..], &mut packed, FlushCompress::Sync)
                    .unwrap();
                if packed.len() < packed.capacity() {
                    break;
                }
                packed.reserve(4096);
            }
            framed(&packed)
        }
    }

    fn framed(packed: &[u8]) -> Vec<u8> {
        let mut wire = (packed.len() as u32).to_be_bytes().to_vec();
        wire.extend(packed);
        wire
    }

    /// Decode one rectangle's `plain` data at `rect` of a `size` framebuffer.
    fn decode(size: (u16, u16), rect: Rect, plain: &[u8]) -> Result<Framebuffer, String> {
        let mut fb = Framebuffer::new(size.0, size.1).unwrap();
        let wire = Packer::new().pack(plain);
        let mut from = &wire[..];
        Zrle::default().decode(&mut from, &mut fb, rect)?;
        assert!(from.is_empty(), "the rectangle's bytes were all read");
        Ok(fb)
    }

    /// The blue byte of every pixel of `rect`, row after row.
    fn blues(fb: &Framebuffer, rect: Rect) -> Vec<u8> {
        let width = usize::from(fb.width());
        rect.rows()
            .flat_map(|y| rect.columns().map(move |x| (y * width + x) * PIXEL))
            .map(|at| fb.pixels()[at])
            .collect()
    }

    fn color(blue: u8) -> [u8; COLOR] {
        [blue, 0x22, 0x33]
    }

    const AT: Rect = Rect::new(3, 2, 5, 3);

    /// Decode a tile covering [`AT`] and give its blues.
    fn tile(plain: &[u8]) -> Result<Vec<u8>, String> {
        decode((10, 10), AT, plain).map(|fb| blues(&fb, AT))
    }

    #[test]
    fn a_raw_tile_is_its_pixels_in_blue_green_red_order() {
        let mut plain = vec![0];
        plain.extend((0..15).flat_map(color));
        let fb = decode((10, 10), AT, &plain).unwrap();
        assert_eq!(blues(&fb, AT), (0..15).collect::<Vec<u8>>());
        let first = (2 * 10 + 3) * PIXEL;
        assert_eq!(fb.pixels()[first..first + 4], [0, 0x22, 0x33, 0]);
        assert_eq!(fb.pixels()[first - 4..first], [0; 4], "beside the tile");
    }

    #[test]
    fn a_solid_tile_is_one_color() {
        assert_eq!(tile(&[1, 9, 9, 9]).unwrap(), [9; 15]);
    }

    #[test]
    fn a_packed_palette_pads_each_row_to_a_byte_and_starts_at_the_highest_bits() {
        let palette = |colors: u8| (10..10 + colors).flat_map(color);
        let mut one_bit = vec![2];
        one_bit.extend(palette(2));
        one_bit.extend([0b1010_1111, 0b0000_0111, 0b1111_1000]);
        assert_eq!(
            tile(&one_bit).unwrap(),
            [11, 10, 11, 10, 11, 10, 10, 10, 10, 10, 11, 11, 11, 11, 11]
        );
        for colors in [3, 4] {
            let mut two_bits = vec![colors];
            two_bits.extend(palette(colors));
            two_bits.extend([0b0001_1000, 0b0111_1111, 0, 0, 0b1010_1010, 0b1000_0000]);
            assert_eq!(
                tile(&two_bits).unwrap(),
                [10, 11, 12, 10, 11, 10, 10, 10, 10, 10, 12, 12, 12, 12, 12]
            );
        }
        for colors in [5, 16] {
            let mut four_bits = vec![colors];
            four_bits.extend(palette(colors));
            four_bits.extend([0x01, 0x23, 0x4f, 0, 0, 0, 0x44, 0x44, 0x40]);
            assert_eq!(
                tile(&four_bits).unwrap(),
                [10, 11, 12, 13, 14, 10, 10, 10, 10, 10, 14, 14, 14, 14, 14]
            );
        }
    }

    #[test]
    fn plain_runs_cross_the_rows_of_their_tile() {
        let mut plain = vec![128];
        for (blue, length) in [(1, 7), (2, 1), (3, 7)] {
            plain.extend(color(blue));
            plain.push(length - 1);
        }
        assert_eq!(
            tile(&plain).unwrap(),
            [1, 1, 1, 1, 1, 1, 1, 2, 3, 3, 3, 3, 3, 3, 3]
        );
    }

    #[test]
    fn a_runs_length_adds_up_over_bytes_of_255() {
        let rect = Rect::new(0, 0, 64, 16);
        // The lengths the protocol's text gives as examples, and what is left of the tile.
        let runs: [(u8, &[u8], usize); 5] = [
            (1, &[254], 255),
            (2, &[255, 0], 256),
            (3, &[0], 1),
            (4, &[255, 254], 510),
            (5, &[1], 2),
        ];
        let mut plain = vec![128];
        let mut expected = Vec::new();
        for (blue, bytes, length) in runs {
            plain.extend(color(blue));
            plain.extend(bytes);
            expected.extend(vec![blue; length]);
        }
        assert_eq!(expected.len(), 64 * 16);
        let fb = decode((64, 16), rect, &plain).unwrap();
        assert_eq!(blues(&fb, rect), expected);
    }

    #[test]
    fn palette_runs_mix_single_pixels_and_runs() {
        let mut plain = vec![130];
        plain.extend([color(7), color(8)].concat());
        plain.extend([0, 1, 0x80, 4, 0x81, 7]);
        assert_eq!(
            tile(&plain).unwrap(),
            [7, 8, 7, 7, 7, 7, 7, 8, 8, 8, 8, 8, 8, 8, 8]
        );
        let mut largest = vec![255];
        largest.extend((0..127).flat_map(color));
        largest.extend([126, 0x80 | 5, 13]);
        assert_eq!(
            tile(&largest).unwrap(),
            [126, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5]
        );
    }

    #[test]
    fn tiles_run_left_to_right_and_down_and_are_cut_at_the_edges() {
        let rect = Rect::new(1, 1, 130, 70);
        let mut plain = Vec::new();
        for blue in 1..=6 {
            plain.push(1);
            plain.extend(color(blue));
        }
        let fb = decode((140, 80), rect, &plain).unwrap();
        for (i, blue) in blues(&fb, rect).into_iter().enumerate() {
            let (x, y) = (i % 130, i / 130);
            assert_eq!(usize::from(blue), 1 + x / 64 + y / 64 * 3, "{x},{y}");
        }
        assert_eq!(fb.pixels()[(80 * 140 - 1) * PIXEL], 0, "past the rectangle");
    }

    #[test]
    fn one_zlib_stream_runs_through_every_rectangle_of_a_connection() {
        let (mut packer, mut zrle) = (Packer::new(), Zrle::default());
        let mut fb = Framebuffer::new(64, 64).unwrap();
        let rect = Rect::new(0, 0, 64, 64);
        for round in 0..20 {
            let mut plain = vec![0];
            plain.extend((0..64 * 64).flat_map(|i| color((i * 7 % 251) as u8 ^ round)));
            let wire = packer.pack(&plain);
            // Bytes that arrive one at a time change nothing.
            let mut from = Trickle(&wire);
            zrle.decode(&mut from, &mut fb, rect).unwrap();
            let expected: Vec<u8> = (0..64 * 64).map(|i| (i * 7 % 251) as u8 ^ round).collect();
            assert_eq!(blues(&fb, rect), expected, "round {round}");
        }
    }

    /// A stream that gives a byte at a time.
    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let len = bytes.len().min(1);
            self.0.read(&mut bytes[..len])
        }
    }

    #[test]
    fn a_rectangle_without_pixels_still_takes_its_bytes_off_the_stream() {
        let (mut packer, mut zrle) = (Packer::new(), Zrle::default());
        let mut fb = Framebuffer::new(64, 64).unwrap();
        let mut wire = packer.pack(&[]);
        wire.extend(packer.pack(&[1, 5, 5, 5]));
        let mut from = &wire[..];
        zrle.decode(&mut from, &mut fb, Rect::new(9, 9, 0, 7))
            .unwrap();
        zrle.decode(&mut from, &mut fb, Rect::new(0, 0, 1, 1))
            .unwrap();
        assert_eq!(fb.pixels()[0], 5);
        assert!(from.is_empty());
    }

    #[test]
    fn forms_the_protocol_leaves_unused_are_refused() {
        for form in (17..=127).chain([129]) {
            assert!(tile(&[form; 2000]).is_err(), "form {form}");
        }
    }

    #[test]
    fn a_run_past_its_tile_is_refused_however_long_its_length_goes_on() {
        let mut one_too_many = vec![128];
        one_too_many.extend(color(1));
        one_too_many.push(15);
        assert!(tile(&one_too_many).is_err());
        let mut endless = vec![128];
        endless.extend(color(1));
        endless.extend([255; 100_000]);
        assert!(tile(&endless).unwrap_err().contains("past the end"));
        let mut palette = vec![129 + 1];
        palette.extend([color(1), color(2)].concat());
        palette.extend([0x80, 255, 255, 255]);
        assert!(tile(&palette).is_err());
    }

    #[test]
    fn an_index_past_its_palette_is_refused() {
        let mut packed = vec![3];
        packed.extend((0..3).flat_map(color));
        packed.extend([0xff; 6]);
        assert!(tile(&packed).is_err());
        let mut runs = vec![130];
        runs.extend((0..2).flat_map(color));
        runs.extend([2; 15]);
        assert!(tile(&runs).is_err());
    }

    #[test]
    fn data_that_ends_early_or_is_no_zlib_stream_is_refused() {
        assert!(tile(&[0, 1, 2]).unwrap_err().contains("ends within"));
        let mut fb = Framebuffer::new(10, 10).unwrap();
        for wire in [framed(&[0xff; 40]), framed(&[]), vec![0, 0, 0, 9, 1]] {
            assert!(Zrle::default().decode(&mut &wire[..], &mut fb, AT).is_err());
        }
    }

    #[test]
    fn a_length_no_rectangle_needs_is_refused_before_a_byte_of_it_is_read() {
        let mut fb = Framebuffer::new(10, 10).unwrap();
        let mut from = &[0xff; 4][..];
        let refused = Zrle::default().decode(&mut from, &mut fb, AT).unwrap_err();
        assert!(refused.contains("compressed bytes"), "{refused}");
    }

    #[test]
    fn a_rectangle_that_inflates_past_its_tiles_is_refused_early() {
        // 64 MiB of zeros in about 64 KiB, which the length alone does not give away.
        let mut plain = vec![1, 1, 2, 3];
        plain.resize(64 << 20, 0);
        let wire = Packer::new().pack(&plain);
        let rect = Rect::new(0, 0, 200, 200);
        let mut fb = Framebuffer::new(200, 200).unwrap();
        assert!(((wire.len() - 4) as u64) < most_packed(rect));
        let mut zrle = Zrle::default();
        assert!(zrle.decode(&mut &wire[..], &mut fb, rect).is_err());
        assert!(zrle.stream.total_out() < 512 * 1024);
    }
}
