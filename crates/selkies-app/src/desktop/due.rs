/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! When the window's thread has its next turn, where nothing wakes it before.
//!
//! What the stream brings, the user does and the system says wakes it. What is left are times that
//! pass: short ones while something is under way that counts in milliseconds, a key held or a finger
//! down, and otherwise the few that may be late by a blink.

use super::*;

/// The time between two turns while something is under way.
const SHORT: Duration = Duration::from_millis(8);
/// The time between two turns of a session where nothing is: for a window that was minimized, a
/// device of the sound that was lost, a clipboard that could not be written.
const LONG: Duration = Duration::from_millis(500);

impl DesktopApp {
    /// Whether something counts on turns a few milliseconds apart.
    fn is_hurried(&self) -> bool {
        self.seamless.is_some()
            || self.seamless_overlay
            || self.front.is_hurried()
            || self
                .secondaries
                .values()
                .any(|second| second.display.waits())
            || self.keys.holds_any()
            || self.hands_are_down()
            || self.plays_a_game()
    }

    /// How long the thread may sleep from `now` on. `steps` is whether an animation is drawn.
    pub(super) fn next_turn(&self, now: Instant, steps: bool) -> ControlFlow {
        if steps {
            return ControlFlow::WaitUntil(self.steps.next(now));
        }
        let wake = self.front.ui.next_wake_ms();
        let interface = wake.map(|ms| Duration::from_millis(u64::from(ms)));
        let session = (self.front.has_active_session() || !self.secondaries.is_empty())
            .then(|| if self.is_hurried() { SHORT } else { LONG });
        let next = interface.into_iter().chain(session).min();
        next.map_or(ControlFlow::Wait, |after| {
            ControlFlow::WaitUntil(now + after)
        })
    }
}
