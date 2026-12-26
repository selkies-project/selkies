/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The client's copy of the server's framebuffer: 32-bit pixels in blue, green, red, unused
//! order, the format the client asks for, which the encoders take as they lie.
//!
//! The server states every size and position, so each is checked here before a pixel is touched:
//! a framebuffer larger than [`MAX_PIXELS`] is refused rather than allocated, and a rectangle
//! that leaves the framebuffer ends the connection, since a server that sends one has lost
//! track of the size it shares with the client. What changed is kept as a short list of
//! rectangles, folded into one that spans them once there are many.

use std::ops::Range;

/// The most pixels a framebuffer may have, 256 MiB of them: two 8K displays side by side.
pub const MAX_PIXELS: u32 = 1 << 26;

/// Bytes of one pixel.
pub const PIXEL: usize = 4;

/// The most damage rectangles kept apart.
const MAX_DAMAGE: usize = 128;

/// One pixel in the order it lies in memory: blue, green, red, unused.
pub type Pixel = [u8; PIXEL];

/// A rectangle in framebuffer pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }

    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub fn area(self) -> u32 {
        u32::from(self.w) * u32::from(self.h)
    }

    /// The columns it spans.
    pub fn columns(self) -> Range<usize> {
        usize::from(self.x)..usize::from(self.x) + usize::from(self.w)
    }

    /// The rows it spans.
    pub fn rows(self) -> Range<usize> {
        usize::from(self.y)..usize::from(self.y) + usize::from(self.h)
    }

    /// The smallest rectangle holding both, for two that lie in one framebuffer.
    pub fn union(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let right = (self.x + self.w).max(other.x + other.w);
        let bottom = (self.y + self.h).max(other.y + other.h);
        Self::new(x, y, right - x, bottom - y)
    }
}

/// Add `rect` to `list`, folding a long list into one rectangle spanning it.
pub fn note(list: &mut Vec<Rect>, rect: Rect) {
    if rect.is_empty() {
        return;
    }
    if list.len() == MAX_DAMAGE {
        let span = list.iter().copied().fold(rect, Rect::union);
        list.clear();
        list.push(span);
    } else {
        list.push(rect);
    }
}

/// The framebuffer as the updates received so far leave it, and what they changed.
pub struct Framebuffer {
    width: u16,
    height: u16,
    pixels: Vec<u8>,
    /// The most pixels any size of it may have.
    most: u32,
    /// What changed since the last [`Self::settle`].
    damage: Vec<Rect>,
}

impl Framebuffer {
    /// A black framebuffer of at most [`MAX_PIXELS`], now and at every later size, or why this
    /// size is refused.
    pub fn new(width: u16, height: u16) -> Result<Self, String> {
        Self::bounded(width, height, MAX_PIXELS)
    }

    /// [`Self::new`] with a bound of its own.
    pub fn bounded(width: u16, height: u16, most: u32) -> Result<Self, String> {
        Ok(Self {
            width,
            height,
            pixels: vec![0; checked_len(width, height, most)?],
            most,
            damage: Vec::new(),
        })
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    /// Every pixel, row after row without padding.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn damage(&self) -> &[Rect] {
        &self.damage
    }

    /// Forget the damage, once it was handed on.
    pub fn settle(&mut self) {
        self.damage.clear();
    }

    /// Record `rect` as changed.
    pub fn note(&mut self, rect: Rect) {
        note(&mut self.damage, rect);
    }

    /// Whether `rect` lies in the framebuffer, as an error that ends the connection.
    pub fn admit(&self, rect: Rect) -> Result<(), String> {
        let fits = u32::from(rect.x) + u32::from(rect.w) <= u32::from(self.width)
            && u32::from(rect.y) + u32::from(rect.h) <= u32::from(self.height);
        if fits {
            return Ok(());
        }
        Err(format!(
            "the server sent a {}x{} rectangle at {},{}, outside the {}x{} framebuffer",
            rect.w, rect.h, rect.x, rect.y, self.width, self.height
        ))
    }

    /// The bytes of `columns` in row `y`.
    pub fn row_mut(&mut self, columns: &Range<usize>, y: usize) -> &mut [u8] {
        let row = y * usize::from(self.width);
        &mut self.pixels[(row + columns.start) * PIXEL..(row + columns.end) * PIXEL]
    }

    /// Paint `rect`, which [`Self::admit`] admitted, in one color.
    pub fn fill(&mut self, rect: Rect, color: Pixel) {
        let columns = rect.columns();
        for y in rect.rows() {
            self.row_mut(&columns, y)
                .as_chunks_mut::<PIXEL>()
                .0
                .fill(color);
        }
    }

    /// Copy the pixels at `(from_x, from_y)` over `to`; the two may overlap.
    pub fn copy(&mut self, to: Rect, from_x: u16, from_y: u16) -> Result<(), String> {
        self.admit(to)?;
        self.admit(Rect::new(from_x, from_y, to.w, to.h))?;
        let width = usize::from(self.width);
        let len = usize::from(to.w) * PIXEL;
        let mut copy_row = |row: usize| {
            let from = ((usize::from(from_y) + row) * width + usize::from(from_x)) * PIXEL;
            let onto = ((usize::from(to.y) + row) * width + usize::from(to.x)) * PIXEL;
            self.pixels.copy_within(from..from + len, onto);
        };
        // Downward the last row goes first, or it would be read after it was written over.
        let rows = 0..usize::from(to.h);
        if from_y < to.y {
            rows.rev().for_each(&mut copy_row);
        } else {
            rows.for_each(&mut copy_row);
        }
        Ok(())
    }

    /// Take a new size, keeping the pixels both sizes have, as the protocol advises for servers
    /// that send only what changed with the size.
    pub fn resize(&mut self, width: u16, height: u16) -> Result<(), String> {
        if (width, height) == (self.width, self.height) {
            return Ok(());
        }
        let mut pixels = vec![0; checked_len(width, height, self.most)?];
        let kept = usize::from(width.min(self.width)) * PIXEL;
        let old = self.pixels.chunks_exact(usize::from(self.width) * PIXEL);
        for (new, old) in pixels.chunks_exact_mut(usize::from(width) * PIXEL).zip(old) {
            new[..kept].copy_from_slice(&old[..kept]);
        }
        self.pixels = pixels;
        self.width = width;
        self.height = height;
        self.damage.clear();
        Ok(())
    }
}

/// The bytes a framebuffer of this size takes, or why it is refused.
fn checked_len(width: u16, height: u16, most: u32) -> Result<usize, String> {
    let pixels = u32::from(width) * u32::from(height);
    if pixels == 0 {
        return Err(format!(
            "the server announced a framebuffer without pixels, {width}x{height}"
        ));
    }
    if pixels > most {
        return Err(format!(
            "the server announced a {width}x{height} framebuffer, more than the {most} pixels taken"
        ));
    }
    Ok(pixels as usize * PIXEL)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A framebuffer whose every pixel names its own position.
    fn numbered(width: u16, height: u16) -> Framebuffer {
        let mut fb = Framebuffer::new(width, height).unwrap();
        for y in 0..height {
            for x in 0..width {
                fb.fill(Rect::new(x, y, 1, 1), [x as u8, y as u8, 0, 0]);
            }
        }
        fb
    }

    fn at(fb: &Framebuffer, x: u16, y: u16) -> [u8; 2] {
        let i = (usize::from(y) * usize::from(fb.width()) + usize::from(x)) * PIXEL;
        [fb.pixels()[i], fb.pixels()[i + 1]]
    }

    #[test]
    fn a_copy_onto_itself_reads_every_pixel_before_it_is_written_over() {
        for (to, from) in [
            (Rect::new(1, 1, 5, 5), (0, 0)),
            (Rect::new(0, 0, 5, 5), (1, 1)),
            (Rect::new(2, 0, 5, 6), (0, 0)),
            (Rect::new(0, 2, 6, 3), (0, 1)),
        ] {
            let mut fb = numbered(8, 8);
            fb.copy(to, from.0, from.1).unwrap();
            for y in 0..to.h {
                for x in 0..to.w {
                    assert_eq!(
                        at(&fb, to.x + x, to.y + y),
                        [(from.0 + x) as u8, (from.1 + y) as u8],
                        "{to:?} from {from:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_rectangle_is_admitted_up_to_the_last_pixel_and_refused_past_it() {
        let fb = Framebuffer::new(10, 6).unwrap();
        assert!(fb.admit(Rect::new(0, 0, 10, 6)).is_ok());
        assert!(fb.admit(Rect::new(10, 6, 0, 0)).is_ok());
        assert!(fb.admit(Rect::new(9, 5, 1, 1)).is_ok());
        assert!(fb.admit(Rect::new(9, 5, 2, 1)).is_err());
        assert!(fb.admit(Rect::new(0, 6, 1, 1)).is_err());
        assert!(fb.admit(Rect::new(65535, 65535, 65535, 65535)).is_err());
    }

    #[test]
    fn a_copy_that_leaves_the_framebuffer_at_either_end_is_refused() {
        let mut fb = Framebuffer::new(10, 6).unwrap();
        assert!(fb.copy(Rect::new(0, 0, 4, 4), 7, 0).is_err());
        assert!(fb.copy(Rect::new(7, 0, 4, 4), 0, 0).is_err());
    }

    #[test]
    fn a_size_without_pixels_or_past_the_bound_is_refused_before_it_is_allocated() {
        assert!(Framebuffer::new(0, 600).is_err());
        assert!(Framebuffer::new(65535, 65535).is_err());
        let mut fb = numbered(4, 4);
        assert!(fb.resize(65535, 65535).is_err());
        assert_eq!((fb.width(), fb.height()), (4, 4));
    }

    #[test]
    fn a_resize_keeps_the_pixels_both_sizes_have() {
        let mut fb = numbered(6, 4);
        fb.resize(3, 8).unwrap();
        assert_eq!(at(&fb, 2, 3), [2, 3]);
        assert_eq!(at(&fb, 2, 5), [0, 0]);
        fb.resize(9, 2).unwrap();
        assert_eq!(at(&fb, 2, 1), [2, 1]);
        assert_eq!(at(&fb, 8, 1), [0, 0]);
    }

    #[test]
    fn damage_past_the_list_folds_into_a_rectangle_that_spans_it() {
        let mut fb = Framebuffer::new(400, 300).unwrap();
        for i in 0..1000u16 {
            fb.note(Rect::new(i % 397, i % 299, 3, 1));
        }
        assert!(fb.damage().len() <= MAX_DAMAGE);
        let span = fb.damage().iter().copied().reduce(Rect::union).unwrap();
        assert_eq!(span, Rect::new(0, 0, 399, 299));
        fb.settle();
        fb.note(Rect::new(5, 5, 0, 9));
        assert!(fb.damage().is_empty());
    }
}
