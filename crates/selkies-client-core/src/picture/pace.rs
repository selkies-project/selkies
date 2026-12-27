/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The frame rate a decoder that cannot keep up asks the server for.
//!
//! A decoder slower than the stream always has frames waiting, each of them delay on the screen,
//! and lets others go ([`super::gate`]). Fewer frames do away with both. Once it has been behind
//! for some seconds in a row, the pace is a little less than what it did in them; after a while of
//! keeping up the pace rises again, and a rise that turns out too far is taken back and the next
//! one waits twice as long. A second without frames, a still screen's, counts for neither.
//!
//! The decoder may have been behind for another program's sake, or this one's as it opens, and the
//! pace is far below what it can do then. So each rise doubles it until one goes too far. What the
//! decoder did there shows what it can, and the pace goes on from that in small steps.

/// The mean of the frames that wait over a second that counts as behind.
const BEHIND_QUEUE: u32 = 4;
/// The seconds behind in a row before the pace falls.
const ENGAGE: u32 = 3;
/// The share of what the decoder did that is asked for, in hundredths.
const SHARE: u32 = 93;
const SLOWEST: u32 = 10;
/// A pace that rises to this asks for nothing.
const FASTEST: u32 = 240;
/// The seconds of keeping up before the pace rises.
const LIFT: u32 = 20;
/// How far a rise goes until one is taken back, and from then on, in tenths.
const SEARCH: u32 = 20;
const STEP: u32 = 11;
/// How soon after a rise falling behind takes it back, in seconds with frames.
const REGRET: u32 = 10;

#[derive(Debug)]
pub(super) struct Pace {
    /// The frames a second that are asked for, if any are.
    asked: Option<u32>,
    decoded: u32,
    decided: u32,
    waiting: usize,
    let_go: bool,
    behind: u32,
    decoded_behind: u32,
    keeping: u32,
    wait: u32,
    /// The seconds with frames.
    second: u32,
    /// What was asked for before the last rise, and when that was.
    before: Option<(u32, u32)>,
    /// Whether no rise went too far yet.
    searches: bool,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            asked: None,
            decoded: 0,
            decided: 0,
            waiting: 0,
            let_go: false,
            behind: 0,
            decoded_behind: 0,
            keeping: 0,
            wait: LIFT,
            second: 0,
            before: None,
            searches: true,
        }
    }
}

impl Pace {
    pub(super) const fn asked(&self) -> Option<u32> {
        self.asked
    }

    /// A frame was decided on while `waiting` others were.
    pub(super) fn decided(&mut self, waiting: usize, let_go: bool) {
        self.decided += 1;
        self.waiting += waiting;
        self.let_go |= let_go;
    }

    pub(super) fn decoded(&mut self) {
        self.decoded += 1;
    }

    /// Ends a second; returns whether another pace is asked for from now on.
    pub(super) fn second(&mut self) -> bool {
        let (decoded, decided) = (self.decoded, self.decided);
        let behind = self.let_go || self.waiting > (BEHIND_QUEUE * decided) as usize;
        (self.decoded, self.decided) = (0, 0);
        (self.waiting, self.let_go) = (0, false);
        if decided == 0 {
            return false;
        }
        self.second += 1;
        let was = self.asked;
        if behind {
            self.keeping = 0;
            self.behind += 1;
            self.decoded_behind += decoded;
            if self.behind >= ENGAGE {
                self.fall();
            }
        } else {
            (self.behind, self.decoded_behind) = (0, 0);
            self.keeping += 1;
            if self.keeping >= self.wait {
                self.rise();
            }
        }
        self.asked != was
    }

    fn fall(&mut self) {
        let did = SHARE * self.decoded_behind / (100 * self.behind);
        let pace = did.max(SLOWEST);
        (self.behind, self.decoded_behind) = (0, 0);
        self.asked = match self.before.take() {
            Some((before, at)) if self.second - at <= REGRET => {
                self.wait *= 2;
                let searched = std::mem::take(&mut self.searches);
                Some(if searched { pace.max(before) } else { before })
            }
            _ => Some(self.asked.map_or(pace, |asked| asked.min(pace))),
        };
    }

    fn rise(&mut self) {
        let Some(asked) = self.asked else {
            return;
        };
        self.keeping = 0;
        self.before = Some((asked, self.second));
        let by = if self.searches { SEARCH } else { STEP };
        let raised = (by * asked).div_ceil(10);
        self.asked = (raised < FASTEST).then_some(raised);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(pace: &mut Pace, count: u32, frames: u32, decoded: u32, waiting: usize) -> u32 {
        let mut changes = 0;
        for _ in 0..count {
            for _ in 0..frames {
                pace.decided(waiting, false);
            }
            for _ in 0..decoded {
                pace.decoded();
            }
            changes += u32::from(pace.second());
        }
        changes
    }

    #[test]
    fn a_decoder_behind_for_three_seconds_asks_for_a_little_less_than_it_does() {
        let mut pace = Pace::default();
        assert_eq!(seconds(&mut pace, 2, 60, 40, 6), 0);
        assert_eq!(seconds(&mut pace, 1, 60, 40, 6), 1);
        assert_eq!(pace.asked(), Some(37));
    }

    #[test]
    fn a_moment_behind_and_a_still_screen_change_nothing() {
        let mut pace = Pace::default();
        for _ in 0..10 {
            assert_eq!(seconds(&mut pace, 2, 60, 40, 6), 0);
            assert_eq!(seconds(&mut pace, 1, 60, 60, 0), 0);
        }
        assert_eq!(seconds(&mut pace, 100, 0, 0, 0), 0);
        assert_eq!(pace.asked(), None);
    }

    #[test]
    fn the_pace_rises_and_a_step_too_far_is_taken_back() {
        let mut pace = Pace::default();
        seconds(&mut pace, 3, 60, 40, 6);
        assert_eq!(seconds(&mut pace, LIFT - 1, 37, 37, 0), 0);
        assert_eq!(seconds(&mut pace, 1, 37, 37, 0), 1);
        assert_eq!(pace.asked(), Some(74), "twice as many");
        assert_eq!(seconds(&mut pace, 3, 74, 38, 6), 1);
        assert_eq!(pace.asked(), Some(37), "as before the step");
        assert_eq!(seconds(&mut pace, 2 * LIFT - 1, 37, 37, 0), 0);
        assert_eq!(seconds(&mut pace, 1, 37, 37, 0), 1);
        assert_eq!(pace.asked(), Some(41), "by a tenth from now on");
        seconds(&mut pace, REGRET + 1, 41, 41, 0);
        assert_eq!(seconds(&mut pace, 3, 41, 30, 6), 1);
        assert_eq!(pace.asked(), Some(27), "that was not the step's doing");
    }

    #[test]
    fn a_moment_of_a_busy_machine_is_made_good_within_a_minute() {
        let mut pace = Pace::default();
        seconds(&mut pace, 3, 60, 12, 9);
        assert_eq!(pace.asked(), Some(11));
        for _ in 0..60 {
            let frames = pace.asked().map_or(60, |asked| asked.min(60));
            seconds(&mut pace, 1, frames, frames, 0);
        }
        assert_eq!(pace.asked(), Some(88));
    }

    #[test]
    fn a_rise_too_far_leaves_the_pace_at_what_the_decoder_did_there() {
        let mut pace = Pace::default();
        seconds(&mut pace, 3, 60, 12, 9);
        seconds(&mut pace, 2 * LIFT, 20, 20, 0);
        assert_eq!(pace.asked(), Some(44));
        assert_eq!(seconds(&mut pace, 3, 44, 40, 6), 1);
        assert_eq!(pace.asked(), Some(37));
        seconds(&mut pace, 2 * LIFT, 37, 37, 0);
        assert_eq!(pace.asked(), Some(41));
    }

    #[test]
    fn a_rise_is_taken_back_where_a_still_screen_came_between_too() {
        let mut pace = Pace::default();
        seconds(&mut pace, 3, 60, 25, 6);
        assert_eq!(pace.asked(), Some(23));
        seconds(&mut pace, LIFT, 23, 23, 0);
        assert_eq!(pace.asked(), Some(46));
        assert_eq!(seconds(&mut pace, 2 * REGRET, 0, 0, 0), 0);
        assert_eq!(seconds(&mut pace, 3, 46, 25, 6), 1);
        assert_eq!(pace.asked(), Some(23));
        seconds(&mut pace, 2 * LIFT, 23, 23, 0);
        assert_eq!(pace.asked(), Some(26));
    }

    #[test]
    fn a_pace_no_screen_reaches_asks_for_nothing() {
        let mut pace = Pace::default();
        seconds(&mut pace, 3, 300, 230, 6);
        assert_eq!(pace.asked(), Some(213));
        seconds(&mut pace, LIFT, 200, 200, 0);
        assert_eq!(pace.asked(), None);
    }
}
