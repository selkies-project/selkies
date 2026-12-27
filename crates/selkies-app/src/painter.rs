/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the threads that take in the stream know of those that show it: how to wake them, and where
//! they want their pictures.
//!
//! The window's thread draws where nobody else does. Where a thread of its own draws
//! ([`Painter::drawn_by`]), a picture wakes that one, and the window's only where it has a use for it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use selkies_client_core::decode::DecodedFrame;

/// Where the decoder leaves its newest picture. An older one is let go of at once.
pub type LatestPicture = Arc<Mutex<Option<Arc<DecodedFrame>>>>;

type Shower = Box<dyn Fn() + Send + Sync>;

/// The time between two pictures of an animation. Nothing holds the drawing to the display's
/// refresh, as the stream's own pictures are shown at once.
const STEP: Duration = Duration::from_millis(8);

/// The side of the window's thread, and of the one that draws, that the others see.
#[derive(Default)]
pub struct Painter {
    wake: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// What tells the thread that draws of a picture, where it is not the window's.
    shower: Mutex<Option<Shower>>,
    in_memory: AtomicBool,
    /// Whether the window's thread has a use for every picture, whoever draws.
    wants: AtomicBool,
    /// Whether the window's thread waits for a picture.
    awaits: AtomicBool,
    /// Whether it was woken and has not looked since.
    woken: AtomicBool,
}

impl std::fmt::Debug for Painter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Painter")
            .field("in_memory", &self.in_memory)
            .finish_non_exhaustive()
    }
}

impl Painter {
    /// Says how the window's thread is woken, which sleeps while nothing happens.
    pub fn wake_by(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.wake.set(Box::new(wake));
    }

    /// Says whether the pictures are drawn by the processor, from memory.
    pub fn draw_from_memory(&self, in_memory: bool) {
        self.in_memory.store(in_memory, Ordering::Relaxed);
    }

    /// Says whether the window's thread wants every picture, whoever draws them.
    pub fn want_pictures(&self, wants: bool) {
        self.wants.store(wants, Ordering::Relaxed);
    }

    /// Says how the thread that draws is told of a picture, or that the window's draws itself.
    pub fn drawn_by(&self, shower: Option<Shower>) {
        *self.shower.lock() = shower;
    }

    /// Whether the window's thread has the pictures: it draws them itself, or needs their pixels.
    pub fn takes_pictures(&self) -> bool {
        self.wants.load(Ordering::Relaxed) || self.shower.lock().is_none()
    }

    /// Says whether the window's thread wants to know of the next picture that comes.
    pub fn await_picture(&self, awaits: bool) {
        self.awaits.store(awaits, Ordering::Relaxed);
    }

    /// Leaves a picture in `slot`, on the thread that decoded it, and has it shown.
    pub fn take(&self, slot: &LatestPicture, picture: DecodedFrame) {
        self.prepare(&picture);
        let size = (picture.width, picture.height);
        let old = slot.lock().replace(Arc::new(picture));
        let other = old.is_none_or(|old| (old.width, old.height) != size);
        self.show(other);
    }

    /// Has a picture shown that came. `other` is whether it is of another size than the last.
    fn show(&self, other: bool) {
        if let Some(show) = self.shower.lock().as_ref() {
            show();
        }
        if other || self.awaits.load(Ordering::Relaxed) || self.takes_pictures() {
            self.wake();
        }
    }

    /// Has the window's thread look at what came. It looks at all of it, so that it is woken once for
    /// a heap.
    pub fn wake(&self) {
        if let Some(wake) = self.wake.get()
            && !self.woken.swap(true, Ordering::AcqRel)
        {
            wake();
        }
    }

    /// The window's thread looks now: what comes from here on wakes it again.
    pub fn looks(&self) {
        self.woken.store(false, Ordering::Release);
    }

    /// Brings a picture to where it is drawn from, while the window's thread does something else.
    fn prepare(&self, picture: &DecodedFrame) {
        if self.in_memory.load(Ordering::Relaxed) {
            picture.pixels();
        }
    }
}

/// When an animation is drawn next.
#[derive(Debug, Default)]
pub struct Steps(Option<Instant>);

impl Steps {
    /// Whether the next step is due, which is then taken.
    pub fn due(&mut self, now: Instant) -> bool {
        let due = self
            .0
            .is_none_or(|last| now.saturating_duration_since(last) >= STEP);
        if due {
            self.0 = Some(now);
        }
        due
    }

    /// When to look again after `now`.
    pub fn next(&self, now: Instant) -> Instant {
        self.0.map_or(now, |last| last + STEP).max(now)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn an_animation_is_drawn_a_step_at_a_time() {
        let (mut steps, now) = (Steps::default(), Instant::now());
        assert!(steps.due(now));
        assert!(!steps.due(now + STEP / 2));
        assert_eq!(steps.next(now + STEP / 2), now + STEP);
        assert!(steps.due(now + STEP));
    }

    #[test]
    fn the_window_is_woken_once_it_said_how() {
        let (painter, woken) = (Painter::default(), Arc::new(AtomicUsize::new(0)));
        painter.wake();
        let count = Arc::clone(&woken);
        painter.wake_by(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        painter.wake();
        painter.wake();
        assert_eq!(woken.load(Ordering::Relaxed), 1);
        painter.looks();
        painter.wake();
        assert_eq!(woken.load(Ordering::Relaxed), 2);
    }
    #[test]
    fn a_picture_wakes_the_window_only_where_it_has_a_use_for_it() {
        let painter = Painter::default();
        let (woken, shown) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (wakes, shows) = (Arc::clone(&woken), Arc::clone(&shown));
        painter.wake_by(move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        });
        let count = |other: bool| {
            painter.looks();
            let before = woken.load(Ordering::Relaxed);
            painter.show(other);
            woken.load(Ordering::Relaxed) - before
        };
        assert_eq!(count(false), 1);

        painter.drawn_by(Some(Box::new(move || {
            shows.fetch_add(1, Ordering::Relaxed);
        })));
        assert_eq!(count(false), 0);
        assert_eq!(count(true), 1);
        painter.await_picture(true);
        assert_eq!(count(false), 1);
        painter.await_picture(false);
        painter.draw_from_memory(true);
        assert_eq!(count(false), 0, "the processor's thread draws it");
        painter.want_pictures(true);
        assert_eq!(count(false), 1);
        assert_eq!(shown.load(Ordering::Relaxed), 5);
    }
    #[test]
    fn a_picture_of_another_size_is_told_to_the_window_whoever_draws_it() {
        use selkies_client_core::decode::{DecoderBackend, Picture};
        let (painter, slot) = (Painter::default(), LatestPicture::default());
        painter.drawn_by(Some(Box::new(|| {})));
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        painter.wake_by(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        let took = |id: u16, side: u32| {
            painter.looks();
            let pixels = Picture::Rgba(vec![0; (side * side * 4) as usize]);
            let backend = DecoderBackend::SoftwareOpenH264;
            let picture = DecodedFrame::new((side, side), id, backend, pixels);
            painter.take(&slot, picture.expect("a picture"));
            assert_eq!(slot.lock().as_ref().map(|new| new.frame_id), Some(id));
            woken.swap(0, Ordering::Relaxed)
        };
        assert_eq!(
            [took(1, 2), took(2, 2), took(3, 4), took(4, 4)],
            [1, 0, 1, 0]
        );
    }
}
