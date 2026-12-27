// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! When the guest's USB tablet has told of a button, so that a move after it comes as one of its
//! own. QEMU merges a move into the report before it while the guest has not fetched that: a drag
//! then began where the pointer went and not where the button was pressed.

use std::time::Duration;

use tokio::time::Instant;

/// The longest a guest takes to fetch a report of a tablet that is awake.
const REPORTS: Duration = Duration::from_millis(10);

/// How long a tablet rests before it may be asleep: Linux suspends QEMU's after two seconds.
const RESTS: Duration = Duration::from_millis(1800);

/// How long it takes to wake; 70 to 80 ms were measured.
const WAKES: Duration = Duration::from_millis(100);

/// What the tablet was sent, by time.
#[derive(Debug, Default)]
pub(super) struct Tablet {
    used: Option<Instant>,
    awake: Option<Instant>,
    /// When the last change of a button has been fetched.
    told: Option<Instant>,
}

impl Tablet {
    /// Something is sent; when the tablet is awake for it.
    fn wake(&mut self, now: Instant) -> Instant {
        if self.used.is_none_or(|used| now - used >= RESTS) {
            self.awake = Some(now + WAKES);
        }
        self.used = Some(now);
        self.awake.map_or(now, |awake| awake.max(now))
    }

    /// A button changes, which needs no wait.
    pub(super) fn button(&mut self, now: Instant) {
        self.told = Some(self.wake(now) + REPORTS);
    }

    /// The pointer moves: until when that has to wait, if at all.
    pub(super) fn moves(&mut self, now: Instant) -> Option<Instant> {
        self.wake(now);
        self.told.take().filter(|told| *told > now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_move_right_after_a_button_waits() {
        let (mut tablet, start) = (Tablet::default(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(tablet.moves(at(0)), None);
        // Awake since 100 ms.
        assert_eq!(tablet.moves(at(500)), None);
        tablet.button(at(500));
        assert_eq!(tablet.moves(at(502)), Some(at(510)));
        assert_eq!(tablet.moves(at(503)), None, "one wait is enough");
        tablet.button(at(600));
        assert_eq!(tablet.moves(at(616)), None, "a mouse's next move");
    }

    #[test]
    fn a_tablet_that_rested_is_given_the_time_to_wake() {
        let (mut tablet, start) = (Tablet::default(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        tablet.moves(at(0));
        tablet.button(at(5000));
        assert_eq!(tablet.moves(at(5016)), Some(at(5110)));
        // A finger puts the pointer and presses at once.
        assert_eq!(tablet.moves(at(9000)), None);
        tablet.button(at(9001));
        assert_eq!(tablet.moves(at(9001)), Some(at(9110)));
    }
}
