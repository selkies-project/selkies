/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which monitor a capture shows: the one whose place among the desktop's its ID is.
//!
//! The place is all that a page and its monitor have in common. A monitor that comes, goes, or
//! becomes the primary one gives others another place, and one made anew in another size has a
//! display of another name. Whoever sets a monitor's mode or puts the pointer on it counts them as
//! they are then, so a capture that kept to a name would show another monitor than that, or none.

use std::time::{Duration, Instant};

/// How long the monitors have to stand in another order before a capture whose own is there goes by
/// it: longer than Windows takes to exchange one of them for another, which gives the others the
/// place of that one meanwhile.
const SETTLED: Duration = Duration::from_secs(2);

/// Follows the place of monitor `id` through the changes of the desktop.
pub struct Follow {
    id: u32,
    /// Another display than the one shown that has this place, and since when.
    other: Option<(String, Instant)>,
}

impl Follow {
    pub fn new(id: u32) -> Self {
        Self { id, other: None }
    }

    /// The display to show from now on, where that is another than `shown`; `displays` are the
    /// names of all at `now`, in the order the IDs count them.
    ///
    /// The capture of the primary display goes to another at once, as the windows and the pointer
    /// do, and so does one whose monitor is gone, if there is another in its place. Any other
    /// stays with its monitor until the order has [`SETTLED`].
    pub fn moved<'a>(
        &mut self,
        shown: &str,
        displays: &'a [String],
        now: Instant,
    ) -> Option<&'a String> {
        let Some(other) = displays.get(self.id as usize).filter(|at| *at != shown) else {
            self.other = None;
            return None;
        };
        let since = match &self.other {
            Some((name, since)) if name == other => *since,
            _ => {
                self.other = Some((other.clone(), now));
                now
            }
        };
        let stays = self.id != 0 && displays.iter().any(|display| display == shown);
        (!stays || now.saturating_duration_since(since) >= SETTLED).then_some(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The captures of a primary display and of the pages beside it, each on its display.
    struct Captures(Vec<(Follow, String)>);

    impl Captures {
        fn on(displays: &[&str]) -> Self {
            let named = displays.iter().map(ToString::to_string);
            Self((0..).map(Follow::new).zip(named).collect())
        }

        /// What they show once each has looked at the desktop at `now`.
        fn look(&mut self, displays: &[&str], now: Instant) -> Vec<&str> {
            let displays: Vec<String> = displays.iter().map(ToString::to_string).collect();
            for (follow, shown) in &mut self.0 {
                if let Some(other) = follow.moved(shown, &displays, now) {
                    shown.clone_from(other);
                }
            }
            self.0.iter().map(|(_, shown)| shown.as_str()).collect()
        }
    }

    #[test]
    fn a_second_page_goes_on_with_the_monitor_made_in_place_of_its_own() {
        let (mut captures, now) = (Captures::on(&["D1", "D2"]), Instant::now());
        assert_eq!(captures.look(&["D1", "D3", "D2"], now), ["D1", "D2"]);
        assert_eq!(captures.look(&["D1", "D3"], now), ["D1", "D3"]);
    }

    #[test]
    fn no_two_pages_stay_on_one_monitor() {
        let (mut captures, now) = (Captures::on(&["D1", "D2", "D3"]), Instant::now());
        let another_primary = ["D3", "D1", "D2"];
        assert_eq!(captures.look(&another_primary, now), ["D3", "D2", "D3"]);
        let now = now + SETTLED;
        assert_eq!(captures.look(&another_primary, now), another_primary);
        // The third page has no monitor, and shows the second's until it is told so.
        assert_eq!(captures.look(&["D3", "D2"], now), ["D3", "D2", "D2"]);
        assert_eq!(captures.look(&another_primary, now), ["D3", "D2", "D2"]);
        let now = now + SETTLED;
        assert_eq!(captures.look(&another_primary, now), another_primary);
    }

    #[test]
    fn a_second_page_stays_with_its_monitor_while_the_first_ones_is_exchanged() {
        let (mut captures, mut now) = (Captures::on(&["D2", "D1"]), Instant::now());
        for order in [&["D1", "D2", "D3"][..], &["D3", "D1", "D2"], &["D1", "D3"]] {
            assert_eq!(captures.look(order, now)[1], "D1");
            now += SETTLED / 2;
        }
        assert_eq!(captures.look(&["D3", "D1"], now), ["D3", "D1"]);
    }

    #[test]
    fn a_monitor_that_is_gone_is_waited_for() {
        let (mut captures, now) = (Captures::on(&["D1", "D2"]), Instant::now());
        for now in [now, now + SETTLED] {
            assert_eq!(captures.look(&["D1"], now), ["D1", "D2"]);
            assert_eq!(captures.look(&[], now), ["D1", "D2"]);
        }
    }
}
