// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Log lines a guest decides on.
//!
//! What a guest does is worth a line where it does it now and then. One that restarts its agent or
//! opens its sound card in a loop would fill the host's disk with them.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Lines that may come at once, and how long until there is room for another.
const AT_ONCE: u32 = 10;
const ANOTHER: Duration = Duration::from_secs(60);

/// Holds one kind of line to a few at once and then one a minute.
#[derive(Debug, Default)]
pub struct Seldom {
    /// The lines said that count against the next, and since when they do.
    said: Mutex<(u32, Option<Instant>)>,
}

impl Seldom {
    pub const fn new() -> Self {
        Self {
            said: Mutex::new((0, None)),
        }
    }

    /// Whether the line may be said now, which then counts.
    pub fn may(&self) -> bool {
        self.may_at(Instant::now())
    }

    fn may_at(&self, now: Instant) -> bool {
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        let (count, since) = *said;
        let since = since.unwrap_or(now);
        let passed = now.saturating_duration_since(since).as_secs() / ANOTHER.as_secs();
        let forgotten = u32::try_from(passed).unwrap_or(u32::MAX).min(count);
        let (count, since) = match count - forgotten {
            0 => (0, now),
            left => (left, since + ANOTHER * forgotten),
        };
        let may = count < AT_ONCE;
        *said = (count + u32::from(may), Some(since));
        may
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_said_in_a_loop_comes_a_few_times_and_then_once_a_minute() {
        let (seldom, start) = (Seldom::new(), Instant::now());
        let lines = |from: u64, to: u64| {
            let at = |ms| start + Duration::from_millis(ms);
            (from..to).filter(|ms| seldom.may_at(at(*ms))).count()
        };
        assert_eq!(lines(0, 60_000), 10);
        assert_eq!(lines(60_000, 180_000), 2);
        // An hour of quiet makes room for as many as at first, and no more.
        assert_eq!(lines(3_800_000, 3_801_000), 10);
    }
}
