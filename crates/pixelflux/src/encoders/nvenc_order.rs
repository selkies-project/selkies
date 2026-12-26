/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The order NVENC sessions are destroyed in.
//!
//! The driver codes every session of a process on worker threads they share, and keeps the state
//! of those threads in the session that started them, the first. Destroyed while another session
//! is open, that one takes the state with it, and the workers go on reading freed memory until the
//! process dies of it (driver 620.70.10). So the first session of a device outlives its close: it is
//! kept, idle and without its buffers, until no other is open. That is one session a device at the
//! most, since none after it starts the workers while it is there.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// The sessions of the process, `S` being what destroys one.
struct Sessions<S> {
    /// The device each open session is on, by the number it was opened under.
    open: Vec<(u64, usize)>,
    /// The first sessions closed before the others: their number, device, and what is left.
    kept: Vec<(u64, usize, S)>,
    next: u64,
}

impl<S> Sessions<S> {
    const fn new() -> Self {
        Self {
            open: Vec::new(),
            kept: Vec::new(),
            next: 0,
        }
    }

    /// Count a session on `device`: its number, and whether it is the device's first.
    fn enter(&mut self, device: usize) -> (u64, bool) {
        let first = !self.open.iter().any(|&(_, d)| d == device)
            && !self.kept.iter().any(|&(_, d, _)| d == device);
        self.next += 1;
        self.open.push((self.next, device));
        (self.next, first)
    }

    /// Take session `number` off the count, keeping `session` where it is given one, and return
    /// what is to be destroyed now: nothing while a session is open, then all that was kept, the
    /// newest first.
    fn leave(&mut self, number: u64, session: Option<S>) -> Vec<S> {
        if let Some(i) = self.open.iter().position(|&(n, _)| n == number) {
            let (_, device) = self.open.swap_remove(i);
            self.kept.extend(session.map(|s| (number, device, s)));
        }
        if !self.open.is_empty() {
            return Vec::new();
        }
        self.kept.sort_by_key(|&(n, ..)| std::cmp::Reverse(n));
        self.kept.drain(..).map(|(.., s)| s).collect()
    }
}

/// What destroys a session, run once.
type Destroy = Box<dyn FnOnce() + Send>;

static SESSIONS: Mutex<Sessions<Destroy>> = Mutex::new(Sessions::new());

fn sessions() -> MutexGuard<'static, Sessions<Destroy>> {
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An initialized session's place among the process's. Dropped, it says the session is destroyed
/// already, or was never initialized.
pub(super) struct Place {
    number: u64,
    first: bool,
}

/// Holds off every other session while a device's first is initialized.
pub(super) struct Starting(Option<MutexGuard<'static, Sessions<Destroy>>>);

impl Starting {
    /// The session is initialized, or will not be.
    pub(super) fn done(self) {
        drop(self.0);
    }
}

impl Place {
    /// Take a place for a session about to be initialized on `device`. The second value is held
    /// until that is done: while a device's first session starts, no other may.
    pub(super) fn take(device: usize) -> (Place, Starting) {
        let mut sessions = sessions();
        let (number, first) = sessions.enter(device);
        (Place { number, first }, Starting(first.then_some(sessions)))
    }

    /// Destroy the session of this place, now or once no other is open.
    pub(super) fn leave(mut self, destroy: impl FnOnce() + Send + 'static) {
        if !std::mem::take(&mut self.first) {
            destroy();
            return;
        }
        let mut sessions = sessions();
        // Under the lock, so that no session starts beside the last one's end.
        for destroy in sessions.leave(self.number, Some(Box::new(destroy))) {
            destroy();
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut sessions = sessions();
        for destroy in sessions.leave(self.number, None) {
            destroy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_devices_first_session_goes_after_every_other() {
        let mut s = Sessions::new();
        let (a, first) = s.enter(1);
        assert!(first);
        let (b, first) = s.enter(1);
        assert!(!first);
        assert!(s.leave(a, Some("a")).is_empty(), "b is open");
        // Restarts beside b keep nothing more.
        for _ in 0..3 {
            let (c, first) = s.enter(1);
            assert!(!first, "a is still there");
            assert!(s.leave(c, None).is_empty());
        }
        assert_eq!(s.leave(b, None), ["a"]);
        assert!(s.enter(1).1, "nothing is left");
    }

    #[test]
    fn a_first_session_closed_last_goes_at_once() {
        let mut s = Sessions::new();
        let ((a, _), (b, _)) = (s.enter(1), s.enter(1));
        assert!(s.leave(b, None).is_empty());
        assert_eq!(s.leave(a, Some("a")), ["a"]);
    }

    #[test]
    fn the_first_sessions_of_two_devices_go_newest_first() {
        let mut s = Sessions::new();
        let ((a, first_a), (b, first_b)) = (s.enter(1), s.enter(2));
        assert!(first_a && first_b);
        assert!(s.leave(b, Some("b")).is_empty(), "a is open");
        assert_eq!(s.leave(a, Some("a")), ["b", "a"]);
    }

    #[test]
    fn a_place_given_up_is_counted_once() {
        let mut s = Sessions::<&str>::new();
        let (a, _) = s.enter(1);
        let (b, _) = s.enter(1);
        assert!(s.leave(a, None).is_empty());
        assert!(s.leave(a, None).is_empty());
        assert!(s.leave(b, None).is_empty());
        assert!(s.open.is_empty() && s.kept.is_empty());
    }
}
