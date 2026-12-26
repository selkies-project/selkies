/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The size of a picture, and a picture in the formats the camera offers.
//!
//! Pictures travel as NV12. Applications choose between that and YUY2, which older programs take
//! for granted in a camera, so the library converts on the way out.

/// The longest side a camera of ours has.
pub const LONGEST: u32 = 4096;

/// The size of the camera's pictures: even, and at least 2 and at most [`LONGEST`] a side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    width: u32,
    height: u32,
}

impl Size {
    /// What a camera has that was told no size, or none it can have.
    pub const DEFAULT: Size = Size {
        width: 1280,
        height: 720,
    };

    /// `width` x `height`, or `None` where the camera cannot have it.
    pub const fn new(width: u32, height: u32) -> Option<Size> {
        const fn fits(side: u32) -> bool {
            side >= 2 && side <= LONGEST && side.is_multiple_of(2)
        }
        if fits(width) && fits(height) {
            Some(Size { width, height })
        } else {
            None
        }
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    /// The bytes of one picture as NV12: 25 MB at most.
    pub const fn bytes(self) -> usize {
        self.width as usize * self.height as usize / 2 * 3
    }
}

/// A format the camera offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Brightness, then color at half the size, both in rows as wide as the picture.
    Nv12,
    /// Brightness and color in one row, color at half the width.
    Yuy2,
}

impl Format {
    /// Every format, the one applications are offered first in front.
    pub const ALL: [Format; 2] = [Format::Nv12, Format::Yuy2];

    /// The four characters Windows writes it with.
    pub const fn fourcc(self) -> u32 {
        u32::from_le_bytes(match self {
            Format::Nv12 => *b"NV12",
            Format::Yuy2 => *b"YUY2",
        })
    }

    /// The bytes of one row without what pads it.
    pub const fn row(self, size: Size) -> usize {
        match self {
            Format::Nv12 => size.width as usize,
            Format::Yuy2 => size.width as usize * 2,
        }
    }

    /// The rows of one picture, those of color included.
    pub const fn rows(self, size: Size) -> usize {
        match self {
            Format::Nv12 => size.height as usize / 2 * 3,
            Format::Yuy2 => size.height as usize,
        }
    }
}

/// A black picture of `size` as NV12.
pub fn black(size: Size) -> Vec<u8> {
    let mut picture = vec![128; size.bytes()];
    picture[..size.width as usize * size.height as usize].fill(16);
    picture
}

/// Write the NV12 `picture` of `size` as `format` into `out`, whose rows begin `pitch` bytes apart;
/// false, and nothing written, where a length does not fit.
pub fn write(picture: &[u8], size: Size, format: Format, out: &mut [u8], pitch: usize) -> bool {
    let (row, rows) = (format.row(size), format.rows(size));
    let Some(needed) = pitch.checked_mul(rows - 1).and_then(|n| n.checked_add(row)) else {
        return false;
    };
    if picture.len() != size.bytes() || pitch < row || out.len() < needed {
        return false;
    }
    let width = size.width as usize;
    match format {
        Format::Nv12 => {
            for (to, from) in out.chunks_mut(pitch).zip(picture.chunks_exact(width)) {
                to[..row].copy_from_slice(from);
            }
        }
        Format::Yuy2 => {
            let (light, color) = picture.split_at(width * size.height as usize);
            let color = color.chunks_exact(width).flat_map(|line| [line, line]);
            let lines = light.chunks_exact(width).zip(color);
            for (to, (light, color)) in out.chunks_mut(pitch).zip(lines) {
                let pairs = light
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(color.as_chunks::<2>().0);
                for (to, (y, uv)) in to[..row].as_chunks_mut::<4>().0.iter_mut().zip(pairs) {
                    *to = [y[0], uv[0], y[1], uv[1]];
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_is_even_and_bounded() {
        for (width, height) in [
            (0, 2),
            (2, 0),
            (3, 2),
            (2, 3),
            (4098, 2),
            (2, u32::MAX),
            (1, 1),
        ] {
            assert_eq!(Size::new(width, height), None, "{width}x{height}");
        }
        assert_eq!(Size::new(2, 2).unwrap().bytes(), 6);
        assert_eq!(Size::new(LONGEST, LONGEST).unwrap().bytes(), 25_165_824);
        let default = Size::DEFAULT;
        assert_eq!(Size::new(default.width, default.height), Some(default));
    }

    #[test]
    fn a_picture_is_written_in_each_format_and_what_pads_a_row_is_left_alone() {
        let size = Size::new(4, 2).unwrap();
        let picture = [1, 2, 3, 4, 5, 6, 7, 8, 21, 22, 23, 24];
        let mut out = [0xee; 18];
        assert!(write(&picture, size, Format::Nv12, &mut out, 6));
        assert_eq!(
            out,
            [
                1, 2, 3, 4, 0xee, 0xee, 5, 6, 7, 8, 0xee, 0xee, 21, 22, 23, 24, 0xee, 0xee
            ]
        );
        let mut out = [0xee; 17];
        assert!(write(&picture, size, Format::Yuy2, &mut out, 9));
        assert_eq!(
            out,
            [1, 21, 2, 22, 3, 23, 4, 24, 0xee, 5, 21, 6, 22, 7, 23, 8, 24]
        );
    }

    #[test]
    fn a_length_that_does_not_fit_writes_nothing() {
        let size = Size::new(4, 2).unwrap();
        let picture = [9; 12];
        for (picture, room, pitch) in [
            (&picture[..11], 12, 4),
            (&picture[..], 11, 4),
            (&picture[..], 12, 3),
            (&picture[..], 12, 5),
            (&picture[..], 12, usize::MAX),
        ] {
            let mut out = vec![0; room];
            assert!(!write(picture, size, Format::Nv12, &mut out, pitch));
            assert!(out.iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn black_is_black_in_each_format() {
        let size = Size::new(4, 2).unwrap();
        let mut out = [0; 16];
        assert!(write(&black(size), size, Format::Yuy2, &mut out, 8));
        assert_eq!(out, [16, 128].repeat(8)[..]);
    }
}
