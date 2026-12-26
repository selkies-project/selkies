/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a decoder does with each frame that arrives, so that one that falls behind costs the
//! stream as little as it can.
//!
//! A decoder with more than it can do has to let something go, and that breaks the frames that
//! predict from it. Where the encoder says what each frame predicts from, the frame is let go, the
//! server is told which it was, and only what predicts from it is held back: the encoder goes on
//! past it, without a key frame. Where the encoder does not say, or never goes past it, a key frame
//! is asked for. One that finds the decoder behind takes the place of everything ahead of it.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The frames that wait for a decoder that is behind.
const OVERLOAD_QUEUE: usize = 6;
/// How long so many must have waited before one is let go.
const OVERLOAD_HOLD: Duration = Duration::from_millis(250);
/// How long frames may go undecoded before a key frame is asked for.
const LOST_RECOVERY: Duration = Duration::from_secs(1);
/// The frames let go that are remembered. A frame predicts from one of the last few.
const LOST_MEMORY: usize = 64;
/// How far behind a frame one let go is forgotten, as the 16 bits of its number come round again.
const LOST_HORIZON: u16 = 0x8000;

/// What to do with a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Decode,
    /// Decode it in place of all that waits, which it does not predict from.
    Flush,
    /// Let it go, and tell the server which it was.
    Lost,
    /// Let it go, as only a key frame helps.
    KeyFrame,
}

#[derive(Debug, Default)]
pub(super) struct Gate {
    lost: VecDeque<u16>,
    lost_since: Option<Instant>,
    behind_since: Option<Instant>,
    /// Whether what comes has a key frame to go on from.
    begun: bool,
}

impl Gate {
    /// Nothing decoded so far is of use.
    pub(super) fn invalidated(&mut self) {
        self.begun = false;
    }

    /// Decides on a frame that predicts from `reference`, its own number where the encoder does not
    /// say, while `waiting` others wait for the decoder.
    pub(super) fn decide(
        &mut self,
        is_key: bool,
        id: u16,
        reference: u16,
        waiting: usize,
        now: Instant,
    ) -> Decision {
        if is_key {
            *self = Self {
                begun: true,
                ..Self::default()
            };
            return if waiting > OVERLOAD_QUEUE {
                Decision::Flush
            } else {
                Decision::Decode
            };
        }
        if !self.begun {
            return Decision::KeyFrame;
        }
        while let Some(oldest) = self.lost.front()
            && id.wrapping_sub(*oldest) >= LOST_HORIZON
        {
            self.lost.pop_front();
        }
        let says = reference != id;
        let past = |since: Option<Instant>, longest| {
            since.is_some_and(|since| now.duration_since(since) > longest)
        };
        if says && self.lost.contains(&reference) {
            self.remember(id);
            if past(self.lost_since, LOST_RECOVERY) {
                self.begun = false;
                return Decision::KeyFrame;
            }
            return Decision::Lost;
        }
        if waiting <= OVERLOAD_QUEUE {
            (self.behind_since, self.lost_since) = (None, None);
            return Decision::Decode;
        }
        let since = *self.behind_since.get_or_insert(now);
        if !past(Some(since), OVERLOAD_HOLD) {
            return Decision::Decode;
        }
        if !says {
            self.begun = false;
            return Decision::KeyFrame;
        }
        self.remember(id);
        self.lost_since.get_or_insert(now);
        Decision::Lost
    }

    fn remember(&mut self, id: u16) {
        self.lost.push_back(id);
        if self.lost.len() > LOST_MEMORY {
            self.lost.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: fn(Instant, u64) -> Instant = |begun, ms| begun + Duration::from_millis(ms);

    #[test]
    fn frames_before_a_key_frame_are_not_decoded() {
        let (mut gate, now) = (Gate::default(), Instant::now());
        assert_eq!(gate.decide(false, 1, 0, 0, now), Decision::KeyFrame);
        assert_eq!(gate.decide(true, 2, 2, 0, now), Decision::Decode);
        assert_eq!(gate.decide(false, 3, 2, 0, now), Decision::Decode);
        gate.invalidated();
        assert_eq!(gate.decide(false, 4, 3, 0, now), Decision::KeyFrame);
    }

    #[test]
    fn a_decoder_behind_lets_a_frame_go_and_what_predicts_from_it() {
        let (mut gate, now) = (Gate::default(), Instant::now());
        gate.decide(true, 0, 0, 0, now);
        assert_eq!(
            gate.decide(false, 1, 0, 7, now),
            Decision::Decode,
            "a burst"
        );
        let later = AT(now, 300);
        assert_eq!(gate.decide(false, 2, 1, 7, later), Decision::Lost);
        assert_eq!(gate.decide(false, 3, 2, 1, later), Decision::Lost);
        assert_eq!(gate.decide(false, 4, 1, 1, later), Decision::Decode);
        assert_eq!(gate.decide(false, 5, 4, 1, later), Decision::Decode);
    }

    #[test]
    fn an_encoder_that_never_goes_past_it_is_asked_for_a_key_frame() {
        let (mut gate, now) = (Gate::default(), Instant::now());
        gate.decide(true, 0, 0, 0, now);
        gate.decide(false, 1, 0, 7, now);
        for id in 2..40 {
            let told = gate.decide(false, id, id - 1, 7, AT(now, 300 + u64::from(id)));
            assert_eq!(told, Decision::Lost, "{id}");
        }
        let late = AT(now, 1500);
        assert_eq!(gate.decide(false, 40, 39, 7, late), Decision::KeyFrame);
        assert_eq!(gate.decide(false, 41, 40, 0, late), Decision::KeyFrame);
        assert_eq!(gate.decide(true, 42, 42, 9, late), Decision::Flush);
        assert_eq!(gate.decide(false, 43, 42, 0, late), Decision::Decode);
    }

    #[test]
    fn an_encoder_that_does_not_say_is_asked_for_a_key_frame() {
        let (mut gate, now) = (Gate::default(), Instant::now());
        gate.decide(true, 0, 0, 0, now);
        gate.decide(false, 1, 1, 7, now);
        let told = gate.decide(false, 2, 2, 7, AT(now, 300));
        assert_eq!(told, Decision::KeyFrame);
    }

    #[test]
    fn a_number_that_comes_round_again_is_another_frame() {
        let (mut gate, now) = (Gate::default(), Instant::now());
        gate.decide(true, 0, 0, 0, now);
        gate.decide(false, 1, 0, 7, now);
        assert_eq!(gate.decide(false, 2, 1, 7, AT(now, 300)), Decision::Lost);
        gate.decide(false, 0x8003, 0x8002, 0, AT(now, 400));
        assert_eq!(gate.decide(false, 3, 2, 0, AT(now, 500)), Decision::Decode);
    }
}
