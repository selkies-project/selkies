/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! How often each agent may do a thing: one every so often, with some saved up by who was still.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A pace, and what each agent has spent of it.
pub(super) struct Pace {
    /// How long one takes to be had again.
    each: Duration,
    /// How long's worth can be had at once.
    saved: Duration,
    /// Until when each agent has spent its own; one that is past is as good as none.
    spent: Mutex<BTreeMap<String, Instant>>,
}

impl Pace {
    pub(super) const fn new(each: Duration, saved: Duration) -> Pace {
        Pace {
            each,
            saved,
            spent: Mutex::new(BTreeMap::new()),
        }
    }

    /// Whether `agent` may have one at `now`, which is then counted.
    pub(super) fn take(&self, agent: &str, now: Instant) -> bool {
        let mut spent = self.spent.lock().unwrap_or_else(PoisonError::into_inner);
        spent.retain(|_, until| *until > now);
        let until = spent.get(agent).copied().unwrap_or(now);
        let fits = until < now + self.saved;
        if fits {
            spent.insert(agent.to_string(), until + self.each);
        }
        fits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_has_what_it_saved_up_and_then_its_pace() {
        let pace = Pace::new(Duration::from_millis(50), Duration::from_secs(2));
        let start = Instant::now();
        let made = |agent: &str, after: Duration| {
            let at = start + after;
            (0..1000).filter(|_| pace.take(agent, at)).count()
        };
        assert_eq!(made("a", Duration::ZERO), 40);
        assert_eq!(made("b", Duration::ZERO), 40, "each has its own");
        assert_eq!(made("a", Duration::from_secs(1)), 20);
        assert_eq!(
            made("a", Duration::from_secs(60)),
            40,
            "and no more saved up"
        );
        let spent = pace.spent.lock().unwrap();
        assert_eq!(spent.len(), 1, "who is still is forgotten");
    }
}
