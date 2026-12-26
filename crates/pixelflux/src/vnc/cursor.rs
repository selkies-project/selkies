/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The server's pointer, drawn by the consumer at its own pointer's place rather than by the
//! server into the framebuffer, where it would trail the hand by a frame and its delays.
//!
//! The registered sink is the process's, as the X11 cursor monitor's is: a consumer registers
//! once and takes the pointer of whichever capture runs. The server sends an image only when it
//! changes, so the last one is kept for a consumer that registers after it came. Until a server
//! sent its first the consumer has an arrow: some never send any, and one that draws the server's
//! pointer in place of its own would leave the hand without.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use super::Controls;
use super::message::Cursor;
use crate::capturer::pointer;
use crate::report::StreamReport;
use crate::sink::{CursorImage, CursorSink};

/// The sink and what it is due: the current image, and the capture whose it is.
struct Slot {
    sink: Option<Arc<dyn CursorSink>>,
    last: Option<(Arc<StreamReport>, CursorImage)>,
}

static SLOT: Mutex<Slot> = Mutex::new(Slot {
    sink: None,
    last: None,
});

/// Register the consumer of cursor images and hand it the current one; `None` withdraws it.
pub(crate) fn set_sink(sink: Option<Arc<dyn CursorSink>>) {
    let last = {
        let mut slot = SLOT.lock().unwrap_or_else(PoisonError::into_inner);
        slot.sink.clone_from(&sink);
        slot.last.clone()
    };
    if let (Some(sink), Some((_, last))) = (sink, last) {
        sink.cursor(last);
    }
}

/// The arrow, its tip at the top left: `#` for its outline and `.` for its face.
const ARROW: [&[u8; 12]; 19] = [
    b"#           ",
    b"##          ",
    b"#.#         ",
    b"#..#        ",
    b"#...#       ",
    b"#....#      ",
    b"#.....#     ",
    b"#......#    ",
    b"#.......#   ",
    b"#........#  ",
    b"#.........# ",
    b"#......#####",
    b"#...#..#    ",
    b"#..##..#    ",
    b"#.#  #..#   ",
    b"##   #..#   ",
    b"#     #..#  ",
    b"      #..#  ",
    b"       ##   ",
];

/// Hand the consumer the arrow as the pointer of the capture `of`, unless one of its own is there,
/// as after a reconnection: an image of another capture may be another server's pointer. Where the
/// server paints its pointer into the picture there is none, and none of a capture that stopped.
pub(super) fn arrow(of: &Controls) {
    if of.stopped() || of.capture_cursor.load(Ordering::Relaxed) {
        return;
    }
    let its_own = {
        let slot = SLOT.lock().unwrap_or_else(PoisonError::into_inner);
        let last = slot.last.as_ref();
        last.is_some_and(|(whose, _)| Arc::ptr_eq(whose, &of.report))
    };
    if its_own {
        return;
    }
    let pixels = ARROW.iter().copied().flatten().map(|pixel| match pixel {
        b'#' => 0xff00_0000,
        b'.' => 0xffff_ffff,
        _ => 0,
    });
    let pixels: Vec<u32> = pixels.collect();
    let size = (ARROW[0].len(), ARROW.len());
    let cap = of.cursor_cap.load(Ordering::Relaxed);
    hand(of, drawn(&pixels, size, (0, 0), cap));
}

/// Hand a cursor the server of the capture `of` sent to the consumer, no larger than it asked.
pub(super) fn deliver(of: &Controls, cursor: &Cursor) {
    hand(of, image(cursor, of.cursor_cap.load(Ordering::Relaxed)));
}

/// Hand `image` to the consumer as the pointer of the capture `of`, and keep it.
fn hand(of: &Controls, image: CursorImage) {
    if crate::SHUTDOWN.load(Ordering::Relaxed) {
        return;
    }
    let sink = {
        let mut slot = SLOT.lock().unwrap_or_else(PoisonError::into_inner);
        slot.last = Some((of.report.clone(), image.clone()));
        slot.sink.clone()
    };
    if let Some(sink) = sink {
        sink.cursor(image);
    }
}

/// Forget the current image where it is of the capture `of`, whose server is gone: one started
/// since may have brought its own.
pub(super) fn forget(of: &Controls) {
    let mut slot = SLOT.lock().unwrap_or_else(PoisonError::into_inner);
    slot.last
        .take_if(|(whose, _)| Arc::ptr_eq(whose, &of.report));
}

/// The cursor's pixels as ARGB, the colors multiplied by the alpha: one its mask leaves out is
/// transparent, and without a mask each has an alpha of its own.
fn argb(cursor: &Cursor) -> Vec<u32> {
    let width = usize::from(cursor.width);
    let pixels = cursor.pixels.as_chunks::<4>().0.iter();
    let Some(mask) = &cursor.mask else {
        return pixels
            .map(|&[r, g, b, a]| u32::from_be_bytes([a, r.min(a), g.min(a), b.min(a)]))
            .collect();
    };
    pixels
        .enumerate()
        .map(|(at, &[b, g, r, _])| {
            let (x, y) = (at % width, at / width);
            let shown = mask[y * width.div_ceil(8) + x / 8] & (0x80 >> (x % 8)) != 0;
            if shown {
                u32::from_be_bytes([255, r, g, b])
            } else {
                0
            }
        })
        .collect()
}

/// The image a consumer draws, its longest edge within `cap`. A cursor without pixels, which a
/// server sends for no pointer, hides it.
fn image(cursor: &Cursor, cap: i32) -> CursorImage {
    let size = (usize::from(cursor.width), usize::from(cursor.height));
    let hot = (i32::from(cursor.hot_x), i32::from(cursor.hot_y));
    drawn(&argb(cursor), size, hot, cap)
}

fn drawn(argb: &[u32], size: (usize, usize), hot: (i32, i32), cap: i32) -> CursorImage {
    let (kind, png, hot_x, hot_y) = pointer::to_png(argb, size, hot, cap);
    CursorImage {
        kind,
        png,
        hot_x,
        hot_y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursors_mask_makes_pixels_transparent_and_keeps_the_others_colors() {
        let cursor = Cursor {
            width: 9,
            height: 2,
            hot_x: 0,
            hot_y: 0,
            pixels: (0..18).flat_map(|i| [i, 100 + i, 200 + i, 77]).collect(),
            mask: Some(vec![0b1000_0001, 0b1000_0000, 0b0100_0000, 0]),
        };
        let shown: Vec<_> = argb(&cursor)
            .into_iter()
            .enumerate()
            .filter(|&(_, pixel)| pixel != 0)
            .collect();
        assert_eq!(
            shown,
            [
                (0, 0xffc8_6400),
                (7, 0xffcf_6b07),
                (8, 0xffd0_6c08),
                (10, 0xffd2_6e0a),
            ]
        );
    }

    #[test]
    fn a_shadow_keeps_its_transparency_and_a_color_its_channel() {
        let cursor = Cursor {
            width: 4,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            // Opaque red, half a green, a shadow, and a color past its alpha.
            pixels: [
                [255, 0, 0, 255],
                [0, 128, 0, 128],
                [0, 0, 0, 64],
                [9, 0, 0, 0],
            ]
            .concat(),
            mask: None,
        };
        assert_eq!(argb(&cursor), [0xffff_0000, 0x8000_8000, 0x4000_0000, 0]);
        let shown = image::load_from_memory(&image(&cursor, 128).png).unwrap();
        let shown: Vec<_> = shown.to_rgba8().pixels().map(|p| p.0).collect();
        assert_eq!(
            shown,
            [[255, 0, 0, 255], [0, 255, 0, 128], [0, 0, 0, 64]],
            "cropped to what shows"
        );
    }

    #[test]
    fn a_cursor_without_pixels_hides_the_pointer() {
        let cursor = Cursor {
            width: 0,
            height: 0,
            hot_x: 0,
            hot_y: 0,
            pixels: Vec::new(),
            mask: Some(Vec::new()),
        };
        assert_eq!(image(&cursor, 128).kind, "hide");
    }
}
