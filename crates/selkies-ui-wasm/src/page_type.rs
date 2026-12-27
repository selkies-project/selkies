/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Letters drawn by the page.
//!
//! The browser has a text engine and the fonts of its system, for every language and every
//! script; the page draws each piece of text with it on a canvas of its own (`type.ts`) and hands
//! the picture in. These are the only functions the module asks of its host.

use selkies_ui::font::{Face, FontMetrics, RasterizedGlyph, Type};

#[link(wasm_import_module = "type")]
unsafe extern "C" {
    /// Writes the ascent, the descent, and the height of a capital of a face to `out`.
    #[link_name = "metrics"]
    fn type_metrics(face: u32, size: f32, out: *mut f32);
    /// How wide a text of `len` bytes at `text` is.
    #[link_name = "advance"]
    fn type_advance(face: u32, size: f32, text: *const u8, len: usize, from_right: u32) -> f32;
    /// Draws a text, and writes its width, height, left, top, and advance to `out`.
    #[link_name = "raster"]
    fn type_raster(
        face: u32,
        size: f32,
        text: *const u8,
        len: usize,
        from_right: u32,
        out: *mut f32,
    );
    /// Writes the coverage of what was drawn last to `out`, a byte for each pixel.
    #[link_name = "take"]
    fn type_take(out: *mut u8, len: usize);
}

/// The most pixels a piece may have: the atlas's.
const MOST_PIXELS: u32 = 2048 * 2048;

/// The number the page knows a face by.
const fn number(face: Face) -> u32 {
    match face {
        Face::Bold => 1,
        Face::Mono => 2,
        Face::MonoBold => 3,
        Face::Icons => 4,
        Face::Prompts => 5,
        Face::Regular => 0,
    }
}

/// The page's text engine.
pub struct PageType;

impl Type for PageType {
    fn metrics(&mut self, face: Face, size: f32) -> FontMetrics {
        let mut out = [0.0_f32; 3];
        // SAFETY: the page writes the three numbers `out` has room for, during the call.
        unsafe { type_metrics(number(face), size, out.as_mut_ptr()) };
        let [ascent, descent, cap_height] = out;
        FontMetrics {
            ascent,
            descent,
            leading: 0.0,
            cap_height,
            line_height: (size * 1.25).max(ascent + descent).ceil(),
        }
    }

    fn advance(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> f32 {
        // SAFETY: the page reads `text` during the call alone.
        unsafe {
            type_advance(
                number(face),
                size,
                text.as_ptr(),
                text.len(),
                from_right.into(),
            )
        }
    }

    fn raster(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> RasterizedGlyph {
        let mut out = [0.0_f32; 5];
        // SAFETY: the page reads `text`, and writes the five numbers `out` has room for, during
        // the call alone.
        unsafe {
            type_raster(
                number(face),
                size,
                text.as_ptr(),
                text.len(),
                from_right.into(),
                out.as_mut_ptr(),
            );
        }
        let [width, height, left, top, advance] = out;
        let (width, height) = (width as u32, height as u32);
        let count = width.saturating_mul(height).min(MOST_PIXELS);
        let mut alpha = vec![0_u8; count as usize];
        if count > 0 {
            // SAFETY: the page writes no more than the `alpha.len()` bytes there are.
            unsafe { type_take(alpha.as_mut_ptr(), alpha.len()) };
        }
        RasterizedGlyph {
            width: if count == width.saturating_mul(height) {
                width
            } else {
                0
            },
            height,
            left: left as i32,
            top: top as i32,
            advance,
            alpha,
            color: None,
        }
    }
}
