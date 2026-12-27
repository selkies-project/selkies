/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Watches that a picture follows once one was asked for.
//!
//! The request is one message, sent at the very moment the session begins, and a still screen sends
//! no key frame but the first: where either is lost, nothing else brings the picture. It is asked for
//! again, and a session that still brings none is replaced.

use std::time::{Duration, Instant};

/// How long a picture may take, and how often it is asked for again.
const WAIT: Duration = Duration::from_secs(3);
const TIMES: u8 = 3;

/// What is to be done about the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    Nothing,
    /// It is asked for again.
    Ask,
    /// The session brings none.
    Replace,
}

/// The picture that is waited for, if one is.
#[derive(Debug, Default)]
pub struct Awaited {
    since: Option<Instant>,
    asked: u8,
    /// The server said that it sends none: it streams what this client does not show, for as long as
    /// this session lasts, or the machine it shows is away.
    declined: bool,
    away: bool,
}

impl Awaited {
    /// The picture was asked for.
    pub fn ask(&mut self, now: Instant) {
        self.since = Some(now);
        self.asked = 0;
    }

    /// It came, or nobody wants it.
    pub fn done(&mut self) {
        self.since = None;
    }

    /// The server streams nothing this client shows.
    pub fn decline(&mut self) {
        self.declined = true;
    }

    /// Whether the machine whose picture it is is away. Once it is back a picture has to come.
    pub fn away(&mut self, away: bool, now: Instant) {
        if std::mem::replace(&mut self.away, away) && !away {
            self.ask(now);
        }
    }

    /// What is due at `now`.
    pub fn look(&mut self, now: Instant) -> Due {
        let late = |since: Instant| now.saturating_duration_since(since) >= WAIT;
        if self.declined || self.away || !self.since.is_some_and(late) {
            return Due::Nothing;
        }
        if self.asked == TIMES {
            self.since = None;
            return Due::Replace;
        }
        self.asked += 1;
        self.since = Some(now);
        Due::Ask
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is done in the 20 s from `now` on, by the second.
    fn follow(awaited: &mut Awaited, now: Instant) -> Vec<(u64, Due)> {
        (1..=20)
            .map(|s| (s, awaited.look(now + Duration::from_secs(s))))
            .filter(|(_, due)| *due != Due::Nothing)
            .collect()
    }

    #[test]
    fn a_picture_that_stays_out_is_asked_for_three_times_and_then_the_session_is_replaced() {
        let (mut awaited, now) = (Awaited::default(), Instant::now());
        assert_eq!(follow(&mut awaited, now), [], "none is asked for yet");
        awaited.ask(now);
        let (ask, replace) = (Due::Ask, Due::Replace);
        let all = [(3, ask), (6, ask), (9, ask), (12, replace)];
        assert_eq!(follow(&mut awaited, now), all);
    }

    #[test]
    fn a_picture_that_came_is_not_asked_for_however_still_the_screen_is() {
        let (mut awaited, now) = (Awaited::default(), Instant::now());
        awaited.ask(now);
        assert_eq!(awaited.look(now + WAIT), Due::Ask);
        awaited.done();
        assert_eq!(follow(&mut awaited, now + WAIT), []);
    }

    #[test]
    fn no_session_is_replaced_for_a_picture_the_server_says_it_has_not() {
        let (mut awaited, now) = (Awaited::default(), Instant::now());
        awaited.ask(now);
        awaited.away(true, now);
        assert_eq!(follow(&mut awaited, now), []);
        let back = now + Duration::from_secs(60);
        awaited.away(false, back);
        assert_eq!(awaited.look(back), Due::Nothing);
        assert_eq!(awaited.look(back + WAIT), Due::Ask);
        awaited.decline();
        assert_eq!(follow(&mut awaited, back + WAIT), []);
    }
}
