/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! When a capture that is told of changes codes a frame, and when it opens a lost source again.

use std::time::{Duration, Instant};

use crate::pace::{FramePace, TickTrigger};

/// What the capture does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Code the newest picture.
    Code(TickTrigger),
    /// Wait for a change until then, and ask again.
    Wait(Instant),
}

/// The pacing of a capture the screen's changes wake (`FramePace::windowed`), with the change that
/// is still to be coded.
///
/// A change the pacing refuses is not dropped: it stays pending, the wait shortens to the moment
/// it is due, and the newest picture is coded then. The last picture before a screen goes still
/// so always reaches the stream within a frame's period of its time.
#[derive(Debug)]
pub struct Cadence {
    pace: FramePace,
    /// A change landed that no frame has carried yet.
    pending: bool,
    /// The source was asked for a change since the last frame.
    asked: bool,
    /// Until when the pending change waits for the next frame of a source drawing at the cadence
    /// (`FramePace::merge_until`).
    held: Option<Instant>,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            pace: FramePace::windowed(),
            pending: false,
            asked: false,
            held: None,
        }
    }
}

impl Cadence {
    /// The screen changed. A change the pending one waited for ends its wait: the picture holds
    /// both.
    pub fn changed(&mut self) {
        if self.pending && self.held.is_some() {
            self.held = Some(Instant::now());
        }
        self.pending = true;
    }

    /// What a capture whose frames last `period` does at `now`.
    ///
    /// The timer codes the picture there is only after the source was asked for a newer one since
    /// the last frame. An encoder that takes longer than a period leaves no time to wait between
    /// two frames, and the stream would repeat one picture for as long as the screen moves.
    pub fn next(&mut self, period: Duration, now: Instant) -> Step {
        let due = self.pace.next_due(period, now);
        if !self.pending {
            if now >= due && self.asked {
                return Step::Code(TickTrigger::Timer);
            }
            self.asked = true;
            return Step::Wait(due.max(now));
        }
        let pull = self
            .pace
            .pull_at(TickTrigger::HostFrame, period, now)
            .min(due);
        if now < pull {
            return Step::Wait(pull);
        }
        if self.held.is_none() {
            self.held = self
                .pace
                .merge_until(period, now)
                .map(|until| until.min(due));
        }
        match self.held {
            Some(until) if now < until => Step::Wait(until),
            _ => Step::Code(TickTrigger::HostFrame),
        }
    }

    /// The picture was handed to the encoder at `now`, for `trigger`; `sent` where a frame came
    /// of it.
    pub fn coded(&mut self, trigger: TickTrigger, period: Duration, now: Instant, sent: bool) {
        self.pace.record_tick(trigger, period, now, sent);
        self.pending = false;
        self.asked = false;
        self.held = None;
    }
}

/// How long a source that came up has to stand before its next loss counts as a new one.
const STEADY: Duration = Duration::from_secs(2);
/// The wait after the first failed attempt, which doubles up to [`LONGEST`].
const SHORTEST: Duration = Duration::from_millis(50);
const LONGEST: Duration = Duration::from_secs(2);
/// How long a source may be gone before the capture says it no longer captures. A mode change or
/// a desktop switch is over well before.
const GRACE: Duration = Duration::from_secs(3);

/// The attempts to open a lost source again: at once, then ever further apart, whether an attempt
/// fails or its source is lost again right after it came up.
#[derive(Debug, Default)]
pub struct Recovery {
    attempts: u32,
    lost_at: Option<Instant>,
    next: Option<Instant>,
    up_since: Option<Instant>,
}

impl Recovery {
    /// The source was lost at `now`, or an attempt to open it failed.
    pub fn lost(&mut self, now: Instant) {
        if self
            .up_since
            .take()
            .is_some_and(|up| now.saturating_duration_since(up) >= STEADY)
        {
            self.attempts = 0;
        }
        self.lost_at.get_or_insert(now);
        let wait = match self.attempts {
            0 => Duration::ZERO,
            n => SHORTEST.saturating_mul(1 << (n - 1).min(10)).min(LONGEST),
        };
        self.attempts += 1;
        self.next = Some(now + wait);
    }

    /// When the next attempt is due; `None` while the source stands.
    pub fn retry_at(&self) -> Option<Instant> {
        self.next
    }

    /// The source came up at `now`.
    pub fn up(&mut self, now: Instant) {
        self.lost_at = None;
        self.next = None;
        self.up_since = Some(now);
    }

    /// Whether the source has been gone so long that the capture delivers nothing.
    pub fn gone(&self, now: Instant) -> bool {
        self.lost_at
            .is_some_and(|at| now.saturating_duration_since(at) >= GRACE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A screen refreshing `refresh` times a second that changes on `changes` refreshes and then
    /// stands still, captured at `fps` with an encoder that takes `coding` periods a frame: the
    /// numbers of the changes its frames showed, and how long after the last change the frame
    /// showing it came. Only a wait learns that the screen changed, as with a real source.
    fn run(
        refresh: f64,
        fps: f64,
        coding: f64,
        changes: u32,
        phase: f64,
    ) -> (Vec<u32>, Option<Duration>) {
        let start = Instant::now();
        let period = Duration::from_secs_f64(1.0 / fps);
        let at = |n: u32| start + Duration::from_secs_f64((f64::from(n) + phase) / refresh);
        let mut cadence = Cadence::default();
        let (mut now, mut seen, mut landed) = (start, Vec::new(), 0);
        let end = at(changes) + period * 8;
        let mut last = None;
        while now < end {
            match cadence.next(period, now) {
                Step::Code(trigger) => {
                    if trigger == TickTrigger::HostFrame {
                        seen.push(landed);
                        if landed == changes {
                            last = Some(now - at(changes - 1));
                        }
                    }
                    cadence.coded(trigger, period, now, trigger == TickTrigger::HostFrame);
                    now += period.mul_f64(coding);
                }
                Step::Wait(until) if landed < changes && at(landed) <= until => {
                    now = now.max(at(landed));
                    while landed < changes && at(landed) <= now {
                        landed += 1;
                    }
                    if cadence.held.is_some() {
                        cadence.held = Some(now);
                    }
                    cadence.pending = true;
                }
                Step::Wait(until) => now = until.max(now + Duration::from_micros(1)),
            }
        }
        (seen, last)
    }

    /// Whatever the screen's rate and the stream's, however long it moved, the last picture before
    /// it stands still is coded, and within a period and a quarter of when it was shown.
    #[test]
    fn the_last_picture_before_a_still_screen_is_always_sent() {
        for (refresh, fps) in [
            (60.0, 60.0),
            (60.0, 30.0),
            (60.0, 24.0),
            (144.0, 60.0),
            (240.0, 60.0),
            (59.94, 60.0),
            (30.0, 60.0),
            (60.0, 144.0),
        ] {
            for changes in 1..200 {
                for phase in [0.0, 0.3, 0.77] {
                    let (seen, last) = run(refresh, fps, 0.0, changes, phase);
                    let late = last.unwrap_or_else(|| {
                        panic!("{refresh} Hz at {fps} fps: {changes} changes, coded {seen:?}")
                    });
                    assert!(
                        late.as_secs_f64() <= 1.26 / fps.min(refresh) + 1.0 / refresh,
                        "{refresh} Hz at {fps} fps: the last of {changes} came {late:?} late"
                    );
                }
            }
        }
    }

    /// The pending change does not raise the rate: a screen faster than the stream is coded at
    /// the stream's rate, give or take the extra frames of the pacing's reserve.
    #[test]
    fn a_faster_screen_is_coded_at_the_streams_rate() {
        for (refresh, fps) in [(60.0, 30.0), (144.0, 60.0), (240.0, 60.0)] {
            let seconds = 5.0;
            let (seen, _) = run(refresh, fps, 0.0, (refresh * seconds) as u32, 0.1);
            let rate = seen.len() as f64 / seconds;
            assert!(
                rate <= fps * 1.05 + 1.0 && rate >= fps * 0.9,
                "{refresh} Hz at {fps} fps coded {rate} a second"
            );
        }
    }

    /// An encoder that takes longer than a period leaves no time to wait between two frames, and
    /// each of them still shows a new picture while the screen moves.
    #[test]
    fn a_slow_encoder_codes_a_moving_screen() {
        for coding in [1.1, 1.6, 2.5, 4.0] {
            let (seen, _) = run(60.0, 60.0, coding, 600, 0.1);
            let most = 600.0 / coding;
            assert!(
                seen.len() as f64 >= most * 0.9,
                "at {coding} periods a frame {} of {most:.0} frames showed a new picture",
                seen.len()
            );
        }
    }

    /// The first attempt is made at once, the next ones apart, and never more than two a
    /// millisecond apart however the source fails.
    #[test]
    fn attempts_to_open_a_lost_source_spread_out() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        let (mut now, mut waits) = (start, Vec::new());
        for _ in 0..10 {
            recovery.lost(now);
            let next = recovery.retry_at().unwrap();
            waits.push((next - now).as_millis());
            now = next;
        }
        assert_eq!(waits, [0, 50, 100, 200, 400, 800, 1600, 2000, 2000, 2000]);
    }

    /// A source that comes up only to be lost again is not opened in a loop, and one that stood is
    /// opened at once.
    #[test]
    fn a_source_lost_right_after_it_came_up_waits_longer_each_time() {
        let mut now = Instant::now();
        let mut recovery = Recovery::default();
        let mut opened = 0;
        let end = now + Duration::from_secs(10);
        while now < end {
            recovery.lost(now);
            now = recovery.retry_at().unwrap();
            recovery.up(now);
            opened += 1;
            assert_eq!(recovery.retry_at(), None);
            now += Duration::from_millis(1);
        }
        assert!(opened <= 12, "{opened} times in ten seconds");
        now += STEADY;
        recovery.lost(now);
        assert_eq!(recovery.retry_at(), Some(now));
    }

    /// A short loss is not the end of a capture, a long one is, until the source is back.
    #[test]
    fn a_capture_is_gone_only_once_its_source_stayed_away() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        assert!(!recovery.gone(start));
        recovery.lost(start);
        assert!(!recovery.gone(start + GRACE / 2));
        recovery.lost(start + GRACE / 2);
        assert!(recovery.gone(start + GRACE));
        recovery.up(start + GRACE);
        assert!(!recovery.gone(start + GRACE * 2));
    }
}
