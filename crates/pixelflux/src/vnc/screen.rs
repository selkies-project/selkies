/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The remote screen as the encoder sees it, kept apart from the framebuffer the session decodes
//! into (`framebuffer`), so a frame is never taken in the middle of an update.
//!
//! The session publishes each update once it came whole. Publishing copies what the update says
//! it changed, a tile at a time, and leaves out the tiles whose pixels are the ones already
//! there: servers send whole areas for a small change, and every pixel for a repair
//! (`writer`), and neither is to be coded again as motion or to take a still screen's refined
//! picture back. A tile that did change is told from one that did not at the first row that
//! differs, so comparing costs next to nothing where there is something to copy.
//!
//! The encoder holds the lock while it codes a frame. Only the session's next publication waits
//! for that, after it asked the server for the update after it, and it would have no encoder to
//! hand its picture to before then.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::framebuffer::{Framebuffer, PIXEL, Rect, note};

/// The edge of the tiles an update is compared in.
const TILE: usize = 64;

/// The published picture.
#[derive(Default)]
pub struct Picture {
    pub width: u16,
    pub height: u16,
    /// Every pixel, in the framebuffer's format; empty until the first update.
    pub pixels: Vec<u8>,
    /// What changed since the encoder last took it.
    pub changed: Vec<Rect>,
    /// When the oldest of those changes was published, on the capture clock.
    pub changed_ns: i64,
    /// Counts the publications that changed something.
    pub published: u64,
    /// The buffers of earlier sizes, freed by the encoder once its session, which may have
    /// pinned them for its device, took the new one.
    pub retired: Vec<Vec<u8>>,
}

/// The picture and the wait for its next change.
#[derive(Default)]
pub struct Screen {
    picture: Mutex<Picture>,
    changed: Condvar,
}

impl Screen {
    pub fn lock(&self) -> MutexGuard<'_, Picture> {
        self.picture.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Give the lock back until the picture changes, [`Self::wake`] is called, or `wait` passed.
    pub fn wait<'a>(
        &'a self,
        picture: MutexGuard<'a, Picture>,
        wait: Duration,
    ) -> MutexGuard<'a, Picture> {
        self.changed
            .wait_timeout(picture, wait)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    /// End a wait, for a change that is not the picture's. Taking the lock first means a waiter
    /// either sees the change before it waits or is woken.
    pub fn wake(&self) {
        drop(self.lock());
        self.changed.notify_all();
    }

    /// Publish what `fb` says it changed, which it then forgets; true where any pixel did.
    pub fn publish(&self, fb: &mut Framebuffer) -> bool {
        if fb.damage().is_empty() {
            return false;
        }
        let mut picture = self.lock();
        let picture = &mut *picture;
        let before = picture.changed.len();
        if (picture.width, picture.height) != (fb.width(), fb.height()) || picture.pixels.is_empty()
        {
            let old = std::mem::replace(&mut picture.pixels, fb.pixels().to_vec());
            if !old.is_empty() {
                picture.retired.push(old);
            }
            (picture.width, picture.height) = (fb.width(), fb.height());
            picture.changed.clear();
            picture
                .changed
                .push(Rect::new(0, 0, fb.width(), fb.height()));
        } else {
            for &rect in fb.damage() {
                copy_changed(fb, rect, &mut picture.pixels, &mut picture.changed);
            }
            if picture.changed.len() == before {
                fb.settle();
                return false;
            }
        }
        fb.settle();
        if before == 0 {
            picture.changed_ns = crate::clock::now_ns();
        }
        picture.published += 1;
        self.changed.notify_all();
        true
    }
}

/// Copy the tiles of `rect` whose pixels differ from `fb` to `onto`, and note them as changed,
/// neighbors in a row of tiles as one rectangle.
fn copy_changed(from: &Framebuffer, rect: Rect, onto: &mut [u8], changed: &mut Vec<Rect>) {
    let stride = usize::from(from.width()) * PIXEL;
    let (rows, columns) = (rect.rows(), rect.columns());
    for top in rows.clone().step_by(TILE) {
        let rows = top..rows.end.min(top + TILE);
        let mut run: Option<Rect> = None;
        for left in columns.clone().step_by(TILE) {
            let bytes = left * PIXEL..columns.end.min(left + TILE) * PIXEL;
            let differs = rows.clone().find(|y| {
                let row = y * stride + bytes.start..y * stride + bytes.end;
                from.pixels()[row.clone()] != onto[row]
            });
            let Some(first) = differs else {
                if let Some(run) = run.take() {
                    note(changed, run);
                }
                continue;
            };
            for y in first..rows.end {
                let row = y * stride + bytes.start..y * stride + bytes.end;
                onto[row.clone()].copy_from_slice(&from.pixels()[row]);
            }
            let tile = Rect::new(
                left as u16,
                top as u16,
                (bytes.len() / PIXEL) as u16,
                rows.len() as u16,
            );
            run = Some(run.map_or(tile, |run| run.union(tile)));
        }
        if let Some(run) = run {
            note(changed, run);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn published(fb: &mut Framebuffer) -> Screen {
        let screen = Screen::default();
        fb.note(Rect::new(0, 0, fb.width(), fb.height()));
        assert!(screen.publish(fb));
        screen.lock().changed.clear();
        screen
    }

    #[test]
    fn an_update_that_repeats_the_picture_changes_nothing() {
        let mut fb = Framebuffer::new(200, 150).unwrap();
        let screen = published(&mut fb);
        fb.note(Rect::new(0, 0, 200, 150));
        assert!(!screen.publish(&mut fb));
        assert!(screen.lock().changed.is_empty());
        assert_eq!(screen.lock().published, 1);
        assert!(fb.damage().is_empty());
    }

    #[test]
    fn a_small_change_in_a_large_update_is_published_as_the_tiles_it_lies_in() {
        let mut fb = Framebuffer::new(200, 150).unwrap();
        let screen = published(&mut fb);
        fb.fill(Rect::new(60, 10, 10, 1), [1, 2, 3, 0]);
        fb.fill(Rect::new(199, 149, 1, 1), [4, 5, 6, 0]);
        fb.note(Rect::new(0, 0, 200, 150));
        assert!(screen.publish(&mut fb));
        let picture = screen.lock();
        assert_eq!(
            picture.changed,
            [Rect::new(0, 0, 128, 64), Rect::new(192, 128, 8, 22)]
        );
        assert_eq!(picture.pixels, fb.pixels());
    }

    #[test]
    fn a_new_size_is_published_whole_and_the_old_buffer_kept_for_the_encoder() {
        let mut fb = Framebuffer::new(32, 32).unwrap();
        let screen = published(&mut fb);
        fb.resize(64, 16).unwrap();
        fb.note(Rect::new(0, 0, 1, 1));
        assert!(screen.publish(&mut fb));
        let picture = screen.lock();
        assert_eq!(picture.changed, [Rect::new(0, 0, 64, 16)]);
        assert_eq!(picture.retired.len(), 1);
        assert_eq!(picture.pixels.len(), 64 * 16 * PIXEL);
    }
}
