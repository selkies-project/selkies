/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the threads that take in the stream know of the one that draws it: how to wake it, and
//! where it wants its pictures.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use selkies_client_core::decode::DecodedFrame;

/// The time between two pictures of an animation. Nothing holds the drawing to the display's
/// refresh, as the stream's own pictures are shown at once.
const STEP: Duration = Duration::from_millis(8);

/// The side of the drawing thread that the others see.
#[derive(Default)]
pub struct Painter {
    wake: OnceLock<Box<dyn Fn() + Send + Sync>>,
    in_memory: AtomicBool,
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
    /// Says how the drawing thread is woken, which sleeps while nothing happens.
    pub fn wake_by(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.wake.set(Box::new(wake));
    }

    /// Says whether the pictures are drawn by the processor, from memory.
    pub fn draw_from_memory(&self, in_memory: bool) {
        self.in_memory.store(in_memory, Ordering::Relaxed);
    }

    /// Has the drawing thread look at what came. It looks at all of it, so that it is woken once for
    /// a heap.
    pub fn wake(&self) {
        if let Some(wake) = self.wake.get()
            && !self.woken.swap(true, Ordering::AcqRel)
        {
            wake();
        }
    }

    /// The drawing thread looks now: what comes from here on wakes it again.
    pub fn looks(&self) {
        self.woken.store(false, Ordering::Release);
    }

    /// Brings a picture to where it is drawn from, while the drawing thread does something else.
    pub fn prepare(&self, picture: &DecodedFrame) {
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
    use std::sync::Arc;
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
    fn the_drawing_thread_is_woken_once_it_said_how() {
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
}
