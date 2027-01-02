/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The user's own camera as a room has it: 240x180 in VP8, which is what SealSkin's page decodes.
//!
//! Every picture is a key frame, as a WebP is one. So none that the server or a slow connection lets
//! go is missed by the next, and whoever comes into the room sees the camera at once. That costs more
//! than pictures that predict from each other, which so small a picture at 15 a second has room for:
//! the quality follows the picture, so that a second of them stays near [`BYTES`] times 15, half of
//! what a browser is asked for its camera.

use image_webp::{ColorType, EncoderParams, WebPEncoder};

use super::Face;
use crate::camera::{I420Picture, RawPicture};
use crate::decode::color::{Colors, PlaneLayout, Planes};
use crate::types::{ClientCoreError, Result};

/// The size of the picture, as SealSkin's page has it.
const WIDTH: usize = 240;
const HEIGHT: usize = 180;
/// The bytes a picture is to have: 500 kbit/s at 15 a second.
const BYTES: usize = 4_200;
/// What the quality is kept between, of 100, and what it begins at.
const QUALITIES: std::ops::RangeInclusive<u8> = 20..=88;
const QUALITY: u8 = 70;

/// Makes the room's pictures of a camera's.
pub struct OwnFace {
    raw: I420Picture,
    /// The small picture's three planes, one after the other.
    small: Vec<u8>,
    rgb: Vec<u8>,
    quality: u8,
}

impl Default for OwnFace {
    fn default() -> Self {
        Self {
            raw: I420Picture::default(),
            small: vec![0; WIDTH * HEIGHT * 3 / 2],
            rgb: Vec::with_capacity(WIDTH * HEIGHT * 3),
            quality: QUALITY,
        }
    }
}

/// A part of a plane: where it begins, and its size.
#[derive(Clone, Copy)]
struct Part {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

/// Fills `to`, `width` across, with `part` of a plane `stride` across: each sample is the mean of those
/// it stands for.
fn shrink(from: &[u8], stride: usize, part: Part, to: &mut [u8], width: usize) {
    let height = to.len() / width;
    let span = |n: usize, of: usize, whole: usize, begin: usize| {
        let at = begin + n * whole / of;
        at..(begin + (n + 1) * whole / of).max(at + 1)
    };
    for (y, row) in to.chunks_exact_mut(width).enumerate() {
        let rows = span(y, height, part.height, part.y);
        for (x, to) in row.iter_mut().enumerate() {
            let columns = span(x, width, part.width, part.x);
            let count = rows.len() * columns.len();
            let lines = rows.clone().map(|y| &from[y * stride..][columns.clone()]);
            let sum: usize = lines.flatten().map(|sample| usize::from(*sample)).sum();
            *to = u8::try_from((sum + count / 2) / count).unwrap_or(u8::MAX);
        }
    }
}

impl OwnFace {
    /// What the room is shown of `raw`, the middle of it where it is wider or higher, and that as a
    /// frame.
    ///
    /// # Errors
    ///
    /// As for a picture of the camera's that is not read ([`I420Picture::take`]).
    pub fn take(&mut self, raw: &RawPicture<'_>) -> Result<(Face, Vec<u8>)> {
        self.raw.take(raw)?;
        let (width, height) = (self.raw.width(), self.raw.height());
        let (wide, high) = (height * WIDTH / HEIGHT, width * HEIGHT / WIDTH);
        // Of whole pairs, which the colors have a sample for.
        let pairs = |side: usize| (side / 2).max(1);
        let half = Part {
            width: pairs(width.min(wide)),
            height: pairs(height.min(high)),
            x: (width - width.min(wide)) / 4,
            y: (height - height.min(high)) / 4,
        };
        let whole = Part {
            x: half.x * 2,
            y: half.y * 2,
            width: half.width * 2,
            height: half.height * 2,
        };
        let (y, u, v) = self.raw.planes();
        let (small_y, colors) = self.small.split_at_mut(WIDTH * HEIGHT);
        let (small_u, small_v) = colors.split_at_mut(WIDTH * HEIGHT / 4);
        shrink(y, width, whole, small_y, WIDTH);
        shrink(u, width / 2, half, small_u, WIDTH / 2);
        shrink(v, width / 2, half, small_v, WIDTH / 2);
        let planes = Planes {
            width: WIDTH as u32,
            height: HEIGHT as u32,
            layout: PlaneLayout::default(),
            planes: [(small_y, WIDTH), (small_u, WIDTH / 2), (small_v, WIDTH / 2)],
        };
        let pixels = planes.to_rgba8(Colors {
            full_range: false,
            bt601: true,
        })?;
        let face = Face {
            width: WIDTH as u32,
            height: HEIGHT as u32,
            pixels,
        };
        let frame = self.encode(&face.pixels)?;
        Ok((face, frame))
    }

    fn encode(&mut self, pixels: &[u8]) -> Result<Vec<u8>> {
        self.rgb.clear();
        let pixels = pixels.as_chunks::<4>().0.iter();
        self.rgb
            .extend(pixels.flat_map(|[r, g, b, _]| [*r, *g, *b]));
        let mut file = Vec::with_capacity(2 * BYTES);
        let mut encoder = WebPEncoder::new(&mut file);
        let mut params = EncoderParams::default();
        params.use_lossy = true;
        params.lossy_quality = self.quality;
        encoder.set_params(params);
        let failed = |why: String| ClientCoreError::Codec(format!("the camera's picture: {why}"));
        encoder
            .encode(&self.rgb, WIDTH as u32, HEIGHT as u32, ColorType::Rgb8)
            .map_err(|err| failed(err.to_string()))?;
        let frame = frame_of(&file).ok_or_else(|| failed("the file has no frame".to_owned()))?;
        // Down in large steps and up in small ones, as a picture too many is felt and one too plain
        // is not.
        let step = if frame.len() > BYTES {
            self.quality.saturating_sub(4)
        } else if frame.len() < BYTES * 4 / 5 {
            self.quality + 1
        } else {
            self.quality
        };
        self.quality = step.clamp(*QUALITIES.start(), *QUALITIES.end());
        Ok(frame.to_vec())
    }
}

/// The frame of VP8 that a WebP of one is.
fn frame_of(file: &[u8]) -> Option<&[u8]> {
    let rest = file.strip_prefix(b"RIFF")?.get(4..)?;
    let rest = rest.strip_prefix(b"WEBPVP8 ")?;
    let (length, rest) = rest.split_first_chunk::<4>()?;
    rest.get(..usize::try_from(u32::from_le_bytes(*length)).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::{Matrix, RawFormat};
    use crate::decode::read_key_frame;
    use crate::faces::still;
    use crate::types::VideoCodec;

    /// A camera's picture: red, green, and blue a third each from left to right, as much of it as is
    /// wider than the room's in black on both sides, under noise of so much.
    fn camera(width: usize, height: usize, noise: u32) -> Vec<u8> {
        let seen = height * WIDTH / HEIGHT;
        let edge = width.saturating_sub(seen) / 2;
        let mut random = 1u32;
        let mut picture = Vec::with_capacity(width * height * 4);
        for at in 0..width * height {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let grain = (random >> 24) * noise / 256;
            let third = (at % width)
                .checked_sub(edge)
                .map(|x| x * 3 / seen.min(width));
            let mut pixel = [0, 0, 0, 255];
            if let Some(color @ 0..3) = third {
                pixel[2 - color] = 200;
            }
            picture.extend(pixel.map(|c: u8| c.saturating_add(u8::try_from(grain).unwrap_or(0))));
        }
        picture
    }

    fn raw(data: &[u8], width: usize, height: usize) -> RawPicture<'_> {
        RawPicture {
            format: RawFormat::Bgra,
            width: width as u32,
            height: height as u32,
            stride: width as u32 * 4,
            matrix: Matrix::Bt601,
            full_range: true,
            data,
        }
    }

    #[test]
    fn a_room_is_shown_the_middle_of_a_camera_of_any_size_as_it_is_seen_here() {
        for (width, height) in [
            (1280, 720),
            (640, 480),
            (1920, 1080),
            (160, 120),
            (322, 242),
        ] {
            let data = camera(width, height, 0);
            let mut own = OwnFace::default();
            let (seen, frame) = own.take(&raw(&data, width, height)).expect("a frame");
            let head = read_key_frame(VideoCodec::Vp8, &frame).expect("a key frame");
            assert_eq!((head.width, head.height), (240, 180));
            let shown = still(&frame).expect("decoded");
            for face in [&seen, &shown] {
                for (third, color) in [[200, 0, 0], [0, 200, 0], [0, 0, 200]].iter().enumerate() {
                    let at = (90 * 240 + 40 + third * 80) * 4;
                    let near = face.pixels[at..at + 3].iter().zip(color);
                    let most = near
                        .map(|(a, b): (&u8, &i32)| (i32::from(*a) - b).abs())
                        .max();
                    assert!(most < Some(12), "{width}x{height} {third}: {most:?}");
                }
                assert!(
                    face.pixels[90 * 240 * 4] > 150,
                    "nothing beside the middle is in it"
                );
            }
        }
        let mut own = OwnFace::default();
        let (seen, _) = own
            .take(&raw(&camera(480, 640, 0), 480, 640))
            .expect("a frame");
        assert_eq!((seen.width, seen.height), (240, 180), "one that stands");
    }

    #[test]
    fn a_picture_that_is_hard_to_code_is_plainer_and_no_larger() {
        let mut own = OwnFace::default();
        let data = camera(640, 480, 90);
        let sizes: Vec<usize> = (0..30)
            .map(|_| own.take(&raw(&data, 640, 480)).expect("a frame").1.len())
            .collect();
        let late = &sizes[20..];
        assert!(late.iter().all(|size| *size < BYTES * 5 / 4), "{sizes:?}");
        let data = camera(640, 480, 0);
        for _ in 0..80 {
            own.take(&raw(&data, 640, 480)).expect("a frame");
        }
        assert_eq!(own.quality, *QUALITIES.end());
    }
}
