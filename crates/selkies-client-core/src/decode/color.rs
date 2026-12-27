/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A decoder's planes and their way to red, green, and blue.
//!
//! Decoders hand out a plane of brightness with the color beside it in one interleaved plane or in
//! two, at every pixel or at every second one, in 8 bits or in 10. [`PlaneLayout`] says which,
//! [`Planes`] holds the planes themselves, [`Colors`] says what their samples stand for, and
//! [`Planes::to_rgba8`] converts them where no graphics card does.

use parking_lot::Mutex;
use yuv::{
    YuvBiPlanarImage, YuvConversionMode, YuvError, YuvPlanarImage, YuvRange, YuvStandardMatrix,
    i010_to_rgba, i410_to_rgba, p010_to_rgba, p410_to_rgba, yuv_nv12_to_rgba, yuv_nv24_to_rgba,
    yuv420_to_rgba, yuv444_to_rgba,
};

use crate::decode::frame::{HeldPlanes, checked_rgba_buffer_len};
use crate::types::{ClientCoreError, Result};

/// How a sample lies in memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Depth {
    /// A byte.
    #[default]
    Eight,
    /// Ten bits at the lower end of a little-endian word.
    TenLow,
    /// Ten bits at the upper end of a little-endian word.
    TenHigh,
}

impl Depth {
    /// The bytes of a sample.
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::Eight => 1,
            Self::TenLow | Self::TenHigh => 2,
        }
    }
}

/// How the planes of a picture are laid out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PlaneLayout {
    /// Whether every pixel has a color of its own (4:4:4), rather than each square of four.
    pub full_color: bool,
    /// Whether both parts of the color lie in one plane, one after the other.
    pub interleaved: bool,
    pub depth: Depth,
}

/// Which colors a stream's samples stand for, as its key frame says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Colors {
    /// Whether the samples use all their values, rather than the range of television.
    pub full_range: bool,
    /// Whether they are by BT.601, the older of the two standards, rather than by BT.709.
    pub bt601: bool,
}

impl Colors {
    /// How much of the red and of the blue there is in the brightness.
    #[must_use]
    pub const fn weights(self) -> (f32, f32) {
        if self.bt601 {
            (0.299, 0.114)
        } else {
            (0.2126, 0.0722)
        }
    }
}

/// The planes of a picture, each with the bytes from one row to the next; the third is empty where
/// the color is interleaved.
#[derive(Clone, Copy, Debug)]
pub struct Planes<'a> {
    pub width: u32,
    pub height: u32,
    pub layout: PlaneLayout,
    pub planes: [(&'a [u8], usize); 3],
}

fn bad(why: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Codec(format!("the decoded planes: {why}"))
}

/// The samples of a plane of words, and how many lie from one row to the next.
fn words(plane: &[u8], stride: usize) -> Result<(&[u16], u32)> {
    // SAFETY: any two bytes are a `u16`.
    let (before, samples, _) = unsafe { plane.align_to::<u16>() };
    if !before.is_empty() || !stride.is_multiple_of(2) || cfg!(target_endian = "big") {
        return Err(bad("samples that are not aligned"));
    }
    Ok((samples, side(stride / 2)?))
}

fn side(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| bad("rows too long"))
}

/// The converter's words for the colors.
const fn standard(colors: Colors) -> (YuvRange, YuvStandardMatrix) {
    let range = if colors.full_range {
        YuvRange::Full
    } else {
        YuvRange::Limited
    };
    let matrix = if colors.bt601 {
        YuvStandardMatrix::Bt601
    } else {
        YuvStandardMatrix::Bt709
    };
    (range, matrix)
}

impl<'a> Planes<'a> {
    /// The width in samples and the rows of plane `index`, 0 for one that is not there.
    #[must_use]
    pub const fn extent(&self, index: usize) -> (u32, u32) {
        if index == 0 {
            return (self.width, self.height);
        }
        if index > 2 || (index == 2 && self.layout.interleaved) {
            return (0, 0);
        }
        let (across, down) = if self.layout.full_color {
            (self.width, self.height)
        } else {
            (self.width.div_ceil(2), self.height.div_ceil(2))
        };
        (
            if self.layout.interleaved {
                2 * across
            } else {
                across
            },
            down,
        )
    }

    /// Whether every plane holds the rows the size says.
    pub(crate) fn check(&self) -> Result<()> {
        for (index, (plane, stride)) in self.planes.iter().enumerate() {
            let (across, down) = self.extent(index);
            let row = across as usize * self.layout.depth.bytes();
            let need = (down as usize)
                .saturating_sub(1)
                .saturating_mul(*stride)
                .saturating_add(row);
            if *stride < row || plane.len() < need {
                return Err(bad(format!(
                    "plane {index} has {} bytes in rows of {stride}, and {need} are needed",
                    plane.len()
                )));
            }
        }
        Ok(())
    }

    /// Converts the picture to tightly packed RGBA of 8 bits.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the size is out of bounds or a plane is too short.
    pub fn to_rgba8(&self, colors: Colors) -> Result<Vec<u8>> {
        let (rgba_stride, length) = checked_rgba_buffer_len(self.width, self.height)?;
        self.check()?;
        let mut rgba = vec![0; length];
        let to = (rgba.as_mut_slice(), rgba_stride);
        let done = match self.layout.depth {
            Depth::Eight => {
                let mut planes = [(&[][..], 0); 3];
                for (plane, (data, stride)) in planes.iter_mut().zip(self.planes) {
                    *plane = (data, side(stride)?);
                }
                self.convert_bytes(planes, colors, to)
            }
            Depth::TenLow | Depth::TenHigh => {
                let mut planes = [(&[][..], 0); 3];
                for (plane, (data, stride)) in planes.iter_mut().zip(self.planes) {
                    *plane = words(data, stride)?;
                }
                // The converter reads separate planes from the lower end alone.
                if self.layout.depth == Depth::TenHigh && !self.layout.interleaved {
                    let low =
                        planes.map(|(plane, _)| plane.iter().map(|v| v >> 6).collect::<Vec<_>>());
                    let strides = planes.map(|plane| plane.1);
                    let planes = std::array::from_fn(|at| (low[at].as_slice(), strides[at]));
                    self.convert_words(planes, colors, to)
                } else {
                    self.convert_words(planes, colors, to)
                }
            }
        };
        done.map_err(bad)?;
        Ok(rgba)
    }

    fn planar<'b, T: Copy + std::fmt::Debug>(
        &self,
        planes: [(&'b [T], u32); 3],
    ) -> YuvPlanarImage<'b, T> {
        let [
            (y_plane, y_stride),
            (u_plane, u_stride),
            (v_plane, v_stride),
        ] = planes;
        YuvPlanarImage {
            y_plane,
            y_stride,
            u_plane,
            u_stride,
            v_plane,
            v_stride,
            width: self.width,
            height: self.height,
        }
    }

    fn paired<'b, T: Copy + std::fmt::Debug>(
        &self,
        planes: [(&'b [T], u32); 3],
    ) -> YuvBiPlanarImage<'b, T> {
        let [(y_plane, y_stride), (uv_plane, uv_stride), _] = planes;
        YuvBiPlanarImage {
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            width: self.width,
            height: self.height,
        }
    }

    fn convert_bytes(
        &self,
        planes: [(&[u8], u32); 3],
        colors: Colors,
        (to, stride): (&mut [u8], u32),
    ) -> std::result::Result<(), YuvError> {
        let (range, matrix) = standard(colors);
        let fast = YuvConversionMode::Fast;
        match (self.layout.interleaved, self.layout.full_color) {
            (false, false) => yuv420_to_rgba(&self.planar(planes), to, stride, range, matrix),
            (false, true) => yuv444_to_rgba(&self.planar(planes), to, stride, range, matrix),
            (true, false) => {
                yuv_nv12_to_rgba(&self.paired(planes), to, stride, range, matrix, fast)
            }
            (true, true) => yuv_nv24_to_rgba(&self.paired(planes), to, stride, range, matrix, fast),
        }
    }

    fn convert_words(
        &self,
        planes: [(&[u16], u32); 3],
        colors: Colors,
        (to, stride): (&mut [u8], u32),
    ) -> std::result::Result<(), YuvError> {
        let (range, matrix) = standard(colors);
        let fast = YuvConversionMode::Fast;
        match (self.layout.interleaved, self.layout.full_color) {
            (false, false) => i010_to_rgba(&self.planar(planes), to, stride, range, matrix),
            (false, true) => i410_to_rgba(&self.planar(planes), to, stride, range, matrix),
            (true, false) => p010_to_rgba(&self.paired(planes), to, stride, range, matrix, fast),
            (true, true) => p410_to_rgba(&self.paired(planes), to, stride, range, matrix, fast),
        }
    }
}

/// Buffers of pictures that are gone, for the next ones: a new one of this size is memory the
/// system has to clear, page by page.
static SPARE: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
/// How many are kept.
const SPARES: usize = 4;

/// Planes in a buffer of their own.
pub struct PlaneBuffer {
    data: Vec<u8>,
    width: u32,
    height: u32,
    layout: PlaneLayout,
    /// Where each plane begins, and the bytes from one of its rows to the next.
    places: [(usize, usize); 3],
}

impl PlaneBuffer {
    /// Room for a picture, its rows without a gap, filled by `fill`: it is given each plane in
    /// turn with the bytes of a row.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the size is out of bounds, or what `fill` fails with.
    pub fn filled(
        (width, height): (u32, u32),
        layout: PlaneLayout,
        mut fill: impl FnMut(usize, &mut [u8], usize) -> Result<()>,
    ) -> Result<Self> {
        checked_rgba_buffer_len(width, height)?;
        let shape = Planes {
            width,
            height,
            layout,
            planes: [(&[], 0); 3],
        };
        let mut places = [(0, 0); 3];
        let mut length = 0;
        for (index, place) in places.iter_mut().enumerate() {
            let (across, down) = shape.extent(index);
            let row = across as usize * layout.depth.bytes();
            *place = (length, row);
            length += row * down as usize;
        }
        let mut data = SPARE.lock().pop().unwrap_or_default();
        data.resize(length, 0);
        for (index, (start, row)) in places.into_iter().enumerate() {
            let end = places.get(index + 1).map_or(length, |next| next.0);
            if end > start {
                fill(index, &mut data[start..end], row)?;
            }
        }
        Ok(Self {
            data,
            width,
            height,
            layout,
            places,
        })
    }

    /// Copies the planes out of a buffer that will not last.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where a plane is shorter than its size says.
    pub fn copy(planes: &Planes<'_>) -> Result<Self> {
        planes.check()?;
        let size = (planes.width, planes.height);
        Self::filled(size, planes.layout, |index, to, row| {
            let (from, stride) = planes.planes[index];
            for (to, from) in to.chunks_exact_mut(row).zip(from.chunks(stride)) {
                to.copy_from_slice(&from[..row]);
            }
            Ok(())
        })
    }
}

/// Planes whose samples may lie apart from each other, as Android hands them out: each with the
/// bytes from one row to the next and from one sample to the next. The color is at every second
/// pixel.
#[derive(Clone, Copy, Debug)]
pub struct SpacedPlanes<'a> {
    pub width: u32,
    pub height: u32,
    pub depth: Depth,
    pub planes: [(&'a [u8], usize, usize); 3],
}

impl<'a> SpacedPlanes<'a> {
    /// The same planes with the color in one, where its two parts take turns in memory.
    #[must_use]
    pub fn paired(&self) -> Option<Planes<'a>> {
        let bytes = self.depth.bytes();
        let [
            (first, first_row, step),
            (second, second_row, second_step),
            (third, third_row, third_step),
        ] = self.planes;
        let turns = second.as_ptr().wrapping_add(bytes) == third.as_ptr();
        if step != bytes
            || (second_step, third_step) != (2 * bytes, 2 * bytes)
            || second_row != third_row
            || !turns
        {
            return None;
        }
        // SAFETY: both are parts of one plane: the second part begins a sample after the first,
        // so that what reaches from the start of the one to the end of the other is in it.
        let both = unsafe { std::slice::from_raw_parts(second.as_ptr(), third.len() + bytes) };
        Some(Planes {
            width: self.width,
            height: self.height,
            layout: PlaneLayout {
                full_color: false,
                interleaved: true,
                depth: self.depth,
            },
            planes: [(first, first_row), (both, second_row), (&[], 0)],
        })
    }

    /// Copies the samples close together, into three planes.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where a plane is shorter than its size says.
    pub fn copy(&self) -> Result<PlaneBuffer> {
        let layout = PlaneLayout {
            full_color: false,
            interleaved: false,
            depth: self.depth,
        };
        let bytes = self.depth.bytes();
        PlaneBuffer::filled((self.width, self.height), layout, |index, to, row| {
            let (from, stride, step) = self.planes[index];
            for (at, to) in to.chunks_exact_mut(row).enumerate() {
                let samples = from
                    .get(at * stride..)
                    .unwrap_or_default()
                    .chunks(step.max(1));
                let mut filled = 0;
                for (to, sample) in to.chunks_exact_mut(bytes).zip(samples) {
                    let sample = sample
                        .get(..bytes)
                        .ok_or_else(|| bad("a row that is too short"))?;
                    to.copy_from_slice(sample);
                    filled += bytes;
                }
                if filled < row {
                    return Err(bad("a plane that is too short"));
                }
            }
            Ok(())
        })
    }
}

impl HeldPlanes for PlaneBuffer {
    fn planes(&self) -> Planes<'_> {
        Planes {
            width: self.width,
            height: self.height,
            layout: self.layout,
            planes: self.places.map(|(start, row)| (&self.data[start..], row)),
        }
    }
}

impl Drop for PlaneBuffer {
    fn drop(&mut self) {
        let mut spare = SPARE.lock();
        if spare.len() < SPARES {
            spare.push(std::mem::take(&mut self.data));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Red as each of the standards writes it, in 8 bits.
    const RED: [(Colors, [u16; 3]); 4] = [
        (colors(false, false), [63, 102, 240]),
        (colors(true, false), [54, 99, 255]),
        (colors(false, true), [81, 90, 240]),
        (colors(true, true), [76, 85, 255]),
    ];

    const fn colors(full_range: bool, bt601: bool) -> Colors {
        Colors { full_range, bt601 }
    }

    fn picture(layout: PlaneLayout, (colors, red): (Colors, [u16; 3])) -> Vec<u8> {
        const WIDTH: usize = 34;
        const HEIGHT: usize = 18;
        let sample = |value: u16| match layout.depth {
            Depth::Eight => vec![value as u8],
            Depth::TenLow => (value << 2).to_le_bytes().to_vec(),
            Depth::TenHigh => (value << 8).to_le_bytes().to_vec(),
        };
        let [y, u, v] = red.map(sample);
        let color = if layout.full_color {
            WIDTH * HEIGHT
        } else {
            WIDTH * HEIGHT / 4
        };
        let across = if layout.full_color { WIDTH } else { WIDTH / 2 };
        let bytes = layout.depth.bytes();
        let (second, third) = if layout.interleaved {
            ([u, v].concat().repeat(color), Vec::new())
        } else {
            (u.repeat(color), v.repeat(color))
        };
        let first = y.repeat(WIDTH * HEIGHT);
        let (paired, own) = if layout.interleaved { (2, 0) } else { (1, 1) };
        // Rows end in bytes that are no part of the picture, as a decoder's do.
        let padded = |plane: &[u8], row: usize| -> (Vec<u8>, usize) {
            let rows = plane.chunks(row.max(1));
            (rows.flat_map(|r| [r, &[0; 6]].concat()).collect(), row + 6)
        };
        let (first, first_row) = padded(&first, WIDTH * bytes);
        let (second, second_row) = padded(&second, across * paired * bytes);
        let (third, third_row) = padded(&third, across * own * bytes);
        Planes {
            width: WIDTH as u32,
            height: HEIGHT as u32,
            layout,
            planes: [
                (&first, first_row),
                (&second, second_row),
                (&third, third_row),
            ],
        }
        .to_rgba8(colors)
        .expect("a picture")
    }

    #[test]
    fn a_copy_holds_the_planes_without_gaps() {
        let (first, color) = ((0..30).collect::<Vec<u8>>(), [7; 12]);
        let planes = Planes {
            width: 4,
            height: 3,
            layout: PlaneLayout::default(),
            planes: [(&first, 10), (&color, 6), (&color, 6)],
        };
        let copy = PlaneBuffer::copy(&planes).expect("copied");
        let held = copy.planes();
        assert_eq!(
            held.planes[0].0[..12],
            [0, 1, 2, 3, 10, 11, 12, 13, 20, 21, 22, 23]
        );
        assert_eq!((held.planes[0].1, held.planes[1].1), (4, 2));
        assert_eq!(held.planes[2].0, [7; 4]);
    }

    #[test]
    fn red_is_red_in_every_layout() {
        for at in 0..12 {
            let layout = PlaneLayout {
                full_color: at & 1 != 0,
                interleaved: at & 2 != 0,
                depth: [Depth::Eight, Depth::TenLow, Depth::TenHigh][at >> 2],
            };
            // Ten bits in two planes lie at the lower end, and interleaved ones at the upper.
            if matches!((layout.interleaved, layout.depth), (true, Depth::TenLow)) {
                continue;
            }
            for red in RED {
                for pixel in picture(layout, red).chunks(4) {
                    let near = |value: u8, wanted: u8| value.abs_diff(wanted) <= 3;
                    assert!(
                        near(pixel[0], 255) && near(pixel[1], 0) && near(pixel[2], 0),
                        "{layout:?}, {:?}: {pixel:?}",
                        red.0
                    );
                    assert_eq!(pixel[3], 255);
                }
            }
        }
    }

    #[test]
    fn parts_of_a_color_that_take_turns_are_one_plane() {
        let first = [1, 2, 3, 4, 5, 6, 7, 8];
        let pairs = [10, 20, 11, 21];
        let spaced = SpacedPlanes {
            width: 4,
            height: 2,
            depth: Depth::Eight,
            planes: [(&first, 4, 1), (&pairs[..3], 4, 2), (&pairs[1..], 4, 2)],
        };
        let planes = spaced.paired().expect("they take turns");
        assert_eq!(planes.planes[1].0, pairs);
        planes.check().expect("all of it is there");
        // The other way around they are not what the converters call a pair.
        let swapped = SpacedPlanes {
            planes: [(&first, 4, 1), (&pairs[1..], 4, 2), (&pairs[..3], 4, 2)],
            ..spaced
        };
        assert!(swapped.paired().is_none());
        let copy = swapped.copy().expect("enough of each");
        let planes = copy.planes().planes;
        assert_eq!(planes[0].0[..8], first);
        assert_eq!(planes[1].0[..2], [20, 21]);
        assert_eq!(planes[2].0[..2], [10, 11]);
        let short = SpacedPlanes {
            planes: [
                (&first[..7], 4, 1),
                (&pairs[1..], 4, 2),
                (&pairs[..3], 4, 2),
            ],
            ..spaced
        };
        assert!(short.copy().is_err());
    }

    #[test]
    fn a_plane_too_short_is_refused() {
        let layout = PlaneLayout::default();
        let short = Planes {
            width: 16,
            height: 16,
            layout,
            planes: [(&[0; 256], 16), (&[0; 64], 8), (&[0; 63], 8)],
        };
        assert!(short.to_rgba8(Colors::default()).is_err());
        let narrow = Planes {
            planes: [(&[0; 256], 15), (&[0; 64], 8), (&[0; 64], 8)],
            ..short
        };
        assert!(narrow.to_rgba8(Colors::default()).is_err());
    }
}
