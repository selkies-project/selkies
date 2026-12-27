/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a stream is, read from its key frames: chroma, depth, size, and colors.
//!
//! The server's settings say what was asked for, and its key frame what is sent. A decoder takes a
//! codec in some of its formats and not in others, so what is asked of it, and what is said when
//! it refuses, is always a [`StreamFormat`].

use std::fmt;

use crate::decode::color::Colors;
use crate::types::VideoCodec;

/// The format of a video stream, as far as it decides whether a decoder shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamFormat {
    pub codec: VideoCodec,
    /// Whether every pixel has a color of its own (4:4:4).
    pub full_color: bool,
    /// Whether a sample has 10 bits.
    pub ten_bit: bool,
}

impl StreamFormat {
    /// The plain format of a codec: 4:2:0 at 8 bits.
    #[must_use]
    pub const fn plain(codec: VideoCodec) -> Self {
        Self {
            codec,
            full_color: false,
            ten_bit: false,
        }
    }

    /// Every format the server's encoders make.
    #[must_use]
    pub fn all() -> Vec<Self> {
        let mut all = Vec::new();
        for (codec, full_colors, depths) in [
            (VideoCodec::H264, 2, 2),
            (VideoCodec::H265, 2, 2),
            (VideoCodec::Vp9, 2, 2),
            (VideoCodec::Av1, 1, 2),
            (VideoCodec::Vp8, 1, 1),
        ] {
            for at in 0..full_colors * depths {
                all.push(Self {
                    codec,
                    full_color: at / depths == 1,
                    ten_bit: at % depths == 1,
                });
            }
        }
        all
    }
}

impl fmt::Display for StreamFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.codec.label())?;
        if self.full_color {
            f.write_str(" 4:4:4")?;
        }
        if self.ten_bit {
            f.write_str(" 10-bit")?;
        }
        Ok(())
    }
}

/// What a key frame says of its stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyFrame {
    pub format: StreamFormat,
    pub width: u32,
    pub height: u32,
    pub colors: Colors,
}

/// Reads the format of a key frame, or `None` where it holds no header this knows.
#[must_use]
pub fn read_key_frame(codec: VideoCodec, data: &[u8]) -> Option<KeyFrame> {
    let shape = match codec {
        VideoCodec::H264 => nal_units(data)
            .find(|nal| nal.first().is_some_and(|head| head & 0x1f == 7))
            .and_then(|nal| h264_sps(&unescaped(nal.get(1..)?)))?,
        VideoCodec::H265 => nal_units(data)
            .find(|nal| nal.first().is_some_and(|head| (head >> 1) & 0x3f == 33))
            .and_then(|nal| h265_sps(&unescaped(nal.get(2..)?)))?,
        VideoCodec::Vp8 => vp8_header(data)?,
        VideoCodec::Vp9 => vp9_header(data)?,
        VideoCodec::Av1 => av1_sequence(data)?,
        VideoCodec::Jpeg => return None,
    };
    Some(KeyFrame {
        format: StreamFormat {
            codec,
            full_color: shape.chroma == 3,
            ten_bit: shape.depth > 8,
        },
        width: shape.size.0,
        height: shape.size.1,
        colors: shape.colors,
    })
}

/// The NAL units of an Annex B buffer, without their start codes.
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = start_code(data).map(|(_, after)| &data[after..]);
    std::iter::from_fn(move || {
        let unit = rest?;
        let (end, after) = start_code(unit).unwrap_or((unit.len(), unit.len()));
        rest = (after < unit.len()).then(|| &unit[after..]);
        let zeros = unit[..end].iter().rev().take_while(|b| **b == 0).count();
        Some(&unit[..end - zeros])
    })
}

/// Where the next start code begins and ends.
fn start_code(data: &[u8]) -> Option<(usize, usize)> {
    let mut at = 2;
    while at < data.len() {
        match data[at] {
            1 if data[at - 1] == 0 && data[at - 2] == 0 => return Some((at - 2, at + 1)),
            0 | 1 => at += 1,
            _ => at += 3,
        }
    }
    None
}

/// The first bytes of a NAL unit without its emulation prevention, enough for any header here.
fn unescaped(nal: &[u8]) -> Vec<u8> {
    const MOST: usize = 512;
    let mut out = Vec::with_capacity(nal.len().min(MOST));
    let mut zeros = 0;
    for &byte in nal.iter().take(MOST) {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// Bits from the most significant on; past the end there are none.
pub(super) struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    pub(super) const fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    pub(super) fn flag(&mut self) -> Option<bool> {
        let byte = self.data.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(bit == 1)
    }

    pub(super) fn take(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = value << 1 | u32::from(self.flag()?);
        }
        Some(value)
    }

    pub(super) fn skip(&mut self, count: usize) {
        self.at += count;
    }

    /// An unsigned Exp-Golomb number.
    pub(super) fn golomb(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1) as u32 + self.take(zeros)?)
    }

    fn signed_golomb(&mut self) -> Option<i32> {
        let code = i64::from(self.golomb()?);
        i32::try_from(if code % 2 == 1 {
            code / 2 + 1
        } else {
            -(code / 2)
        })
        .ok()
    }
}

/// What a header says.
#[derive(Clone, Copy, Debug)]
struct Shape {
    /// 1 for 4:2:0 and 3 for 4:4:4, as H.264 counts.
    chroma: u32,
    depth: u32,
    size: (u32, u32),
    colors: Colors,
}

/// The matrices of BT.601 by the numbers the standards share: 625 and 525 lines.
const fn is_bt601(matrix: u32) -> bool {
    matches!(matrix, 5 | 6)
}

/// The colors of the usability information H.264 and H.265 share the beginning of; one that is
/// cut short, or does not say, leaves them as they are.
fn usability(bits: &mut Bits<'_>) -> Option<Colors> {
    const EXTENDED: u32 = 255;
    let mut colors = Colors::default();
    if bits.flag()? && bits.take(8)? == EXTENDED {
        bits.skip(32);
    }
    if bits.flag()? {
        bits.skip(1);
    }
    if bits.flag()? {
        bits.skip(3);
        colors.full_range = bits.flag()?;
        if bits.flag()? {
            bits.skip(16);
            colors.bt601 = is_bt601(bits.take(8)?);
        }
    }
    Some(colors)
}

/// The picture inside a coded size, cropped in units of its chroma.
fn cropped(chroma: u32, coded: (u32, u32), rows: u32, crop: [u32; 4]) -> Option<(u32, u32)> {
    let across = if matches!(chroma, 1 | 2) { 2 } else { 1 };
    let down = if chroma == 1 { 2 } else { 1 } * rows;
    let [left, right, top, bottom] = crop;
    let width = coded
        .0
        .checked_sub(left.checked_add(right)?.checked_mul(across)?)?;
    let height = coded
        .1
        .checked_sub(top.checked_add(bottom)?.checked_mul(down)?)?;
    (width > 0 && height > 0).then_some((width, height))
}

fn h264_sps(sps: &[u8]) -> Option<Shape> {
    let mut bits = Bits::new(sps);
    let profile = bits.take(8)?;
    bits.skip(16);
    bits.golomb()?;
    let (mut chroma, mut depth) = (1, 8);
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma = bits.golomb()?;
        if chroma == 3 {
            bits.skip(1);
        }
        depth = bits.golomb()?.checked_add(8)?;
        bits.golomb()?;
        bits.skip(1);
        if bits.flag()? {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if bits.flag()? {
                    skip_scaling_list(&mut bits, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.golomb()?;
    match bits.golomb()? {
        0 => {
            bits.golomb()?;
        }
        1 => {
            bits.skip(1);
            bits.golomb()?;
            bits.golomb()?;
            for _ in 0..bits.golomb()?.min(255) {
                bits.golomb()?;
            }
        }
        _ => {}
    }
    bits.golomb()?;
    bits.skip(1);
    let across = bits.golomb()?.checked_add(1)?.checked_mul(16)?;
    let down = bits.golomb()?.checked_add(1)?;
    let rows = if bits.flag()? { 1 } else { 2 };
    if rows == 2 {
        bits.skip(1);
    }
    bits.skip(1);
    let mut crop = [0; 4];
    if bits.flag()? {
        for edge in &mut crop {
            *edge = bits.golomb()?;
        }
    }
    let coded = (across, down.checked_mul(16 * rows)?);
    let size = cropped(chroma, coded, rows, crop)?;
    let said = bits.flag().unwrap_or(false);
    let colors = said.then(|| usability(&mut bits)).flatten();
    Some(Shape {
        chroma,
        depth,
        size,
        colors: colors.unwrap_or_default(),
    })
}

fn skip_scaling_list(bits: &mut Bits<'_>, size: u32) -> Option<()> {
    let (mut last, mut next) = (8, 8);
    for _ in 0..size {
        if next != 0 {
            next = (last + bits.signed_golomb()?).rem_euclid(256);
        }
        last = if next == 0 { last } else { next };
    }
    Some(())
}

fn h265_sps(sps: &[u8]) -> Option<Shape> {
    let mut bits = Bits::new(sps);
    bits.skip(4);
    let layers = bits.take(3)?;
    bits.skip(1);
    // The general profile, tier, and level, then the same of each layer that has its own.
    bits.skip(88 + 8);
    let mut present = Vec::new();
    for _ in 0..layers {
        present.push((bits.flag()?, bits.flag()?));
    }
    if layers > 0 {
        bits.skip(2 * (8 - layers as usize));
    }
    for (profile, level) in present {
        bits.skip(if profile { 88 } else { 0 } + if level { 8 } else { 0 });
    }
    bits.golomb()?;
    let chroma = bits.golomb()?;
    if chroma == 3 {
        bits.skip(1);
    }
    let coded = (bits.golomb()?, bits.golomb()?);
    let mut crop = [0; 4];
    if bits.flag()? {
        for edge in &mut crop {
            *edge = bits.golomb()?;
        }
    }
    let depth = bits.golomb()?.checked_add(8)?;
    let size = cropped(chroma, coded, 1, crop)?;
    Some(Shape {
        chroma,
        depth,
        size,
        colors: h265_colors(&mut bits, layers, chroma).unwrap_or_default(),
    })
}

/// Reads on from a parameter set's depths to its colors, `None` where it says none.
fn h265_colors(bits: &mut Bits<'_>, layers: u32, chroma: u32) -> Option<Colors> {
    bits.golomb()?;
    let order_bits = bits.golomb()?.checked_add(4)?;
    let each = bits.flag()?;
    for _ in 0..if each { layers + 1 } else { 1 } {
        for _ in 0..3 {
            bits.golomb()?;
        }
    }
    for _ in 0..6 {
        bits.golomb()?;
    }
    if bits.flag()? && bits.flag()? {
        skip_h265_scaling(bits, chroma)?;
    }
    bits.skip(2);
    if bits.flag()? {
        bits.skip(8);
        bits.golomb()?;
        bits.golomb()?;
        bits.skip(1);
    }
    let mut pictures = 0;
    for index in 0..bits.golomb()?.min(64) {
        pictures = skip_reference_set(bits, index, pictures)?;
    }
    if bits.flag()? {
        for _ in 0..bits.golomb()?.min(32) {
            bits.skip(order_bits as usize + 1);
        }
    }
    bits.skip(2);
    if bits.flag()? { usability(bits) } else { None }
}

fn skip_h265_scaling(bits: &mut Bits<'_>, chroma: u32) -> Option<()> {
    for size in 0..4u32 {
        let step = if size == 3 && chroma != 3 { 3 } else { 1 };
        for _ in (0..6).step_by(step) {
            if bits.flag()? {
                if size > 1 {
                    bits.signed_golomb()?;
                }
                for _ in 0..64.min(1 << (4 + (size << 1))) {
                    bits.signed_golomb()?;
                }
            } else {
                bits.golomb()?;
            }
        }
    }
    Some(())
}

/// Skips a set of reference pictures; returns how many it has, which the next one may build on.
fn skip_reference_set(bits: &mut Bits<'_>, index: u32, before: u32) -> Option<u32> {
    if index > 0 && bits.flag()? {
        bits.skip(1);
        bits.golomb()?;
        let mut kept = 0;
        for _ in 0..=before {
            if bits.flag()? || bits.flag()? {
                kept += 1;
            }
        }
        return Some(kept);
    }
    let (negative, positive) = (bits.golomb()?, bits.golomb()?);
    let pictures = negative.checked_add(positive).filter(|n| *n <= 32)?;
    for _ in 0..pictures {
        bits.golomb()?;
        bits.skip(1);
    }
    Some(pictures)
}

fn vp8_header(data: &[u8]) -> Option<Shape> {
    let key = data.first()? & 1 == 0 && data.get(3..6)? == [0x9d, 0x01, 0x2a];
    let side = |at: usize| {
        Some(u32::from(
            u16::from_le_bytes([*data.get(at)?, *data.get(at + 1)?]) & 0x3fff,
        ))
    };
    let size = (side(6)?, side(8)?);
    // The one matrix its header can name.
    let colors = Colors {
        full_range: false,
        bt601: true,
    };
    key.then_some(Shape {
        chroma: 1,
        depth: 8,
        size,
        colors,
    })
}

fn vp9_header(data: &[u8]) -> Option<Shape> {
    const SRGB: u32 = 7;
    let mut bits = Bits::new(data);
    if bits.take(2)? != 2 {
        return None;
    }
    let profile = bits.take(1)? | bits.take(1)? << 1;
    if profile == 3 {
        bits.skip(1);
    }
    let (existing, inter) = (bits.flag()?, bits.flag()?);
    bits.skip(2);
    if existing || inter || bits.take(24)? != 0x49_83_42 {
        return None;
    }
    let depth = match (profile >= 2).then(|| bits.flag()) {
        None => 8,
        Some(deeper) => {
            if deeper? {
                12
            } else {
                10
            }
        }
    };
    let mut chroma = 1;
    let mut colors = Colors::default();
    let space = bits.take(3)?;
    if space == SRGB {
        chroma = 3;
        if profile & 1 == 1 {
            bits.skip(1);
        }
    } else {
        // BT.601, and the film version of the same
        colors.bt601 = matches!(space, 1 | 3);
        colors.full_range = bits.flag()?;
        if profile & 1 == 1 {
            chroma = match (bits.flag()?, bits.flag()?) {
                (false, false) => 3,
                (true, false) => 2,
                _ => 1,
            };
            bits.skip(1);
        }
    }
    let size = (bits.take(16)? + 1, bits.take(16)? + 1);
    Some(Shape {
        chroma,
        depth,
        size,
        colors,
    })
}

/// A unit of an AV1 temporal unit.
#[derive(Clone, Copy, Debug)]
pub struct Obu<'a> {
    pub kind: u8,
    /// All of it, with its header.
    pub whole: &'a [u8],
    pub payload: &'a [u8],
}

impl Obu<'_> {
    pub const SEQUENCE_HEADER: u8 = 1;
    pub const TEMPORAL_DELIMITER: u8 = 2;
}

/// The units of an AV1 temporal unit, up to one that is cut short.
pub fn av1_units(mut data: &[u8]) -> impl Iterator<Item = Obu<'_>> {
    std::iter::from_fn(move || {
        let head = *data.first()?;
        let mut at = if head & 4 == 0 { 1 } else { 2 };
        let mut size = data.len().checked_sub(at)?;
        if head & 2 != 0 {
            size = 0;
            for shift in 0..8 {
                let byte = *data.get(at)?;
                at += 1;
                size |= usize::from(byte & 0x7f).checked_shl(7 * shift)?;
                if byte & 0x80 == 0 {
                    break;
                }
            }
        }
        let end = at.checked_add(size)?;
        let unit = Obu {
            kind: head >> 3 & 0xf,
            whole: data.get(..end)?,
            payload: data.get(at..end)?,
        };
        data = &data[end..];
        Some(unit)
    })
}

/// The sequence header among a temporal unit's OBUs.
fn av1_sequence(data: &[u8]) -> Option<Shape> {
    let mut units = av1_units(data);
    av1_sequence_header(
        units
            .find(|unit| unit.kind == Obu::SEQUENCE_HEADER)?
            .payload,
    )
}

fn av1_sequence_header(unit: &[u8]) -> Option<Shape> {
    let mut bits = Bits::new(unit);
    let profile = bits.take(3)?;
    bits.skip(1);
    let reduced = bits.flag()?;
    if reduced {
        bits.skip(5);
    } else {
        let mut delay_bits = None;
        if bits.flag()? {
            bits.skip(64);
            if bits.flag()? {
                bits.golomb()?;
            }
            if bits.flag()? {
                delay_bits = Some(bits.take(5)? as usize + 1);
                bits.skip(32 + 5 + 5);
            }
        }
        let delays = bits.flag()?;
        for _ in 0..=bits.take(5)? {
            bits.skip(12);
            if bits.take(5)? > 7 {
                bits.skip(1);
            }
            if let Some(length) = delay_bits
                && bits.flag()?
            {
                bits.skip(2 * length + 1);
            }
            if delays && bits.flag()? {
                bits.skip(4);
            }
        }
    }
    let (across, down) = (bits.take(4)? + 1, bits.take(4)? + 1);
    let (width, height) = (bits.take(across)? + 1, bits.take(down)? + 1);
    if !reduced && bits.flag()? {
        bits.skip(7);
    }
    bits.skip(3);
    if !reduced {
        bits.skip(4);
        let order_hint = bits.flag()?;
        if order_hint {
            bits.skip(2);
        }
        // A tool of the screen's, chosen by each frame unless the sequence says.
        let screen = if bits.flag()? { true } else { bits.flag()? };
        if screen && !bits.flag()? {
            bits.skip(1);
        }
        if order_hint {
            bits.skip(3);
        }
    }
    bits.skip(3);
    let deeper = bits.flag()?;
    let depth = if profile == 2 && deeper && bits.flag()? {
        12
    } else if deeper {
        10
    } else {
        8
    };
    let gray = profile != 1 && bits.flag()?;
    let mut colors = Colors::default();
    if bits.flag()? {
        bits.skip(16);
        colors.bt601 = is_bt601(bits.take(8)?);
    }
    colors.full_range = bits.flag()?;
    Some(Shape {
        chroma: if profile == 1 && !gray { 3 } else { 1 },
        depth,
        size: (width, height),
        colors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::ability::sample;

    #[test]
    fn a_key_frame_says_its_format_and_size() {
        let all = StreamFormat::all();
        assert_eq!(all.len(), 15);
        for format in all {
            let read = read_key_frame(format.codec, sample(format).expect("a sample"));
            let said = read.map(|read| (read.format, read.width, read.height));
            assert_eq!(said, Some((format, 320, 240)), "{format}");
            let colors = Colors {
                full_range: false,
                bt601: format.codec == VideoCodec::Vp8,
            };
            assert_eq!(read.map(|read| read.colors), Some(colors), "{format}");
        }
    }

    #[test]
    fn a_key_frame_says_its_colors() {
        for (codec, sample) in [
            (
                VideoCodec::H264,
                &include_bytes!("samples/colors-h264.bin")[..],
            ),
            (VideoCodec::H265, include_bytes!("samples/colors-h265.bin")),
            (VideoCodec::Vp9, include_bytes!("samples/colors-vp9.bin")),
            (VideoCodec::Av1, include_bytes!("samples/colors-av1.bin")),
        ] {
            let colors = read_key_frame(codec, sample).map(|read| read.colors);
            let full = Colors {
                full_range: true,
                bt601: true,
            };
            assert_eq!(colors, Some(full), "{codec:?}");
        }
    }

    #[test]
    fn a_header_cut_short_says_nothing() {
        for format in StreamFormat::all() {
            let whole = sample(format).expect("a sample");
            for cut in 0..whole.len().min(64) {
                let _ = read_key_frame(format.codec, &whole[..cut]);
            }
            assert_eq!(read_key_frame(format.codec, &whole[..4]), None, "{format}");
            assert_eq!(read_key_frame(format.codec, &[0xff; 64]), None, "{format}");
        }
    }

    #[test]
    fn units_are_told_apart_by_their_start_codes() {
        let data = [0, 0, 0, 1, 7, 1, 0, 0, 1, 8, 2, 0, 0, 0, 1, 5];
        let units: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(units, [&[7, 1][..], &[8, 2], &[5]]);
        assert_eq!(nal_units(&[1, 2, 3]).count(), 0);
    }
}
