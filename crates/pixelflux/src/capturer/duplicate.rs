/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a duplicated desktop takes to become the picture its user sees.
//!
//! A system that hands out its own desktop surface hands it out as the monitor scans it, turned
//! where the monitor is, and beside it the pointer, which the monitor's own plane shows. The
//! surface is turned upright ([`Turn`]) and the pointer laid over it ([`Shape`]).

use super::fit::Size;

/// How far the surface is turned clockwise to stand upright.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

impl Turn {
    /// The size of a `surface` once upright. The same turn takes that size back.
    pub fn upright(self, surface: Size) -> Size {
        match self {
            Turn::None | Turn::Half => surface,
            Turn::Quarter | Turn::ThreeQuarters => Size {
                width: surface.height,
                height: surface.width,
            },
        }
    }

    /// Where the rectangle `x`, `y`, `width`, `height` of a `surface` is once upright.
    pub fn place(
        self,
        surface: Size,
        (x, y, width, height): (i32, i32, i32, i32),
    ) -> (i32, i32, i32, i32) {
        let right = surface.width as i32 - x - width;
        let below = surface.height as i32 - y - height;
        match self {
            Turn::None => (x, y, width, height),
            Turn::Quarter => (below, x, height, width),
            Turn::Half => (right, below, width, height),
            Turn::ThreeQuarters => (y, right, height, width),
        }
    }
}

/// The three ways a system describes a pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Two masks of a bit a pixel, one below the other: the first keeps the screen, and the second
    /// then inverts it.
    Monochrome,
    /// B,G,R,A with straight alpha.
    Color,
    /// B,G,R and a mask in place of alpha: clear, the color replaces the screen, and set, its bits
    /// invert the screen's.
    Masked,
}

/// A pointer's picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shape {
    pub size: Size,
    /// B,G,R,A. Where the pointer does not blend, no alpha has the color invert the screen, which
    /// black does nothing of, and any replaces it.
    pub pixels: Vec<[u8; 4]>,
    /// Alpha mixes the color with the screen.
    pub blends: bool,
}

impl Shape {
    /// The pointer of `kind` in `data`, `width` pixels wide and `rows` high at `pitch` bytes a row,
    /// both masks of a monochrome one counted on their own; `None` where the data holds less.
    pub fn read(kind: Kind, (width, rows): (u32, u32), pitch: usize, data: &[u8]) -> Option<Self> {
        let (across, down) = (width as usize, rows as usize);
        let least = if kind == Kind::Monochrome {
            across.div_ceil(8)
        } else {
            across * 4
        };
        if width == 0 || rows == 0 || pitch < least {
            return None;
        }
        let row = |y: usize| data.get(y * pitch..)?.get(..least);
        let mut pixels = Vec::with_capacity(across * down);
        for y in 0..down {
            if kind == Kind::Monochrome {
                let (keeps, inverts) = (row(y)?, row(y + down)?);
                let bit = |mask: &[u8], x: usize| mask[x / 8] & (0x80 >> (x % 8)) != 0;
                pixels.extend((0..across).map(|x| {
                    let c = if bit(inverts, x) { 255 } else { 0 };
                    [c, c, c, if bit(keeps, x) { 0 } else { 255 }]
                }));
            } else {
                pixels.extend(row(y)?.as_chunks::<4>().0.iter().map(|&[b, g, r, a]| {
                    if kind == Kind::Masked {
                        [b, g, r, if a == 0 { 255 } else { 0 }]
                    } else {
                        [b, g, r, a]
                    }
                }));
            }
        }
        Some(Self {
            size: Size {
                width,
                height: rows,
            },
            pixels,
            blends: kind == Kind::Color,
        })
    }

    /// The pixel at `x`, `y`; `None` outside.
    pub fn at(&self, x: i32, y: i32) -> Option<[u8; 4]> {
        let (x, y) = (u32::try_from(x).ok()?, u32::try_from(y).ok()?);
        (x < self.size.width && y < self.size.height)
            .then(|| self.pixels[(y * self.size.width + x) as usize])
    }
}

/// The `screen`'s color under a pointer's `pixel`, as the capture's shader draws it.
pub fn over(pixel: [u8; 4], blends: bool, screen: [u8; 4]) -> [u8; 4] {
    let alpha = u32::from(pixel[3]);
    let mut shown = screen;
    for (shown, color) in shown.iter_mut().zip(pixel).take(3) {
        *shown = if !blends && alpha == 0 {
            *shown ^ color
        } else {
            let mixed = u32::from(color) * alpha + u32::from(*shown) * (255 - alpha);
            ((mixed + 127) / 255) as u8
        };
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    const SURFACE: Size = Size {
        width: 6,
        height: 4,
    };
    const TURNS: [Turn; 4] = [Turn::None, Turn::Quarter, Turn::Half, Turn::ThreeQuarters];

    /// The surface's top left corner goes where a clockwise turn takes it, and a rectangle keeps
    /// its pixels.
    #[test]
    fn a_surface_turns_clockwise() {
        let corners = TURNS.map(|turn| turn.place(SURFACE, (0, 0, 1, 1)));
        assert_eq!(
            corners,
            [(0, 0, 1, 1), (3, 0, 1, 1), (5, 3, 1, 1), (0, 5, 1, 1)]
        );
        for turn in TURNS {
            let upright = turn.upright(SURFACE);
            assert_eq!(turn.upright(upright), SURFACE);
            let mut seen = vec![false; (upright.width * upright.height) as usize];
            for y in 0..4 {
                for x in 0..6 {
                    let (u, v, ..) = turn.place(SURFACE, (x, y, 1, 1));
                    seen[(v * upright.width as i32 + u) as usize] = true;
                }
            }
            assert!(seen.iter().all(|&s| s), "{turn:?}");
            let (x, y, width, height) = turn.place(SURFACE, (1, 1, 3, 2));
            let inside = (1..3)
                .flat_map(|v| (1..4).map(move |u| (u, v)))
                .all(|(u, v)| {
                    let (u, v, ..) = turn.place(SURFACE, (u, v, 1, 1));
                    (x..x + width).contains(&u) && (y..y + height).contains(&v)
                });
            assert!(inside && width * height == 6, "{turn:?}");
        }
    }

    /// The two masks of a black and white pointer show the screen, invert it, or cover it.
    #[test]
    fn a_monochrome_pointer_covers_or_inverts() {
        let shape = Shape::read(
            Kind::Monochrome,
            (4, 1),
            2,
            &[0b1100_0000, 0, 0b0101_0000, 0],
        )
        .unwrap();
        let screen = [10, 200, 0, 255];
        let shown: Vec<_> = shape
            .pixels
            .iter()
            .map(|&p| over(p, shape.blends, screen))
            .collect();
        assert_eq!(
            shown,
            [
                screen,
                [245, 55, 255, 255],
                [0, 0, 0, 255],
                [255, 255, 255, 255]
            ]
        );
    }

    /// A color pointer mixes by its alpha, and a masked one covers or inverts by its bits.
    #[test]
    fn a_color_pointer_mixes_and_a_masked_one_does_not() {
        let screen = [100, 100, 100, 255];
        let data = [0, 0, 200, 0, 0, 0, 200, 255, 0, 0, 200, 51];
        let color = Shape::read(Kind::Color, (3, 1), 12, &data).unwrap();
        let shown = |shape: &Shape, x| over(shape.at(x, 0).unwrap(), shape.blends, screen);
        assert_eq!(shown(&color, 0), screen);
        assert_eq!(shown(&color, 1), [0, 0, 200, 255]);
        assert_eq!(shown(&color, 2), [80, 80, 120, 255]);
        let masked = Shape::read(Kind::Masked, (3, 1), 12, &data).unwrap();
        assert_eq!(shown(&masked, 0), [0, 0, 200, 255]);
        assert_eq!(shown(&masked, 1), [100, 100, 100 ^ 200, 255]);
        assert_eq!(color.at(3, 0), None);
        assert_eq!(color.at(0, -1), None);
    }

    /// A shape shorter than it says is no shape.
    #[test]
    fn a_short_shape_is_refused() {
        assert_eq!(Shape::read(Kind::Color, (2, 2), 8, &[0; 15]), None);
        assert_eq!(Shape::read(Kind::Color, (2, 1), 4, &[0; 16]), None);
        assert_eq!(Shape::read(Kind::Monochrome, (9, 2), 2, &[0; 6]), None);
        assert_eq!(Shape::read(Kind::Masked, (0, 1), 4, &[0; 4]), None);
        assert!(Shape::read(Kind::Monochrome, (9, 2), 2, &[0; 8]).is_some());
    }
}
