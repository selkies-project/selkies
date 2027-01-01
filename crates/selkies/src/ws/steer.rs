/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The rate controls both transports share: the steer of a display's rate over
//! congestion ticks, the still-screen cleanup's link allowance, the rate a page is told to
//! remember, and a page's connection verdict.

/// What one tick of the steer reads.
#[derive(Clone, Copy, Debug)]
pub struct SteerTick {
    /// The target in force, in kbps.
    pub current: f64,
    /// The configured target, never exceeded.
    pub ceiling: f64,
    /// The least target allowed.
    pub floor: f64,
    /// What the path delivered over the tick; 0 unmeasured.
    pub goodput_bps: f64,
    /// The receiver's loss fraction.
    pub loss: f64,
    /// The tick's monotonic time.
    pub now: f64,
    /// The queue standing on the path: 0 clean, `None` where no delay is measured.
    pub queue_s: Option<f64>,
    /// What the stream sent over the tick; `None` unmeasured.
    pub offered_bps: Option<f64>,
    /// What the stream sent of the frames `goodput_bps` counts.
    pub acked_offered_bps: Option<f64>,
    /// What the path carried while the queue built, where measured apart.
    pub capacity_bps: Option<f64>,
    /// Whether the transport padded the tick's stream up to the target ([`PathProbe`]).
    pub probed: bool,
    /// Whether the transport's pacer dropped video over the tick. What it dropped never reached
    /// the path, so the tick's feedback covers less than the stream produced.
    pub pacer_dropped: bool,
    /// The rate the transport's pacer paced at when the tick was taken, where it has one. Under
    /// the target, where an overflow's brake or a target rising faster than the pace recovers
    /// leaves it, the wire carries the pace at most.
    pub pace_bps: Option<f64>,
    /// How far the path's delay stood over its own through the tick, under the transport's
    /// queue threshold too; `None` unmeasured.
    pub standing_s: Option<f64>,
}

/// The steer of one display's rate over congestion ticks: a CBR display's target, and a CRF
/// display's peak, the cap its rate factor spends up to (`DisplayState::rate_ceiling`).
///
/// A tick carries two kinds of evidence: the queue standing on the path (over WebSockets
/// measured from the display's frame round trip, over WebRTC from one-way delay) and the loss
/// the receiver reported (WebRTC alone). A standing queue backs the target off on the first
/// tick that shows it, once, to `HEADROOM` of what the path delivered while it stood, and the
/// queue already written ahead drains through that headroom: no cut follows until it has had
/// the time to, at most `DRAIN_MAX_S`, and `SETTLE_S` more, because the draining queue reads as
/// a queue meanwhile and cutting on each such tick would compound the backoff (over WebSockets a
/// path delivering under `NARROWED` of what it did at the cut ends that wait, `narrowed`). Only a backlog
/// deeper than `BACKLOG_S` (a start at a rate far over the path's, a link that slowed) drains
/// faster, the target dipping by what lies past it per `DRAIN_S`, never under `DRAIN_FLOOR` of
/// the capacity, and back to `HEADROOM` of it once that has drained: a target held under the
/// path's rate streams a worse picture than the path carries for as long as it is held, so the
/// queue of an ordinary overshoot is not drained that way (through 15% headroom a 4 s backlog
/// took 20 s, at 2.7 s round trips; a 150 ms overshoot drains in one). Without a measured delivery the backoff is `BACKOFF` of the target, held for
/// `HOLD_S`. A tick whose stream offered under `APP_LIMITED` of the target while the path
/// delivered at least `APP_LIMITED_DELIVERED` of it (a still screen's trickle) cuts nothing
/// on a queue; where delivery is measured by acked frames, the offer compared is what the
/// stream sent of those frames (`acked_offered_bps`), since the tick's offer counts a burst's
/// unacked tail. Loss backs off only on the second lossy tick in a row, by `BACKOFF`, held for
/// `HOLD_S`; where it is `LOSS_FULL` or more, what the path delivered meanwhile is the
/// capacity of a path that queues little, and the target its `HEADROOM`. A stream that has met no queue yet, opening at [`START_KBPS`] under its ceiling,
/// climbs `START_STEP` a second. A clean tick outside a hold raises by `STEP` a second, returning a target a stall
/// or a slower moment cut to the configured one in seconds, but no further than the last
/// capacity while it stands under `NEAR` of it, and by `STEP_NEAR` a second from there, where
/// the climb probes the path's own rate rather than overshooting it; a path delivering clear past
/// the capacity forgets it, and the climb goes on to the most a backoff of the last `KNOWN_S`
/// measured, which it nears the same way: a dip's own capacity says nothing of the path once the
/// dip is over; a tick that offered under `APP_LIMITED`, or measured no offer, stops its step at the
/// capacity (or the current target where none is known), and so does a tick the transport's
/// pacer dropped video in (`pacer_dropped`): the path was not asked to carry what the pacer
/// dropped, so a clean reading of the rest shows no room for more. A second such tick within
/// `HELD_BACK_S`, the pacer pacing under the target, is the queue of a path with a buffer too short to hold one,
/// and backs the target off to what the path carried as a standing queue does. A still screen the
/// transport padded up to the target ([`PathProbe`], `probed`) fills its ticks as content does
/// and climbs as content does as far as a capacity read under `FRESH_S` ago, and no further:
/// padding asks the path for nothing it has just shown, and content that needs more probes past
/// it. Past a capacity read longer ago it climbs `PROBE_STEP` a second, the probe of a path that
/// may have grown while the screen stood still. Padding that left
/// while the pacer paced under the target (`pace_bps`) shows the pace and not the path, and is
/// not read as filling the tick.
///
/// A stall is not a slower path, and interrupts a rate the path was carrying, one in force
/// through `CARRIED_S` of ticks that read no queue and delivered `CARRIED_SHARE` of it: before
/// any there is none to restore, a stream that opened far over its path least of all. A
/// hold of seconds acks a window's frames late and together, a queue of `STALL_QUEUE_S` or
/// more over a delivery under `STALL_DELIVERY` of the target, or one that grew by
/// `STALL_QUEUE_S` since the last tick that read the delay (a queue a slower path builds is
/// read while still small). A backoff on such a tick keeps the target the episode began at,
/// before any backoff in the `STALL_EPISODE_S` ahead of it, as far as that carried rate, and
/// the second tick in a row after it that reads no queue and no loss past `LOSS` restores that
/// target and forgets the capacity (the first can come while the frames the stall held are
/// still on their way); a backoff with no delivery measured keeps its target too, restored the
/// same way past its hold. A queue the path delivered that target through keeps it, and so does
/// a tick whose offer went unmeasured (the gate held it); one under it is a path that did slow
/// and drops it. A backoff within `STALL_EPISODE_S` of a restore keeps nothing, so a path that
/// did slow backs off on its real delivery rather than restoring each time the queue drains.
///
/// A transport that reads its path apart from the tick lands the steer on that reading
/// ([`CongestionSteer::land`], the WebSocket link's path probe): the target and the capacity
/// are the landing, with no drain to wait out, and the reading is a cap. A clean tick's
/// delivery does not forget a landed capacity, nor lift the target over it: where a hop
/// meters with a burst allowance, a tick sent past its rate still reads clean and delivered,
/// which is how a capacity taken from a queue tick stands 10 to 60% over the path. The climb
/// stops at the cap, until content has filled it for `CAP_WAIT_S` (doubling to
/// `CAP_WAIT_MAX_S` while landings do not show the path grown by `CAP_GREW`): then the
/// content probes past it (`cap_probing`, for the transport to watch its acks by),
/// `STEP_NEAR` a second for `CAP_GENTLE_S`, the longest a burst allowance hides so small an
/// overshoot, and `PROBE_STEP` a second from there, since a path that queued nothing
/// through that has grown. A queue backoff ends the landing.
///
/// A path's own rate is learned from the cuts the stream forces and ridden under, rather than
/// climbed back into at `STEP_NEAR` a second until the next cut: that climb rebuilds, every few
/// seconds, the queue the cut drained, and the queue stands through most of the cycle. A queue
/// backoff the stream forced (it sent `MARK_OVER` past what the path delivered, no stall, under
/// `MARK_CEILING` of the ceiling) leaves its delivery as a mark; a queue other traffic keeps
/// stands under a stream the path carries whole, and marks nothing. A later forced cut, after
/// the target climbed back to `NEAR` of the mark, whose delivery lies within `MARK_BAND` of it
/// makes the lesser of the two a wall (the cuts of one congestion, a drain's second, are no
/// second reading of the path). The target rides `WALL_CAP` of the wall, a cap that outlasts the
/// queue backoffs after it, as a landing's does not, and a forced cut under the wall whose queue
/// is short (`BACKLOG_S`) drains it through that margin rather than through `HEADROOM`. A cut at
/// the cap lowers it to `WALL_CAP` of what it delivered; one delivering under `MARK_BAND` of the
/// wall is a narrower path, whose delivery is the wall. Once content has filled the cap for
/// `LIFT_WAIT_S` it lifts the target (`lift`): back to the wall at `STEP` (to the capacity, where
/// that is less), then on at `STEP_NEAR` a second, judged by the standing delay against the
/// delay the lift began at, held there: a reference that followed the delay would take a slow
/// rise for the path's. Delay over it by `LIFT_OVER_S` (or `LIFT_OVER_SHARE` of it) on a tick,
/// or rising `LIFT_RISE_S` a tick past it and the tick before through `LIFT_JUDGE_S`, refuses the
/// lift: the wall is what the path delivered under the queue the lift built, and the target and
/// cap `LIFT_KEEP` of that or of the rate before the delay rose, the lesser; a queue past the
/// transport's threshold refuses it with the cut. A tick that delivered `WALL_GREW` of the wall
/// the lift began under raises the wall to that delivery and the target to `LIFT_PROBE` of it,
/// and such ticks through `LIFT_GROW_S`, ended by one the delay did not rise on, show the path
/// grown (the probe a path that only carried the wall a few hundredths over could not carry shows
/// in the delay first, rising on tick after tick; a lone rise is the frames' noise as often): the
/// wall goes, and the climb runs on at `STEP`. A transport ticking once a `LIFT_GROW_S` lifts past
/// the wall straight to `LIFT_PROBE` of it. A lift whose capacity reads under `MARK_BAND` of the
/// wall takes it for the wall, a narrower path's. A restore after a stall, a landing, and a floor
/// the transport moved (`forget_wall`) end the wall, and another flow's queue holds it off
/// (`share_path`).
///
/// A path whose rate swings, a crowded Wi-Fi, gives cuts that agree on no wall, and a climb after
/// each runs into the next swing. Two cuts within `SWING_S` whose deliveries lie more than
/// `MARK_BAND` apart hold the climb ([`Swing`]) at `WALL_CAP` of the lesser, or of half the greater
/// where that is more, so that one deep dip does not hold a wide path down, for `CAP_WAIT_S`,
/// doubling to `SWING_WAIT_MAX_S` while the climbs past it keep ending in cuts.
#[derive(Clone, Debug, Default)]
pub struct CongestionSteer {
    pub strikes: u32,
    /// When the pacer last dropped video while it paced under the target.
    held_back_at: Option<f64>,
    pub hold_until: f64,
    pub capacity_kbps: Option<f64>,
    /// When the capacity was read: a cut's delivery or a landing's.
    capacity_at: f64,
    /// Whether trains of padding read the capacity (`widen`), which the climb goes to at
    /// `START_STEP`.
    widened: bool,
    /// Whether the path lost what came past its rate (`LOSS_FULL`), the capacity read then.
    lost_past: bool,
    /// What the last two trains the path spread crossed it at, in kbps, and when.
    narrow: [(f64, f64); 2],
    /// Whether that held the last tick's climb back.
    pub limited: bool,
    /// Whether the still screen's probe after a landing's reading is still to be skipped.
    probe_owed: bool,
    /// The most a queue backoff measured the path delivering, and when: what a climb out of a
    /// dip nears with care (`KNOWN_S`).
    known_kbps: Option<(f64, f64)>,
    cruise_kbps: Option<f64>,
    drain_until: f64,
    tick_at: Option<f64>,
    /// The target a stall cut, restored once round trips are back.
    restore_kbps: Option<f64>,
    /// The target and time of the last queue backoff.
    backoff_from: Option<(f64, f64)>,
    /// The earliest a restore may come.
    restore_after: f64,
    /// When the last restore came.
    restored_at: Option<f64>,
    /// The queue the last tick that measured delay read.
    last_queue_s: Option<f64>,
    /// The rate in force on the last tick that delivered `CARRIED_SHARE` of it once ticks
    /// reading no queue and no loss have run `CARRIED_S`, from `clean_since`: what a stall
    /// interrupts. A rate the stream only offered less than is none the path has carried.
    clean_kbps: Option<f64>,
    clean_since: Option<f64>,
    /// Whether the last tick restored the target a stall cut, for the transports' log.
    pub restored: bool,
    /// Whether a queue or loss has backed the target off yet; until then it climbs at
    /// `START_STEP`.
    congested: bool,
    /// Whether a tick has read a standing queue: the path has shown it queues what the stream
    /// sends (`holds_to_target`).
    pub met_queue: bool,
    /// Whether a clean tick has seen the path carry the stream unconstrained: the target at its
    /// ceiling, or over what the stream offered (`holds_to_target`).
    pub carried: bool,
    /// Until when the capacity is a landing's (`land`): for good, or briefly after a
    /// provisional one.
    landed_until: f64,
    /// The rate the landing's reading showed, which the climb stays under.
    landed_cap: Option<f64>,
    /// Since when content has filled the cap, and how long it fills it before it probes.
    cap_fill_since: Option<f64>,
    cap_wait_s: f64,
    /// Whether content is probing past the cap.
    pub cap_probing: bool,
    /// The delivery the last queue backoff the stream forced read, in kbps.
    mark_kbps: Option<f64>,
    /// The rate two marks agreed on, under which the landing's cap holds the climb through
    /// queue backoffs.
    wall_kbps: Option<f64>,
    /// The lift past the wall's cap in progress.
    lift: Option<Lift>,
    /// Another flow's queue raising the path's own delay, and the climb back after it
    /// (`share_path`).
    shared: Option<Shared>,
    /// What the last cuts read of a path whose rate swings.
    swing: Option<Swing>,
}

/// The cuts of a path in one run, none more than `SWING_S` after the one before or its hold.
#[derive(Clone, Copy, Debug)]
struct Swing {
    /// The least and the most the cuts of the last `SWING_S` read the path delivering, in kbps,
    /// and when: a path that dipped once is not held for as long as it is cut.
    low: (f64, f64),
    high: (f64, f64),
    /// What the last cut read and when, and until when the climb is held and for how long it was:
    /// the run is over `SWING_S` past the later of the two.
    last: (f64, f64),
    until: f64,
    wait_s: f64,
}

/// What the stream carried before another flow's queue raised the path's own delay, in kbps,
/// and since when that delay stands back where it was.
#[derive(Clone, Copy, Debug)]
struct Shared {
    kbps: Option<f64>,
    back_at: Option<f64>,
}

/// A lift past a wall's cap, judged by the standing delay.
#[derive(Clone, Copy, Debug)]
struct Lift {
    /// The standing delay the lift began at, held there.
    reference_s: f64,
    /// The standing delay the last tick read.
    last_s: f64,
    /// How long ticks in a row have stood over the reference by the bar, and risen.
    over_s: f64,
    rising_s: f64,
    /// The target on the last tick that read neither.
    clear_kbps: f64,
    /// How long ticks in a row have delivered `WALL_GREW` of the wall the lift began under.
    grew_s: f64,
    /// The wall the lift began under.
    wall_kbps: f64,
}

impl CongestionSteer {
    pub const LOSS: f64 = 0.10;
    /// How soon a second overflow of the pacer shows a path slower than the target.
    pub const HELD_BACK_S: f64 = 3.0;
    /// The loss that is a path's rate, behind a buffer too short to queue the rest, and not a
    /// link's that loses at random.
    pub const LOSS_FULL: f64 = 0.20;
    /// How long what trains read of a path as it was limits the climb (`read_narrow`): a stream
    /// under its target, which asks nothing of the path itself, and one that fills it.
    pub const READ_S: f64 = 12.0;
    pub const READ_FILLED_S: f64 = 5.0;
    pub const BACKOFF: f64 = 0.7;
    pub const HOLD_S: f64 = 2.0;
    pub const STEP: f64 = 1.5;
    pub const START_STEP: f64 = 2.0;
    pub const STEP_NEAR: f64 = 1.05;
    pub const NEAR: f64 = 0.9;
    pub const HEADROOM: f64 = 0.85;
    pub const DRAIN_MAX_S: f64 = 2.0;
    pub const BACKLOG_S: f64 = 0.25;
    pub const DRAIN_S: f64 = 1.0;
    pub const DRAIN_FLOOR: f64 = 0.5;
    pub const SETTLE_S: f64 = 0.5;
    pub const NARROWED: f64 = 0.6;
    pub const KNOWN_S: f64 = 60.0;
    pub const APP_LIMITED: f64 = 0.5;
    pub const APP_LIMITED_DELIVERED: f64 = 0.8;
    pub const PROBE_STEP: f64 = 1.3;
    /// How long a capacity read stands against a still screen's probe (`holds_padding`).
    pub const FRESH_S: f64 = 60.0;
    pub const STALL_QUEUE_S: f64 = 1.0;
    pub const STALL_DELIVERY: f64 = 0.25;
    pub const STALL_EPISODE_S: f64 = 5.0;
    pub const CARRIED_S: f64 = 2.0;
    /// The share of the rate in force a clean tick delivers for the rate to count as carried.
    pub const CARRIED_SHARE: f64 = 0.7;
    pub const CAP_WAIT_S: f64 = 3.0;
    pub const CAP_WAIT_MAX_S: f64 = 60.0;
    pub const CAP_GREW: f64 = 1.05;
    pub const CAP_GENTLE_S: f64 = 6.0;
    /// How long a provisional landing holds its capacity against a clean tick's delivery.
    pub const PROVISIONAL_S: f64 = 5.0;
    pub const MARK_BAND: f64 = 0.2;
    pub const MARK_OVER: f64 = 0.02;
    pub const MARK_CEILING: f64 = 0.9;
    pub const WALL_CAP: f64 = 0.9;
    pub const WALL_GREW: f64 = 1.05;
    pub const LIFT_PROBE: f64 = 1.08;
    pub const LIFT_GROW_S: f64 = 1.0;
    pub const LIFT_WAIT_S: f64 = 0.5;
    pub const LIFT_JUDGE_S: f64 = 1.0;
    pub const LIFT_OVER_S: f64 = 0.015;
    pub const LIFT_OVER_SHARE: f64 = 0.25;
    pub const LIFT_RISE_S: f64 = 0.003;
    pub const LIFT_KEEP: f64 = 0.95;
    pub const SHARED_BACK_S: f64 = 10.0;
    /// How many times a raised ceiling the path's burst delivery holds before a stream takes it
    /// at once (`raised_kbps`).
    pub const RAISE_ROOM: f64 = 2.0;
    /// How long after a cut, or the hold it began, another is of the same run of a swinging path.
    pub const SWING_S: f64 = 30.0;
    /// The longest such a hold: a path that stopped swinging is climbed again after it.
    pub const SWING_WAIT_MAX_S: f64 = 24.0;

    /// Whether the stream is held to its target past what its encoder meets it by (over WebRTC
    /// the bridge's budget, `PipelineBridge::set_budget`): until the path has carried it
    /// unconstrained, so the climb from the start rate overshoots no more than the target, and
    /// for good once the path has queued. A path that carried the ceiling and never queued
    /// carries what an encoder sends past its target too, content its coarsest quantizer cannot
    /// fit (NVENC's AV1 over a noise band: 13 frames a second dropped for the budget at 57 fps).
    pub fn holds_to_target(&self) -> bool {
        self.met_queue || !self.carried
    }

    /// The rate the steer cruises at once the drain ends, while one is pending.
    pub fn cruise_kbps(&self) -> Option<f64> {
        self.cruise_kbps
    }

    /// Since when the ticks have read neither a queue nor loss; `None` after one that read either.
    pub fn clean_since(&self) -> Option<f64> {
        self.clean_since
    }

    /// When the planned drain ends.
    pub fn drain_until(&self) -> f64 {
        self.drain_until
    }

    /// The next target in kbps for one tick.
    pub fn target(&mut self, tick: SteerTick) -> f64 {
        let (current, now) = (tick.current, tick.now);
        let sent_bps = tick.acked_offered_bps.or(tick.offered_bps);
        let target = self.steer(tick);
        if target < current {
            // A stall's cut is restored, and a queue under a stream the path carried whole is
            // another's, as is one while another flow raises the path's delay (`share_path`): none
            // reads the path's rate.
            let read = self.capacity_kbps.filter(|_| {
                self.capacity_at == now && self.restore_kbps.is_none() && self.shared.is_none()
            });
            if let Some(kbps) = read.filter(|k| sent_bps.is_none_or(|sent| sent > k * 1_000.0)) {
                self.note_cut(kbps, now);
            }
            return target;
        }
        match self.swing_kbps(now) {
            // The rate a stall cut is none the climb found.
            Some(held) if !self.restored => target.min(held.max(current)),
            _ => target,
        }
    }

    /// Take a cut that read the path delivering `kbps` into the run it is of.
    fn note_cut(&mut self, kbps: f64, now: f64) {
        let Some(swing) = self
            .swing
            .as_mut()
            .filter(|s| now - s.until.max(s.last.1) <= Self::SWING_S)
        else {
            self.swing = Some(Swing {
                low: (kbps, now),
                high: (kbps, now),
                last: (kbps, now),
                until: now,
                wait_s: 0.0,
            });
            return;
        };
        for (kbps, at) in [std::mem::replace(&mut swing.last, (kbps, now)), (kbps, now)] {
            let old = |read: (f64, f64)| now - read.1 > Self::SWING_S;
            if old((kbps, at)) {
                continue;
            }
            if kbps <= swing.low.0 || old(swing.low) {
                swing.low = (kbps, at);
            }
            if kbps >= swing.high.0 || old(swing.high) {
                swing.high = (kbps, at);
            }
        }
        // A cut within the hold is no climb that failed.
        if swing.low.0 < swing.high.0 * (1.0 - Self::MARK_BAND) && now >= swing.until {
            swing.wait_s = (swing.wait_s * 2.0).clamp(Self::CAP_WAIT_S, Self::SWING_WAIT_MAX_S);
            swing.until = now + swing.wait_s;
        }
    }

    /// The rate a swinging path holds the climb at, while it does.
    pub fn swing_kbps(&self, now: f64) -> Option<f64> {
        self.swing
            .filter(|swing| now < swing.until)
            .map(|swing| swing.low.0.max(swing.high.0 / 2.0) * Self::WALL_CAP)
    }

    fn steer(&mut self, tick: SteerTick) -> f64 {
        let SteerTick {
            current,
            ceiling,
            floor,
            goodput_bps,
            loss,
            now,
            queue_s,
            offered_bps,
            acked_offered_bps,
            capacity_bps,
            probed,
            pacer_dropped,
            pace_bps,
            standing_s,
        } = tick;
        let dt = match self.tick_at {
            None => 1.0,
            Some(at) => (now - at).clamp(0.0, 2.0),
        };
        self.tick_at = Some(now);
        self.restored = false;
        let clamp = |v: f64| v.max(floor).min(ceiling);
        let clean = |q: Option<f64>| q.is_some_and(|q| q <= 0.0);
        let last_queue_s = self.last_queue_s;
        if queue_s.is_some() {
            self.last_queue_s = queue_s;
        }
        let clean_kbps = self.clean_kbps;
        if clean(queue_s)
            && loss <= Self::LOSS
            && (current >= ceiling
                || offered_bps.is_some_and(|o| o < current * 1_000.0 * Self::APP_LIMITED))
        {
            self.carried = true;
        }
        if clean(queue_s) && loss <= Self::LOSS {
            let since = *self.clean_since.get_or_insert(now);
            if now - since >= Self::CARRIED_S
                && goodput_bps >= current * 1_000.0 * Self::CARRIED_SHARE
            {
                self.clean_kbps = Some(current);
            }
        } else if queue_s.is_some() || loss > Self::LOSS {
            self.clean_since = None;
        }
        if let Some(restore) = self.restore_kbps
            && clean(queue_s)
            && clean(last_queue_s)
            && loss <= Self::LOSS
            && now >= self.restore_after
        {
            let restored = current.max(restore);
            self.restore_kbps = None;
            self.cruise_kbps = None;
            self.capacity_kbps = None;
            self.forget_wall();
            self.known_kbps = None;
            self.hold_until = now;
            self.drain_until = now;
            self.strikes = 0;
            self.restored = restored > current;
            if self.restored {
                self.restored_at = Some(now);
            }
            return clamp(restored);
        }
        let mut current = current;
        let queued = queue_s.is_some_and(|q| q > 0.0);
        let drained =
            self.cruise_kbps.is_some() && now >= self.drain_until && !queued && loss <= Self::LOSS;
        if drained {
            current = self.cruise_kbps.take().unwrap_or(current);
        }
        if let Some(queue) = queue_s.filter(|q| *q > 0.0) {
            self.met_queue = true;
            self.strikes = 0;
            self.held_back_at = None;
            let sent_bps = match (offered_bps, acked_offered_bps) {
                (Some(_), Some(acked)) => Some(acked),
                (offered, _) => offered,
            };
            let limited = sent_bps.is_some_and(|sent| {
                sent < current * 1_000.0 * Self::APP_LIMITED
                    && (goodput_bps <= 0.0 || sent <= goodput_bps / Self::APP_LIMITED_DELIVERED)
            });
            if now >= self.hold_until && !limited {
                let capacity = goodput_bps.max(capacity_bps.unwrap_or(0.0));
                let episode_over = self
                    .restored_at
                    .is_none_or(|at| now - at > Self::STALL_EPISODE_S);
                let grew = last_queue_s.is_some_and(|last| queue - last >= Self::STALL_QUEUE_S);
                let stalled = queue >= Self::STALL_QUEUE_S
                    && episode_over
                    && (grew || capacity < current * 1_000.0 * Self::STALL_DELIVERY);
                if stalled || (capacity <= 0.0 && episode_over) {
                    let earlier = self
                        .backoff_from
                        .filter(|(_, at)| now - at <= Self::STALL_EPISODE_S)
                        .map_or(0.0, |(from, _)| from);
                    if let Some(carried) = clean_kbps {
                        let before = current.max(earlier).min(carried);
                        self.restore_kbps =
                            Some(self.restore_kbps.map_or(before, |held| held.max(before)));
                    }
                } else if self
                    .restore_kbps
                    .is_some_and(|restore| offered_bps.is_some() && capacity < restore * 1_000.0)
                {
                    self.restore_kbps = None;
                }
                self.backoff_from = Some((current, now));
                // A cut the stream forced sent past what the path delivered; a queue other
                // traffic keeps stands under a stream the path carries whole.
                let forced = !stalled
                    && capacity > 0.0
                    && sent_bps.is_some_and(|sent| sent >= capacity * (1.0 + Self::MARK_OVER));
                // A path that delivered under the wall's cap narrowed: the queue is not one the
                // cap or a lift built.
                let under_cap = self
                    .wall_kbps
                    .is_some_and(|wall| capacity / 1_000.0 < wall * Self::WALL_CAP);
                if forced {
                    log::debug!(
                        "Congestion steer: a cut the stream forced at {current:.0} kbps, {:.0} delivered",
                        capacity / 1_000.0
                    );
                    self.learn_wall(current, capacity / 1_000.0, ceiling);
                }
                if forced && under_cap {
                    log::debug!(
                        "Congestion steer: the path delivered under the wall's cap, the cut takes its queue"
                    );
                }
                let cut = self.queue_backoff(current, capacity / 1_000.0, queue, now);
                // Under a wall the queue a lift or the cap built is short: it drains through the
                // margin the cap keeps under the wall.
                current = match self
                    .landed_cap
                    .filter(|_| forced && !under_cap && self.wall_kbps.is_some())
                {
                    Some(cap) if queue <= Self::BACKLOG_S => {
                        log::debug!(
                            "Congestion steer: the cut drains through the cap {cap:.0} kbps"
                        );
                        self.cruise_kbps = self.cruise_kbps.map(|cruise| cruise.max(cap));
                        cut.max(cap).min(current)
                    }
                    _ => cut,
                };
                self.restore_after = if stalled { now } else { self.hold_until };
            }
            return clamp(current);
        }
        if drained {
            self.strikes = 0;
            return clamp(current);
        }
        // Behind a short buffer the stream's queue stands in the transport's pacer, which braked to
        // what the path carries, and the path reads clean: at the target each key frame overflowed
        // that queue, was cut or followed by one that was, and asked for the next. One such tick is
        // a burst the brake answers; another within `HELD_BACK_S` is a path slower than the target.
        if pacer_dropped && goodput_bps > 0.0 && pace_bps.is_some_and(|p| p < current * 1_000.0) {
            let again = self
                .held_back_at
                .replace(now)
                .is_some_and(|at| now - at <= Self::HELD_BACK_S);
            if again && now >= self.hold_until {
                self.held_back_at = None;
                self.strikes = 0;
                return clamp(self.queue_backoff(current, goodput_bps / 1_000.0, 0.0, now));
            }
        }
        if loss > Self::LOSS {
            self.strikes += 1;
            if self.strikes < 2 {
                return clamp(current);
            }
            self.strikes = 0;
            self.cruise_kbps = None;
            self.hold_until = now + Self::HOLD_S;
            self.congested = true;
            if goodput_bps > 0.0 && queue_s.is_some() && loss >= Self::LOSS_FULL {
                let delivered = goodput_bps / 1_000.0;
                self.capacity_kbps = Some(delivered);
                self.capacity_at = now;
                self.widened = false;
                self.lost_past = true;
                if delivered * Self::HEADROOM < current {
                    return clamp(delivered * Self::HEADROOM);
                }
            }
            return clamp(current * Self::BACKOFF);
        }
        self.strikes = 0;
        if now < self.hold_until {
            return clamp(current);
        }
        let delivered = goodput_bps / 1_000.0;
        let landed = now < self.landed_until;
        if !landed
            && self
                .capacity_kbps
                .is_some_and(|capacity| delivered * Self::NEAR > capacity)
        {
            self.capacity_kbps = None;
        }
        if self
            .known_kbps
            .is_some_and(|(known, at)| delivered * Self::NEAR > known || now - at > Self::KNOWN_S)
        {
            self.known_kbps = None;
        }
        let known = self.known_kbps.map(|(known, _)| known);
        let mut raised = match self.capacity_kbps.or(known) {
            Some(capacity) if current < capacity * Self::NEAR => {
                let step = if self.widened {
                    Self::START_STEP
                } else {
                    Self::STEP
                };
                (current * step.powf(dt)).min(capacity)
            }
            Some(_) => current * Self::STEP_NEAR.powf(dt),
            None if !self.congested => current * Self::START_STEP.powf(dt),
            None => current * Self::STEP.powf(dt),
        };
        let filled = !(pacer_dropped
            || (probed && pace_bps.is_some_and(|pace| pace < current * 1_000.0)))
            && offered_bps.is_some_and(|o| o >= current * 1_000.0 * Self::APP_LIMITED);
        if !filled {
            raised = raised.min(current.max(self.capacity_kbps.unwrap_or(current)));
        } else if probed {
            match self.fresh_capacity(now) {
                Some(capacity) => {
                    if raised > current.max(capacity) {
                        log::debug!(
                            "Congestion steer: a padded tick holds at the capacity {capacity:.0} kbps"
                        );
                    }
                    raised = raised.min(current.max(capacity));
                }
                None => raised = raised.max(current * Self::PROBE_STEP.powf(dt)),
            }
        }
        if landed {
            if !probed && let Some(cap) = self.landed_cap {
                let since = filled.then(|| *self.cap_fill_since.get_or_insert(now));
                let past = since.map(|since| now - since - self.cap_wait_s);
                // At the ceiling there is nothing past the cap to probe for.
                self.cap_probing = past.is_some_and(|past| past >= 0.0) && current < ceiling;
                match past {
                    Some(_) if self.cap_probing && self.wall_kbps.is_some() => {
                        raised = self.lift(current, cap, delivered, standing_s, dt);
                    }
                    Some(past) if self.cap_probing => {
                        let step = if past < Self::CAP_GENTLE_S {
                            Self::STEP_NEAR
                        } else {
                            Self::PROBE_STEP
                        };
                        raised = current * step.powf(dt);
                    }
                    Some(_) => raised = raised.min(cap.max(current)),
                    None => {
                        self.cap_fill_since = None;
                        self.lift = None;
                        raised = raised.min(cap.max(current));
                    }
                }
            }
            return clamp(raised);
        }
        let near = offered_bps.is_some_and(|o| o >= current * 1_000.0 * Self::NEAR);
        let limit = self.narrow_limit(near && !probed, now);
        self.limited = raised > limit;
        clamp(raised.min(limit).max(delivered * Self::HEADROOM))
    }

    /// Land the target on a capacity the transport read apart from the tick, with a queue
    /// standing: the capacity is `kbps`, with no drain or hold to wait out, and `cap_kbps`,
    /// the rate the reading showed, holds the climb until content probes past it.
    pub fn land(&mut self, kbps: f64, cap_kbps: f64, now: f64) {
        let grew = self
            .landed_cap
            .is_none_or(|old| cap_kbps > Self::CAP_GREW * old);
        self.cap_wait_s = if grew || self.cap_wait_s <= 0.0 {
            Self::CAP_WAIT_S
        } else {
            (self.cap_wait_s * 2.0).min(Self::CAP_WAIT_MAX_S)
        };
        self.forget_wall();
        self.landed_cap = Some(cap_kbps);
        self.landed_until = f64::INFINITY;
        self.settle(kbps, now);
    }

    /// Back the target off under a reading too short to land on, keeping the cap: the
    /// transport reads the path through the drain and lands again.
    pub fn land_provisional(&mut self, kbps: f64, now: f64) {
        if now >= self.landed_until {
            self.landed_until = now + Self::PROVISIONAL_S;
        }
        self.settle(kbps, now);
    }

    /// The state both landings leave: the capacity, nothing held, drained or to restore.
    fn settle(&mut self, kbps: f64, now: f64) {
        self.capacity_kbps = Some(kbps);
        self.capacity_at = now;
        self.lost_past = false;
        self.probe_owed = true;
        self.widened = false;
        self.cruise_kbps = None;
        self.restore_kbps = None;
        self.hold_until = now;
        self.drain_until = now;
        self.strikes = 0;
        self.congested = true;
        self.met_queue = true;
        self.tick_at = Some(now);
        self.cap_fill_since = None;
        self.cap_probing = false;
    }

    /// Whether a path delivering `delivered_bps` under a standing queue narrowed since the cut
    /// the hold drains: a drain delivers what the path did, so delivery under `NARROWED` of
    /// the capacity the cut measured is a slower link, whose queue grows for as long as the hold
    /// keeps the target the old path set (`end_hold`).
    pub fn narrowed(&self, delivered_bps: f64) -> bool {
        delivered_bps > 0.0
            && self
                .capacity_kbps
                .is_some_and(|held| delivered_bps < held * 1_000.0 * Self::NARROWED)
    }

    /// End the hold and its drain now, so the next tick's queue backs off to what the path
    /// delivers.
    pub fn end_hold(&mut self, now: f64) {
        self.hold_until = self.hold_until.min(now);
        self.drain_until = self.drain_until.min(now);
    }

    /// The target a standing queue of `queue_s` backs off to, with the drain it plans.
    /// Whether a backoff's hold (its drain and settling) is still in force.
    pub fn holding(&self, now: f64) -> bool {
        now < self.hold_until
    }

    /// The capacity, while it was read under `FRESH_S` ago.
    pub fn fresh_capacity(&self, now: f64) -> Option<f64> {
        self.capacity_kbps
            .filter(|_| now - self.capacity_at < Self::FRESH_S)
    }

    /// Whether a still screen's padding waits at `target` (kbps): within `NEAR` of a capacity
    /// read under `FRESH_S` ago. Padding there asks the path again for the rate it just
    /// showed, at its whole rate where a cut's drain or a sounding read it, and queues the
    /// stream's frames behind it; a path that grows meanwhile shows when content fills the
    /// target, and to the next probe once the reading is old.
    pub fn holds_padding(&self, target: f64, now: f64) -> bool {
        self.fresh_capacity(now)
            .is_some_and(|capacity| target >= capacity * Self::NEAR)
    }

    /// Whether the still screen's probe due now, the first since a landing read the path's
    /// rate, is one a sounding skips: one due after the probe's shortest quiet
    /// (`after_shortest_quiet`, `PathProbe::QUIET_S`) asks the path again, seconds on, for the
    /// rate it has just shown, past it at the path's whole rate where a drain read it. One due
    /// after a longer quiet runs, as do the probes after it; a cut's reading skips none, its
    /// probe tests the path it cut on.
    pub fn skip_probe(&mut self, after_shortest_quiet: bool) -> bool {
        std::mem::take(&mut self.probe_owed) && after_shortest_quiet
    }

    /// The wall the cuts learned, in kbps, where one stands.
    pub fn wall_kbps(&self) -> Option<f64> {
        self.wall_kbps
    }

    /// Hold no wall while another flow's queue raises the path's own delay (`raised`): a wall
    /// read there is the stream's share of the moment, and a cap on it gives the share up to the
    /// other flow. Once the delay is back the climb wins back what the stream carried before as
    /// free, past the capacities read beside the other flow and through its queue's drain, until
    /// it delivers `WALL_CAP` of that (`delivered_kbps`) or `SHARED_BACK_S` passes (a path left
    /// narrower is learned again).
    pub fn share_path(&mut self, raised: bool, delivered_kbps: f64, now: f64) {
        if raised {
            let kbps = match (self.wall_kbps, self.clean_kbps) {
                (Some(wall), Some(clean)) => Some(wall.max(clean)),
                (wall, clean) => wall.or(clean),
            };
            if self.shared.is_none() {
                log::debug!(
                    "Congestion steer: another flow raises the path's delay ({kbps:?} kbps carried)"
                );
            }
            let shared = self.shared.get_or_insert(Shared {
                kbps,
                back_at: None,
            });
            shared.back_at = None;
        } else if let Some(shared) = self.shared.as_mut() {
            // What the path delivered beside the other flow, or through its queue's drain, is no
            // capacity of the path it left.
            self.capacity_kbps = None;
            let back_at = *shared.back_at.get_or_insert(now);
            let carried = shared
                .kbps
                .is_none_or(|kbps| delivered_kbps >= kbps * Self::WALL_CAP);
            if carried || now - back_at >= Self::SHARED_BACK_S {
                log::debug!("Congestion steer: the path's own again ({delivered_kbps:.0} kbps)");
                self.shared = None;
            }
        }
        if self.shared.is_some() {
            self.forget_wall();
        }
    }

    /// Go on at `now` from here, as if the ticks since had not been: a cut read them as the path's
    /// rate, and they were not.
    pub fn resume(&mut self, now: f64) {
        self.tick_at = Some(now);
        self.last_queue_s = Some(0.0);
        self.clean_since = Some(now);
        self.restored = false;
    }

    /// Whether content lifts the target past a wall's cap: a queue the lift builds is read
    /// from its first feedback.
    pub fn lifting(&self) -> bool {
        self.cap_probing && self.wall_kbps.is_some()
    }

    /// Forget the wall and the mark: the path they were read on is not the one the stream
    /// meets now.
    pub fn forget_wall(&mut self) {
        if let Some(wall) = self.wall_kbps.take() {
            log::debug!("Congestion steer: the wall at {wall:.0} kbps forgotten");
            self.landed_until = 0.0;
            self.landed_cap = None;
            self.cap_probing = false;
            self.cap_fill_since = None;
        }
        self.mark_kbps = None;
        self.lift = None;
    }

    /// Where a stream at `current` kbps starts its climb to a ceiling raised to `ceiling`: at the
    /// ceiling where the path never queued and `room_kbps`, what it delivered bursts at, holds
    /// `RAISE_ROOM` of it, else at [`START_KBPS`], as a stream opens. A rate under the old ceiling
    /// is the path's reading rather than the ceiling's, and stays.
    pub fn raised_kbps(
        &self,
        current: f64,
        old_ceiling: f64,
        ceiling: f64,
        room_kbps: Option<f64>,
    ) -> f64 {
        if current.round() < old_ceiling.round() {
            return current;
        }
        if !self.met_queue && room_kbps.is_some_and(|room| room >= ceiling * Self::RAISE_ROOM) {
            return ceiling;
        }
        current.max(START_KBPS).min(ceiling)
    }

    /// Climb from here as a stream that has met no queue does, its ceiling raised from a rate the
    /// path was only asked that much of: what the steer read there is no reading of what the path
    /// carries past it.
    pub fn raise_ceiling(&mut self, now: f64) {
        self.forget_wall();
        self.swing = None;
        self.known_kbps = None;
        self.capacity_kbps = None;
        self.cruise_kbps = None;
        self.restore_kbps = None;
        self.landed_cap = None;
        self.landed_until = 0.0;
        self.hold_until = self.hold_until.min(now);
        self.drain_until = self.drain_until.min(now);
        self.strikes = 0;
        self.congested = false;
    }

    /// Whether trains read the path as widened since its last queue (`widen`).
    pub fn widened(&self) -> bool {
        self.widened
    }

    /// Take `kbps`, which trains of padding crossed the path at (`ws::trains`), for its capacity:
    /// the climb to it, and a still screen's padding, ask the path to sustain it.
    pub fn widen(&mut self, kbps: f64, now: f64) {
        self.forget_wall();
        self.known_kbps = None;
        self.landed_until = 0.0;
        self.landed_cap = None;
        self.cap_probing = false;
        self.cap_fill_since = None;
        self.probe_owed = false;
        self.capacity_kbps = Some(kbps);
        self.capacity_at = now;
        self.lost_past = false;
        self.narrow = Default::default();
        self.widened = true;
    }

    /// The target `current` (kbps) goes to as trains read the path as widened: as far as they show
    /// it to have at least (`TrainRun::WIDER`), short of the capacity they read and `ceiling`.
    pub fn step_to_reading(&self, current: f64, ceiling: f64) -> f64 {
        let step = current * crate::ws::trains::TrainRun::WIDER;
        step.min(self.capacity_kbps.unwrap_or(current))
            .min(ceiling)
            .max(current)
    }

    /// A train the path spread crossed it at `kbps`, with the target at `target_kbps`. Within a
    /// probe's step of the capacity or the target (`PROBE_STEP`), the path is as it was, and the
    /// capacity as good as read now: a still screen's padding past it, once the cut's own reading
    /// had aged, climbed to twice a path the trains had read as narrow a second before.
    pub fn read_narrow(&mut self, kbps: f64, target_kbps: f64, now: f64) {
        self.narrow = [(kbps, now), self.narrow[0]];
        if self
            .capacity_kbps
            .is_some_and(|capacity| kbps <= capacity.max(target_kbps) * Self::PROBE_STEP)
        {
            self.capacity_at = now;
        }
    }

    /// What trains read of the path in the last `within` seconds, in kbps: the higher of two, as
    /// what else crosses it only lowers one.
    fn narrow_kbps(&self, within: f64, now: f64) -> Option<f64> {
        let fresh = self
            .narrow
            .iter()
            .filter(|(kbps, at)| *kbps > 0.0 && now - at <= within);
        fresh.map(|(kbps, _)| *kbps).reduce(f64::max)
    }

    /// The most the climb goes to on a path trains read as narrow. A moving picture's encoder that
    /// sent two thirds of its target raised it past the path for want of a loss, and the next
    /// change of the screen, sent at the target, lost a third.
    fn narrow_limit(&self, filled: bool, now: f64) -> f64 {
        let (within, share) = if filled {
            (Self::READ_FILLED_S, 1.0)
        } else {
            (Self::READ_S, Self::NEAR)
        };
        self.narrow_kbps(within, now)
            .map_or(f64::INFINITY, |kbps| kbps * share)
    }

    /// Whether the capacity was measured under a queue the path or the pacer held: loss alone,
    /// on a path that never queued, measures none for the transport's repairs to be bound by.
    pub fn queued_capacity(&self) -> bool {
        self.capacity_kbps.is_some() && !self.lost_past
    }

    /// The most the wire may carry at `now`, in kbps, where the path loses what is sent past its
    /// rate instead of queueing it: a frame paced over that loses part of itself, is asked for
    /// again as a key frame, and that one loses more.
    pub fn pace_bound_kbps(&self, now: f64) -> Option<f64> {
        let read = self
            .narrow_kbps(Self::READ_S, now)
            .map(|kbps| kbps * Self::NEAR);
        let capacity = self
            .capacity_kbps
            .filter(|_| self.capacity_at > f64::NEG_INFINITY);
        [read, capacity]
            .into_iter()
            .flatten()
            .reduce(f64::max)
            .filter(|_| self.lost_past)
    }

    /// Have a still screen's padding ask past the capacity as once it is old (`FRESH_S`): the path
    /// may have widened, by trains that do not tell its rate (`ws::trains`).
    pub fn doubt_capacity(&mut self) {
        self.narrow = Default::default();
        self.probe_owed = false;
        self.capacity_at = f64::NEG_INFINITY;
    }

    /// Learn from a queue backoff the stream forced at `current` kbps while the path delivered
    /// `delivered_kbps`: a mark, a wall two marks agree on, a lift refused, or a cap the cut
    /// shows over the path.
    fn learn_wall(&mut self, current: f64, delivered_kbps: f64, ceiling: f64) {
        if delivered_kbps >= ceiling * Self::MARK_CEILING {
            return;
        }
        log::debug!(
            "Congestion steer: learn from {delivered_kbps:.0} kbps (mark {:?}, wall {:?})",
            self.mark_kbps,
            self.wall_kbps
        );
        if let Some(wall) = self.wall_kbps {
            if delivered_kbps < wall * (1.0 - Self::MARK_BAND) {
                self.wall_kbps = Some(delivered_kbps);
                self.landed_cap = Some(delivered_kbps * Self::WALL_CAP);
                return;
            }
            match self.lift {
                Some(lift) => {
                    self.refuse(lift.clear_kbps, delivered_kbps);
                }
                None => {
                    let cap = self.landed_cap.unwrap_or(wall * Self::WALL_CAP);
                    self.wall_kbps = Some(wall.min(delivered_kbps));
                    self.landed_cap = Some(cap.min(delivered_kbps * Self::WALL_CAP));
                }
            }
            return;
        }
        match self.mark_kbps {
            Some(mark)
                if current >= mark * Self::NEAR
                    && (mark - delivered_kbps).abs()
                        <= mark.max(delivered_kbps) * Self::MARK_BAND =>
            {
                let wall = mark.min(delivered_kbps);
                self.wall_kbps = Some(wall);
                self.mark_kbps = None;
                self.landed_cap = Some(wall * Self::WALL_CAP);
                self.landed_until = f64::INFINITY;
                self.cap_wait_s = Self::LIFT_WAIT_S;
                self.cap_fill_since = None;
            }
            _ => self.mark_kbps = Some(delivered_kbps),
        }
    }

    /// Refuse the lift: the path delivering `delivered_kbps` with the queue the lift built
    /// standing is the wall, unless that reads more than `MARK_BAND` under the one learned, and
    /// the cap is `LIFT_KEEP` of the lesser of the wall and `clear_kbps`, the rate before the
    /// delay rose. The new cap.
    fn refuse(&mut self, clear_kbps: f64, delivered_kbps: f64) -> f64 {
        log::debug!("Congestion steer: lift refused ({delivered_kbps:.0} kbps delivered)");
        let wall = self.wall_kbps.map_or(delivered_kbps, |wall| {
            if delivered_kbps >= wall * (1.0 - Self::MARK_BAND) {
                wall.min(delivered_kbps)
            } else {
                wall
            }
        });
        self.wall_kbps = Some(wall);
        let keep = clear_kbps.min(wall) * Self::LIFT_KEEP;
        self.landed_cap = Some(keep);
        self.lift = None;
        self.cap_probing = false;
        self.cap_fill_since = None;
        keep
    }

    /// One tick of a lift past the wall's cap `cap`, with the path's delay standing
    /// `standing_s`: the next target.
    fn lift(
        &mut self,
        current: f64,
        cap: f64,
        delivered: f64,
        standing_s: Option<f64>,
        dt: f64,
    ) -> f64 {
        // A capacity read under `MARK_BAND` of the wall since is a narrower path's, as a cut
        // delivering that is (`learn_wall`): growth is judged from it, not from the wider path's.
        if self.lift.is_none()
            && let (Some(wall), Some(capacity)) = (self.wall_kbps, self.capacity_kbps)
            && capacity < wall * (1.0 - Self::MARK_BAND)
        {
            log::debug!(
                "Congestion steer: a narrower path's capacity {capacity:.0} kbps is the wall"
            );
            self.wall_kbps = Some(capacity);
        }
        if self.lift.is_none() {
            log::debug!("Congestion steer: lift from {current:.0} kbps past the cap {cap:.0}");
        }
        let lift = self.lift.get_or_insert(Lift {
            reference_s: standing_s.unwrap_or(0.0),
            last_s: standing_s.unwrap_or(0.0),
            over_s: 0.0,
            rising_s: 0.0,
            clear_kbps: current,
            grew_s: 0.0,
            wall_kbps: self.wall_kbps.unwrap_or(cap),
        });
        let mut clear = true;
        if let Some(stood) = standing_s {
            let over = stood - lift.reference_s;
            let bar = Self::LIFT_OVER_S.max(lift.reference_s * Self::LIFT_OVER_SHARE);
            lift.over_s = if over > bar { lift.over_s + dt } else { 0.0 };
            lift.rising_s = if over > Self::LIFT_RISE_S && stood > lift.last_s + Self::LIFT_RISE_S {
                lift.rising_s + dt
            } else {
                0.0
            };
            lift.last_s = stood;
            clear = lift.over_s <= 0.0 && lift.rising_s <= 0.0;
            if clear {
                lift.clear_kbps = current;
            }
            if lift.over_s > 0.0 || lift.rising_s >= Self::LIFT_JUDGE_S - 1e-6 {
                let clear_kbps = lift.clear_kbps;
                return self.refuse(clear_kbps, delivered).min(current);
            }
        }
        let wall = self.wall_kbps.unwrap_or(cap);
        // A rise of a few milliseconds a tick is the frames' noise as often as a queue: a tick
        // that rose counts towards the growth but does not end its judgement, which the next
        // clear one does; a queue the probe builds rises again, and that refuses the lift.
        let grew = self
            .lift
            .is_some_and(|lift| delivered >= lift.wall_kbps * Self::WALL_GREW);
        let grew_s = match self.lift.as_mut() {
            Some(lift) => {
                lift.grew_s = if grew { lift.grew_s + dt } else { 0.0 };
                lift.grew_s
            }
            None => 0.0,
        };
        if clear && grew_s >= Self::LIFT_GROW_S - 1e-6 {
            log::debug!("Congestion steer: the path grew ({delivered:.0} kbps delivered)");
            self.forget_wall();
            self.capacity_kbps = None;
            return current * Self::STEP.powf(dt);
        }
        // A wall a few hundredths under the path reads as growth once the lift reaches the
        // path: the wall rises to what was delivered and the target to `LIFT_PROBE` of it, which
        // such a path shows in the delay before the growth's judgement is through.
        if grew {
            self.wall_kbps = Some(delivered);
            return current.max(delivered * Self::LIFT_PROBE);
        }
        let below = self
            .capacity_kbps
            .map_or(wall, |capacity| capacity.min(wall));
        // In whole kbps: the transports round the target, and a target a fraction under the
        // wall would stand there.
        if current + 1.0 < below {
            return (current * Self::STEP.powf(dt)).min(below);
        }
        // A tick as long as the growth's judgement goes past the wall to `LIFT_PROBE` of it at
        // once: a creep at `STEP_NEAR` would ask the path for no more than `WALL_GREW` of it, and
        // a path that grew would show it only by its noise.
        if dt >= Self::LIFT_GROW_S - 1e-6 {
            return current.max(wall * Self::LIFT_PROBE);
        }
        current * Self::STEP_NEAR.powf(dt)
    }

    fn queue_backoff(&mut self, current: f64, delivered_kbps: f64, queue_s: f64, now: f64) -> f64 {
        self.congested = true;
        self.widened = false;
        self.lost_past = false;
        if self.wall_kbps.is_none() {
            self.landed_until = 0.0;
        }
        self.cap_probing = false;
        if self.cap_fill_since.take().is_some() {
            log::debug!("Congestion steer: a queue backoff ends the cap's fill");
        }
        self.lift = None;
        if delivered_kbps <= 0.0 {
            self.cruise_kbps = None;
            self.hold_until = now + Self::HOLD_S;
            return current * Self::BACKOFF;
        }
        self.capacity_kbps = Some(delivered_kbps);
        self.capacity_at = now;
        self.known_kbps = self
            .known_kbps
            .filter(|(known, at)| *known > delivered_kbps && now - at <= Self::KNOWN_S)
            .or(Some((delivered_kbps, now)));
        let backlog = (queue_s - Self::BACKLOG_S).max(0.0);
        let fraction = Self::DRAIN_FLOOR.max(Self::HEADROOM - backlog / Self::DRAIN_S);
        self.drain_until = now + (queue_s / (1.0 - fraction)).min(Self::DRAIN_MAX_S);
        self.cruise_kbps = Some(delivered_kbps * Self::HEADROOM);
        self.hold_until = self.drain_until + Self::SETTLE_S;
        current.min(delivered_kbps * fraction)
    }
}

/// Padding that lets a still screen's stream test its path once congestion control has cut its
/// target under the configured rate.
///
/// A tick whose stream offered under [`CongestionSteer::APP_LIMITED`] of the target tests
/// nothing of the path, so the steer raises it no further than the capacity the path last
/// showed: a desktop that sits still after a real queue keeps the cut rate until its screen
/// moves. While the target stands under the ceiling, the steer's hold is over and the stream
/// itself fills less than `APP_LIMITED` of the target, the transport pads it to the target
/// ([`PathProbe::rate_bps`]), so the path carries, or queues, the rate the steer asks of it, and
/// the steer climbs or backs off as on a moving screen. A queue on a tick that followed padding
/// ends the probe, the path found: the next one waits `QUIET_S`, doubling to `QUIET_MAX_S`
/// while probes keep ending that way, and back to `QUIET_S` once a target reaches the ceiling.
/// A tick that measured no delay pads nothing, nor does the transport pad while its pacer
/// paces under the target: the padding would leave at the pace, so the probe starts once the
/// pace is over the target again. A capped CRF display is padded as a constant-rate one is,
/// under its own ceiling ([`peak_ceiling_kbps`]): a still screen's rate factor spends little of
/// its peak whatever it is, but the peak is what the next change of the screen is coded under,
/// and a change is over before a tick can read the path by it, so the path is read ahead of
/// it, by the padding.
#[derive(Clone, Debug)]
pub struct PathProbe {
    /// Whether the last tick asked for padding.
    pub padding: bool,
    quiet_until: f64,
    quiet_s: f64,
}

impl Default for PathProbe {
    fn default() -> Self {
        PathProbe {
            padding: false,
            quiet_until: 0.0,
            quiet_s: Self::QUIET_S,
        }
    }
}

impl PathProbe {
    pub const QUIET_S: f64 = 15.0;
    pub const QUIET_MAX_S: f64 = 240.0;

    /// The transport's probe met no queue as far as it went: nothing to wait out before the
    /// next, which a ceiling that rises asks for.
    pub fn carried(&mut self, now: f64) {
        self.padding = false;
        self.quiet_until = now;
        self.quiet_s = Self::QUIET_S;
    }

    /// The transport ended the probe on a queue it read apart from the tick: the next one
    /// waits as after a tick that read one.
    pub fn ended(&mut self, now: f64) {
        self.padding = false;
        self.quiet_until = now + self.quiet_s;
        self.quiet_s = (self.quiet_s * 2.0).min(Self::QUIET_MAX_S);
    }

    /// Whether the quiet the probe last waited out was its shortest, `QUIET_S`.
    pub fn after_shortest_quiet(&self) -> bool {
        self.quiet_s <= 2.0 * Self::QUIET_S
    }

    /// Whether a probe that met a queue still has its quiet to wait out at `now`.
    pub fn quiet(&self, now: f64) -> bool {
        now < self.quiet_until
    }

    /// The padding to send until the next tick, in bits per second.
    ///
    /// # Arguments
    ///
    /// * `target_kbps` - The target the steer just set.
    /// * `ceiling_kbps` - The configured target.
    /// * `content_bps` - What the stream itself sent over the tick, padding left out; `None`
    ///   unmeasured, which pads nothing.
    /// * `queue_s` - The queue the tick read, as [`SteerTick::queue_s`].
    /// * `held` - Whether the steer holds its target after a cut (its drain).
    /// * `now` - The tick's monotonic time.
    pub fn rate_bps(
        &mut self,
        target_kbps: f64,
        ceiling_kbps: f64,
        content_bps: Option<f64>,
        queue_s: Option<f64>,
        held: bool,
        now: f64,
    ) -> f64 {
        let padded = std::mem::take(&mut self.padding);
        if target_kbps >= ceiling_kbps {
            self.quiet_s = Self::QUIET_S;
            return 0.0;
        }
        if queue_s.is_some_and(|q| q > 0.0) {
            if padded {
                self.quiet_until = now + self.quiet_s;
                self.quiet_s = (self.quiet_s * 2.0).min(Self::QUIET_MAX_S);
            }
            return 0.0;
        }
        let Some(content_bps) = content_bps else {
            return 0.0;
        };
        if queue_s.is_none() || held || now < self.quiet_until {
            return 0.0;
        }
        let target_bps = target_kbps * 1_000.0;
        if content_bps >= target_bps * CongestionSteer::APP_LIMITED {
            return 0.0;
        }
        self.padding = true;
        target_bps - content_bps
    }
}

/// What one tick of a still-screen cleanup probe reads.
#[derive(Clone, Copy, Debug)]
pub struct LinkProbeTick {
    /// Sustained delivery over the tick's measurement span, in bits per second.
    pub measured_bps: Option<f64>,
    /// Whether the whole measurement span is valid for the supported-rate window.
    pub sample_in_history: bool,
    /// The queue standing on the path, as [`SteerTick::queue_s`].
    pub queue_s: Option<f64>,
    /// Whether the cleanup itself ran at the rate allowed for this tick.
    pub filled: bool,
    /// The tick's monotonic time.
    pub now: f64,
}

/// The rate (kbps) a display's still-screen cleanup may run at over its path, which pixelflux
/// is told (`update_link_rate`): `SHARE` of the least the path showed over its last `TICKS`
/// congestion ticks that measured it, `ceiling` over a path too fast to tell, and 0 before a
/// measurement or while one of no room stands among them. Where pacers drain the display,
/// the rate they take a cleanup at bounds it.
///
/// Once congestion has cut the display's target, [`LinkAllowance::probe_tick`] can instead
/// raise that supported rate as [`PathProbe`] does: a filled, queue-free tick multiplies it by
/// [`CongestionSteer::PROBE_STEP`] a second, never past the configured ceiling. A queue, or a
/// new lower supported reading, snaps it back to the window's minimum. A queue immediately
/// after a probe starts a quiet period, which doubles while successive probes end in queues.
///
/// While the display streams to more pages than the one whose path the allowance reads
/// ([`LinkAllowance::share`]), the encoder is told 0 and the cleanup keeps to the constant
/// rate: a shared viewer's path is unknown, and the rate is the bound the controller set for
/// every page. The allowance goes on reading the path, and the encoder is told it again once
/// the display streams to one page.
#[derive(Clone, Debug)]
pub struct LinkAllowance {
    rates: std::collections::VecDeque<f64>,
    pub kbps: Option<i64>,
    /// Whether the display streams to more pages than the one whose path is read, which holds
    /// the encoder at no link rate.
    shared: bool,
    probe_at: Option<f64>,
    probed: bool,
    quiet_until: f64,
    quiet_s: f64,
}

impl Default for LinkAllowance {
    fn default() -> Self {
        LinkAllowance {
            rates: std::collections::VecDeque::new(),
            kbps: None,
            shared: false,
            probe_at: None,
            probed: false,
            quiet_until: 0.0,
            quiet_s: PathProbe::QUIET_S,
        }
    }
}

impl LinkAllowance {
    pub const SHARE: f64 = 0.9;
    pub const TICKS: usize = 20;

    fn path_bps(&self, pace: Option<f64>) -> Option<f64> {
        let mut path = self.rates.iter().copied().reduce(f64::min);
        if let (Some(p), Some(pace)) = (path, pace)
            && p > 0.0
        {
            path = Some(p.min(pace));
        }
        path
    }

    fn rate_kbps(path: Option<f64>, ceiling: f64) -> i64 {
        match path {
            None => 0,
            Some(p) if p <= 0.0 => 0,
            Some(p) if p.is_infinite() => ceiling as i64,
            Some(p) => ((p * Self::SHARE / 1000.0).round() as i64).max(1),
        }
    }

    fn supported_kbps(&self, ceiling: f64, pace: Option<f64>) -> i64 {
        Self::rate_kbps(self.path_bps(pace), ceiling)
    }

    fn publish(&mut self, kbps: i64) -> Option<i64> {
        if Some(kbps) == self.kbps {
            return None;
        }
        self.kbps = Some(kbps);
        (!self.shared).then_some(kbps)
    }

    /// Whether the display streams to more pages than the one whose path the allowance reads;
    /// the rate for the encoder where that changed: 0 once shared, the allowance once not.
    pub fn share(&mut self, shared: bool) -> Option<i64> {
        if shared == self.shared {
            return None;
        }
        self.shared = shared;
        Some(self.told_kbps())
    }

    /// The rate the encoder holds the cleanup to: the allowance, or 0 while the display is
    /// shared.
    pub fn told_kbps(&self) -> i64 {
        if self.shared {
            0
        } else {
            self.kbps.unwrap_or(0)
        }
    }

    /// Fold in a tick's reading of the path (`None` where the tick measured none), within
    /// `pace` where pacers drain it; the allowance where it changed, for the encoder.
    pub fn note(&mut self, bps: Option<f64>, ceiling: f64, pace: Option<f64>) -> Option<i64> {
        if let Some(bps) = bps {
            self.rates.push_back(bps);
            while self.rates.len() > Self::TICKS {
                self.rates.pop_front();
            }
        }
        let kbps = self.supported_kbps(ceiling, pace);
        self.publish(kbps)
    }

    /// Probe the cleanup's allowance while congestion holds the display under its ceiling.
    ///
    /// `tick.measured_bps` is sustained delivery over the tick's measurement span, never a
    /// frame's bytes divided by its round trip. Add it to the supported-rate window only when
    /// `tick.sample_in_history` says the whole span is a valid path measurement; an app-limited
    /// or otherwise under-filled span with that flag false cannot lower the allowance. Only a
    /// measured zero or negative `tick.queue_s` is clean, and an unknown queue never grows the
    /// probe. `tick.filled` means the cleanup itself ran at the rate allowed for this tick, not
    /// that the producer emitted frames. `ceiling` is the ordinary configured video rate in
    /// kbps, and `pace` the optional pacer bound in bits per second. The allowance is returned
    /// where it changed.
    pub fn probe_tick(
        &mut self,
        tick: LinkProbeTick,
        ceiling: f64,
        pace: Option<f64>,
    ) -> Option<i64> {
        let LinkProbeTick {
            measured_bps,
            sample_in_history,
            queue_s,
            filled,
            now,
        } = tick;
        let dt = match self.probe_at {
            None => 1.0,
            Some(at) => (now - at).clamp(0.0, 2.0),
        };
        self.probe_at = Some(now);
        let previous = self.supported_kbps(ceiling, pace);
        if sample_in_history && let Some(bps) = measured_bps {
            self.rates.push_back(bps);
            while self.rates.len() > Self::TICKS {
                self.rates.pop_front();
            }
        }
        let supported = self.supported_kbps(ceiling, pace);
        let lower_support = supported < previous;
        let queued = queue_s.is_some_and(|q| q > 0.0);
        let was_probed = std::mem::take(&mut self.probed);
        let current = self.kbps.unwrap_or(0);
        let mut next = if current == 0 { supported } else { current };
        if queued || lower_support {
            next = supported;
            if queued && was_probed {
                self.quiet_until = now + self.quiet_s;
                self.quiet_s = (self.quiet_s * 2.0).min(PathProbe::QUIET_MAX_S);
            }
        } else if queue_s.is_some_and(|q| q <= 0.0) && filled && now >= self.quiet_until && next > 0
        {
            next = (next as f64 * CongestionSteer::PROBE_STEP.powf(dt)).round() as i64;
            if next < ceiling as i64 {
                self.probed = true;
            } else {
                self.quiet_s = PathProbe::QUIET_S;
            }
        }
        next = next.min(ceiling as i64);
        if let Some(pace) = pace {
            next = next.min(Self::rate_kbps(Some(pace), ceiling));
        }
        self.publish(next.max(0))
    }
}

/// Whether a display's steered rate has held long enough for its page to keep: a rate within
/// `HOLD_BAND` of where it settled for `HOLD_S` is returned once, and a move out of the band
/// starts over. The page sends it back when it next connects (`start_kbps`).
#[derive(Clone, Debug, Default)]
pub struct RateHold {
    kbps: Option<f64>,
    since: f64,
    told: bool,
}

impl RateHold {
    pub const HOLD_S: f64 = 10.0;
    pub const HOLD_BAND: f64 = 0.05;

    /// Fold in the rate in force at `now`; the rate to tell the page, or `None`.
    pub fn note(&mut self, kbps: f64, now: f64) -> Option<i64> {
        match self.kbps {
            Some(held) if (kbps - held).abs() <= Self::HOLD_BAND * held => {}
            _ => {
                self.kbps = Some(kbps);
                self.since = now;
                self.told = false;
                return None;
            }
        }
        if self.told || now - self.since < Self::HOLD_S {
            return None;
        }
        self.told = true;
        self.kbps.map(|k| k.round() as i64)
    }
}

/// The rate a steered stream starts at where its page remembered none, in kbps.
///
/// A stream that opens at a ceiling over what its path carries writes seconds of queue before
/// the first congestion tick reads one, and where no ping has crossed the path ahead of the
/// video (`ws::link`'s `seed_floor`), the round trips it learns its floor from have already
/// crossed that queue, so the queue reads as the path's own. 30 Mbit/s into a 5 Mbit/s path
/// held round trips at 3 s and more for the first seconds of every session. Starting here and
/// climbing at `CongestionSteer::START_STEP` reaches the default 8 Mbit/s target in a second
/// and a 30 Mbit/s one in three on a path that carries it, while a path of 4 Mbit/s or more
/// takes the start without a queue. A lower start costs a second more of climb per halving and
/// codes the session's first key frame at it.
pub const START_KBPS: f64 = 4000.0;

/// The ceiling of a capped CRF display's peak, in kbps: the rate at which the largest frame its
/// stream has sent (`largest_frame_bytes`) could leave on every one of its `fps` frames, from
/// [`START_KBPS`] up to the configured range's high end `hi_kbps`.
///
/// A peak is a burst allowance, the encoder's bucket of a few frames of it
/// (`pixelflux::encoders::CAPPED_VBV_FRAMES`), so the display needs no more of its path than
/// holds a run of the frames its content codes to, and its path is sounded no further: under
/// the range's high end the padding of a probe would climb to a gigabit a second where the
/// path carries it, and a tick's delivery read past a hop's burst allowance would lift the
/// peak as far. The largest frame grows as the peak does, a change coded under a binding peak
/// being cut to it, so a display whose changes outgrow its ceiling takes a few of them to
/// reach the one they need, each sounded before the peak follows.
pub fn peak_ceiling_kbps(largest_frame_bytes: u64, fps: f64, hi_kbps: f64) -> f64 {
    (largest_frame_bytes as f64 * 8.0 * fps.max(1.0) / 1_000.0)
        .max(START_KBPS)
        .min(hi_kbps)
}

/// The rate the page remembered (`ccStartKbps`), or `None` where it sent no positive number.
pub fn remembered_kbps(remembered: Option<&serde_json::Value>) -> Option<f64> {
    let kbps = match remembered? {
        serde_json::Value::Number(n) => n.as_f64()?,
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (kbps.is_finite() && kbps > 0.0).then_some(kbps)
}

/// The rate a steered stream starts at: the one its page remembered, else `START_KBPS`, within
/// the configured range and under the ceiling.
pub fn start_kbps(remembered: Option<&serde_json::Value>, lo_kbps: f64, ceiling_kbps: f64) -> f64 {
    remembered_kbps(remembered)
        .unwrap_or(START_KBPS)
        .min(ceiling_kbps)
        .max(lo_kbps)
}

/// Whether one page's connection is poor: the share of its display's frames that do not
/// reach it, judged over windows of `WINDOW_S` with a hysteresis so that it does not
/// flicker. A window at `POOR_SHARE`, or at `TWICE_SHARE` after one that was too, makes the
/// verdict poor, and one at `OK_SHARE` or under makes it good again. A window of fewer than
/// `MIN_FRAMES` frames (a still screen, a caret) is not judged, nor is the first, which a
/// joining page's wait for its key frame takes up.
#[derive(Clone, Debug)]
pub struct ConnectionVerdict {
    pub poor: bool,
    since: Option<f64>,
    frames: u64,
    missed: u64,
    judged: u64,
    share: f64,
    window_s: f64,
}

impl Default for ConnectionVerdict {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionVerdict {
    pub const WINDOW_S: f64 = 3.0;
    pub const POOR_SHARE: f64 = 0.30;
    pub const TWICE_SHARE: f64 = 0.15;
    pub const OK_SHARE: f64 = 0.05;
    pub const MIN_FRAMES: u64 = 15;

    pub fn new() -> Self {
        Self::with_window(Self::WINDOW_S)
    }

    /// A verdict judging windows of `window_s`, for the suites that shorten them.
    pub fn with_window(window_s: f64) -> Self {
        ConnectionVerdict {
            poor: false,
            since: None,
            frames: 0,
            missed: 0,
            judged: 0,
            share: 0.0,
            window_s,
        }
    }

    /// Take back a frame counted missed from the pacer's hand: its last packet left after all.
    pub fn take_back_missed(&mut self) {
        self.missed = self.missed.saturating_sub(1);
    }

    /// Count `frames` the display produced for the page and `missed` frames of those or
    /// earlier ones that will not reach it; the new verdict, or `None`.
    pub fn note(&mut self, frames: u64, missed: u64, now: f64) -> Option<bool> {
        let since = *self.since.get_or_insert(now);
        self.frames += frames;
        self.missed += missed;
        if now - since < self.window_s {
            return None;
        }
        let (frames, missed) = (self.frames, self.missed);
        self.since = Some(now);
        self.frames = 0;
        self.missed = 0;
        if frames < Self::MIN_FRAMES {
            return None;
        }
        let share = (missed as f64 / frames as f64).min(1.0);
        let previous = self.share;
        self.share = share;
        self.judged += 1;
        if self.judged == 1 {
            return None;
        }
        if !self.poor
            && (share >= Self::POOR_SHARE
                || (share >= Self::TWICE_SHARE && previous >= Self::TWICE_SHARE))
        {
            self.poor = true;
            return Some(true);
        }
        if self.poor && share <= Self::OK_SHARE {
            self.poor = false;
            return Some(false);
        }
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A tick from its numbers (`current`, `ceiling`, `floor`, `goodput_bps`, `loss`, `now`) and
    /// its measures (`queue_s`, `offered_bps`, `acked_offered_bps`, `capacity_bps`).
    pub(crate) fn tick_of(numbers: [f64; 6], measures: [Option<f64>; 4]) -> SteerTick {
        let [current, ceiling, floor, goodput_bps, loss, now] = numbers;
        let [queue_s, offered_bps, acked_offered_bps, capacity_bps] = measures;
        SteerTick {
            current,
            ceiling,
            floor,
            goodput_bps,
            loss,
            now,
            queue_s,
            offered_bps,
            acked_offered_bps,
            capacity_bps,
            probed: false,
            pacer_dropped: false,
            pace_bps: None,
            standing_s: None,
        }
    }

    const CEILING: f64 = 8000.0;
    const FLOOR: f64 = 100.0;
    const GOODPUT: f64 = 20_000_000.0;
    const DELIVERED: f64 = 5_000_000.0;

    fn tick(
        steer: &mut CongestionSteer,
        current: f64,
        goodput: f64,
        loss: f64,
        now: f64,
        queue: Option<f64>,
        offered: Option<f64>,
    ) -> f64 {
        steer.target(tick_of(
            [current, CEILING, FLOOR, goodput, loss, now],
            [queue, offered, None, None],
        ))
    }

    /// A raised ceiling is taken at once over a path that never queued and shows the room, and
    /// climbed to from the start rate anywhere else; a rate the path set stays.
    #[test]
    fn a_raised_ceiling_is_climbed_to_as_a_stream_opens() {
        let mut steer = CongestionSteer::default();
        let wide = Some(200_000.0);
        assert_eq!(steer.raised_kbps(8000.0, 8000.0, 50000.0, wide), 50000.0);
        assert_eq!(
            steer.raised_kbps(8000.0, 8000.0, 50000.0, Some(60_000.0)),
            8000.0,
            "bursts cross little faster than the ceiling"
        );
        assert_eq!(steer.raised_kbps(100.0, 100.0, 16000.0, None), START_KBPS);
        assert_eq!(steer.raised_kbps(100.0, 100.0, 2000.0, None), 2000.0);
        assert_eq!(
            steer.raised_kbps(3000.0, 8000.0, 16000.0, wide),
            3000.0,
            "the path's rate, not the old ceiling's"
        );
        // A queue over a 100 kbit/s path, then the ceiling raised.
        let ceiling =
            |steer: &mut CongestionSteer, now: f64, current: f64, queue: f64, bps: f64| {
                steer.target(tick_of(
                    [current, 16000.0, FLOOR, bps, 0.0, now],
                    [Some(queue), Some(current * 1_000.0), None, None],
                ))
            };
        ceiling(&mut steer, 10.0, 110.0, 0.4, 90_000.0);
        assert!(steer.met_queue && steer.holding(10.5));
        let start = steer.raised_kbps(100.0, 100.0, 16000.0, wide);
        assert_eq!(
            start, START_KBPS,
            "a path that queued is not taken at its bursts"
        );
        steer.raise_ceiling(10.5);
        assert_eq!(
            ceiling(&mut steer, 11.0, start, 0.0, 4_000_000.0),
            2.0 * START_KBPS,
            "climbs as at the start, past the old path's capacity, hold and drain"
        );
    }

    /// Once widened, a target climbs to what the trains read as to a capacity, and a still
    /// screen's padding goes.
    #[test]
    fn a_widened_path_ends_the_wait_on_the_capacity_a_cut_read() {
        let mut steer = CongestionSteer::default();
        let cut = tick(
            &mut steer,
            8000.0,
            1_000_000.0,
            0.0,
            10.0,
            Some(0.1),
            Some(8e6),
        );
        assert!(cut < 1000.0 && steer.holds_padding(950.0, 20.0));
        assert!(!steer.holding(20.0));
        assert_eq!(
            tick(&mut steer, cut, 0.6e6, 0.0, 19.0, Some(0.0), Some(0.6e6)),
            850.0,
            "the drain is over"
        );
        steer.widen(6000.0, 20.0);
        assert!(!steer.holds_padding(950.0, 20.0));
        let climbed = tick(
            &mut steer,
            950.0,
            700_000.0,
            0.0,
            21.0,
            Some(0.0),
            Some(0.7e6),
        );
        assert!(
            (climbed - 950.0 * CongestionSteer::START_STEP.powi(2)).abs() < 1.0,
            "at START_STEP, not STEP_NEAR: {climbed}"
        );
    }

    /// The first still-screen probe after a landing is skipped where it comes after the
    /// probe's shortest quiet, once; a cut owes none.
    #[test]
    fn the_probe_after_a_landing_is_skipped_after_the_shortest_quiet() {
        let mut probe = PathProbe::default();
        probe.ended(0.0);
        assert!(probe.after_shortest_quiet(), "a quiet of QUIET_S waited");
        let mut steer = CongestionSteer::default();
        steer.land(4000.0, 4100.0, 0.0);
        assert!(steer.skip_probe(probe.after_shortest_quiet()), "skipped");
        assert!(!steer.skip_probe(true), "once");
        probe.ended(PathProbe::QUIET_S);
        assert!(!probe.after_shortest_quiet(), "a longer quiet waited");
        steer.land(4000.0, 4100.0, 40.0);
        assert!(!steer.skip_probe(probe.after_shortest_quiet()), "runs");
        assert!(!steer.skip_probe(true), "and owes no other");
        let mut cut = CongestionSteer::default();
        tick(
            &mut cut,
            8000.0,
            4_000_000.0,
            0.0,
            0.0,
            Some(0.2),
            Some(8e6),
        );
        assert!(!cut.skip_probe(true), "a cut's reading owes none");
    }

    /// A capacity the transport read with a queue standing holds against a clean tick's
    /// over-read, and its cap holds the climb until content has filled it for the wait: then
    /// the content climbs past it, and not once the target stands at the ceiling. A landing
    /// that shows no growth doubles the wait.
    #[test]
    fn a_landed_capacity_caps_the_climb_until_content_probes_past_it() {
        let mut steer = CongestionSteer::default();
        steer.land(4000.0, 4100.0, 0.0);
        let mut current = 4000.0;
        let mut probing_from = None;
        for i in 1..=5 {
            // Delivery over-read by a burst allowance, the stream filling its target.
            let now = f64::from(i) * 0.5;
            current = tick(
                &mut steer,
                current,
                6_000_000.0,
                0.0,
                now,
                Some(0.0),
                Some(current * 1_000.0),
            );
        }
        assert!((current - 4100.0).abs() < 1.0, "held at the cap: {current}");
        assert_eq!(steer.capacity_kbps, Some(4000.0), "not forgotten");
        assert!(!steer.cap_probing);
        for i in 6..=80 {
            let now = f64::from(i) * 0.5;
            current = tick(
                &mut steer,
                current,
                4_000_000.0,
                0.0,
                now,
                Some(0.0),
                Some(current * 1_000.0),
            );
            if steer.cap_probing && probing_from.is_none() {
                probing_from = Some(now);
            }
        }
        assert!(
            probing_from.is_some_and(|at| (CongestionSteer::CAP_WAIT_S
                ..=CongestionSteer::CAP_WAIT_S + 1.0)
                .contains(&at)),
            "{probing_from:?}"
        );
        assert_eq!(current, CEILING, "content climbed past the cap");
        assert!(!steer.cap_probing, "nothing to probe for at the ceiling");

        // A light screen under the cap does not probe: the wait counts content that fills it.
        let mut steer = CongestionSteer::default();
        steer.land(4000.0, 4100.0, 0.0);
        let mut current = 4000.0;
        for i in 1..=40 {
            current = tick(
                &mut steer,
                current,
                300_000.0,
                0.0,
                f64::from(i) * 0.5,
                Some(0.0),
                Some(300_000.0),
            );
            assert!(!steer.cap_probing);
        }
        assert!(current <= 4100.0, "{current}");

        // The same reading again doubles the wait, up to its ceiling; a grown one resets it.
        let mut steer = CongestionSteer::default();
        steer.land(4000.0, 4100.0, 0.0);
        steer.land(4000.0, 4150.0, 10.0);
        assert_eq!(steer.cap_wait_s, 2.0 * CongestionSteer::CAP_WAIT_S);
        for at in 2..12 {
            steer.land(4000.0, 4100.0, f64::from(at) * 10.0);
        }
        assert_eq!(steer.cap_wait_s, CongestionSteer::CAP_WAIT_MAX_S);
        steer.land(6000.0, 6200.0, 200.0);
        assert_eq!(steer.cap_wait_s, CongestionSteer::CAP_WAIT_S);
    }

    /// A tick filling `current` over a path delivering `delivered` kbps whose delay stands
    /// `standing_s` over its own, the queue reading clean.
    fn filled(
        steer: &mut CongestionSteer,
        current: f64,
        delivered: f64,
        now: f64,
        standing_s: f64,
    ) -> f64 {
        steer.target(SteerTick {
            standing_s: Some(standing_s),
            ..tick_of(
                [current, CEILING, FLOOR, delivered * 1_000.0, 0.0, now],
                [Some(0.0), Some(current * 1_000.0), None, None],
            )
        })
    }

    /// A steer that met a wall at 4900 kbps twice: cut from 8000 (5000 delivered), climbed
    /// back past the first cut's delivery and cut again (4900 delivered), each time sending
    /// past what the path delivered; the time after.
    fn walled() -> (CongestionSteer, f64) {
        let mut steer = CongestionSteer::default();
        tick(
            &mut steer,
            8000.0,
            DELIVERED,
            0.0,
            0.0,
            Some(0.1),
            Some(8e6),
        );
        assert_eq!(steer.wall_kbps(), None, "one cut is a mark");
        tick(
            &mut steer,
            5200.0,
            4_900_000.0,
            0.0,
            5.0,
            Some(0.1),
            Some(5.2e6),
        );
        assert_eq!(steer.wall_kbps(), Some(4900.0), "two that agree are a wall");
        (steer, 5.0)
    }

    /// Cuts that read 5000 and then 2000 kbps hold the climb under half the greater, a cut after
    /// the hold holds it twice as long, and one long after is a run of its own.
    #[test]
    fn cuts_that_disagree_hold_the_climb_of_a_swinging_path() {
        let mut steer = CongestionSteer::default();
        let cut = |steer: &mut CongestionSteer, current: f64, kbps: f64, now: f64| {
            let sent = Some(current * 1_000.0);
            tick(steer, current, kbps * 1_000.0, 0.0, now, Some(0.1), sent)
        };
        cut(&mut steer, 8000.0, 5000.0, 0.0);
        assert_eq!(steer.swing_kbps(0.1), None, "one cut swings nothing");
        let mut current = cut(&mut steer, 7000.0, 2000.0, 10.0);
        let held = 2500.0 * CongestionSteer::WALL_CAP;
        assert_eq!(steer.swing_kbps(10.1), Some(held));
        let mut now = 10.0;
        while now < 12.5 {
            now += 0.5;
            current = filled(&mut steer, current, current, now, 0.0);
            assert!(current <= held, "held at {now}: {current}");
        }
        while now < 20.0 {
            now += 0.5;
            current = filled(&mut steer, current, current, now, 0.0);
        }
        assert!(current > held, "climbs again past the hold: {current}");
        cut(&mut steer, 7000.0, 4000.0, 20.5);
        assert!(steer.swing_kbps(26.0).is_some() && steer.swing_kbps(27.0).is_none());
        cut(&mut steer, 7000.0, 2000.0, 80.0);
        assert_eq!(steer.swing_kbps(80.1), None, "a run of its own");
    }

    /// A cut that agrees with the one before keeps the run, one beside another flow is none of the
    /// path's, and a raised ceiling ends the hold.
    #[test]
    fn a_run_of_cuts_lasts_from_its_last_one() {
        let cut = |steer: &mut CongestionSteer, kbps: f64, now: f64| {
            let sent = Some(7_500_000.0);
            tick(steer, 7500.0, kbps * 1_000.0, 0.0, now, Some(0.1), sent)
        };
        let mut steer = CongestionSteer::default();
        cut(&mut steer, 5000.0, 0.0);
        cut(&mut steer, 4900.0, 20.0);
        cut(&mut steer, 2000.0, 40.0);
        assert!(steer.swing_kbps(40.1).is_some(), "20 s after the last cut");
        steer.raise_ceiling(40.2);
        assert_eq!(steer.swing_kbps(40.3), None, "a new setting climbs");

        let mut steer = CongestionSteer::default();
        for (kbps, now) in [(5000.0, 0.0), (2000.0, 10.0)] {
            steer.share_path(true, kbps, now);
            cut(&mut steer, kbps, now);
        }
        assert_eq!(steer.swing_kbps(10.1), None, "another flow's queue");
    }

    /// A path that dipped once and then delivers 5000 kbps for good, cut every 10 s as a climb
    /// finds it, is held no more once the dip is `SWING_S` old.
    #[test]
    fn a_path_that_dipped_once_is_not_held_for_good() {
        let mut steer = CongestionSteer::default();
        let mut cut = |kbps: f64, now: f64| {
            let sent = Some(7_500_000.0);
            tick(
                &mut steer,
                7500.0,
                kbps * 1_000.0,
                0.0,
                now,
                Some(0.1),
                sent,
            );
            steer.swing_kbps(now + 0.1)
        };
        cut(5000.0, 0.0);
        assert!(cut(2000.0, 10.0).is_some());
        let held: Vec<bool> = (2..20)
            .map(|i| cut(5000.0, f64::from(i) * 10.0).is_some())
            .collect();
        assert!(held[3..].iter().all(|held| !held), "{held:?}");
    }

    /// A stall within a hold gives back the rate it cut, which the path carried.
    #[test]
    fn a_stall_within_a_hold_is_restored_past_it() {
        let mut steer = CongestionSteer::default();
        for (kbps, now) in [(5000.0, 0.0), (2000.0, 8.0), (5000.0, 16.0), (2000.0, 28.0)] {
            let sent = Some(7_500_000.0);
            tick(
                &mut steer,
                7500.0,
                kbps * 1_000.0,
                0.0,
                now,
                Some(0.1),
                sent,
            );
        }
        for i in 0..10 {
            filled(&mut steer, 6000.0, 6000.0, 31.0 + f64::from(i) * 0.5, 0.0);
        }
        let cut = tick(&mut steer, 6000.0, 200_000.0, 0.0, 36.2, Some(2.0), None);
        assert!(cut < 1000.0 && steer.swing_kbps(38.5).is_some(), "{cut}");
        let sent = Some(cut * 1_000.0);
        for now in [37.5, 38.5] {
            let back = tick(&mut steer, cut, cut * 1_000.0, 0.0, now, Some(0.0), sent);
            if now > 38.0 {
                assert!(steer.restored && back >= 5999.0, "{back}");
            }
        }
    }

    /// Two cuts the stream forced (sending past what the path delivered) that agree within
    /// `MARK_BAND`, the second after the climb came back to `NEAR` of the first's delivery,
    /// are a wall: the climb stops at `WALL_CAP` of it until content has filled that for
    /// `LIFT_WAIT_S`, then lifts. Two cuts of one congestion, the second through the first's
    /// drain, are no second reading, and a cut under a stream the path carried whole (a queue
    /// other traffic keeps) is none at all.
    #[test]
    fn two_cuts_the_stream_forced_that_agree_are_a_wall_the_climb_rides_under() {
        let (mut steer, mut now) = walled();
        let cap = 4900.0 * CongestionSteer::WALL_CAP;
        let mut current = 4165.0;
        let mut lifted_at = None;
        while now < 12.0 && lifted_at.is_none() {
            now += 0.5;
            current = filled(&mut steer, current, current, now, 0.0);
            if steer.lifting() {
                lifted_at = Some(now);
            } else {
                assert!(current <= cap + 1.0, "held at the cap at {now}: {current}");
            }
        }
        assert!(lifted_at.is_some(), "content lifts past the cap: {current}");

        let mut steer = CongestionSteer::default();
        tick(
            &mut steer,
            8000.0,
            DELIVERED,
            0.0,
            0.0,
            Some(0.1),
            Some(8e6),
        );
        tick(
            &mut steer,
            4250.0,
            4_800_000.0,
            0.0,
            1.0,
            Some(0.3),
            Some(4.25e6),
        );
        assert_eq!(
            steer.wall_kbps(),
            None,
            "a cut through the drain is no second reading"
        );

        let mut steer = CongestionSteer::default();
        tick(
            &mut steer,
            8000.0,
            DELIVERED,
            0.0,
            0.0,
            Some(0.1),
            Some(5e6),
        );
        tick(
            &mut steer,
            5200.0,
            5_100_000.0,
            0.0,
            5.0,
            Some(0.1),
            Some(5.1e6),
        );
        assert_eq!(
            steer.wall_kbps(),
            None,
            "a stream the path carried whole forced nothing"
        );
    }

    /// Past the cap a lift returns to the wall at `STEP` and climbs on at `STEP_NEAR`, judged
    /// on the delay it started at, held there: delay that rose `LIFT_RISE_S` a tick through
    /// `LIFT_JUDGE_S` refuses it, the wall becoming what the path delivered under the queue the
    /// lift built and the target and cap `LIFT_KEEP` of that or of the rate before the delay
    /// rose, the lesser; delay that stood where the lift began refuses nothing.
    #[test]
    fn a_lift_past_the_wall_is_refused_by_a_delay_rising_from_where_it_began() {
        let (mut steer, mut now) = walled();
        let mut current = 4165.0;
        while !steer.lifting() {
            now += 0.5;
            current = filled(&mut steer, current, current, now, 0.010);
            assert!(now < 20.0);
        }
        while current < 4900.0 {
            now += 0.5;
            current = filled(&mut steer, current, current, now, 0.010);
        }
        assert!(
            (current - 4900.0).abs() < 1.0,
            "back to the wall at STEP: {current}"
        );
        now += 0.5;
        let before = filled(&mut steer, current, 4850.0, now, 0.011);
        assert!(
            (before - 4900.0 * CongestionSteer::STEP_NEAR.sqrt()).abs() < 1.0,
            "{before}"
        );
        now += 0.5;
        let up = filled(&mut steer, before, 4850.0, now, 0.016);
        assert!(up > before, "one rise refuses nothing: {up}");
        now += 0.5;
        let back = filled(&mut steer, up, 4850.0, now, 0.021);
        assert_eq!(steer.wall_kbps(), Some(4850.0));
        assert!(
            (back - 4850.0 * CongestionSteer::LIFT_KEEP).abs() < 1.0,
            "{before} {up} {back}"
        );
        assert!(!steer.lifting());
    }

    /// A lift whose path delivers `WALL_GREW` of the wall through `LIFT_GROW_S` on ticks that
    /// read the delay where it began shows the path grown: the first raises the wall to its
    /// delivery, the judgement through forgets it and the climb runs on at `STEP`.
    #[test]
    fn a_lift_the_path_carries_past_the_wall_forgets_it() {
        let (mut steer, mut now) = walled();
        let mut current = 4165.0;
        while steer.wall_kbps().is_some() {
            now += 0.5;
            current = filled(&mut steer, current, current, now, 0.002);
            assert!(now < 30.0, "{current}");
        }
        assert!(current >= 4900.0 * CongestionSteer::WALL_GREW, "{current}");
        let next = filled(&mut steer, current, current, now + 0.5, 0.002);
        let step = (current * CongestionSteer::STEP.sqrt()).min(CEILING);
        assert!((next - step).abs() < 1.0, "{current} {next}");
    }

    /// Growth is judged on delivery through `LIFT_GROW_S`, ended by a tick the delay did not
    /// rise on: delay that rises a tick and falls back, as the frames' noise does, holds no grown
    /// path under the wall, and a path that carries the wall only a few hundredths over shows the
    /// probe in a delay that rises on, which refuses the lift. The model reads the delay of the
    /// queue halfway through each tick.
    #[test]
    fn a_lift_judges_growth_past_the_noise_and_refuses_a_probe_the_path_queues() {
        let (mut steer, mut now) = walled();
        let mut current = 4165.0;
        let mut noisy = false;
        while steer.wall_kbps().is_some() {
            now += 0.5;
            noisy = !noisy;
            let stood = if noisy { 0.008 } else { 0.002 };
            current = filled(&mut steer, current, current, now, stood);
            assert!(now < 12.0, "held under the wall: {current}");
        }

        let (mut steer, mut now) = walled();
        let path = 4900.0 * 1.07;
        let (mut current, mut queue_s) = (4165.0_f64, 0.0_f64);
        let mut refused = false;
        for _ in 0..60 {
            now += 0.5;
            let grown = (queue_s + (current - path) / path * 0.5).max(0.0);
            let stood = (queue_s + grown) / 2.0;
            queue_s = grown;
            let lifting = steer.lifting();
            current = filled(&mut steer, current, current.min(path), now, stood);
            refused |= lifting && !steer.lifting() && current < path;
            assert!(steer.wall_kbps().is_some(), "{now}: {current}");
            assert!(current < path * 1.2, "{now}: {current}");
        }
        assert!(refused);
    }

    /// A path that narrowed under a wall without a cut the stream forced (its capacity read
    /// under `MARK_BAND` of the wall) has its lifts judged from that capacity: once it widens
    /// again the growth shows within seconds, not after a creep back to the old wall.
    #[test]
    fn a_lift_after_the_path_narrowed_judges_growth_from_the_narrower_path() {
        let (mut steer, mut now) = walled();
        now += 5.0;
        let mut current = tick(
            &mut steer,
            3500.0,
            2_000_000.0,
            0.0,
            now,
            Some(0.1),
            Some(2e6),
        );
        assert_eq!(steer.wall_kbps(), Some(4900.0), "a cut it did not force");
        let since = now;
        while steer.wall_kbps().is_some() {
            now += 0.5;
            current = filled(&mut steer, current, current, now, 0.002);
            assert!(
                now - since < 6.0,
                "{now}: {current} {:?}",
                steer.wall_kbps()
            );
        }
    }

    /// While another flow's queue raises the path's delay the steer holds no wall; after it the
    /// climb runs free of the wall and of the capacity read beside the other flow until the
    /// stream delivers `WALL_CAP` of what it carried before, or `SHARED_BACK_S` passes on a path
    /// left narrower.
    #[test]
    fn a_path_another_flow_shares_holds_no_wall_until_the_stream_carries_its_rate_again() {
        let (mut steer, mut now) = walled();
        steer.share_path(true, 1000.0, now);
        assert_eq!(steer.wall_kbps(), None);
        for back in [false, true] {
            let (mut fresh, at) = walled();
            fresh.share_path(true, 1000.0, at);
            fresh.share_path(false, 2000.0, at + 1.0);
            let after = if back { 4900.0 } else { 2000.0 };
            fresh.share_path(false, after, at + 2.0);
            assert_eq!(fresh.shared.is_none(), back, "{after}");
        }
        now += 1.0;
        steer.capacity_kbps = Some(2000.0);
        steer.share_path(false, 2000.0, now);
        assert!(steer.shared.is_some() && steer.capacity_kbps.is_none());
        steer.share_path(false, 2000.0, now + CongestionSteer::SHARED_BACK_S);
        assert!(steer.shared.is_none());
    }

    /// A cut the stream forced under a wall, its queue short, drains through the cap rather
    /// than down to `HEADROOM`; one at the cap lowers the cap to `WALL_CAP` of what it
    /// delivered; one delivering under the cap is cut as any; one under `MARK_BAND` of the wall is a narrower path, whose
    /// delivery is the wall. A cut over a queue other traffic keeps leaves the wall alone, and
    /// a landing and a forgotten path end it.
    #[test]
    fn a_wall_outlasts_the_cuts_it_explains() {
        let (mut steer, now) = walled();
        let cut = tick(
            &mut steer,
            4410.0,
            4_800_000.0,
            0.0,
            now + 5.0,
            Some(0.1),
            Some(4.9e6),
        );
        assert!(
            (cut - 4800.0 * CongestionSteer::WALL_CAP).abs() < 1.0,
            "drains through the cap, lowered to what the cut delivered: {cut}"
        );
        assert_eq!(steer.wall_kbps(), Some(4800.0));
        let (mut steer, now) = walled();
        let cut = tick(
            &mut steer,
            4410.0,
            4_200_000.0,
            0.0,
            now + 5.0,
            Some(0.1),
            Some(4.41e6),
        );
        assert!(
            (cut - 4200.0 * CongestionSteer::HEADROOM).abs() < 1.0,
            "one delivering under the cap is the path's narrowing, cut as any: {cut}"
        );
        let (mut steer, now) = walled();
        tick(
            &mut steer,
            4410.0,
            2_000_000.0,
            0.0,
            now + 5.0,
            Some(0.1),
            Some(4.41e6),
        );
        assert_eq!(steer.wall_kbps(), Some(2000.0), "a narrower path");
        let (mut steer, now) = walled();
        let cut = tick(
            &mut steer,
            4410.0,
            4_410_000.0,
            0.0,
            now + 5.0,
            Some(0.1),
            Some(4.41e6),
        );
        assert!(cut < 4000.0, "other traffic's queue cuts as before: {cut}");
        assert_eq!(steer.wall_kbps(), Some(4900.0), "and leaves the wall");
        let (mut steer, now) = walled();
        steer.land(3000.0, 3100.0, now + 1.0);
        assert_eq!(steer.wall_kbps(), None);
        let (mut steer, _) = walled();
        steer.forget_wall();
        assert_eq!(steer.wall_kbps(), None);
    }

    /// A queue backoff ends a landing: the capacity is the tick's again, and a clean tick's
    /// delivery lifts the target as before.
    #[test]
    fn a_queue_backoff_ends_a_landing() {
        let mut steer = CongestionSteer::default();
        steer.land(4000.0, 4100.0, 0.0);
        let cut = tick(
            &mut steer,
            4000.0,
            3_000_000.0,
            0.0,
            0.5,
            Some(0.2),
            Some(4_000_000.0),
        );
        assert!(cut < 4000.0, "{cut}");
        assert_eq!(steer.capacity_kbps, Some(3000.0));
        assert!(!steer.cap_probing);
    }

    /// The stream is held to its target through the climb from its start, let go once a clean
    /// tick sees the path carry it at its ceiling or over what it offered, and held again for good
    /// from the first standing queue: loss does not let it go, nor end it.
    #[test]
    fn a_stream_is_held_until_its_path_carries_it_and_once_it_queues() {
        let mut steer = CongestionSteer::default();
        assert!(steer.holds_to_target());
        tick(
            &mut steer,
            4000.0,
            GOODPUT,
            0.0,
            0.0,
            Some(0.0),
            Some(4_000_000.0),
        );
        assert!(steer.holds_to_target(), "a filled climb under the ceiling");
        tick(
            &mut steer,
            8000.0,
            GOODPUT,
            0.2,
            1.0,
            Some(0.0),
            Some(8_000_000.0),
        );
        assert!(steer.holds_to_target(), "a lossy tick at the ceiling");
        tick(
            &mut steer,
            8000.0,
            GOODPUT,
            0.0,
            2.0,
            Some(0.0),
            Some(8_000_000.0),
        );
        assert!(!steer.holds_to_target(), "a clean tick at the ceiling");
        tick(&mut steer, 5600.0, DELIVERED, 0.0, 4.0, Some(0.1), None);
        assert!(steer.met_queue && steer.holds_to_target());
        for t in 5..40 {
            tick(
                &mut steer,
                8000.0,
                GOODPUT,
                0.0,
                f64::from(t),
                Some(0.0),
                None,
            );
        }
        assert!(
            steer.holds_to_target(),
            "a path that queued once is kept as one"
        );

        let mut steer = CongestionSteer::default();
        tick(
            &mut steer,
            4000.0,
            GOODPUT,
            0.0,
            0.0,
            None,
            Some(1_000_000.0),
        );
        assert!(steer.holds_to_target(), "an unmeasured queue");
        tick(
            &mut steer,
            4000.0,
            GOODPUT,
            0.0,
            1.0,
            Some(0.0),
            Some(1_000_000.0),
        );
        assert!(
            !steer.holds_to_target(),
            "a clean tick that offered under the target"
        );
    }

    #[test]
    fn loss_backs_off_on_the_second_lossy_tick() {
        let mut steer = CongestionSteer::default();
        assert_eq!(
            tick(&mut steer, 8000.0, GOODPUT, 0.2, 0.0, None, None),
            8000.0
        );
        assert_eq!(
            tick(&mut steer, 8000.0, GOODPUT, 0.2, 1.0, None, None),
            5600.0
        );
        assert_eq!(
            tick(&mut steer, 5600.0, GOODPUT, 0.0, 2.0, None, None),
            5600.0
        );
        let got = tick(
            &mut steer,
            5600.0,
            5_000_000.0,
            0.0,
            3.0,
            None,
            Some(5_600_000.0),
        );
        assert_eq!(
            got.round(),
            8000.0,
            "past the hold the climb is STEP a second, to the ceiling"
        );

        let mut steer = CongestionSteer::default();
        tick(&mut steer, 8000.0, GOODPUT, 0.2, 0.0, None, None);
        tick(&mut steer, 8000.0, GOODPUT, 0.0, 1.0, None, None);
        assert_eq!(
            tick(&mut steer, 8000.0, GOODPUT, 0.2, 2.0, None, None),
            8000.0,
            "a clean tick clears the strike"
        );

        let mut steer = CongestionSteer::default();
        assert_eq!(
            tick(&mut steer, 4000.0, 10_000_000.0, 0.0, 0.0, None, None),
            8000.0,
            "goodput lifts above the step"
        );
        assert_eq!(
            tick(
                &mut steer,
                1000.0,
                500_000.0,
                0.0,
                1.0,
                None,
                Some(1_000_000.0)
            ),
            2000.0,
            "a stream no congestion has met climbs START_STEP"
        );
        assert_eq!(
            tick(&mut steer, 7500.0, GOODPUT, 0.0, 2.0, None, None),
            8000.0,
            "a raise stops at the ceiling"
        );
        tick(&mut steer, 120.0, GOODPUT, 0.2, 3.0, None, None);
        assert_eq!(
            tick(&mut steer, 120.0, GOODPUT, 0.2, 4.0, None, None),
            100.0,
            "a backoff stops at the floor"
        );
    }

    /// An ordinary queue backs the target off once to `HEADROOM` of what the path delivered and
    /// holds it while that headroom drains the queue; the climb then returns to the capacity at
    /// `STEP` and probes past it at `STEP_NEAR`. Only a backlog past `BACKLOG_S` dips deeper, at
    /// most to `DRAIN_FLOOR` and for at most `DRAIN_MAX_S`.
    #[test]
    fn a_standing_queue_backs_off_then_settles() {
        let mut steer = CongestionSteer::default();
        assert_eq!(
            tick(&mut steer, 8000.0, DELIVERED, 0.0, 0.0, Some(0.0), None),
            8000.0
        );
        assert_eq!(
            tick(&mut steer, 8000.0, DELIVERED, 0.0, 0.5, Some(0.1), None).round(),
            4250.0,
            "one backoff to the headroom, no dip"
        );
        assert_eq!(
            tick(&mut steer, 4250.0, DELIVERED, 0.0, 0.7, Some(0.15), None),
            4250.0,
            "the draining queue cuts nothing more"
        );
        assert_eq!(
            tick(&mut steer, 4250.0, 3_750_000.0, 0.0, 1.0, Some(0.0), None).round(),
            4250.0
        );
        assert_eq!(
            tick(&mut steer, 4250.0, DELIVERED, 0.0, 1.2, Some(0.0), None).round(),
            4250.0
        );
        assert_eq!(
            tick(&mut steer, 4250.0, 3_600_000.0, 0.0, 2.2, Some(0.0), None).round(),
            5000.0,
            "back to the capacity at STEP, no further"
        );
        let got = tick(
            &mut steer,
            4900.0,
            4_600_000.0,
            0.0,
            3.2,
            Some(0.0),
            Some(4_900_000.0),
        );
        assert_eq!(
            got.round(),
            (4900.0_f64 * 1.05).round(),
            "within NEAR of the capacity the climb probes"
        );
        let got = tick(
            &mut steer,
            6000.0,
            4_600_000.0,
            0.0,
            4.2,
            Some(0.0),
            Some(6_000_000.0),
        );
        assert_eq!(got.round(), (6000.0_f64 * 1.05).round());

        let mut steer = CongestionSteer::default();
        assert_eq!(
            tick(&mut steer, 8000.0, DELIVERED, 0.0, 0.0, Some(1.5), None).round(),
            2500.0,
            "a backlog dips to the drain floor"
        );
        assert_eq!(
            tick(&mut steer, 2500.0, DELIVERED, 0.0, 1.9, Some(0.9), None),
            2500.0
        );
        assert_eq!(
            tick(&mut steer, 2500.0, DELIVERED, 0.0, 2.1, Some(0.0), None).round(),
            4250.0,
            "back to the headroom once DRAIN_MAX_S has passed"
        );

        let mut steer = CongestionSteer::default();
        tick(&mut steer, 8000.0, DELIVERED, 0.0, 0.0, Some(0.1), None);
        tick(&mut steer, 4250.0, DELIVERED, 0.0, 0.5, Some(0.0), None);
        assert_eq!(
            tick(&mut steer, 4250.0, 4_000_000.0, 0.0, 1.3, Some(0.1), None).round(),
            3400.0,
            "a queue past the hold backs off from what the path delivers now"
        );

        let mut steer = CongestionSteer::default();
        tick(&mut steer, 4000.0, 2_000_000.0, 0.0, 0.0, Some(0.1), None);
        assert_eq!(
            tick(&mut steer, 1500.0, 0.0, 0.0, 1.0, Some(0.0), None).round(),
            1700.0
        );
        assert_eq!(
            tick(&mut steer, 1000.0, 0.0, 0.0, 2.0, Some(0.0), None).round(),
            1500.0
        );
        let got = tick(&mut steer, 1900.0, 1_900_000.0, 0.0, 2.5, Some(0.0), None);
        assert_eq!(
            got.round(),
            (1900.0_f64 * 1.05_f64.powf(0.5)).round(),
            "within NEAR of the capacity the climb probes"
        );
        let got = tick(
            &mut steer,
            2300.0,
            2_300_000.0,
            0.0,
            3.5,
            Some(0.0),
            Some(2_300_000.0),
        );
        assert!(
            steer.capacity_kbps.is_none() && got.round() == (2300.0_f64 * 1.5).round(),
            "a path delivering past the capacity forgets it: {got}"
        );

        let mut steer = CongestionSteer::default();
        assert_eq!(
            tick(&mut steer, 8000.0, 0.0, 0.0, 0.0, Some(0.04), None),
            5600.0
        );
        assert_eq!(
            tick(&mut steer, 5600.0, 0.0, 0.0, 1.9, Some(0.0), None),
            5600.0
        );
        assert_eq!(
            tick(&mut steer, 200.0, 150_000.0, 0.0, 10.0, Some(0.5), None),
            100.0
        );
    }

    #[test]
    fn a_trickle_cuts_nothing_and_raises_no_further_than_the_capacity() {
        let mut steer = CongestionSteer::default();
        assert_eq!(
            tick(
                &mut steer,
                8000.0,
                24_000.0,
                0.0,
                0.0,
                Some(0.03),
                Some(24_000.0)
            ),
            8000.0
        );
        assert_eq!(
            tick(
                &mut steer,
                8000.0,
                DELIVERED,
                0.0,
                1.0,
                Some(0.1),
                Some(7_600_000.0)
            )
            .round(),
            4250.0
        );
        let mut steer = CongestionSteer::default();
        assert!(
            tick(
                &mut steer,
                8000.0,
                733_000.0,
                0.25,
                0.0,
                Some(0.48),
                Some(1_083_000.0)
            ) < 733.0
        );
        let mut steer = CongestionSteer::default();
        let got = steer.target(tick_of(
            [8000.0, CEILING, FLOOR, 217_000.0, 0.0, 0.0],
            [Some(0.15), Some(1_558_000.0), Some(217_000.0), None],
        ));
        assert_eq!(
            got, 8000.0,
            "the acked frames delivered what the stream sent of them"
        );
        let mut steer = CongestionSteer::default();
        let got = steer.target(tick_of(
            [8000.0, CEILING, FLOOR, 733_000.0, 0.25, 0.0],
            [Some(0.48), Some(1_083_000.0), Some(1_083_000.0), None],
        ));
        assert!(got < 733.0);
        let mut steer = CongestionSteer::default();
        let got = steer.target(tick_of(
            [8000.0, CEILING, FLOOR, 217_000.0, 0.0, 0.0],
            [Some(0.15), None, Some(217_000.0), None],
        ));
        assert!(
            got < 8000.0,
            "a tick the gate held backs off whatever its acked frames sent"
        );

        let (top, bottom, trickle) = (16000.0, 1000.0, 300_000.0);
        let mut steer = CongestionSteer::default();
        let mut cur = steer.target(tick_of(
            [top, top, bottom, DELIVERED, 0.0, 0.0],
            [Some(0.3), Some(9_000_000.0), None, None],
        ));
        for t in 1..41 {
            cur = steer.target(tick_of(
                [cur, top, bottom, trickle, 0.0, f64::from(t)],
                [Some(0.0), Some(trickle), None, None],
            ));
        }
        assert_eq!(cur.round(), 5000.0);
        let got = steer.target(tick_of(
            [cur, top, bottom, 4_800_000.0, 0.0, 41.0],
            [Some(0.0), Some(5_000_000.0), None, None],
        ));
        assert_eq!(got.round(), (5000.0_f64 * 1.05).round());
        let got = steer.target(tick_of(
            [got, top, bottom, trickle, 0.0, 42.0],
            [Some(0.0), Some(trickle), None, None],
        ));
        assert_eq!(got.round(), (5000.0_f64 * 1.05).round());
        let got = steer.target(tick_of(
            [got, top, bottom, 6_000_000.0, 0.0, 43.0],
            [Some(0.0), Some(6_000_000.0), None, None],
        ));
        assert!(steer.capacity_kbps.is_none() && got.round() == (5000.0_f64 * 1.05 * 1.5).round());

        let mut steer = CongestionSteer::default();
        assert_eq!(
            steer.target(tick_of(
                [5000.0, top, bottom, trickle, 0.0, 0.0],
                [Some(0.0), Some(trickle), None, None]
            )),
            5000.0
        );
        assert_eq!(
            steer
                .target(tick_of(
                    [5000.0, top, bottom, 4_800_000.0, 0.0, 1.0],
                    [Some(0.0), Some(4_900_000.0), None, None]
                ))
                .round(),
            10000.0,
            "a stream no congestion has met climbs START_STEP once it fills"
        );
        let mut steer = CongestionSteer::default();
        steer.target(tick_of(
            [top, top, bottom, 4_000_000.0, 0.2, 0.0],
            [None, Some(4_000_000.0), None, None],
        ));
        let mut cur = steer.target(tick_of(
            [top, top, bottom, 4_000_000.0, 0.2, 1.0],
            [None, Some(4_000_000.0), None, None],
        ));
        for t in 2..20 {
            cur = steer.target(tick_of(
                [cur, top, bottom, trickle, 0.0, f64::from(t)],
                [None, Some(trickle), None, None],
            ));
        }
        assert_eq!(cur.round(), 11200.0);
        let mut steer = CongestionSteer::default();
        let mut cur = steer.target(tick_of(
            [8000.0, top, bottom, 3_000_000.0, 0.0, 0.0],
            [Some(0.3), Some(6_000_000.0), None, None],
        ));
        for t in 1..12 {
            cur = steer.target(tick_of(
                [cur, top, bottom, trickle, 0.0, f64::from(t)],
                [Some(0.0), None, None, None],
            ));
        }
        assert_eq!(
            cur.round(),
            3000.0,
            "ticks that measured no offer stop at the capacity"
        );
        let mut steer = CongestionSteer::default();
        assert_eq!(
            steer.target(tick_of(
                [5000.0, top, bottom, trickle, 0.0, 0.0],
                [Some(0.0), None, None, None]
            )),
            5000.0
        );
    }

    /// A clean tick that filled its target raises it. One the pacer dropped video in stops at
    /// the capacity the path showed, or where it stands with none known, as a trickle does.
    #[test]
    fn a_tick_the_pacer_dropped_video_in_raises_no_further_than_the_capacity() {
        let clean = |steer: &mut CongestionSteer, current: f64, now: f64, pacer_dropped: bool| {
            steer.target(SteerTick {
                pacer_dropped,
                ..tick_of(
                    [current, CEILING, FLOOR, 4_000_000.0, 0.0, now],
                    [Some(0.0), Some(5_000_000.0), None, None],
                )
            })
        };
        let cases = [(false, 5250.0, 8000.0), (true, 5000.0, 5000.0)];
        for (pacer_dropped, at_capacity, uncut) in cases {
            // A queue cuts the target to the headroom under the 5000 kbps the path delivered.
            let mut steer = CongestionSteer::default();
            let cut = tick(
                &mut steer,
                8000.0,
                DELIVERED,
                0.0,
                0.0,
                Some(0.1),
                Some(7_600_000.0),
            );
            assert_eq!(cut.round(), 4250.0);
            let cruise = clean(&mut steer, cut, 5.0, pacer_dropped);
            assert_eq!(cruise.round(), 4250.0, "the drain's end");
            let risen = clean(&mut steer, cruise, 6.0, pacer_dropped);
            assert_eq!(risen.round(), 5000.0, "up to the capacity either way");
            let next = clean(&mut steer, risen, 7.0, pacer_dropped);
            assert_eq!(next.round(), at_capacity, "pacer_dropped {pacer_dropped}");

            let mut steer = CongestionSteer::default();
            let first = clean(&mut steer, 5000.0, 0.0, pacer_dropped);
            assert_eq!(first.round(), uncut, "pacer_dropped {pacer_dropped}");
        }
    }

    /// A path that loses what comes past its rate is read by what it delivered meanwhile, and the
    /// pace is bound to that; a link that loses a fifth at random is backed off as before.
    #[test]
    fn a_cut_on_heavy_loss_reads_what_the_path_delivered() {
        let lossy = |steer: &mut CongestionSteer, current: f64, now: f64, loss: f64| {
            steer.target(tick_of(
                [current, 40_000.0, FLOOR, 18_100_000.0, loss, now],
                [Some(0.0), Some(18_100_000.0 / (1.0 - loss)), None, None],
            ))
        };
        let mut steer = CongestionSteer::default();
        assert_eq!(lossy(&mut steer, 22_500.0, 1.0, 0.36), 22_500.0);
        let cut = lossy(&mut steer, 22_500.0, 2.0, 0.36);
        assert_eq!(cut.round(), 18_100.0 * CongestionSteer::HEADROOM);
        assert_eq!(steer.pace_bound_kbps(7.0), Some(18_100.0));
        assert!(!steer.queued_capacity(), "repairs stay unbound");
        assert!(steer.holds_padding(18_100.0, 30.0));
        // Losing on at a target the path should carry, it backs off as before.
        let again = [6.0, 7.0].map(|now| lossy(&mut steer, cut, now, 0.36));
        assert_eq!(again[1].round(), (cut * CongestionSteer::BACKOFF).round());
        steer.widen(80_000.0, 8.0);
        assert_eq!(steer.pace_bound_kbps(7.0), None);
        assert_eq!(steer.step_to_reading(15_000.0, 40_000.0), 40_000.0);
        assert_eq!(steer.step_to_reading(10_000.0, 40_000.0), 30_000.0);

        let mut steer = CongestionSteer::default();
        lossy(&mut steer, 22_500.0, 1.0, 0.15);
        let cut = lossy(&mut steer, 22_500.0, 2.0, 0.15);
        assert_eq!(cut.round(), (22_500.0 * CongestionSteer::BACKOFF).round());
        assert_eq!(steer.pace_bound_kbps(7.0), None);
    }

    /// What a train read of the path limits the climb of a stream that sends less than its target,
    /// and one that fills it for a moment; once a train finds the path wider nothing does.
    #[test]
    fn a_narrow_reading_limits_the_climb() {
        let clean = |steer: &mut CongestionSteer, current: f64, now: f64, share: f64| {
            let sent = current * 1_000.0 * share;
            steer.target(tick_of(
                [current, 40_000.0, FLOOR, sent, 0.0, now],
                [Some(0.0), Some(sent), None, None],
            ))
        };
        let mut steer = CongestionSteer::default();
        (steer.capacity_kbps, steer.congested) = (Some(17_000.0), true);
        steer.read_narrow(20_000.0, 17_000.0, 5.0);
        steer.read_narrow(12_000.0, 17_000.0, 6.0);
        let under = clean(&mut steer, 17_500.0, 7.0, 0.6);
        assert_eq!(under, 18_000.0, "the higher of two readings");
        assert!(steer.limited, "and the path is asked again");
        assert_eq!(clean(&mut steer, 22_000.0, 8.0, 0.6), 18_000.0);
        assert_eq!(clean(&mut steer, 19_500.0, 9.0, 1.0), 20_000.0);
        assert!(
            clean(&mut steer, 20_000.0, 12.0, 1.0) > 20_000.0,
            "content asks for itself"
        );
        steer.read_narrow(20_000.0, 17_000.0, 13.0);
        steer.doubt_capacity();
        assert!(clean(&mut steer, 20_000.0, 14.0, 0.6) > 20_000.0);
    }

    /// A path slower than the target behind a buffer too short to queue in: the pacer brakes to it and
    /// drops what the target sends past that, and the path itself reads clean.
    #[test]
    fn a_stream_its_pacer_keeps_dropping_backs_off_to_what_the_path_carried() {
        let tick =
            |steer: &mut CongestionSteer, current: f64, now: f64, dropped: bool, pace: f64| {
                steer.target(SteerTick {
                    pacer_dropped: dropped,
                    pace_bps: Some(pace * 1_000.0),
                    ..tick_of(
                        [current, 40_000.0, FLOOR, 13_600_000.0, 0.0, now],
                        [Some(0.0), Some(14_000_000.0), None, None],
                    )
                })
            };
        let mut steer = CongestionSteer::default();
        assert_eq!(tick(&mut steer, 40_000.0, 1.0, true, 16_000.0), 40_000.0);
        for now in 2..5 {
            assert_eq!(
                tick(&mut steer, 40_000.0, f64::from(now), false, 18_000.0),
                40_000.0
            );
        }
        let burst = tick(&mut steer, 40_000.0, 5.0, true, 16_000.0);
        assert_eq!(burst, 40_000.0, "one burst, and another long after");
        assert_eq!(tick(&mut steer, 40_000.0, 6.0, false, 18_000.0), 40_000.0);
        // What arrived is what the path carried: a pace that recovers from its brake is not.
        let cut = tick(&mut steer, 40_000.0, 7.0, true, 23_000.0);
        assert_eq!(cut.round(), 13_600.0 * CongestionSteer::HEADROOM);
        assert!(tick(&mut steer, cut, 8.0, false, 20_000.0) >= cut);

        // A pacer at the target or past it holds nothing back, whatever a key frame overflowed.
        let mut steer = CongestionSteer::default();
        for now in 1..5 {
            let held = tick(&mut steer, 40_000.0, f64::from(now), true, 60_000.0);
            assert_eq!(held, 40_000.0);
        }
    }

    /// A pending cruise through a tick reading a backlog: a queue past `BACKLOG_S`, the one that
    /// dips the target under the cruise while it drains.
    fn draining() -> (CongestionSteer, f64) {
        let mut steer = CongestionSteer::default();
        let current = steer.target(tick_of(
            [6000.0, 6000.0, 1000.0, 5_000_000.0, 0.0, 0.0],
            [Some(0.5), Some(6_000_000.0), None, None],
        ));
        (steer, current)
    }

    fn cruise_tick(
        steer: &mut CongestionSteer,
        current: f64,
        loss: f64,
        now: f64,
        queue: Option<f64>,
        floor: f64,
        ceiling: f64,
    ) -> f64 {
        steer.target(tick_of(
            [current, ceiling, floor, 5_000_000.0, loss, now],
            [queue, Some(6_000_000.0), None, None],
        ))
    }

    #[test]
    fn a_pending_cruise_keeps_loss_handling() {
        let (mut steer, current) = draining();
        assert_eq!(current, 3000.0);
        assert_eq!(
            cruise_tick(&mut steer, current, 0.2, 1.0, Some(0.0), 1000.0, 6000.0),
            current
        );
        assert_eq!(steer.strikes, 1);

        let (mut steer, current) = draining();
        let current = cruise_tick(&mut steer, current, 0.2, 1.0, Some(0.0), 1000.0, 6000.0);
        assert_eq!(
            cruise_tick(&mut steer, current, 0.2, 2.0, Some(0.0), 1000.0, 6000.0),
            2100.0
        );
        assert_eq!(steer.strikes, 0);
        assert!(steer.cruise_kbps().is_none());

        let (mut steer, current) = draining();
        let current = cruise_tick(&mut steer, current, 0.2, 1.0, Some(0.0), 1000.0, 6000.0);
        let current = cruise_tick(&mut steer, current, 0.0, 2.0, Some(0.0), 1000.0, 6000.0);
        assert_eq!(current, 4250.0);
        assert_eq!(steer.strikes, 0);
        assert_eq!(
            cruise_tick(&mut steer, current, 0.2, 3.0, Some(0.0), 1000.0, 6000.0),
            current
        );
        assert_eq!(steer.strikes, 1);

        let (mut steer, current) = draining();
        let current = cruise_tick(&mut steer, current, 0.2, 0.2, Some(0.0), 1000.0, 6000.0);
        assert_eq!(steer.strikes, 1);
        let current = cruise_tick(&mut steer, current, 0.0, 1.3, Some(0.0), 1000.0, 6000.0);
        assert_eq!(current, 4250.0);
        assert_eq!(steer.strikes, 0);
        assert_eq!(
            cruise_tick(&mut steer, current, 0.2, 2.0, Some(0.0), 1000.0, 6000.0),
            current
        );

        let (mut steer, current) = draining();
        assert_eq!(
            cruise_tick(&mut steer, current, 0.1, 1.3, Some(0.0), 1000.0, 6000.0),
            4250.0,
            "threshold equality restores"
        );
        assert!(steer.cruise_kbps().is_none());
        let (mut steer, current) = draining();
        let above = f64::from_bits(0.1_f64.to_bits() + 1);
        assert_eq!(
            cruise_tick(&mut steer, current, above, 1.0, Some(0.0), 1000.0, 6000.0),
            current
        );
        let (mut steer, current) = draining();
        assert_eq!(
            cruise_tick(&mut steer, current, 0.2, 1.0, None, 1000.0, 6000.0),
            current
        );
        assert_eq!(steer.strikes, 1);
        for (floor, ceiling, expected) in [(4000.0, 6000.0, 4000.0), (1000.0, 3000.0, 3000.0)] {
            let (mut steer, current) = draining();
            assert_eq!(
                cruise_tick(&mut steer, current, 0.2, 1.0, Some(0.0), floor, ceiling),
                expected
            );
        }
        let (mut steer, current) = draining();
        let current = cruise_tick(&mut steer, current, 0.0, 1.3, Some(0.0), 1000.0, 6000.0);
        assert_eq!(current, 4250.0);
        assert_eq!(
            cruise_tick(&mut steer, current, 0.0, 1.4, Some(0.0), 1000.0, 6000.0),
            current
        );
        let mut steer = CongestionSteer::default();
        assert_eq!(
            steer.target(tick_of(
                [6000.0, 6000.0, 1000.0, 1_000_000.0, 0.0, 1.0],
                [Some(0.1), Some(1_000_000.0), None, None]
            )),
            6000.0,
            "an application-limited queue does not cut"
        );
    }

    /// A steer with a standing queue read at 31 s.
    fn queued() -> CongestionSteer {
        let mut steer = CongestionSteer::default();
        let value = steer.target(tick_of(
            [6000.0, 6000.0, 1000.0, 2_121_025.0, 351.0 / 596.0, 31.0],
            [Some(0.186_666_666_666_667_42), None, None, None],
        ));
        assert_eq!(value.round(), 1803.0);
        steer
    }

    fn queue_tick(
        steer: &mut CongestionSteer,
        now: f64,
        queue: Option<f64>,
        current: f64,
        goodput: f64,
        (floor, ceiling): (f64, f64),
        loss: f64,
    ) -> i64 {
        steer
            .target(tick_of(
                [current, ceiling, floor, goodput, loss, now],
                [queue, None, None, None],
            ))
            .round() as i64
    }

    #[test]
    fn a_path_that_narrows_during_the_drain_ends_the_hold() {
        let q = Some(0.4);
        let range = (100.0, 6000.0);
        // Cut at 31.0 on 2121 kbps delivered: held to 1803 while that queue drains.
        let mut steer = queued();
        assert!(!steer.narrowed(1_500_000.0));
        assert_eq!(
            queue_tick(&mut steer, 31.5, q, 1803.0, 1_500_000.0, range, 0.0),
            1803,
            "a drain delivering most of what the path did cuts nothing more"
        );
        let mut steer = queued();
        assert_eq!(
            queue_tick(&mut steer, 31.5, q, 1803.0, 1_000_000.0, range, 0.0),
            1803,
            "the hold alone cuts nothing"
        );
        assert!(steer.narrowed(1_000_000.0));
        steer.end_hold(31.5);
        assert_eq!(
            queue_tick(&mut steer, 31.5, q, 1803.0, 1_000_000.0, range, 0.0),
            700,
            "delivering under NARROWED of the cut's capacity backs off to what it delivers now"
        );
    }

    #[test]
    fn a_pending_cruise_respects_a_standing_queue_and_the_limits() {
        let q = Some(0.188_416_666_666_665_12);
        let loss = 138.0 / 339.0;
        let range = (1000.0, 6000.0);
        let mut steer = queued();
        assert_eq!(
            queue_tick(&mut steer, 32.0, q, 1803.0, 1_797_770.0, range, loss),
            1803,
            "the queue still draining cuts nothing more"
        );
        assert_eq!(
            queue_tick(&mut steer, 32.01, q, 1803.0, 1_797_770.0, range, loss),
            1803
        );

        let mut steer = queued();
        let deadline = steer.drain_until();
        let held = |steer: &mut CongestionSteer, now: f64| {
            queue_tick(steer, now, q, 1803.0, 1_797_770.0, range, loss)
        };
        assert_eq!(held(&mut steer, deadline - 0.001), 1803);
        assert_eq!(
            held(&mut steer, deadline),
            1803,
            "the settle follows the drain"
        );

        let mut steer = queued();
        let current = queue_tick(&mut steer, 32.0, q, 1803.0, 1_797_770.0, range, loss);
        let resumed = queue_tick(
            &mut steer,
            32.3,
            Some(0.0),
            current as f64,
            1_797_770.0,
            range,
            0.0,
        );
        assert_eq!(resumed, 1803);
        assert!(steer.cruise_kbps().is_none());
        assert_eq!(
            queue_tick(
                &mut steer,
                32.31,
                Some(0.0),
                resumed as f64,
                1_797_770.0,
                range,
                0.0
            ),
            1803
        );

        let mut steer = queued();
        let now = steer.hold_until;
        assert_eq!(
            queue_tick(&mut steer, now, q, 1803.0, 1_797_770.0, range, loss),
            1528,
            "a queue past the hold backs off to the headroom of what the path delivers now"
        );
        assert!(steer.drain_until() > now);
        assert!(steer.hold_until > steer.drain_until());

        let mut steer = queued();
        let now = steer.hold_until;
        assert_eq!(
            queue_tick(&mut steer, now, q, 1407.0, 0.0, range, loss),
            1000
        );
        assert!(steer.cruise_kbps().is_none());

        assert_eq!(
            queue_tick(&mut queued(), 32.3, None, 1803.0, 1_797_770.0, range, 0.0),
            1803
        );
        assert_eq!(
            queue_tick(
                &mut queued(),
                32.0,
                q,
                1407.0,
                1_797_770.0,
                (1600.0, 6000.0),
                loss
            ),
            1600
        );
        assert_eq!(
            queue_tick(
                &mut queued(),
                32.0,
                q,
                1407.0,
                1_797_770.0,
                (1000.0, 1200.0),
                loss
            ),
            1200
        );
    }

    #[test]
    fn the_link_allowance_keeps_the_least_reading_of_its_window() {
        let mut allowance = LinkAllowance::default();
        assert_eq!(allowance.note(None, 12000.0, None), Some(0));
        assert_eq!(allowance.note(None, 12000.0, None), None);
        assert_eq!(allowance.note(Some(2_000_000.0), 12000.0, None), Some(1800));
        assert_eq!(allowance.note(Some(1_000_000.0), 12000.0, None), Some(900));
        assert_eq!(allowance.note(Some(3_000_000.0), 12000.0, None), None);
        for _ in 0..(LinkAllowance::TICKS - 1) {
            allowance.note(Some(3_000_000.0), 12000.0, None);
        }
        assert_eq!(allowance.kbps, Some(2700));
        assert_eq!(
            LinkAllowance::default().note(Some(f64::INFINITY), 12000.0, None),
            Some(12000)
        );
        let mut paced = LinkAllowance::default();
        assert_eq!(
            paced.note(Some(16_000_000.0), 12000.0, Some(1_000_000.0)),
            Some(900)
        );
    }

    #[test]
    fn a_shared_display_tells_the_encoder_no_link_rate_until_it_streams_to_one_page_again() {
        let mut allowance = LinkAllowance::default();
        assert_eq!(
            allowance.note(Some(20_000_000.0), 48000.0, None),
            Some(18000)
        );
        assert_eq!(allowance.share(true), Some(0), "a viewer joins");
        assert_eq!(allowance.share(true), None);
        assert_eq!(
            allowance.note(Some(10_000_000.0), 48000.0, None),
            None,
            "the path is read, the encoder is told nothing"
        );
        assert_eq!(allowance.kbps, Some(9000));
        assert_eq!(
            allowance.told_kbps(),
            0,
            "a budget sized by it holds to the rate"
        );
        assert_eq!(allowance.share(false), Some(9000), "the viewer leaves");
        assert_eq!(allowance.told_kbps(), 9000);
        assert_eq!(allowance.share(false), None);
        assert_eq!(allowance.note(Some(4_000_000.0), 48000.0, None), Some(3600));
    }

    fn cleanup_tick(
        measured_bps: Option<f64>,
        sample_in_history: bool,
        queue_s: Option<f64>,
        filled: bool,
        now: f64,
    ) -> LinkProbeTick {
        LinkProbeTick {
            measured_bps,
            sample_in_history,
            queue_s,
            filled,
            now,
        }
    }

    #[test]
    fn the_cleanup_probe_grows_gradually_only_on_filled_clean_ticks() {
        let mut allowance = LinkAllowance::default();
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 0.0),
                12000.0,
                None,
            ),
            Some(0),
            "no observation is no allowance, not an unbounded one"
        );
        allowance.note(Some(1_000_000.0), 12000.0, None);
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), false, 1.0),
                12000.0,
                None,
            ),
            None,
            "an unfilled tick tests nothing"
        );
        assert_eq!(
            allowance.probe_tick(cleanup_tick(None, false, None, true, 2.0), 12000.0, None,),
            None,
            "an unknown queue tests nothing"
        );
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 3.0),
                12000.0,
                None,
            ),
            Some(1170),
            "the first one-second rise is 1.3, not a jump to the ceiling"
        );
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(-0.1), true, 4.0),
                12000.0,
                None,
            ),
            Some(1521),
            "a measured negative queue is queue-free too"
        );
    }

    #[test]
    fn the_cleanup_probe_snaps_to_the_known_minimum_and_quiets_repeated_probes() {
        let mut allowance = LinkAllowance::default();
        allowance.note(Some(1_000_000.0), 12000.0, None);
        for _ in 0..5 {
            allowance.note(Some(4_000_000.0), 12000.0, None);
        }
        allowance.probe_tick(
            cleanup_tick(None, false, Some(0.0), true, 0.0),
            12000.0,
            None,
        );
        assert_eq!(allowance.kbps, Some(1170));
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(Some(8_000_000.0), true, Some(0.2), true, 1.0),
                12000.0,
                None,
            ),
            Some(900),
            "noisy high readings cannot refute the measured minimum"
        );
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 15.0),
                12000.0,
                None,
            ),
            None,
            "a filled clean tick does not regrow during the quiet period"
        );
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 16.0),
                12000.0,
                None,
            ),
            Some(1170)
        );
        allowance.probe_tick(
            cleanup_tick(None, false, Some(0.2), true, 17.0),
            12000.0,
            None,
        );
        assert_eq!(allowance.kbps, Some(900));
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 46.0),
                12000.0,
                None,
            ),
            None
        );
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 47.0),
                12000.0,
                None,
            ),
            Some(1170),
            "a second queuing probe doubles the quiet period"
        );
    }

    #[test]
    fn only_sound_history_samples_refute_a_cleanup_probe() {
        let mut allowance = LinkAllowance::default();
        allowance.note(Some(1_000_000.0), 12000.0, None);
        allowance.probe_tick(
            cleanup_tick(None, false, Some(0.0), true, 0.0),
            12000.0,
            None,
        );
        assert_eq!(allowance.kbps, Some(1170));
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(Some(100_000.0), false, Some(0.0), false, 1.0),
                12000.0,
                Some(16_000_000.0),
            ),
            None,
            "an under-delivered clean paced tick stays out of the rate window"
        );
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(Some(100_000.0), true, Some(0.0), false, 2.0),
                12000.0,
                Some(16_000_000.0),
            ),
            Some(90),
            "a new sound lower minimum backs the probe off without waiting for a queue"
        );
    }

    #[test]
    fn the_cleanup_probe_stops_at_the_video_ceiling() {
        let mut allowance = LinkAllowance::default();
        allowance.note(Some(10_000_000.0), 12000.0, None);
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 0.0),
                12000.0,
                None,
            ),
            Some(11700)
        );
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 1.0),
                12000.0,
                None,
            ),
            Some(12000)
        );
        assert_eq!(
            allowance.probe_tick(
                cleanup_tick(None, false, Some(0.0), true, 2.0),
                12000.0,
                None,
            ),
            None
        );
    }

    /// A capped CRF display's ceiling: its largest frame on every frame, from the start rate
    /// to the configured rate.
    #[test]
    fn a_peaks_ceiling_follows_the_largest_frame() {
        assert_eq!(peak_ceiling_kbps(0, 60.0, 1_000_000.0), START_KBPS);
        assert_eq!(peak_ceiling_kbps(67_000, 60.0, 1_000_000.0), 32_160.0);
        assert_eq!(peak_ceiling_kbps(1_160_000, 60.0, 1_000_000.0), 556_800.0);
        assert_eq!(peak_ceiling_kbps(4_000_000, 60.0, 1_000_000.0), 1_000_000.0);
        assert_eq!(peak_ceiling_kbps(67_000, 0.0, 1_000_000.0), START_KBPS);
    }

    /// A probe the path carried leaves no quiet before the next, where one a queue ended
    /// waits `QUIET_S`.
    #[test]
    fn a_carried_probe_waits_out_nothing() {
        let pads = |probe: &mut PathProbe, now: f64| {
            probe.rate_bps(4000.0, 8000.0, Some(0.0), Some(0.0), false, now) > 0.0
        };
        let mut probe = PathProbe::default();
        assert!(pads(&mut probe, 0.0));
        probe.ended(0.5);
        assert!(!pads(&mut probe, 1.0), "quiet after a queue");
        assert!(pads(&mut probe, 0.5 + PathProbe::QUIET_S));
        probe.carried(20.0);
        assert!(pads(&mut probe, 20.5), "none after a path that carried it");
    }

    #[test]
    fn a_rate_held_ten_seconds_is_told_once() {
        let mut hold = RateHold::default();
        assert_eq!(hold.note(4000.0, 0.0), None);
        assert_eq!(hold.note(4100.0, 5.0), None);
        assert_eq!(hold.note(4000.0, 10.0), Some(4000));
        assert_eq!(hold.note(4000.0, 20.0), None);
        assert_eq!(
            hold.note(2000.0, 21.0),
            None,
            "a move out of the band starts over"
        );
        assert_eq!(hold.note(2000.0, 30.0), None);
        assert_eq!(hold.note(2000.0, 31.0), Some(2000));
        assert_eq!(start_kbps(Some(&json!("3000")), 100.0, 30000.0), 3000.0);
        assert_eq!(start_kbps(Some(&json!(50)), 100.0, 30000.0), 100.0);
        assert_eq!(start_kbps(Some(&json!(90000)), 100.0, 30000.0), 30000.0);
        assert_eq!(
            start_kbps(Some(&json!("inf")), 100.0, 30000.0),
            START_KBPS,
            "a page that remembers no rate starts the climb"
        );
        assert_eq!(start_kbps(Some(&json!(0)), 100.0, 30000.0), START_KBPS);
        assert_eq!(start_kbps(None, 100.0, 30000.0), START_KBPS);
        assert_eq!(start_kbps(None, 100.0, 2000.0), 2000.0, "under the ceiling");
    }

    /// One window per share, `frames` frames each, the missed ones spread through it; the
    /// verdict each window's close reported, by window.
    fn verdicts(shares: &[f64], frames: u64) -> Vec<(usize, bool)> {
        let mut verdict = ConnectionVerdict::new();
        let mut now = 0.0;
        let mut told = Vec::new();
        let step = ConnectionVerdict::WINDOW_S / frames as f64;
        for (window, share) in shares.iter().enumerate() {
            for i in 0..frames {
                let missed = (((i + 1) as f64 * share).round() - (i as f64 * share).round()) as u64;
                if let Some(change) = verdict.note(1, missed, now) {
                    told.push((window - 1, change));
                }
                now += step;
            }
        }
        if let Some(change) = verdict.note(1, 0, now + ConnectionVerdict::WINDOW_S) {
            told.push((shares.len() - 1, change));
        }
        told
    }

    #[test]
    fn the_connection_verdict_has_moonlights_hysteresis() {
        assert_eq!(
            verdicts(&[1.0], 60),
            vec![],
            "a page's first window is not judged"
        );
        assert_eq!(verdicts(&[0.0, 0.35], 60), vec![(1, true)]);
        assert_eq!(verdicts(&[0.0, 0.2, 0.0], 60), vec![]);
        assert_eq!(verdicts(&[0.0, 0.2, 0.2], 60), vec![(2, true)]);
        assert_eq!(
            verdicts(&[0.0, 0.35, 0.1, 0.1, 0.0], 60),
            vec![(1, true), (4, false)]
        );
        assert_eq!(
            verdicts(&[0.0, 1.0, 1.0], ConnectionVerdict::MIN_FRAMES - 1),
            vec![]
        );
    }

    /// One tick of `steer` at the stall cases' floor: `(current, ceiling, goodput, loss, now)`,
    /// the queue read, the offer measured, and whether padding filled it.
    fn at(
        steer: &mut CongestionSteer,
        [current, ceiling, goodput, loss, now]: [f64; 5],
        queue: Option<f64>,
        offered: Option<f64>,
        probed: bool,
    ) -> f64 {
        steer.target(SteerTick {
            probed,
            ..tick_of(
                [current, ceiling, STALL_FLOOR, goodput, loss, now],
                [queue, offered, None, None],
            )
        })
    }

    const STALL_FLOOR: f64 = 135.0;

    /// Clean ticks at `rate` through `CARRIED_S` before 0: a stream the path carried.
    fn carried(rate: f64, delivered: f64) -> CongestionSteer {
        let mut steer = CongestionSteer::default();
        for now in [-3.0, -0.5] {
            at(
                &mut steer,
                [rate, CEILING, delivered, 0.0, now],
                Some(0.0),
                Some(rate * 1000.0),
                false,
            );
        }
        steer
    }

    /// Two clean ticks half a second apart from `t` (a restore wants the second): the target
    /// after them, and whether the first restored.
    fn settle(steer: &mut CongestionSteer, current: f64, t: f64, delivered: f64) -> (f64, bool) {
        let current = at(
            steer,
            [current, CEILING, delivered, 0.0, t],
            Some(0.0),
            Some(delivered),
            false,
        );
        let first = steer.restored;
        let current = at(
            steer,
            [current, CEILING, delivered, 0.0, t + 0.5],
            Some(0.0),
            Some(delivered),
            false,
        );
        (current, first)
    }

    /// Clean ticks at `times` until one restores; the target then.
    fn until_restored(
        steer: &mut CongestionSteer,
        mut current: f64,
        times: &[f64],
        delivered: f64,
    ) -> f64 {
        for &t in times {
            current = at(
                steer,
                [current, CEILING, delivered, 0.0, t],
                Some(0.0),
                Some(delivered),
                false,
            );
            if steer.restored {
                break;
            }
        }
        current
    }

    #[test]
    fn a_stall_restores_the_rate_before_it() {
        let mut steer = CongestionSteer::default();
        at(
            &mut steer,
            [5774.0, CEILING, 5_196_600.0, 0.0, -3.0],
            Some(0.0),
            Some(5_774_000.0),
            false,
        );
        at(
            &mut steer,
            [5774.0, CEILING, 5_196_600.0, 0.0, -0.5],
            Some(0.0),
            Some(5_774_000.0),
            false,
        );
        let cur = at(
            &mut steer,
            [5774.0, CEILING, 0.0, 0.0, 0.0],
            Some(0.15),
            None,
            false,
        );
        assert_eq!(
            cur.round(),
            4042.0,
            "a queued tick with no delivery backs off"
        );
        let cur = at(
            &mut steer,
            [cur, CEILING, 269_000.0, 0.0, 2.0],
            Some(3.36),
            None,
            false,
        );
        assert_eq!(
            cur.round(),
            135.0,
            "a deep queue over a trickle of the target cuts to the floor"
        );
        let (got, first) = settle(&mut steer, cur, 3.0, 120_000.0);
        assert!(
            !first && got.round() == 5774.0 && steer.restored && steer.capacity_kbps.is_none(),
            "the second tick back at the floor restores the rate the stall began at: {first} {got}"
        );
        let got = at(
            &mut steer,
            [got, CEILING, 120_000.0, 0.0, 4.0],
            Some(0.0),
            Some(120_000.0),
            false,
        );
        assert!(
            got.round() == 5774.0 && !steer.restored,
            "and restores once"
        );

        let mut steer = carried(8000.0, 7_200_000.0);
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 0.0, 0.0, 0.0],
            Some(0.04),
            None,
            false,
        );
        let cur = at(
            &mut steer,
            [cur, CEILING, 1_500_000.0, 0.0, 2.0],
            Some(0.0),
            None,
            false,
        );
        assert!(
            cur.round() == 5600.0 && !steer.restored,
            "the first clean tick after a hold restores nothing yet"
        );
        let cur = at(
            &mut steer,
            [cur, CEILING, 2_916_000.0, 0.0, 2.5],
            Some(2.2),
            None,
            false,
        );
        assert_eq!(
            steer.restore_kbps,
            Some(8000.0),
            "the hold's frames behind it are the stall's queue"
        );
        let got = until_restored(&mut steer, cur, &[5.0, 6.0, 7.0, 8.0, 9.0, 10.0], 120_000.0);
        assert!(
            got.round() == 8000.0 && steer.restored,
            "restored once they drained: {got}"
        );
    }

    #[test]
    fn a_stall_restores_no_rate_the_path_never_delivered() {
        // Clean ticks at 18 Mbit/s of a stream that offers 1: the path carried 1.
        let offered = |steer: &mut CongestionSteer, rate: f64, from: f64| {
            for now in [from, from + 2.5] {
                at(
                    steer,
                    [rate, 30_000.0, 1_000_000.0, 0.0, now],
                    Some(0.0),
                    Some(1_000_000.0),
                    false,
                );
            }
        };
        let mut steer = CongestionSteer::default();
        offered(&mut steer, 18_000.0, -3.0);
        let cur = at(
            &mut steer,
            [18_000.0, 30_000.0, 300_000.0, 0.0, 0.0],
            Some(2.0),
            None,
            false,
        );
        let (got, _) = settle(&mut steer, cur, 1.0, 120_000.0);
        assert!(
            got < 1000.0 && !steer.restored,
            "nothing it delivered to go back to: {got}"
        );

        // One that delivered 5 Mbit/s before the target rose over it goes back to that, however
        // many ticks the stall takes.
        let mut steer = carried(5000.0, 4_500_000.0);
        offered(&mut steer, 18_000.0, 0.0);
        let cur = at(
            &mut steer,
            [18_000.0, 30_000.0, 300_000.0, 0.0, 3.0],
            Some(2.0),
            None,
            false,
        );
        let cur = at(
            &mut steer,
            [cur, 30_000.0, 0.0, 0.0, 5.5],
            Some(3.0),
            None,
            false,
        );
        let got = until_restored(&mut steer, cur, &[8.0, 9.0, 10.0, 11.0], 120_000.0);
        assert!(
            got.round() == 5000.0 && steer.restored,
            "the rate it carried: {got}"
        );
    }

    /// Clean ticks a second apart from `t` over a path of `path` kbps, the target after each.
    fn climb(
        steer: &mut CongestionSteer,
        ticks: u32,
        mut current: f64,
        t: f64,
        path: f64,
    ) -> Vec<f64> {
        (0..ticks)
            .map(|i| {
                let delivered = current.min(path) * 1000.0;
                current = at(
                    steer,
                    [current, 50_000.0, delivered, 0.0, t + f64::from(i)],
                    Some(0.0),
                    Some(delivered),
                    false,
                );
                current
            })
            .collect()
    }

    #[test]
    fn a_climb_out_of_a_dip_nears_what_the_path_carried_before_it() {
        let backoff = |steer: &mut CongestionSteer, current: f64, delivered: f64, now: f64| {
            at(
                steer,
                [current, 50_000.0, delivered, 0.0, now],
                Some(0.3),
                Some(current * 1000.0),
                false,
            )
        };
        let mut steer = CongestionSteer::default();
        backoff(&mut steer, 9_500.0, 9_000_000.0, 0.0);
        let cut = backoff(&mut steer, 7_500.0, 2_000_000.0, 10.0);
        assert!(cut < 2_000.0);
        let targets = climb(&mut steer.clone(), 12, cut, 14.0, 9_300.0);
        assert!(
            targets
                .iter()
                .all(|t| *t <= 9_300.0 * CongestionSteer::STEP_NEAR.powi(6)),
            "no overshoot of a path that came back as it was: {targets:?}"
        );
        assert!(targets[8] >= 8_000.0, "nor a slow climb to it: {targets:?}");
        let targets = climb(&mut steer.clone(), 18, cut, 14.0, 50_000.0);
        assert!(
            *targets.last().unwrap() > 20_000.0,
            "a path that grew is found: {targets:?}"
        );
        let targets = climb(&mut steer, 12, cut, 100.0, 50_000.0);
        assert!(
            targets[8] > 10_000.0,
            "an old reading is dropped: {targets:?}"
        );
    }

    #[test]
    fn a_slower_path_restores_nothing() {
        let mut steer = CongestionSteer::default();
        for now in [-3.0, -0.5] {
            steer.target(tick_of(
                [5000.0, CEILING, FLOOR, 4_500_000.0, 0.0, now],
                [Some(0.0), Some(5_000_000.0), None, None],
            ));
        }
        let cur = steer.target(tick_of(
            [5000.0, CEILING, FLOOR, 2_000_000.0, 0.0, 0.0],
            [Some(0.3), None, None, None],
        ));
        let got = steer.target(tick_of(
            [cur, CEILING, FLOOR, 1_700_000.0, 0.0, 1.6],
            [Some(0.0), Some(1_700_000.0), None, None],
        ));
        assert!(
            got.round() == 1700.0 && !steer.restored,
            "a shallow queue over its real delivery: {got}"
        );
        let mut steer = CongestionSteer::default();
        let cur = at(
            &mut steer,
            [5000.0, CEILING, 2_000_000.0, 0.0, 0.0],
            Some(1.5),
            None,
            false,
        );
        let (got, _) = settle(&mut steer, cur, 6.0, 1_000_000.0);
        assert!(
            got < 2500.0 && !steer.restored,
            "a deep queue over a quarter or more of the target: {got}"
        );

        let mut steer = carried(5000.0, 4_500_000.0);
        let cur = at(
            &mut steer,
            [5000.0, CEILING, 300_000.0, 0.0, 0.0],
            Some(2.0),
            None,
            false,
        );
        let cur = at(
            &mut steer,
            [cur, CEILING, 120_000.0, 0.0, 9.0],
            Some(0.4),
            Some(150_000.0),
            false,
        );
        let (got, _) = settle(&mut steer, cur, 20.0, 120_000.0);
        assert!(
            got < 1000.0,
            "a stall followed by a queue over its real delivery: {got}"
        );

        let mut steer = carried(5000.0, 4_500_000.0);
        let cur = at(
            &mut steer,
            [5000.0, CEILING, 300_000.0, 0.0, 0.0],
            Some(2.0),
            None,
            false,
        );
        let got = at(
            &mut steer,
            [cur, CEILING, 120_000.0, 0.0, 1.0],
            None,
            None,
            false,
        );
        assert_eq!(
            got.round(),
            cur.round(),
            "a tick that measured no delay restores nothing"
        );
        at(
            &mut steer,
            [cur, CEILING, 120_000.0, 0.0, 1.5],
            Some(0.0),
            None,
            false,
        );
        let got = at(
            &mut steer,
            [cur, CEILING, 120_000.0, 0.3, 2.0],
            Some(0.0),
            None,
            false,
        );
        assert_eq!(got.round(), cur.round(), "nor does a lossy one");
        let got = at(
            &mut steer,
            [cur, CEILING, 120_000.0, 0.0, 3.0],
            Some(0.0),
            None,
            false,
        );
        assert!(
            got.round() == 5000.0 && steer.restored,
            "a clean one after them does: {got}"
        );
    }

    #[test]
    fn the_shapes_a_stall_takes() {
        let mut steer = CongestionSteer::default();
        at(
            &mut steer,
            [8000.0, CEILING, 6_000_000.0, 0.0, -2.5],
            Some(0.0),
            Some(6_000_000.0),
            false,
        );
        at(
            &mut steer,
            [8000.0, CEILING, 6_000_000.0, 0.0, 0.0],
            Some(0.0),
            Some(6_000_000.0),
            false,
        );
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 6_125_000.0, 0.0, 0.5],
            Some(1.2),
            None,
            false,
        );
        let (got, _) = settle(&mut steer, cur, 3.0, 200_000.0);
        assert!(
            got.round() == 8000.0 && steer.restored,
            "a deep queue straight after a clean tick: {got}"
        );

        let mut steer = carried(8000.0, 7_200_000.0);
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 0.0, 0.0, 0.0],
            Some(0.1),
            None,
            false,
        );
        let got = at(
            &mut steer,
            [cur, CEILING, 200_000.0, 0.0, 1.0],
            Some(0.0),
            Some(200_000.0),
            false,
        );
        assert_eq!(
            got.round(),
            5600.0,
            "a backoff with nothing delivered holds"
        );
        let got = at(
            &mut steer,
            [got, CEILING, 200_000.0, 0.0, 2.5],
            Some(0.0),
            Some(200_000.0),
            false,
        );
        assert!(
            got.round() == 8000.0 && steer.restored,
            "and comes back past the hold: {got}"
        );

        let mut steer = carried(8000.0, 7_200_000.0);
        let mut cur = at(
            &mut steer,
            [8000.0, CEILING, 6_000_000.0, 0.0, 0.0],
            Some(0.05),
            None,
            false,
        );
        for t in [0.5, 1.0, 1.5, 2.0] {
            cur = at(
                &mut steer,
                [cur, CEILING, 6_000_000.0, 0.0, t],
                Some(0.3),
                None,
                false,
            );
        }
        let cur = at(
            &mut steer,
            [cur, CEILING, 6_000_000.0, 0.0, 2.5],
            Some(1.2),
            None,
            false,
        );
        let (got, _) = settle(&mut steer, cur, 6.0, 6_000_000.0);
        assert!(
            got < 8000.0 && !steer.restored,
            "a deep queue reached through queued ticks is the path: {got}"
        );

        let mut steer = carried(8000.0, 7_200_000.0);
        at(
            &mut steer,
            [8000.0, CEILING, 6_000_000.0, 0.0, 0.0],
            Some(0.17),
            None,
            false,
        );
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 6_263_000.0, 0.0, 2.5],
            Some(1.22),
            None,
            false,
        );
        let (got, _) = settle(&mut steer, cur, 4.0, 200_000.0);
        assert!(
            got.round() == 8000.0 && steer.restored,
            "a queue that grew a second since the tick before: {got}"
        );
        let mut steer = CongestionSteer::default();
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 6_000_000.0, 0.0, 0.0],
            Some(1.2),
            None,
            false,
        );
        let (got, _) = settle(&mut steer, cur, 4.0, 6_000_000.0);
        assert!(
            got < 8000.0 && !steer.restored,
            "a deep first queue over most of the target is not: {got}"
        );
    }

    #[test]
    fn a_restore_is_not_repeated_over_a_path_that_slowed() {
        let mut steer = carried(5000.0, 4_500_000.0);
        let cur = at(
            &mut steer,
            [5000.0, CEILING, 300_000.0, 0.0, 0.0],
            Some(2.0),
            None,
            false,
        );
        let (cur, _) = settle(&mut steer, cur, 1.0, 120_000.0);
        assert!(
            cur.round() == 5000.0 && steer.restored,
            "the stall restores: {cur}"
        );
        let cur = at(
            &mut steer,
            [cur, CEILING, 300_000.0, 0.0, 2.0],
            Some(2.0),
            None,
            false,
        );
        assert!(
            cur < 300.0,
            "the restored target queueing over the slow path backs off: {cur}"
        );
        let got = until_restored(&mut steer, cur, &[6.0, 7.0, 8.0, 9.0], 120_000.0);
        assert!(
            got < 1000.0 && !steer.restored,
            "and its drain restores nothing: {got}"
        );

        let mut steer = carried(8000.0, 7_200_000.0);
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 0.0, 0.0, 0.0],
            Some(0.1),
            None,
            false,
        );
        let (cur, _) = settle(&mut steer, cur, 2.5, 200_000.0);
        let cur = at(
            &mut steer,
            [cur, CEILING, 0.0, 0.0, 3.5],
            Some(0.1),
            None,
            false,
        );
        let (got, _) = settle(&mut steer, cur, 5.5, 200_000.0);
        assert!(
            got.round() == 5600.0 && !steer.restored,
            "nor a gated tick straight after a restore: {got}"
        );
    }

    #[test]
    fn a_burst_the_path_delivered_keeps_the_restore() {
        let mut steer = carried(8000.0, 7_200_000.0);
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 0.0, 0.0, 0.0],
            Some(0.04),
            None,
            false,
        );
        let cur = at(
            &mut steer,
            [cur, CEILING, 12_000_000.0, 0.0, 2.5],
            Some(0.15),
            None,
            false,
        );
        assert_eq!(
            steer.restore_kbps,
            Some(8000.0),
            "a burst's shallow queue the path delivered keeps it"
        );
        let (got, _) = settle(&mut steer, cur, 6.0, 200_000.0);
        assert_eq!(
            got.round(),
            8000.0,
            "so the target comes back once the round trips are clean"
        );

        let mut steer = carried(8000.0, 7_200_000.0);
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 0.0, 0.0, 0.0],
            Some(0.04),
            None,
            false,
        );
        let cur = at(
            &mut steer,
            [cur, CEILING, 3_000_000.0, 0.0, 2.5],
            Some(0.15),
            Some(3_500_000.0),
            false,
        );
        let (got, _) = settle(&mut steer, cur, 6.0, 200_000.0);
        assert!(
            got < 8000.0 && !steer.restored,
            "one delivered under it is a path that slowed: {got}"
        );

        let mut steer = carried(8000.0, 7_200_000.0);
        let cur = at(
            &mut steer,
            [8000.0, CEILING, 0.0, 0.0, 0.0],
            Some(0.04),
            None,
            false,
        );
        let cur = at(
            &mut steer,
            [cur, CEILING, 3_000_000.0, 0.0, 2.5],
            Some(0.15),
            None,
            false,
        );
        let (got, _) = settle(&mut steer, cur, 6.0, 200_000.0);
        assert!(
            got.round() == 8000.0 && steer.restored,
            "the gate's release is not one: {got}"
        );
    }

    #[test]
    fn a_session_started_over_a_slower_path_has_nothing_to_restore() {
        let ceiling = CEILING * 2.0;
        let tick = |steer: &mut CongestionSteer,
                    cur: f64,
                    goodput: f64,
                    now: f64,
                    q: f64,
                    offered: Option<f64>| {
            steer.target(tick_of(
                [cur, ceiling, 100.0, goodput, 0.0, now],
                [Some(q), offered, None, None],
            ))
        };
        let mut steer = CongestionSteer::default();
        let cur = tick(&mut steer, 12000.0, 0.0, 0.0, 0.04, None);
        let mut got = tick(&mut steer, cur, 1_200_000.0, 2.5, 3.0, None);
        for t in [8.0, 8.5, 9.0] {
            got = tick(&mut steer, got, 300_000.0, t, 0.0, Some(300_000.0));
        }
        assert!(
            got < 2000.0 && !steer.restored && steer.restore_kbps.is_none(),
            "{got}"
        );
        let mut steer = CongestionSteer::default();
        let cur = tick(&mut steer, 12000.0, 900_000.0, 0.0, 0.0, Some(1_000_000.0));
        let cur = tick(&mut steer, cur, 0.0, 0.5, 0.04, None);
        let mut got = tick(&mut steer, cur, 1_200_000.0, 3.0, 3.0, None);
        for t in [8.0, 8.5, 9.0] {
            got = tick(&mut steer, got, 300_000.0, t, 0.0, Some(300_000.0));
        }
        assert!(
            got < 2000.0 && !steer.restored && steer.restore_kbps.is_none(),
            "one clean tick carries no rate: {got}"
        );
    }

    /// A steer a queue cut, holding the capacity it measured there: the state a padded probe
    /// runs in, a still screen under a cut target.
    fn cut_at(capacity_kbps: f64) -> CongestionSteer {
        CongestionSteer {
            congested: true,
            capacity_kbps: Some(capacity_kbps),
            met_queue: true,
            ..Default::default()
        }
    }

    /// Past the capacity a filled stream climbs `STEP_NEAR` a second, and a still screen the
    /// transport padded holds there while the capacity is fresh, and climbs `PROBE_STEP` past
    /// it once it is old; under it the padding climbs to it as content does.
    #[test]
    fn a_padded_still_screen_climbs_to_the_capacity_and_no_further() {
        let mut steer = cut_at(1000.0);
        let got = at(
            &mut steer,
            [1000.0, CEILING, 1_000_000.0, 0.0, 0.0],
            Some(0.0),
            Some(1_000_000.0),
            true,
        );
        assert_eq!(
            got.round(),
            1000.0,
            "a clean probed tick filled to the capacity"
        );
        assert!(steer.holds_padding(1000.0, 1.0) && !steer.holds_padding(800.0, 1.0));
        let mut steer = cut_at(1000.0);
        let old = CongestionSteer::FRESH_S + 1.0;
        assert!(
            !steer.holds_padding(1000.0, old),
            "a capacity read a while ago"
        );
        let got = at(
            &mut steer,
            [1000.0, CEILING, 1_000_000.0, 0.0, old],
            Some(0.0),
            Some(1_000_000.0),
            true,
        );
        assert_eq!(
            got.round(),
            (1000.0 * CongestionSteer::PROBE_STEP).round(),
            "is probed past, `PROBE_STEP` a second"
        );
        let mut steer = cut_at(1000.0);
        let got = at(
            &mut steer,
            [600.0, CEILING, 600_000.0, 0.0, 0.0],
            Some(0.0),
            Some(600_000.0),
            true,
        );
        assert_eq!(
            got.round(),
            (600.0 * CongestionSteer::STEP).round(),
            "a probed tick under the capacity steps toward it"
        );
        let mut steer = cut_at(1000.0);
        at(
            &mut steer,
            [1000.0, CEILING, 1_000_000.0, 0.0, 0.0],
            Some(0.0),
            Some(1_000_000.0),
            false,
        );
        let got = at(
            &mut steer,
            [1000.0, CEILING, 1_000_000.0, 0.0, 0.5],
            Some(0.0),
            Some(1_000_000.0),
            false,
        );
        assert_eq!(
            got.round(),
            (1000.0 * CongestionSteer::STEP_NEAR.powf(0.5)).round(),
            "an unprobed one the near step"
        );
        let mut steer = cut_at(1000.0);
        at(
            &mut steer,
            [1000.0, CEILING, 100_000.0, 0.0, 0.0],
            Some(0.0),
            Some(100_000.0),
            true,
        );
        let got = at(
            &mut steer,
            [1000.0, CEILING, 100_000.0, 0.0, 0.5],
            Some(0.0),
            Some(100_000.0),
            true,
        );
        assert_eq!(
            got.round(),
            1000.0,
            "a probed tick the padding did not fill holds as a trickle does"
        );
    }

    /// Padding the pacer let out while it paced under the target is the pace's rate, not the
    /// path's. Half the target of it reads as a filled tick, and with no capacity known a filled
    /// tick takes a full step.
    #[test]
    fn padding_sent_under_a_braked_pace_does_not_fill_its_tick() {
        let padded = |pace_bps: Option<f64>| {
            let mut steer = CongestionSteer {
                congested: true,
                ..Default::default()
            };
            steer.target(SteerTick {
                probed: true,
                pace_bps,
                ..tick_of(
                    [1400.0, CEILING, FLOOR, 1_000_000.0, 0.0, 0.0],
                    [Some(0.0), Some(1_000_000.0), None, None],
                )
            })
        };
        let cases = [
            (None, 2100.0, "no pacer"),
            (Some(3_500_000.0), 2100.0, "a pace over the target"),
            (Some(1_000_000.0), 1400.0, "a pace under it"),
        ];
        for (pace_bps, target, case) in cases {
            assert_eq!(padded(pace_bps).round(), target, "{case}");
        }
    }

    #[test]
    fn the_path_probe_pads_a_still_screen_under_a_cut_target() {
        let mut probe = PathProbe::default();
        assert_eq!(
            probe.rate_bps(8000.0, CEILING, Some(100_000.0), Some(0.0), false, 0.0),
            0.0,
            "at the ceiling"
        );
        assert_eq!(
            probe.rate_bps(2000.0, CEILING, Some(100_000.0), Some(0.0), true, 1.0),
            0.0,
            "held after a cut"
        );
        assert_eq!(
            probe.rate_bps(2000.0, CEILING, Some(100_000.0), None, false, 2.0),
            0.0,
            "no delay measured"
        );
        assert_eq!(
            probe.rate_bps(2000.0, CEILING, None, Some(0.0), false, 2.5),
            0.0,
            "an unknown offer"
        );
        assert_eq!(
            probe.rate_bps(2000.0, CEILING, Some(1_200_000.0), Some(0.0), false, 3.0),
            0.0,
            "half filled"
        );
        assert_eq!(
            probe.rate_bps(2000.0, CEILING, Some(100_000.0), Some(0.0), false, 3.5),
            1_900_000.0,
            "a still screen under a cut target pads up to the target"
        );

        let mut steer = CongestionSteer::default();
        let cur = steer.target(tick_of(
            [2000.0, CEILING, 100.0, 1_900_000.0, 0.0, 10.0],
            [Some(0.0), Some(100_000.0), None, None],
        ));
        assert_eq!(
            cur, 2000.0,
            "unpadded, the steer climbs no further on that trickle"
        );
        let cur = steer.target(tick_of(
            [cur, CEILING, 100.0, 2_000_000.0, 0.0, 11.0],
            [Some(0.0), Some(2_000_000.0), None, None],
        ));
        assert!(cur > 2000.0, "padded to the target, it steps up: {cur}");

        assert_eq!(
            probe.rate_bps(2300.0, CEILING, Some(100_000.0), Some(0.3), false, 4.0),
            0.0,
            "a queue ends it"
        );
        assert_eq!(
            probe.rate_bps(2000.0, CEILING, Some(100_000.0), Some(0.0), false, 10.0),
            0.0
        );
        assert_eq!(
            probe.quiet_until,
            4.0 + PathProbe::QUIET_S,
            "and quiets it for QUIET_S"
        );
        assert!(
            probe.rate_bps(
                2000.0,
                CEILING,
                Some(100_000.0),
                Some(0.0),
                false,
                4.0 + PathProbe::QUIET_S
            ) > 0.0
        );
        probe.rate_bps(2300.0, CEILING, Some(100_000.0), Some(0.3), false, 20.0);
        assert_eq!(
            probe.quiet_until,
            20.0 + 2.0 * PathProbe::QUIET_S,
            "a second ending in a queue, twice as long"
        );
        for i in 0..8 {
            probe.padding = true;
            probe.rate_bps(
                2300.0,
                CEILING,
                Some(100_000.0),
                Some(0.3),
                false,
                100.0 + f64::from(i),
            );
        }
        assert_eq!(
            probe.quiet_s,
            PathProbe::QUIET_MAX_S,
            "never past QUIET_MAX_S"
        );
        probe.rate_bps(8000.0, CEILING, Some(100_000.0), Some(0.0), false, 400.0);
        assert_eq!(
            probe.quiet_s,
            PathProbe::QUIET_S,
            "a target at the ceiling starts the quiet over"
        );
        let mut probe = PathProbe::default();
        assert_eq!(
            probe.rate_bps(2000.0, CEILING, Some(100_000.0), Some(0.4), false, 0.0),
            0.0
        );
        assert_eq!(
            probe.quiet_until, 0.0,
            "a queue on a tick that followed no padding quiets nothing"
        );
    }
}
