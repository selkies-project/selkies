/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The encodings that carry pixels without compression (RFC 6143, section 7.7): Raw, CopyRect,
//! RRE, and Hextile, each decoded straight into the framebuffer. The compressed one is `zrle`.
//!
//! RRE and Hextile draw a rectangle as a background and the rectangles that lie on it, which the
//! server may state in any size and number: each has to lie in the rectangle or tile it belongs
//! to, and those of RRE together may paint no more than a few times the rectangle's own area,
//! which twelve bytes apiece could otherwise ask for without end.

use std::io::Read;

use super::framebuffer::{Framebuffer, PIXEL, Pixel, Rect};
use super::wire;

/// The edge of a Hextile tile.
const HEXTILE: u16 = 16;

/// How many times over RRE's rectangles may paint the one they lie in. An encoder that splits
/// the picture into them paints no pixel twice.
const MAX_REPAINT: u64 = 4;

/// The bits of a Hextile tile's first byte.
mod hextile {
    pub const RAW: u8 = 1;
    pub const BACKGROUND: u8 = 2;
    pub const FOREGROUND: u8 = 4;
    pub const RECTANGLES: u8 = 8;
    pub const COLORED: u8 = 16;
}

/// Every pixel as it is.
pub fn raw(from: &mut impl Read, fb: &mut Framebuffer, rect: Rect) -> Result<(), String> {
    if rect.is_empty() {
        return Ok(());
    }
    let columns = rect.columns();
    for y in rect.rows() {
        wire::fill(from, fb.row_mut(&columns, y))?;
    }
    Ok(())
}

/// Pixels the framebuffer already holds at another position.
pub fn copy(from: &mut impl Read, fb: &mut Framebuffer, rect: Rect) -> Result<(), String> {
    let (x, y) = (wire::u16(from)?, wire::u16(from)?);
    fb.copy(rect, x, y)
}

/// A background and rectangles of one color each.
pub fn rre(from: &mut impl Read, fb: &mut Framebuffer, rect: Rect) -> Result<(), String> {
    let count = wire::u32(from)?;
    fb.fill(rect, wire::array(from)?);
    let mut paint = u64::from(rect.area()) * MAX_REPAINT;
    for _ in 0..count {
        let color: Pixel = wire::array(from)?;
        let part = Rect::new(
            wire::u16(from)?,
            wire::u16(from)?,
            wire::u16(from)?,
            wire::u16(from)?,
        );
        let part = within(rect, part).ok_or("RRE: a rectangle outside the one it belongs to")?;
        paint = paint
            .checked_sub(u64::from(part.area()).max(1))
            .ok_or("RRE: more rectangles than the one they lie in holds")?;
        fb.fill(part, color);
    }
    Ok(())
}

/// Tiles of raw pixels, or of a background and small rectangles. The colors a tile leaves out
/// are the last ones a tile before it gave.
pub fn hextile(from: &mut impl Read, fb: &mut Framebuffer, rect: Rect) -> Result<(), String> {
    let mut background = [0; PIXEL];
    let mut foreground = [0; PIXEL];
    for y in (0..rect.h).step_by(usize::from(HEXTILE)) {
        for x in (0..rect.w).step_by(usize::from(HEXTILE)) {
            let tile = Rect::new(
                rect.x + x,
                rect.y + y,
                HEXTILE.min(rect.w - x),
                HEXTILE.min(rect.h - y),
            );
            let form = wire::u8(from)?;
            if form & hextile::RAW != 0 {
                raw(from, fb, tile)?;
                continue;
            }
            if form & hextile::BACKGROUND != 0 {
                background = wire::array(from)?;
            }
            if form & hextile::FOREGROUND != 0 {
                foreground = wire::array(from)?;
            }
            fb.fill(tile, background);
            if form & hextile::RECTANGLES == 0 {
                continue;
            }
            for _ in 0..wire::u8(from)? {
                let color = if form & hextile::COLORED != 0 {
                    wire::array(from)?
                } else {
                    foreground
                };
                let [position, size] = wire::array(from)?;
                let part = Rect::new(
                    u16::from(position >> 4),
                    u16::from(position & 15),
                    u16::from(size >> 4) + 1,
                    u16::from(size & 15) + 1,
                );
                let part = within(tile, part).ok_or("Hextile: a rectangle outside its tile")?;
                fb.fill(part, color);
            }
        }
    }
    Ok(())
}

/// `part`, whose position is relative to `whole`, in the framebuffer's coordinates; None where it
/// leaves `whole`.
fn within(whole: Rect, part: Rect) -> Option<Rect> {
    let fits = u32::from(part.x) + u32::from(part.w) <= u32::from(whole.w)
        && u32::from(part.y) + u32::from(part.h) <= u32::from(whole.h);
    fits.then(|| Rect::new(whole.x + part.x, whole.y + part.y, part.w, part.h))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: Rect = Rect::new(1, 2, 18, 17);

    fn decode<'a>(
        read: impl Fn(&mut &'a [u8], &mut Framebuffer, Rect) -> Result<(), String>,
        wire: &'a [u8],
    ) -> Result<Framebuffer, String> {
        let mut fb = Framebuffer::new(20, 20).unwrap();
        let mut from = wire;
        read(&mut from, &mut fb, AT)?;
        assert!(from.is_empty(), "the rectangle's bytes were all read");
        Ok(fb)
    }

    fn blue(fb: &Framebuffer, x: usize, y: usize) -> u8 {
        fb.pixels()[(y * usize::from(fb.width()) + x) * PIXEL]
    }

    /// A 32-bit pixel of the client's format.
    fn pixel(blue: u8) -> [u8; 4] {
        [blue, 0, 0, 0]
    }

    fn rre_wire(count: u32, parts: &[(u8, [u16; 4])]) -> Vec<u8> {
        let mut wire = count.to_be_bytes().to_vec();
        wire.extend(pixel(1));
        for (color, at) in parts {
            wire.extend(pixel(*color));
            wire.extend(at.iter().flat_map(|v| v.to_be_bytes()));
        }
        wire
    }

    #[test]
    fn rre_paints_its_rectangles_over_the_background_in_order() {
        let parts = [(2, [0, 0, 3, 3]), (3, [2, 2, 16, 15])];
        let fb = decode(rre, &rre_wire(2, &parts)).unwrap();
        assert_eq!(blue(&fb, 0, 2), 0, "beside the rectangle");
        assert_eq!(blue(&fb, 1, 2), 2);
        assert_eq!(blue(&fb, 3, 4), 3);
        assert_eq!(blue(&fb, 18, 18), 3);
        assert_eq!(blue(&fb, 1, 18), 1);
    }

    #[test]
    fn rre_refuses_rectangles_outside_its_own_and_painting_without_end() {
        assert!(decode(rre, &rre_wire(1, &[(2, [10, 0, 9, 1])])).is_err());
        assert!(decode(rre, &rre_wire(1, &[(2, [0, 65535, 1, 65535])])).is_err());
        let whole = [(2, [0, 0, 18, 17]); 10];
        let refused = decode(rre, &rre_wire(u32::MAX, &whole)).err().unwrap();
        assert!(refused.contains("more rectangles"), "{refused}");
        let empty = vec![(2, [0, 0, 0, 0]); 2000];
        let refused = decode(rre, &rre_wire(u32::MAX, &empty)).err().unwrap();
        assert!(refused.contains("more rectangles"), "{refused}");
    }

    #[test]
    fn hextile_carries_its_colors_from_tile_to_tile() {
        // 18x17 at 16: tiles of 16x16, 2x16, 16x1, and 2x1.
        let mut wire = vec![2 | 4 | 8];
        wire.extend([pixel(1), pixel(2)].concat());
        wire.extend([1, 0xff, 0x00]); // one pixel in the last corner
        wire.extend([8, 1, 0x00, 0x10]); // the colors before: 2x1 at the tile's origin
        wire.push(1); // raw
        wire.extend((0..16).flat_map(|i| pixel(100 + i)));
        wire.extend([2 | 8 | 16]);
        wire.extend(pixel(5));
        wire.push(1);
        wire.extend(pixel(6));
        wire.extend([0x10, 0x00]);
        let fb = decode(hextile, &wire).unwrap();
        assert_eq!(blue(&fb, 1, 2), 1);
        assert_eq!(blue(&fb, 16, 17), 2);
        assert_eq!(
            [blue(&fb, 17, 2), blue(&fb, 18, 2), blue(&fb, 17, 3)],
            [2, 2, 1]
        );
        assert_eq!([blue(&fb, 1, 18), blue(&fb, 16, 18)], [100, 115]);
        assert_eq!([blue(&fb, 17, 18), blue(&fb, 18, 18)], [5, 6]);
    }

    #[test]
    fn hextile_refuses_a_rectangle_that_leaves_a_cut_tile() {
        let mut wire = vec![2];
        wire.extend(pixel(1));
        wire.extend([4 | 8]);
        wire.extend(pixel(2));
        wire.extend([1, 0x20, 0x00]); // the third column of a tile of two
        assert!(decode(hextile, &wire).err().unwrap().contains("outside"));
    }

    #[test]
    fn raw_pixels_land_in_their_rectangle_alone() {
        let wire: Vec<u8> = (0..AT.area())
            .flat_map(|i| pixel(1 + i as u8 % 200))
            .collect();
        let fb = decode(raw, &wire).unwrap();
        assert_eq!(
            [blue(&fb, 0, 2), blue(&fb, 1, 2), blue(&fb, 19, 2)],
            [0, 1, 0]
        );
        assert_eq!(blue(&fb, 1, 3), 19);
        assert!(decode(raw, &wire[1..]).is_err());
    }
}
