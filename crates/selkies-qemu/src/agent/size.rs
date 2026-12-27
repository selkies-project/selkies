// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! When the guest's agent is to set the size of the guest's screens.
//!
//! QEMU offers the guest each new size as another monitor would, and most desktops take it. Some
//! list it and stay as they are, such as XFCE on X11, and there the agent can set it. It is asked
//! for no other guest: Linux's deletes the user's `monitors.xml` when it sets a size, and cuts the
//! width down to a multiple of 8. So a guest first has ample time to follow by itself, counted from
//! the last change, and only one that did not is set sooner from then on. Each size is asked for
//! once, whatever the guest makes of it.

use std::time::Duration;

use tokio::time::Instant;

/// The width and height of the two screens, 0 by 0 for one that is off.
pub type Screens = [(u32, u32); 2];

/// How long a guest has to follow by itself, of which GNOME takes three seconds, and how long one
/// has that did not the last time: no more than tells the end of a drag.
const FOLLOWS_WITHIN: Duration = Duration::from_secs(10);
const LAGGARD_WITHIN: Duration = Duration::from_secs(1);

/// Whether the guest follows the sizes it is offered.
#[derive(Debug, Default)]
pub struct Follow {
    offered: Screens,
    /// When it is looked at whether the guest has them.
    due: Option<Instant>,
    /// Whether it did not follow the last time.
    lags: bool,
}

impl Follow {
    /// QEMU offered the guest `screens`.
    pub fn offer(&mut self, screens: Screens, now: Instant) {
        if self.offered != screens {
            self.offered = screens;
            self.wait(now);
        }
    }

    /// An agent started, maybe with a desktop that follows where the last one did not.
    pub fn restart(&mut self, now: Instant) {
        self.lags = false;
        self.wait(now);
    }

    fn wait(&mut self, now: Instant) {
        let within = if self.lags {
            LAGGARD_WITHIN
        } else {
            FOLLOWS_WITHIN
        };
        self.due = (self.offered[0] != (0, 0)).then(|| now + within);
    }

    /// When [`Self::look`] is to be called next.
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    /// The screens the agent is to set, once it is time, where the guest `shows` others.
    pub fn look(&mut self, shows: Screens, now: Instant) -> Option<Screens> {
        self.due.take_if(|due| *due <= now)?;
        let mut screens = self.offered.iter().zip(shows);
        self.lags = screens.any(|(offered, shown)| *offered != (0, 0) && *offered != shown);
        self.lags.then_some(self.offered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFF: (u32, u32) = (0, 0);
    const OLD: Screens = [(1920, 1080), OFF];
    const NEW: Screens = [(1500, 900), OFF];

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn a_guest_that_follows_by_itself_is_never_set() {
        let (mut follow, start) = (Follow::default(), Instant::now());
        follow.offer(NEW, start);
        assert_eq!(follow.look(OLD, start + ms(9_999)), None);
        assert_eq!(follow.look(NEW, start + ms(10_000)), None);
        assert_eq!(follow.due(), None);
    }

    #[test]
    fn a_guest_that_stays_as_it_is_is_set_once() {
        let (mut follow, start) = (Follow::default(), Instant::now());
        follow.offer(NEW, start);
        assert_eq!(follow.look(OLD, start + ms(10_000)), Some(NEW));
        // What the agent makes of it, 1496 for 1500, is left as it is, also when the page says the
        // same again.
        follow.offer(NEW, start + ms(10_100));
        assert_eq!(follow.due(), None);
        assert_eq!(follow.look([(1496, 900), OFF], start + ms(50_000)), None);
    }

    #[test]
    fn nothing_is_set_while_the_size_still_changes() {
        let (mut follow, start) = (Follow::default(), Instant::now());
        for (pause, steps) in [(9_900, 0..5), (900, 5..25)] {
            // The second time it is known not to follow.
            let start = start + ms(u64::from(steps.start) * 100_000);
            for step in steps.clone() {
                let at = start + ms(u64::from(step - steps.start) * pause);
                assert_eq!(follow.look(OLD, at), None);
                follow.offer([(1000 + step, 900), OFF], at);
            }
            let (last, due) = (steps.end - 1, follow.due().unwrap());
            assert_eq!(follow.look(OLD, due), Some([(1000 + last, 900), OFF]));
        }
    }

    #[test]
    fn a_guest_that_did_not_follow_waits_less_until_it_does() {
        let (mut follow, start) = (Follow::default(), Instant::now());
        follow.offer(NEW, start);
        assert_eq!(follow.look(OLD, start + ms(10_000)), Some(NEW));
        follow.offer(OLD, start + ms(20_000));
        assert_eq!(follow.due(), Some(start + ms(21_000)));
        assert_eq!(follow.look(OLD, start + ms(21_000)), None);
        follow.offer(NEW, start + ms(30_000));
        assert_eq!(follow.due(), Some(start + ms(40_000)));
    }

    #[test]
    fn an_agent_that_starts_gives_the_guest_its_time_anew() {
        let (mut follow, start) = (Follow::default(), Instant::now());
        follow.restart(start);
        assert_eq!(follow.due(), None, "nothing was offered yet");
        follow.offer(NEW, start);
        assert_eq!(follow.look(OLD, start + ms(10_000)), Some(NEW));
        follow.restart(start + ms(90_000));
        assert_eq!(follow.due(), Some(start + ms(100_000)));
        assert_eq!(follow.look(OLD, start + ms(100_000)), Some(NEW));
    }

    #[test]
    fn a_second_screen_counts_while_it_is_on() {
        let (mut follow, start) = (Follow::default(), Instant::now());
        let both = [(1500, 900), (800, 600)];
        follow.offer(both, start);
        assert_eq!(follow.look(NEW, start + ms(10_000)), Some(both));
        follow.offer(NEW, start + ms(20_000));
        assert_eq!(follow.look(both, start + ms(30_000)), None, "it is off");
    }
}
