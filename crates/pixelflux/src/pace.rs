//! The frame pacing every capture backend shares: when a display is due a frame, and how far
//! a change that just happened may bring the next one forward.
//!
//! A capture renders on its frame timer, and something that actually happened -- input the
//! compositor processed, a frame a host delivered, a region the X server reports damaged --
//! may render one ahead of that timer. Input's pull spends from a budget that refills slowly,
//! so input faster than the cadence raises the output rate by no more than the refill; a
//! change the screen or a host reports spends only what its own late frames paid back, so it
//! moves the cadence onto the frames it reports without raising the rate. Either way a change
//! arriving on its own schedule is published as it lands rather than up to a period later.
//!
//! The X11 captures, which the X server's damage reports wake, pace in windows instead
//! (`FramePace::windowed`): one frame a period, a change taking its period's frame as it lands,
//! as the NvFBC driver pushes frames, and a change landing in a period a frame already took
//! sent as an extra frame from a budget that refills slowly, so a source drawing at the cadence
//! keeps its own periods. A screen whose frames outpace the cadence gets no extra frames: its
//! change in a taken period goes out with its next one, and the rate stays the cadence's.

use std::time::{Duration, Instant};

/// What asks a display for a frame: its frame timer, fresh input, a frame the host just
/// delivered under host capture, or a region the X server reports damaged. All but the timer
/// say something has actually changed, and so may pull the cadence's phase forward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TickTrigger {
    Timer,
    Input,
    HostFrame,
    Damage,
}

impl TickTrigger {
    /// Whether this trigger may render ahead of the timer, moving the cadence to its phase.
    fn pulls_forward(self) -> bool {
        !matches!(self, TickTrigger::Timer)
    }

    /// Whether the time this trigger may pull a frame forward by refills with wall time: fresh
    /// input's, whose latency the pull is for. A screen that changes faster than the cadence, a
    /// video or an application rendering unsynced, would otherwise raise the output rate by the
    /// refill for as long as it runs.
    fn refills(self) -> bool {
        matches!(self, TickTrigger::Input)
    }
}

/// The share of a frame period the timer's tick may run early by, absorbing its wakeup jitter.
const TIMER_TICK_MIN_FRACTION: f64 = 0.9;
/// The share of a frame period that has to pass before input or a host frame may pull the
/// next frame forward.
const INPUT_TICK_MIN_FRACTION: f64 = 0.5;
/// The share of wall time that accrues as time an input pull may bring frames forward by. A
/// frame pulled forward by some time is one the cadence earns that much later, so the
/// sustained rate can rise above the configured one by at most this share.
const INPUT_BORROW_REFILL: f64 = 1.0 / 32.0;
/// The share of a frame period the timer waits beyond a whole one after an input frame while
/// the input paces itself at the cadence, so input arriving a little slower than the timer
/// still renders its own frames instead of landing just behind a timer frame and waiting a
/// period.
const TIMER_GRACE_AFTER_PULL: f64 = 0.25;
/// The share of a frame period before the next window opens in which a change, paced in windows,
/// takes that window's frame at once rather than waiting for it to open. One frame a window
/// still holds the rate at the cadence; a source drawing at the cadence whose frames end just
/// short of the boundary otherwise waits for it every frame (a 60 fps full-screen animation on
/// Xvfb waited 0.8 ms a frame on average, in some phases of its clock against the windows').
const WINDOW_EARLY_FRACTION: f64 = 0.25;
/// The share of a period after the last frame from which a change landing in a window a frame
/// already took may be sent as an extra frame (`FramePace::windowed`).
const EXTRA_MIN_FRACTION: f64 = 0.5;
/// The extra frames a capture paced in windows holds in reserve.
const EXTRA_CAP: f64 = 2.0;
/// The share of an extra frame each period adds to that reserve: the sustained rate rises
/// above the configured one by at most this share, and a source drawing faster than the
/// cadence by more than it earns none (`FramePace::outpaced`). A slower refill leaves fewer
/// extras for keystrokes beside a source at the cadence, and a keystroke finding none waits
/// for the source's next frame (`FramePace::merge_until`): over a 60 Hz animation at 60 fps
/// with a keystroke about every 0.7 s, landing at any phase of it, the keystrokes waited 6.0 ms
/// at p90 at 1/32, 7.8 ms at 1/64 and 12.6 ms at 1/128.
const EXTRA_REFILL: f64 = 1.0 / 32.0;
/// The bound of the count by which a capture paced in windows judges whether its changes
/// outpace the cadence (`FramePace::outpaced`): each window a damage or host frame takes moves
/// it one toward the bound where that frame came sooner than `1 - EXTRA_REFILL` of a period
/// after the one that took a window before it, and one toward zero otherwise, and the changes
/// outpace the cadence while it stands above half the bound. Whichever kind most windows'
/// changes are wins out within a few periods of the screen turning to it; a keystroke now and
/// then, which takes a window ahead of the source's frame and leaves the source's next take a
/// period after that, moves it no further either way.
const OUTPACED_MAX: u8 = 16;
/// The periods over which the rate of the frames a capture paced in windows sent is weighed
/// (`FramePace::keeps_up`): long enough that an encode running long now and then, between runs of
/// frames sent at the source's pace, does not read as a capture keeping up or falling behind.
const SENT_RATE_PERIODS: f64 = 64.0;
/// The periods without a reported change after which the screen counts as still
/// (`FramePace::still`): more than the timer waits after a change's frame.
const STILL_PERIODS: f64 = 1.5;
/// The input spacings, as shares of the frame period, that count as pacing at the cadence:
/// a client at the cadence give or take its jitter. A faster client is borrowing frames and a
/// slower one is content the timer paces, and the timer keeps its period behind either.
const PACED_INPUT_MIN_FRACTION: f64 = 0.75;
const PACED_INPUT_MAX_FRACTION: f64 = 1.25;
/// The share of a stream period a frame of a stream thinner than its display may come early by
/// (`FramePace::thinned_until`), so a timer tick a little short of the period still takes it
/// rather than waiting a wakeup longer and setting each frame after it back.
const THINNED_EARLY_FRACTION: f64 = 0.02;

/// A capture's frame pacing: the last frame it rendered, and how far a pull may still bring
/// the next one forward.
///
/// The shared frame timer fires for the earliest due capture; each capture renders on it once
/// its own period has (nearly) passed. Fresh input may also render a frame, and so may a frame
/// the host compositor delivers under host capture or a region the X server reports damaged:
/// a whole period after the last one the pull renders at once, and from half a period on it
/// brings the frame forward, spending the time it comes early by from a budget that is paid
/// back by a pull that arrives late and holds half a period at most. Input's budget also
/// refills at `INPUT_BORROW_REFILL`; the others' does not (`TickTrigger::refills`). A pointer
/// moving at the client's refresh rate is thus captured as it lands rather than up to a period
/// later, and a host's or an application's frames are published as they arrive rather than on
/// the next timer tick, while input at a rate the cadence cannot follow raises the output rate
/// by no more than the refill, and frames reported faster than the cadence not at all.
///
/// After an input frame, while the input's own spacing sits at the cadence
/// (`PACED_INPUT_MIN_FRACTION` to `PACED_INPUT_MAX_FRACTION` of a period), the timer stands
/// back for `TIMER_GRACE_AFTER_PULL` beyond a period, so such input keeps rendering its own
/// frames whether it runs a hair faster or slower than the timer, or jitters around it: a timer
/// that resumed exactly a period after the frame would render just ahead of a move landing a
/// little late, which then could not pull and waited a period. When the input stops, the timer
/// renders after the grace and carries on from there. A faster client, a slower one, and a
/// host's frames leave the timer its period as before.
///
/// Damage the X server reports at the cadence earns the same grace: it is an application
/// presenting on the server's vblank, which runs on a clock of its own (a framebuffer server's
/// fake vblank fires on a millisecond timer, so its frames land up to a millisecond either side
/// of the period). Without the grace a timer tick taken just ahead of such a frame captures the
/// one before it again, and the frame it missed is published late or never.
#[derive(Debug, Default)]
pub struct FramePace {
    /// Last tick this capture actually rendered.
    pub last_tick: Option<Instant>,
    /// Whether that frame was input's, with the input pacing itself at the cadence, so the
    /// timer stands back for the next move.
    last_paced: bool,
    /// Input's budget left when it was last spent, and when that was; a fresh capture holds the
    /// cap.
    borrow_budget: Option<(Duration, Instant)>,
    /// The budget host frames and damage pull from, which refills only from their own late
    /// frames; a fresh capture holds the cap.
    phase_budget: Option<Duration>,
    /// Where the timer was held off to by a tick that rendered nothing (host capture with no
    /// fresh frame), so it neither spins nor counts against the next frame.
    deferred_until: Option<Instant>,
    /// The last damage frame, and the running average of the spacing between damage frames;
    /// paced in windows, a host's frames count as damage frames.
    last_damage: Option<Instant>,
    /// A still tick gave the next pull a fresh capture's budget, which that pull spends whole.
    rephase: bool,
    damage_spacing: Option<Duration>,
    /// Paced in windows (`Self::windowed`): the end of the last period a frame closed.
    window_end: Option<Instant>,
    windowed: bool,
    /// Paced in windows, the extra frames left when one was last sent, when, and the period
    /// that owns the elapsed time since then; a fresh capture holds the cap.
    extra: Option<(f64, Instant, Duration)>,
    /// Paced in windows, the last damage or host frame that took a window, and the count by which
    /// those frames outpace the cadence or not (`OUTPACED_MAX`, `Self::outpaced`).
    last_take: Option<Instant>,
    outpacing: u8,
    /// Paced in windows, the last frame sent and the rate of the frames sent, in frames a second,
    /// weighted by how recent they are (`Self::keeps_up`).
    last_sent: Option<Instant>,
    sent_rate: Option<f64>,
    /// Paced in windows, whether the frames sent fell behind the cadence (`Self::keeps_up`).
    behind: bool,
    /// The last frame that carried a picture to the stream (`Self::carried`), from which a
    /// stream thinner than its display holds the next (`Self::thinned_until`).
    last_carried: Option<Instant>,
}

impl FramePace {
    /// Pacing in windows, for a capture a change wakes (XShm and DRI3 on the X server's damage
    /// reports, the compositor on a client's commit, input or a host frame): each
    /// period is a window holding one frame. A change takes its window's frame as it lands; a
    /// window no change took ends on the timer's frame. A change is published at once unless a
    /// change already took its window, in which case it waits for the next window, taking it
    /// `WINDOW_EARLY_FRACTION` of a period before it opens: the NvFBC capture's schedule, whose
    /// driver pushes frames the same way. Without windows a change could come forward no
    /// earlier than half a period after the last frame, and one landing just after a timer
    /// frame waited that long.
    ///
    /// Such a change is instead sent as an extra frame where the reserve holds one
    /// (`EXTRA_CAP`, refilled at `EXTRA_REFILL` a period), from `EXTRA_MIN_FRACTION` of a
    /// period after the last frame, and leaves the windows as they were. Taken from the next
    /// window, it would close that window ahead of a source drawing at the cadence, whose next
    /// frame then lands in a window already taken and waits as long again: any wait sustains
    /// itself, a source a hair faster than the cadence grows it to a period, and a 60 Hz
    /// application on its own clock under a 60 fps capture waited a median 6 ms a frame and up
    /// to 15, and one keystroke during a 60 Hz animation held each of its frames 12.5 ms. With
    /// the reserve spent, such a change is held for the source's next frame instead of taking
    /// the next window from it (`Self::merge_until`), and so is one beside a source whose frames
    /// outpace the cadence, which earns no extra frames (`Self::outpaced`).
    pub fn windowed() -> Self {
        Self {
            windowed: true,
            ..Self::default()
        }
    }

    /// Where the window a frame at `now` falls in ends: the open window after the last one a
    /// frame closed, or a later one where whole windows went by without a tick.
    fn window_closed_by(&self, period: Duration, now: Instant) -> Instant {
        match self.window_end {
            None => now,
            Some(end) => {
                let mut close = end + period;
                while close < now {
                    close += period;
                }
                close
            }
        }
    }

    /// A tick paced in windows: a timer tick ends the open window whether it sent a frame or
    /// not, which keeps the windows on the timer's schedule; a change's frame closes the window
    /// it lands in, and a change not sent leaves it open. A tick that came late (a busy capture
    /// or compositor thread, an encode that ran long) still ends the window it was due for, so
    /// the next opens on schedule and the rate holds: moving the grid to the late tick gave up
    /// the time it was late by, every time, and a loaded session streamed below its rate. A
    /// change taken less than a window after the open window's timer was due ends that window
    /// too, or a screen changing a little slower than the cadence lost a window to each encode
    /// that ran past a period. Only windows that passed whole without a tick are given up. A
    /// change sent before the next window would take it is an extra frame, which spends the
    /// reserve and leaves the windows as they were.
    fn window_tick(&mut self, trigger: TickTrigger, period: Duration, now: Instant, sent: bool) {
        self.rebase_extra(period, now);
        let scheduled = self.next_due(period, now);
        if trigger == TickTrigger::Timer {
            self.window_end = Some(if now <= scheduled {
                scheduled
            } else {
                scheduled
                    + period * ((now - scheduled).as_nanos() / period.as_nanos().max(1)) as u32
            });
        } else if sent && now < self.window_pull(period, now) {
            let left = (self.extra_frames(now) - 1.0).max(0.0);
            self.extra = Some((left, now, period));
        } else if sent {
            self.window_end = Some(
                if self.window_end.is_some() && now > scheduled && now < scheduled + period {
                    scheduled
                } else {
                    self.window_closed_by(period, now)
                },
            );
            if matches!(trigger, TickTrigger::Damage | TickTrigger::HostFrame)
                && let Some(prev) = self.last_take
            {
                self.outpacing = if now - prev < period.mul_f64(1.0 - EXTRA_REFILL) {
                    (self.outpacing + 1).min(OUTPACED_MAX)
                } else {
                    self.outpacing.saturating_sub(1)
                };
            }
            if matches!(trigger, TickTrigger::Damage | TickTrigger::HostFrame) {
                self.last_take = Some(now);
            }
        }
        if sent {
            if matches!(trigger, TickTrigger::Damage | TickTrigger::HostFrame) {
                self.damage_paced(period, now);
            }
            if trigger != TickTrigger::Timer {
                // Each frame's own rate, one over the time since the frame before, weighted by
                // that time: the average is the frames over the time they took.
                let tau = period.as_secs_f64() * SENT_RATE_PERIODS;
                self.sent_rate = Some(match (self.sent_rate, self.last_sent) {
                    (Some(rate), Some(last)) => {
                        let dt = now
                            .saturating_duration_since(last)
                            .as_secs_f64()
                            .clamp(1e-4, tau);
                        let w = (-dt / tau).exp();
                        rate * w + (1.0 - w) / dt
                    }
                    _ => 1.0 / period.as_secs_f64(),
                });
                self.last_sent = Some(now);
                self.behind = !self.keeps_up(period, now);
            }
            self.last_tick = Some(now);
            self.deferred_until = None;
        }
    }

    /// Whether a capture rendering every `period` is due a frame at `now`, given what asks.
    /// Paced in windows, a change is due once its window is open and the timer at the open
    /// window's end, give or take the timer's own lateness.
    pub fn due(&self, trigger: TickTrigger, period: Duration, now: Instant) -> bool {
        if self.windowed {
            return if trigger.pulls_forward() {
                now >= self.pull_at(trigger, period, now)
            } else {
                now + period.mul_f64(1.0 - TIMER_TICK_MIN_FRACTION) >= self.next_due(period, now)
            };
        }
        let Some(last) = self.last_tick else {
            return true;
        };
        let elapsed = now.saturating_duration_since(last);
        if !trigger.pulls_forward() {
            return elapsed >= self.timer_wait(period);
        }
        elapsed >= period
            || (elapsed >= period.mul_f64(INPUT_TICK_MIN_FRACTION)
                && self.budget(trigger, period, now) >= period - elapsed)
    }

    /// Whether input spaced `interval` apart paces itself at the cadence of `period`.
    pub fn input_paced(interval: Option<Duration>, period: Duration) -> bool {
        interval.is_some_and(|i| {
            i >= period.mul_f64(PACED_INPUT_MIN_FRACTION)
                && i <= period.mul_f64(PACED_INPUT_MAX_FRACTION)
        })
    }

    /// Record the frame rendered at `now`. A pull ahead of the period spends the budget by
    /// what it came early; one behind the period pays back what it came late. A timer tick
    /// within half a period of when it was due counts as on time, so a timer that wakes a
    /// little late, as one does under load, keeps the rate instead of losing what it was late
    /// by every frame. `input_paced` says whether the input driving the capture paces itself
    /// at the cadence (`Self::input_paced`), which is what lets the timer stand back after an
    /// input frame.
    pub fn ticked(
        &mut self,
        trigger: TickTrigger,
        period: Duration,
        now: Instant,
        input_paced: bool,
    ) {
        if self.windowed {
            self.window_tick(trigger, period, now, true);
            return;
        }
        if trigger.pulls_forward()
            && let Some(last) = self.last_tick
        {
            let elapsed = now.saturating_duration_since(last);
            let budget = self.budget(trigger, period, now);
            let left = if elapsed < period {
                budget.saturating_sub(period - elapsed)
            } else {
                (budget + (elapsed - period)).min(period.mul_f64(INPUT_TICK_MIN_FRACTION))
            };
            if trigger.refills() {
                self.borrow_budget = Some((left, now));
            } else if std::mem::take(&mut self.rephase) {
                self.phase_budget = Some(Duration::ZERO);
            } else {
                self.phase_budget = Some(left);
            }
        }
        let mut at = now;
        if trigger == TickTrigger::Timer && self.last_tick.is_some() {
            let scheduled = self.next_due(period, now);
            let off = if now > scheduled {
                now - scheduled
            } else {
                scheduled - now
            };
            if off < period / 2 {
                at = scheduled;
            }
        }
        let damage_paced = trigger == TickTrigger::Damage && self.damage_paced(period, now);
        self.last_paced = (trigger == TickTrigger::Input && input_paced) || damage_paced;
        self.last_tick = Some(at);
        self.deferred_until = None;
    }

    /// Fold a damage frame at `now` into the spacing of damage frames, and say whether that
    /// spacing sits at the cadence of `period`.
    fn damage_paced(&mut self, period: Duration, now: Instant) -> bool {
        if let Some(prev) = self.last_damage {
            let dt = now.saturating_duration_since(prev).min(period * 4);
            self.damage_spacing = Some(
                self.damage_spacing
                    .map_or(dt, |avg| avg.mul_f64(0.875) + dt.mul_f64(0.125)),
            );
        }
        self.last_damage = Some(now);
        Self::input_paced(self.damage_spacing, period)
    }

    /// How long after the last frame the timer's own tick renders again.
    fn timer_wait(&self, period: Duration) -> Duration {
        if self.last_paced {
            period.mul_f64(1.0 + TIMER_GRACE_AFTER_PULL)
        } else {
            period.mul_f64(TIMER_TICK_MIN_FRACTION)
        }
    }

    /// Whether the screen stands still at `now`: no change reported for `STILL_PERIODS` periods,
    /// longer than the timer waits after a change's frame, so a screen that keeps changing never
    /// does.
    pub fn still(&self, period: Duration, now: Instant) -> bool {
        self.last_damage
            .is_none_or(|at| now.saturating_duration_since(at) >= period.mul_f64(STILL_PERIODS))
    }

    /// Give the next change the pull a fresh capture has, for a tick that found the screen
    /// still (`Self::still`): it moves the cadence onto the change and leaves nothing to
    /// borrow, so the frame after it waits a whole period.
    pub fn stood_still(&mut self) {
        self.phase_budget = None;
        self.rephase = true;
    }

    /// Record a tick of a capture the Damage extension wakes (the X11 paths), once it is known
    /// whether it sent a frame. Paced in windows (`Self::windowed`), a timer tick ends the open
    /// window and a change's frame closes the one it lands in. Otherwise a sent frame counts
    /// (`Self::ticked`), one that published nothing holds the timer off a period
    /// (`Self::defer`), and a sent timer's tick that finds the screen still gives the change
    /// after it a fresh capture's pull (`Self::stood_still`): where every tick is sent
    /// (streaming mode, XShm), the changes before it spent the budget, which a still screen's
    /// frames, never late, do not pay back, and each change would wait for the next tick. A
    /// tick that sent nothing spent nothing, and the budget refills alone.
    pub fn record_tick(
        &mut self,
        trigger: TickTrigger,
        period: Duration,
        now: Instant,
        sent: bool,
    ) {
        if self.windowed {
            self.window_tick(trigger, period, now, sent);
            return;
        }
        if !sent {
            self.defer(now + period);
            return;
        }
        self.ticked(trigger, period, now, false);
        if trigger == TickTrigger::Timer && self.still(period, now) {
            self.stood_still();
        }
    }

    /// Hold the timer off this capture until `until` without a frame counting: a tick that
    /// published nothing must neither spin the timer nor move the cadence a fresh frame is
    /// measured against.
    pub fn defer(&mut self, until: Instant) {
        self.deferred_until = Some(until);
    }

    /// Time since this capture last rendered, if it has.
    pub fn since_last_tick(&self, now: Instant) -> Option<Duration> {
        self.last_tick
            .map(|last| now.saturating_duration_since(last))
    }

    /// How far a pull by `trigger` may bring the next frame forward at `now`.
    fn budget(&self, trigger: TickTrigger, period: Duration, now: Instant) -> Duration {
        let cap = period.mul_f64(INPUT_TICK_MIN_FRACTION);
        if !trigger.refills() {
            return self.phase_budget.unwrap_or(cap);
        }
        match self.borrow_budget {
            None => cap,
            Some((left, at)) => (left
                + now
                    .saturating_duration_since(at)
                    .mul_f64(INPUT_BORROW_REFILL))
            .min(cap),
        }
    }

    /// The earliest `trigger`, one that pulls forward, may render: a whole period after the
    /// last frame, less what its budget still allows it to borrow. A caller that waits until
    /// then need not test `due` again, since a budget only grows with time.
    pub fn pull_at(&self, trigger: TickTrigger, period: Duration, now: Instant) -> Instant {
        if self.windowed {
            let window = self.window_pull(period, now);
            return match self.last_tick {
                Some(last) if self.extra_open(period, now) => {
                    window.min(last + period.mul_f64(EXTRA_MIN_FRACTION))
                }
                _ => window,
            };
        }
        self.last_tick.map_or(now, |last| {
            last + period.saturating_sub(self.budget(trigger, period, now))
        })
    }

    /// Paced in windows, until when a change found waiting as its pull comes is held for the
    /// next frame of a source drawing at the cadence or faster; None where it goes as it is.
    ///
    /// With no extra frame open to it (the reserve spent, or the screen's changes outpacing the
    /// cadence, `Self::outpaced`), a change landing in a window a frame already took (a
    /// keystroke during an animation, a frame of a source drawing faster than the cadence) can
    /// only take the next window, ahead of the source's own frame there, which then waits for
    /// the window after, and so on: every frame of the source runs late until an extra frame is
    /// left again, and typing faster than the reserve refills (about two keys a second at 60
    /// fps) keeps it spent. Such a change is held instead until
    /// the source's next frame, which captures the screen whole and so carries the change too.
    /// The source keeps its windows and the rate stays the cadence's; what it costs is a frame
    /// of the source where a change took its window just ahead of it and the source's frame is
    /// then the one held. In virtual time, a 60 Hz animation at 60 fps with a keystroke every
    /// 0.15 s waited 0.07 ms a frame at the median where it waited 4.6 to 15.2 ms by phase, the
    /// keystrokes 0 to 0.1 ms where they waited 10.6, and 92 % of the animation's frames reached
    /// the screen where all of them did.
    ///
    /// A change is held only while the screen's damage frames have been coming at the cadence
    /// (`damage_spacing`, `Self::input_paced`), as they do under a source drawing at it or
    /// faster, never on a screen whose frames come further apart, and for no longer than
    /// `PACED_INPUT_MAX_FRACTION` of a period after the last frame, or, where the changes
    /// outpace the cadence, a period after the hold starts if that is later: the held change is
    /// then a frame of the source itself, whose next one comes within a period of it, and a hold
    /// that ended sooner would send it into the next window ahead of that frame, which would
    /// then wait in its turn. The capture sends the held change with the next change it sees, or
    /// at the time returned. Nothing is held while the frames sent fall behind the cadence
    /// (`Self::keeps_up`). A host's frames count as damage frames, and a host capture takes a
    /// held one at once as the display's content without a frame (`serve_changes`): the host
    /// copies into two buffers, one of them the content on screen, and a frame left waiting in
    /// the queue would leave it nowhere to copy the next frame the hold waits for.
    pub fn merge_until(&self, period: Duration, now: Instant) -> Option<Instant> {
        if !self.windowed || self.extra_open(period, now) || !self.keeps_up(period, now) {
            return None;
        }
        let end = self.window_end?;
        let last = self.last_damage?;
        if now >= end || !Self::input_paced(self.damage_spacing, period) {
            return None;
        }
        let until = last + period.mul_f64(PACED_INPUT_MAX_FRACTION);
        Some(if self.outpaced(period, now) {
            until.max(now + period)
        } else {
            until
        })
    }

    /// Paced in windows, when a change may take the window after the one the last frame
    /// closed: from `WINDOW_EARLY_FRACTION` of a period before it opens.
    fn window_pull(&self, period: Duration, now: Instant) -> Instant {
        self.window_end
            .map_or(now, |end| end - period.mul_f64(WINDOW_EARLY_FRACTION))
    }

    /// Settle the reserve at its old cadence before moving its checkpoint to a changed period.
    /// The first mutating tick to observe the new period is the rebase anchor: `pull_at` and
    /// `next_wake` are immutable queries, so until that tick they keep accounting at the old
    /// period. Whole and fractional old periods are both retained in the reserve rather than
    /// reset or reinterpreted at the new cadence.
    fn rebase_extra(&mut self, period: Duration, now: Instant) {
        if let Some((left, at, old_period)) = self.extra
            && old_period != period
        {
            let left = Self::extra_refill(left, at, old_period, now);
            self.extra = Some((left, now, period));
        }
    }

    fn extra_refill(left: f64, at: Instant, period: Duration, now: Instant) -> f64 {
        let periods = now.saturating_duration_since(at).as_secs_f64() / period.as_secs_f64();
        (left + periods * EXTRA_REFILL).min(EXTRA_CAP)
    }

    /// The extra frames a capture paced in windows may send at `now`.
    fn extra_frames(&self, now: Instant) -> f64 {
        self.extra.map_or(EXTRA_CAP, |(left, at, period)| {
            Self::extra_refill(left, at, period, now)
        })
    }

    /// Whether a change landing in a window a frame already took may go out as an extra frame
    /// at `now`: the reserve holds one, and the screen's changes do not outpace the cadence.
    fn extra_open(&self, period: Duration, now: Instant) -> bool {
        self.extra_frames(now) >= 1.0 && !self.outpaced(period, now)
    }

    /// Paced in windows, whether the screen's changes outpace the cadence: most of the windows
    /// lately were taken by a damage or host frame that came less than `1 - EXTRA_REFILL` of a
    /// period after the one that took a window before it (`OUTPACED_MAX`), as under a source
    /// drawing faster than the cadence by more than the refill. Such a source would spend every
    /// extra frame the reserve earns, each one of its own frames, raising the rate by the refill
    /// in frames that a display at the source's rate mostly cannot paint, so the screen gets
    /// none: its frames that land in a taken window go out with its next frame
    /// (`Self::merge_until`), and the rate stays the cadence's. A source at the cadence, give or
    /// take its jitter, or one a hair faster, keeps the extras for a change beside it, and so
    /// does a still screen.
    fn outpaced(&self, period: Duration, now: Instant) -> bool {
        self.outpacing > OUTPACED_MAX / 2 && self.keeps_up(period, now)
    }

    /// Paced in windows, whether the frames sent keep up with the cadence: their rate over the
    /// last `SENT_RATE_PERIODS` or so is within `EXTRA_REFILL` of it, and once it fell further
    /// behind, is half the refill over the cadence again, as only a capture that the cadence
    /// holds back sends. A capture holding its changes to the cadence sends a little under it,
    /// and one that does not sends the extra frames besides, so without the margin a capture that
    /// cannot reach the cadence would hold its changes whenever a run of frames brought it within
    /// the refill, and lose the frames holding costs it. A capture whose frames take longer than a period to
    /// render and encode sends fewer than the cadence whatever the source draws, and holding its
    /// changes back to the cadence would only cost it more frames (live, a host capture with its
    /// x264 encoder saturated under a 50 fps lock sent 45.7 fps held where it sent 46.6 not), so
    /// a source outpacing such a capture is not held to the cadence (`Self::outpaced`), and
    /// nothing it waits on is held for the next change (`Self::merge_until`).
    fn keeps_up(&self, period: Duration, now: Instant) -> bool {
        let share = self.sent_rate_at(period, now) * period.as_secs_f64();
        share
            >= if self.behind {
                1.0 + EXTRA_REFILL / 2.0
            } else {
                1.0 - EXTRA_REFILL
            }
    }

    /// The rate of the frames sent at `now`, each frame's weighted down exponentially, over
    /// `SENT_RATE_PERIODS` periods, by its age, and the time since the last frame counting as
    /// time without one once it is longer than a period; a capture yet to send counts as keeping
    /// the cadence.
    fn sent_rate_at(&self, period: Duration, now: Instant) -> f64 {
        let tau = period.as_secs_f64() * SENT_RATE_PERIODS;
        match (self.sent_rate, self.last_sent) {
            (Some(rate), Some(last)) => {
                let idle = now.saturating_duration_since(last).saturating_sub(period);
                rate * (-idle.as_secs_f64() / tau).exp()
            }
            _ => 1.0 / period.as_secs_f64(),
        }
    }

    /// When the timer is next due for this capture: a period after the last frame, and the
    /// grace beyond that after an input frame the input paced.
    pub fn next_due(&self, period: Duration, now: Instant) -> Instant {
        if self.windowed {
            // The end of the open window, where no change took it, unless a tick that published
            // nothing held the timer off (`Self::defer`).
            let due = self.window_end.map_or(now, |end| end + period);
            return self.deferred_until.map_or(due, |held| held.max(due));
        }
        let due = self.last_tick.map_or(now, |last| {
            last + if self.last_paced {
                period.mul_f64(1.0 + TIMER_GRACE_AFTER_PULL)
            } else {
                period
            }
        });
        self.deferred_until.map_or(due, |held| held.max(due))
    }

    /// Paced in windows, when the window `now` falls in opened: the boundary a display's vblank
    /// would fall on. None before the first frame.
    pub fn window_opened(&self, period: Duration, now: Instant) -> Option<Instant> {
        let end = self.window_end?;
        let p = period.as_nanos().max(1);
        Some(if now >= end {
            end + period * ((now - end).as_nanos() / p) as u32
        } else {
            end - period * (end - now).as_nanos().div_ceil(p) as u32
        })
    }

    /// Record a frame that carried a picture to the stream at `now`: a change, a key frame, or
    /// a streaming mode's constant-rate frame. A tick that found nothing to send is not one, so
    /// a change after it is not held for a stream period no frame took (`Self::thinned_until`).
    pub fn carried(&mut self, now: Instant) {
        self.last_carried = Some(now);
    }

    /// Until when a capture whose stream is thinner than its display, a frame every `stream` at
    /// the most, holds its next frame: a stream period after the last one that carried a picture
    /// (`Self::carried`), less `THINNED_EARLY_FRACTION`. None where it may render at `now`. The
    /// windows keep the display's own period, and the frames are taken on them as the stream's
    /// period allows.
    pub fn thinned_until(&self, stream: Duration, now: Instant) -> Option<Instant> {
        let open = self.last_carried? + stream.mul_f64(1.0 - THINNED_EARLY_FRACTION);
        (open > now).then_some(open)
    }

    /// When a frame timer armed at `now` next has to fire for a capture `Self::thinned_until`
    /// holds: a whole stream period after its last frame, or the display's next window boundary
    /// before it, where its clients' frame callbacks go out.
    pub fn thinned_wake(&self, period: Duration, stream: Duration, now: Instant) -> Instant {
        let next = self.last_carried.map_or(now, |last| last + stream);
        self.window_opened(period, now)
            .map_or(next, |opened| next.min(opened + period))
    }

    /// When a frame timer armed at `now` next has to fire for this capture. It wakes for a window
    /// still to open whether or not a change waits on it yet: a change landing later has nothing
    /// else to wake it, since a client that draws on frame callbacks goes quiet after its commit.
    /// A window already open takes a change as it lands, so only a change that could not be
    /// rendered keeps the timer close. It never sleeps past the next boundary unless a tick
    /// deferred it (`Self::defer`): a boundary is where the clients' frame callbacks go out, and
    /// a wake for something else landing after a change's pull would otherwise sleep to the end
    /// of the next window, costing a client that draws on those callbacks a frame.
    pub fn next_wake(&self, period: Duration, now: Instant, change_pending: bool) -> Instant {
        let due = self.next_due(period, now);
        let pull = self.pull_at(TickTrigger::Damage, period, now);
        let wake = if change_pending || pull > now {
            due.min(pull)
        } else {
            due
        };
        match self.window_opened(period, now) {
            Some(opened) if self.deferred_until.is_none() => wake.min(opened + period),
            _ => wake,
        }
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    const PERIOD: Duration = Duration::from_millis(20);

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    /// Paced in windows, a change is taken as it lands wherever it falls after a timer frame,
    /// and the timer frame its window would have ended on is skipped: the rate stays the
    /// cadence's.
    #[test]
    fn a_windowed_change_is_taken_as_it_lands_and_the_rate_holds() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        let mut frames = 1u32;
        let mut t = base;
        let end = base + Duration::from_secs(4);
        let mut i = 0u64;
        while t < end {
            // A change once every 5 periods, at a phase that walks through the window.
            let change = t + PERIOD * 4 + Duration::from_micros(300 + (i * 3700) % 19_500);
            i += 1;
            loop {
                let due = pace.next_due(PERIOD, t);
                if due >= change {
                    break;
                }
                t = due;
                pace.record_tick(TickTrigger::Timer, PERIOD, t, true);
                frames += 1;
            }
            let at = pace
                .pull_at(TickTrigger::Damage, PERIOD, change)
                .max(change);
            assert_eq!(at, change, "change {i} waited {:?}", at - change);
            pace.record_tick(TickTrigger::Damage, PERIOD, at, true);
            frames += 1;
            t = at;
        }
        let windows = (t - base).as_secs_f64() / PERIOD.as_secs_f64();
        assert!(
            f64::from(frames) <= windows.ceil() + 1.0,
            "{frames} frames in {windows:.1} windows"
        );
    }

    /// A second change in a window a change already took is sent as an extra frame half a
    /// period after the last, leaving the windows as they were, and once the reserve is spent
    /// waits for the next window, taken `WINDOW_EARLY_FRACTION` of a period before it opens.
    #[test]
    fn a_second_change_in_a_window_spends_the_reserve_then_waits_for_the_next() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        pace.record_tick(TickTrigger::Damage, PERIOD, at(base, 3), true);
        assert_eq!(
            pace.pull_at(TickTrigger::Damage, PERIOD, at(base, 5)),
            at(base, 13)
        );
        assert_eq!(
            pace.next_due(PERIOD, at(base, 5)),
            at(base, 40),
            "its window's timer frame is skipped"
        );
        pace.record_tick(TickTrigger::Damage, PERIOD, at(base, 13), true);
        assert_eq!(
            pace.next_due(PERIOD, at(base, 14)),
            at(base, 40),
            "the extra frame leaves the windows"
        );
        assert_eq!(
            pace.pull_at(TickTrigger::Damage, PERIOD, at(base, 14)),
            at(base, 15)
        );
        pace.record_tick(TickTrigger::Damage, PERIOD, at(base, 15), true);
        pace.record_tick(TickTrigger::Damage, PERIOD, at(base, 25), true);
        assert_eq!(
            pace.pull_at(TickTrigger::Damage, PERIOD, at(base, 26)),
            at(base, 35),
            "the reserve is spent"
        );
    }

    /// Leave the reserve nearly spent through ticks the public gate allows, without reaching
    /// into the accounting to manufacture a state a capture could not reach.
    fn spend_windowed_reserve(period: Duration, base: Instant) -> FramePace {
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, period, base, true);
        for fraction in [0.1, 0.6, 0.75, 1.25] {
            let now = base + period.mul_f64(fraction);
            assert!(pace.due(TickTrigger::Damage, period, now));
            pace.record_tick(TickTrigger::Damage, period, now, true);
        }
        pace
    }

    #[test]
    fn extra_reserve_does_not_refill_old_time_at_a_faster_cadence() {
        let base = Instant::now();
        let old_period = Duration::from_millis(100);
        let new_period = Duration::from_millis(10);
        let mut pace = spend_windowed_reserve(old_period, base);

        // The first ticks at the new rate settle the old reserve and take a window. Nearly a
        // second elapsed at the old rate must not become a whole reserve at the new one.
        pace.record_tick(TickTrigger::Timer, new_period, at(base, 1_000), true);
        pace.record_tick(TickTrigger::Damage, new_period, at(base, 1_001), true);
        assert_eq!(
            pace.pull_at(TickTrigger::Damage, new_period, at(base, 1_006)),
            base + Duration::from_micros(1_007_500),
            "the next change waits for its window rather than getting an unearned extra"
        );
    }

    #[test]
    fn extra_reserve_rebases_from_a_faster_to_a_slower_cadence() {
        let base = Instant::now();
        let old_period = Duration::from_millis(10);
        let new_period = Duration::from_millis(100);
        let mut pace = spend_windowed_reserve(old_period, base);

        // Rebase 53.75 old periods after the last extra, then record another tick at the new
        // rate. The old fraction is counted once, and the last 90 ms refill at the new period.
        pace.record_tick(TickTrigger::Timer, new_period, at(base, 550), true);
        pace.record_tick(TickTrigger::Timer, new_period, at(base, 560), false);
        let left = pace.extra_frames(at(base, 650));
        assert!(
            (left - 1.73125).abs() < 1e-9,
            "reserve was {left}, expected 1.73125"
        );
    }

    /// A source drawing at the cadence keeps its own windows through a change landing between
    /// two of its frames: each of its frames is taken as it lands.
    #[test]
    fn a_source_at_the_cadence_keeps_its_windows_through_a_stray_change() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        for k in 0..20u64 {
            let frame = at(base, 2 + 20 * k);
            assert!(
                pace.pull_at(TickTrigger::Damage, PERIOD, frame) <= frame,
                "frame {k}"
            );
            pace.record_tick(TickTrigger::Damage, PERIOD, frame, true);
            if k == 5 {
                let stray = at(base, 2 + 20 * k + 12);
                assert!(pace.pull_at(TickTrigger::Damage, PERIOD, stray) <= stray);
                pace.record_tick(TickTrigger::Damage, PERIOD, stray, true);
            }
        }
    }

    /// Changes faster than the cadence are published one a window, and no more extra frames
    /// than the reserve and its refill allow.
    #[test]
    fn windowed_changes_faster_than_the_cadence_raise_its_rate_by_the_refill_at_most() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        let (mut frames, mut changes, mut pending) = (1u32, 0u32, false);
        let mut next_change = base + PERIOD.mul_f64(0.7);
        // Stepped every 0.1 ms: a change is pending until its window opens, else the timer ends it.
        for step in 1..=20_000u32 {
            let now = base + Duration::from_micros(100) * step;
            if now >= next_change {
                pending = true;
                changes += 1;
                next_change += PERIOD.mul_f64(0.7);
            }
            if pending && now >= pace.pull_at(TickTrigger::Damage, PERIOD, now) {
                pace.record_tick(TickTrigger::Damage, PERIOD, now, true);
                pending = false;
                frames += 1;
            } else if now >= pace.next_due(PERIOD, now) {
                pace.record_tick(TickTrigger::Timer, PERIOD, now, true);
                frames += 1;
            }
        }
        // The first frame's, one for each window closed, and the extra frames.
        let closed =
            (pace.window_end.expect("windows") - base).as_secs_f64() / PERIOD.as_secs_f64();
        let extra = EXTRA_CAP + closed * EXTRA_REFILL;
        assert!(changes > 130, "{changes} changes");
        assert!(
            f64::from(frames) >= closed.round() + 1.0
                && f64::from(frames) <= closed.round() + 1.0 + extra,
            "{frames} frames over {closed:.1} windows"
        );
    }

    /// With streaming off the still ticks send nothing, and still keep the windows on the
    /// timer's schedule: a change after a still spell is taken at once.
    #[test]
    fn unsent_ticks_keep_the_windows() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        for k in 1..=10u64 {
            pace.record_tick(TickTrigger::Timer, PERIOD, at(base, 20 * k), false);
        }
        assert_eq!(pace.next_due(PERIOD, at(base, 200)), at(base, 220));
        assert!(pace.due(TickTrigger::Damage, PERIOD, at(base, 207)));
        pace.record_tick(TickTrigger::Damage, PERIOD, at(base, 207), true);
        assert_eq!(pace.next_due(PERIOD, at(base, 207)), at(base, 240));
    }

    /// A stream thinner than its display, run as the compositor's frame timer runs it, renders
    /// at the stream's rate and no faster, while the timer still wakes on every window boundary
    /// of the display, where its clients' frame callbacks go out: whether the display's rate is
    /// a whole multiple of the stream's or not.
    #[test]
    fn a_thinned_stream_renders_at_its_rate_and_wakes_on_every_display_boundary() {
        for (display_hz, stream_hz) in [(60.0, 20.0), (60.0, 45.0), (144.0, 30.0)] {
            let period = Duration::from_secs_f64(1.0 / display_hz);
            let stream = Duration::from_secs_f64(1.0 / stream_hz);
            let base = Instant::now();
            let mut pace = FramePace::windowed();
            pace.record_tick(TickTrigger::Timer, period, base, true);
            pace.carried(base);
            let (mut t, mut frames) = (base, 1u32);
            while t < base + Duration::from_secs(4) {
                let boundary = pace.window_opened(period, t).expect("a window") + period;
                let wake = match pace.thinned_until(stream, t) {
                    Some(_) => pace.thinned_wake(period, stream, t),
                    None => pace.next_wake(period, t, false),
                };
                assert!(
                    wake > t && wake <= boundary,
                    "{display_hz} Hz under {stream_hz} fps: the timer woke at {:?} for a boundary at {:?}",
                    wake - t,
                    boundary - t
                );
                t = wake;
                if pace.thinned_until(stream, t).is_none()
                    && pace.due(TickTrigger::Timer, period, t)
                {
                    pace.record_tick(TickTrigger::Timer, period, t, true);
                    pace.carried(t);
                    frames += 1;
                }
            }
            let rate = f64::from(frames - 1) / (t - base).as_secs_f64();
            assert!(
                (rate - stream_hz).abs() <= stream_hz * 0.02,
                "{display_hz} Hz under {stream_hz} fps rendered {rate:.2} fps"
            );
        }
    }

    /// A thinned stream holds a change for a stream period after the last frame that carried a
    /// picture, and not after a tick that found nothing to send: a still screen's next change
    /// goes as it lands.
    #[test]
    fn a_thinned_stream_holds_a_change_only_behind_a_frame_it_sent() {
        let base = Instant::now();
        let stream = Duration::from_millis(100);
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        assert_eq!(pace.thinned_until(stream, at(base, 2)), None);
        pace.carried(at(base, 2));
        assert_eq!(
            pace.thinned_until(stream, at(base, 3)),
            Some(at(base, 100)),
            "a change behind a frame sent waits a stream period, less the early share"
        );
        assert_eq!(pace.thinned_until(stream, at(base, 100)), None);
        pace.record_tick(TickTrigger::Timer, PERIOD, at(base, 140), true);
        assert_eq!(
            pace.thinned_until(stream, at(base, 141)),
            None,
            "an empty tick holds nothing back"
        );
    }

    /// The compositor asks `due` rather than `pull_at`: paced in windows, a change is due as
    /// its window opens and not before, and the timer at the open window's end.
    #[test]
    fn windowed_due_follows_the_windows() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        // The window after the timer's frame is open at once.
        assert!(pace.due(TickTrigger::Damage, PERIOD, at(base, 3)));
        assert!(pace.due(TickTrigger::Input, PERIOD, at(base, 3)));
        assert!(!pace.due(TickTrigger::Timer, PERIOD, at(base, 3)));
        // A change takes it; the next is an extra frame from half a period on, at 13 ms.
        pace.ticked(TickTrigger::Damage, PERIOD, at(base, 3), false);
        assert!(!pace.due(TickTrigger::Damage, PERIOD, at(base, 12)));
        assert_eq!(
            pace.pull_at(TickTrigger::Damage, PERIOD, at(base, 12)),
            at(base, 13)
        );
        assert!(pace.due(TickTrigger::Damage, PERIOD, at(base, 20)));
        // The timer skips the window the change took and ends the next one, at 40 ms, a
        // little early counting.
        assert!(!pace.due(TickTrigger::Timer, PERIOD, at(base, 20)));
        assert!(pace.due(TickTrigger::Timer, PERIOD, at(base, 39)));
    }

    /// A tick that published nothing holds the timer off in windows too (host capture with no
    /// fresh frame), and the next frame lifts the hold.
    #[test]
    fn windowed_timer_keeps_a_deferral() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        pace.defer(at(base, 70));
        assert_eq!(pace.next_due(PERIOD, at(base, 21)), at(base, 70));
        assert!(!pace.due(TickTrigger::Timer, PERIOD, at(base, 40)));
        pace.ticked(TickTrigger::HostFrame, PERIOD, at(base, 45), false);
        assert_eq!(pace.next_due(PERIOD, at(base, 46)), at(base, 80));
    }

    /// The compositor's loop: the timer is armed only when it fires, a little late as a real
    /// timer does, a client commits `draws` after each frame's callback and then waits for the
    /// next, and a commit in an open window is served as it lands. The frames a run renders in
    /// two seconds at 50 fps.
    fn frames_of_a_callback_client(draws: Duration) -> u32 {
        let base = Instant::now();
        let end = base + Duration::from_secs(2);
        let mut pace = FramePace::windowed();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        let mut frames = 1;
        let late = Duration::from_micros(100);
        let mut fires = pace.next_wake(PERIOD, base, false) + late;
        let mut commit = Some(base + draws);
        let mut pending = false;
        loop {
            let now = commit.map_or(fires, |c| c.min(fires));
            if now >= end {
                return frames;
            }
            let fired = now == fires;
            if commit == Some(now) {
                commit = None;
                pending = true;
            }
            let trigger = if pending && pace.due(TickTrigger::Damage, PERIOD, now) {
                Some(TickTrigger::Damage)
            } else if fired && pace.due(TickTrigger::Timer, PERIOD, now) {
                Some(TickTrigger::Timer)
            } else {
                None
            };
            if let Some(trigger) = trigger {
                pace.ticked(trigger, PERIOD, now, false);
                frames += 1;
                pending = false;
                commit = Some(now + draws);
            }
            if fired {
                fires = pace.next_wake(PERIOD, now, pending).max(now) + late;
            }
        }
    }

    /// A client that waits for its callback goes quiet after its commit, so only the timer can
    /// take a commit that landed in a window a frame already took: it wakes as each window opens,
    /// and the client keeps the cadence however early in the period it commits, and the extra
    /// frames at most. A commit taken ahead of its window may take the one that ends just past
    /// the run, one frame more.
    #[test]
    fn a_client_drawing_on_frame_callbacks_keeps_the_cadence() {
        let most = 102.0 + EXTRA_CAP + 100.0 * EXTRA_REFILL;
        for draws_us in [100, 2_000, 10_000, 19_000] {
            let frames = frames_of_a_callback_client(Duration::from_micros(draws_us));
            assert!(
                frames >= 99 && f64::from(frames) <= most,
                "{frames} frames in two seconds at 50 fps, drawing {draws_us} us"
            );
        }
    }

    /// The window a moment falls in opened on the boundary before it, whichever frame closed the
    /// last window: a timer's at the window's end or a change's as it landed.
    #[test]
    fn a_window_opens_on_its_boundary() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        assert_eq!(pace.window_opened(PERIOD, base), None);
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        assert_eq!(pace.window_opened(PERIOD, at(base, 1)), Some(base));
        pace.ticked(TickTrigger::Damage, PERIOD, at(base, 3), false);
        assert_eq!(pace.window_opened(PERIOD, at(base, 4)), Some(base));
        assert_eq!(pace.window_opened(PERIOD, at(base, 20)), Some(at(base, 20)));
        assert_eq!(pace.window_opened(PERIOD, at(base, 45)), Some(at(base, 40)));
    }

    /// With nothing waiting the timer sleeps past a window already open to its end, so a still
    /// screen does not spin it, and a change a frame could not take keeps it close.
    #[test]
    fn the_timer_wakes_for_an_opening_window_and_not_an_open_one() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        assert_eq!(pace.next_wake(PERIOD, at(base, 1), false), at(base, 20));
        assert!(pace.next_wake(PERIOD, at(base, 1), true) <= at(base, 1));
        pace.ticked(TickTrigger::Damage, PERIOD, at(base, 3), false);
        assert_eq!(pace.next_wake(PERIOD, at(base, 4), false), at(base, 13));
        pace.defer(at(base, 70));
        assert_eq!(pace.next_wake(PERIOD, at(base, 4), false), at(base, 13));
        assert_eq!(pace.next_wake(PERIOD, at(base, 21), false), at(base, 70));
    }

    /// A wake for something else, landing after a change's pull and before the next boundary,
    /// still wakes the timer at that boundary, where the clients' frame callbacks go out.
    #[test]
    fn a_wake_between_the_pull_and_the_boundary_still_wakes_at_the_boundary() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        pace.ticked(TickTrigger::Damage, PERIOD, at(base, 3), false);
        assert_eq!(pace.next_wake(PERIOD, at(base, 4), false), at(base, 13));
        assert_eq!(pace.next_wake(PERIOD, at(base, 14), false), at(base, 20));
        assert_eq!(pace.next_wake(PERIOD, at(base, 19), false), at(base, 20));
    }

    /// A timer that fires late, as a busy capture or compositor thread makes it, still ends the
    /// window it was due for: streaming, the frames sent in 1000 periods stay 1000 whether the
    /// ticks come on time or up to 0.9 of a period late (moving the grid to each late tick lost
    /// 9% of them at 0.6 and 23% at 0.9).
    #[test]
    fn late_timer_ticks_keep_the_rate() {
        let base = Instant::now();
        for max_late in [0.0, 0.3, 0.6, 0.9] {
            let mut pace = FramePace::windowed();
            pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
            let (mut seed, mut frames) = (12345u64, 1);
            loop {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let late = (seed >> 33) as f64 / (1u64 << 31) as f64 * max_late;
                let at = pace.next_due(PERIOD, base) + PERIOD.mul_f64(late);
                if at > base + PERIOD * 1000 {
                    break;
                }
                pace.record_tick(TickTrigger::Timer, PERIOD, at, true);
                frames += 1;
            }
            assert!(
                (1000..=1001).contains(&frames),
                "{frames} frames at up to {max_late} late"
            );
        }
    }

    /// A screen changing a little slower than the cadence, captured by a loop whose encode now
    /// and then runs past a period: a change taken after the open window's timer was due ends
    /// that window, as a late timer tick does, so 1000 periods still send 1000 frames (closing
    /// the window it landed in gave up the overdue one, 924 frames here).
    #[test]
    fn a_change_taken_late_keeps_the_rate() {
        let base = Instant::now();
        let end = base + PERIOD * 1000;
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        let (mut t, mut frames, mut taken, mut k) = (base, 1, base, 0u32);
        let mut change = base;
        while t < end {
            // The loop's wait: a pending change once the window opens, else the timer.
            let due = pace.next_due(PERIOD, t);
            let start = t.max(pace.pull_at(TickTrigger::Damage, PERIOD, t).min(due));
            while change <= taken {
                change += PERIOD.mul_f64(1.3);
            }
            let (now, trigger) = if change <= due.max(start) {
                (start.max(change), TickTrigger::Damage)
            } else {
                (due.max(t), TickTrigger::Timer)
            };
            if now > end {
                break;
            }
            taken = now;
            pace.record_tick(trigger, PERIOD, now, true);
            frames += 1;
            k += 1;
            t = now + PERIOD.mul_f64(if k % 6 == 0 { 1.25 } else { 0.77 });
        }
        assert!(
            (999..=1001).contains(&frames),
            "{frames} frames in 1000 periods"
        );
    }

    /// The earliest pull and the pull gate agree, so a caller may wait for the one and skip
    /// the other: a fresh capture pulls at once, a full budget buys half a period, and a spent
    /// one leaves the timer its whole period.
    #[test]
    fn the_earliest_pull_is_the_instant_the_gate_opens() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        assert_eq!(
            pace.pull_at(TickTrigger::Damage, PERIOD, base),
            base,
            "a fresh capture waits for nothing"
        );
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        let earliest = pace.pull_at(TickTrigger::Damage, PERIOD, base);
        assert_eq!(earliest, at(base, 10), "a whole budget buys half a period");
        assert!(pace.due(TickTrigger::Damage, PERIOD, earliest));
        assert!(!pace.due(
            TickTrigger::Damage,
            PERIOD,
            earliest - Duration::from_millis(1)
        ));
        pace.ticked(TickTrigger::Damage, PERIOD, earliest, false);
        assert_eq!(
            pace.pull_at(TickTrigger::Damage, PERIOD, earliest),
            at(base, 30),
            "a spent budget waits the period out"
        );
    }

    #[test]
    fn a_fresh_capture_is_due_at_once() {
        let pace = FramePace::default();
        let now = Instant::now();
        assert!(pace.due(TickTrigger::Timer, PERIOD, now));
        assert!(pace.due(TickTrigger::Input, PERIOD, now));
        assert_eq!(pace.next_due(PERIOD, now), now);
    }

    #[test]
    fn the_timer_ticks_at_its_period_with_jitter_slack() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        assert!(!pace.due(TickTrigger::Timer, PERIOD, at(base, 17)));
        assert!(pace.due(TickTrigger::Timer, PERIOD, at(base, 18)));
        assert_eq!(pace.next_due(PERIOD, at(base, 5)), at(base, 20));
    }

    #[test]
    fn input_pulls_a_frame_forward_from_a_budget() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        assert!(
            !pace.due(TickTrigger::Input, PERIOD, at(base, 9)),
            "under half a period waits for the timer"
        );
        assert!(pace.due(TickTrigger::Input, PERIOD, at(base, 10)));
        pace.ticked(TickTrigger::Input, PERIOD, at(base, 10), false);
        assert_eq!(
            pace.next_due(PERIOD, at(base, 10)),
            at(base, 30),
            "a pull off the cadence leaves the timer its period"
        );
        assert!(pace.due(TickTrigger::Timer, PERIOD, at(base, 30)));
        assert!(
            !pace.due(TickTrigger::Input, PERIOD, at(base, 25)),
            "the budget is spent for a second pull"
        );
        assert!(
            pace.due(TickTrigger::Input, PERIOD, at(base, 30)),
            "a whole period on, input takes the due frame"
        );
        pace.ticked(TickTrigger::Input, PERIOD, at(base, 30), false);
        // About 4 ms refilled by now: a pull of 10 ms does not fit, one of 3 ms does.
        pace.ticked(TickTrigger::Timer, PERIOD, at(base, 120), false);
        assert!(
            !pace.due(TickTrigger::Input, PERIOD, at(base, 130)),
            "a whole pull needs the whole budget back"
        );
        assert!(
            pace.due(TickTrigger::Input, PERIOD, at(base, 137)),
            "a small pull fits what refilled"
        );
        pace.ticked(TickTrigger::Input, PERIOD, at(base, 137), false);
        pace.ticked(TickTrigger::Timer, PERIOD, at(base, 500), false);
        assert!(
            pace.due(TickTrigger::Input, PERIOD, at(base, 510)),
            "the budget is whole again"
        );
    }

    #[test]
    fn input_a_hair_slower_than_the_cadence_renders_every_move() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        // A client pacing at 20.4 ms against a 20 ms period: its first move lands late in the
        // period and pulls its frame; each later move lands after a whole period and renders
        // at once, and no timer tick falls between two of them.
        let spacing = Duration::from_micros(20_400);
        assert!(FramePace::input_paced(Some(spacing), PERIOD));
        let mut t = 16.0;
        pace.ticked(TickTrigger::Input, PERIOD, at(base, 16), true);
        for _ in 0..50 {
            t += 20.4;
            let now = base + Duration::from_micros((t * 1000.0) as u64);
            assert!(
                pace.next_due(PERIOD, now) > now,
                "no timer frame slipped in ahead of the move"
            );
            assert!(
                pace.due(TickTrigger::Input, PERIOD, now),
                "the move renders its own frame"
            );
            pace.ticked(TickTrigger::Input, PERIOD, now, true);
        }
        let stopped = base + Duration::from_micros((t * 1000.0) as u64);
        assert_eq!(
            pace.next_due(PERIOD, stopped),
            stopped + Duration::from_millis(25),
            "once the moves stop, the timer resumes after the grace"
        );
    }

    #[test]
    fn a_pull_that_arrives_late_pays_the_budget_back() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        pace.ticked(TickTrigger::Input, PERIOD, at(base, 10), true);
        assert!(
            !pace.due(TickTrigger::Input, PERIOD, at(base, 25)),
            "the budget is spent"
        );
        pace.ticked(TickTrigger::Input, PERIOD, at(base, 40), true);
        assert!(
            pace.due(TickTrigger::Input, PERIOD, at(base, 50)),
            "a pull 10 ms late earned a 10 ms pull back"
        );
    }

    #[test]
    fn only_input_at_the_cadence_holds_the_timer_back() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        assert!(
            !FramePace::input_paced(Some(Duration::from_millis(7)), PERIOD),
            "a 143 Hz client is not paced at 50 Hz"
        );
        assert!(
            !FramePace::input_paced(Some(Duration::from_millis(40)), PERIOD),
            "nor is one at half the rate"
        );
        assert!(!FramePace::input_paced(None, PERIOD), "nor no input at all");
        pace.ticked(TickTrigger::Input, PERIOD, at(base, 12), false);
        assert_eq!(
            pace.next_due(PERIOD, at(base, 12)),
            at(base, 32),
            "an unpaced pull leaves the timer its period"
        );
        pace.ticked(TickTrigger::Input, PERIOD, at(base, 32), true);
        assert_eq!(
            pace.next_due(PERIOD, at(base, 32)),
            at(base, 57),
            "a paced one adds the grace"
        );
        pace.ticked(TickTrigger::HostFrame, PERIOD, at(base, 57), true);
        assert_eq!(
            pace.next_due(PERIOD, at(base, 57)),
            at(base, 77),
            "a host frame never does"
        );
    }

    #[test]
    fn damage_at_the_cadence_renders_every_frame_through_vblank_jitter() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        // An application presenting on a 20 ms vblank that fires on a millisecond grid, so its
        // frames land 19, 20, or 21 ms apart: each is published as it lands, and no timer
        // tick falls between two of them once the spacing reads as paced.
        let steps = [21, 19, 20, 21, 21, 19, 20, 19, 21, 20];
        let mut t = 0u64;
        pace.ticked(TickTrigger::Damage, PERIOD, at(base, t), false);
        for (i, step) in steps.iter().cycle().take(60).enumerate() {
            t += step;
            let now = at(base, t);
            if i >= 2 {
                assert!(
                    pace.next_due(PERIOD, now) > now,
                    "no timer frame slipped in ahead of frame {i}"
                );
            }
            assert!(
                pace.due(TickTrigger::Damage, PERIOD, now),
                "frame {i} renders as it lands"
            );
            pace.ticked(TickTrigger::Damage, PERIOD, now, false);
        }
        assert_eq!(
            pace.next_due(PERIOD, at(base, t)),
            at(base, t + 25),
            "once it stops, the timer resumes after the grace"
        );
    }

    #[test]
    fn damage_off_the_cadence_leaves_the_timer_its_period() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        // A pointer sprite moving at 125 Hz against a 20 ms period.
        for i in 0..40 {
            pace.ticked(TickTrigger::Damage, PERIOD, at(base, 8 * i), false);
        }
        assert_eq!(pace.next_due(PERIOD, at(base, 312)), at(base, 332));
    }

    #[test]
    fn a_host_frame_pulls_forward_like_input() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        assert!(
            !pace.due(TickTrigger::HostFrame, PERIOD, at(base, 9)),
            "under half a period waits for the timer"
        );
        assert!(pace.due(TickTrigger::HostFrame, PERIOD, at(base, 10)));
        pace.ticked(TickTrigger::HostFrame, PERIOD, at(base, 10), false);
        assert_eq!(
            pace.next_due(PERIOD, at(base, 10)),
            at(base, 30),
            "the cadence follows the host's frames"
        );
        assert!(
            !pace.due(TickTrigger::Timer, PERIOD, at(base, 20)),
            "the old phase's tick is skipped"
        );
        assert!(
            !pace.due(TickTrigger::HostFrame, PERIOD, at(base, 25)),
            "the budget is spent for a second pull"
        );
        assert!(
            pace.due(TickTrigger::HostFrame, PERIOD, at(base, 30)),
            "a whole period on, the frame is due"
        );
    }

    #[test]
    fn a_deferred_tick_holds_the_timer_without_counting_a_frame() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        pace.defer(at(base, 30));
        assert_eq!(
            pace.next_due(PERIOD, at(base, 20)),
            at(base, 30),
            "the timer waits where it was held to"
        );
        assert!(
            pace.due(TickTrigger::HostFrame, PERIOD, at(base, 21)),
            "a frame a period on is still due at once"
        );
        pace.ticked(TickTrigger::HostFrame, PERIOD, at(base, 21), false);
        assert_eq!(
            pace.next_due(PERIOD, at(base, 21)),
            at(base, 41),
            "a rendered frame lifts the hold"
        );
    }

    #[test]
    fn a_timer_that_wakes_late_keeps_its_rate() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        let end = base + Duration::from_secs(2);
        let (mut frames, mut t) = (0, base);
        loop {
            t = pace.next_due(PERIOD, t) + Duration::from_micros(700);
            if t >= end {
                break;
            }
            assert!(pace.due(TickTrigger::Timer, PERIOD, t));
            pace.ticked(TickTrigger::Timer, PERIOD, t, false);
            frames += 1;
        }
        assert!(
            (99..=100).contains(&frames),
            "{frames} frames in two seconds at 50 fps"
        );
    }

    #[test]
    fn a_stalled_timer_starts_its_cadence_again_rather_than_catch_up() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        pace.ticked(TickTrigger::Timer, PERIOD, base, false);
        pace.ticked(TickTrigger::Timer, PERIOD, at(base, 75), false);
        assert_eq!(
            pace.next_due(PERIOD, at(base, 75)),
            at(base, 95),
            "a tick a period and more late counts from when it ran"
        );
    }

    /// The X11 capture's wait: the earliest a damage pull may render, else the timer, with a
    /// change always waiting to be read, as a screen redrawn faster than the cadence has.
    #[test]
    fn damage_faster_than_the_period_holds_the_rate() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        let end = base + Duration::from_secs(2);
        let (mut frames, mut t) = (0, base);
        loop {
            let due = pace.next_due(PERIOD, t);
            t = pace.pull_at(TickTrigger::Damage, PERIOD, t).min(due).max(t);
            if t >= end {
                break;
            }
            pace.ticked(TickTrigger::Damage, PERIOD, t, false);
            frames += 1;
            t += Duration::from_micros(100);
        }
        assert!(
            (100..=101).contains(&frames),
            "{frames} frames in two seconds at 50 fps"
        );
    }

    /// The X11 captures' wait on a screen that stands still between changes: their still ticks
    /// give each change the whole pull, so a change is due as it lands from half a period after
    /// a tick on, however many came before it (counted without it, the changes spent the budget
    /// and waited for the timer), and where the still ticks were sent the frame after it waits a
    /// whole period. It holds whether a still tick sends a frame (streaming mode, and XShm
    /// always) or publishes nothing.
    #[test]
    fn changes_between_still_periods_pull_as_a_fresh_capture_does() {
        for sent in [true, false] {
            changes_between_still_periods_pull(sent);
        }
    }

    fn changes_between_still_periods_pull(sent: bool) {
        let base = Instant::now();
        let mut pace = FramePace::default();
        // A capture's first frame is always sent.
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        let mut t = base;
        for i in 0..40u32 {
            let change = t + PERIOD * 16 + Duration::from_micros(500 + u64::from(i) * 470 % 19_000);
            let mut tick = t;
            loop {
                let due = pace.next_due(PERIOD, t);
                if due >= change {
                    break;
                }
                t = due;
                tick = t;
                pace.record_tick(TickTrigger::Timer, PERIOD, t, sent);
            }
            let at = pace
                .pull_at(TickTrigger::Damage, PERIOD, change)
                .max(change);
            assert!(
                at <= change.max(tick + PERIOD / 2),
                "change {i} (still ticks sent: {sent}) waited {:?}",
                at - change
            );
            pace.record_tick(TickTrigger::Damage, PERIOD, at, true);
            // Where the still ticks were sent, the pull spent a fresh capture's budget whole; where
            // none was, the change came a still spell after the last frame, which refilled it. The
            // first change follows the first frame, which is sent on a screen still till then.
            let left = if sent || i == 0 {
                Duration::ZERO
            } else {
                PERIOD / 2
            };
            assert_eq!(
                pace.pull_at(TickTrigger::Damage, PERIOD, at),
                at + PERIOD - left,
                "the change after change {i} (still ticks sent: {sent}) borrows {left:?}"
            );
            t = at;
        }
    }

    /// The screen stands still only once a period and a half has passed without a change: the
    /// timer's tick after a change's frame, graced or not, still counts as a frame.
    #[test]
    fn the_screen_is_still_a_period_and_a_half_after_its_last_change() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        assert!(pace.still(PERIOD, base), "a capture with no change yet");
        pace.ticked(TickTrigger::Damage, PERIOD, base, false);
        assert!(
            !pace.still(PERIOD, at(base, 25)),
            "the graced timer's tick after a change's frame"
        );
        assert!(!pace.still(PERIOD, at(base, 29)));
        assert!(pace.still(PERIOD, at(base, 30)), "a period and a half on");
    }

    #[test]
    fn input_faster_than_the_period_raises_the_rate_by_the_refill_at_most() {
        let base = Instant::now();
        let mut pace = FramePace::default();
        let end = base + Duration::from_secs(2);
        let (mut frames, mut next_input, mut next_timer) = (0, base, base);
        loop {
            let t = next_input.min(next_timer);
            if t >= end {
                break;
            }
            if t == next_timer {
                if pace.due(TickTrigger::Timer, PERIOD, t) {
                    pace.ticked(TickTrigger::Timer, PERIOD, t, false);
                    frames += 1;
                }
                next_timer = pace.next_due(PERIOD, t);
            }
            if t == next_input {
                if pace.due(TickTrigger::Input, PERIOD, t) {
                    pace.ticked(TickTrigger::Input, PERIOD, t, false);
                    frames += 1;
                    next_timer = pace.next_due(PERIOD, t);
                }
                next_input = t + Duration::from_millis(7);
            }
        }
        assert!(
            (100..=104).contains(&frames),
            "{frames} frames in two seconds at 50 fps"
        );
    }

    /// One run of the virtual-time harness (`simulate`): a source drawing at `src_hz` (none at
    /// 0) from `phase` seconds, each frame up to `src_jitter` seconds either side of its slot,
    /// as a framebuffer server's millisecond vblank timer puts it, and keystrokes every
    /// `key_every` seconds (none at 0) from 0.2 s, each drawn 2 ms after the key and each
    /// interval up to `key_jitter` of itself longer or shorter, under a capture paced in windows
    /// at `cap_fps`, for `secs` seconds, each change's frame recorded as `trigger`.
    #[derive(Clone, Copy)]
    struct Sim {
        trigger: TickTrigger,
        /// Host capture only: a host frame landing where no frame may go and that the pacing
        /// would hold is taken as the content on screen without a frame, freeing the host's
        /// copy, and published with the next frame or at the hold's end.
        retain: bool,
        /// How long each frame keeps the capture busy (render and encode), in seconds.
        busy: f64,
        src_hz: f64,
        cap_fps: f64,
        key_every: f64,
        phase: f64,
        src_jitter: f64,
        key_jitter: f64,
        secs: f64,
    }

    impl Sim {
        fn new(src_hz: f64, cap_fps: f64, key_every: f64) -> Self {
            Self {
                trigger: TickTrigger::Damage,
                retain: false,
                busy: 0.0,
                src_hz,
                cap_fps,
                key_every,
                phase: 0.0031,
                src_jitter: 0.0,
                key_jitter: 0.0,
                secs: 10.0,
            }
        }
    }

    /// What a run of the harness sent: the frames, how long each of the source's frames and
    /// each keystroke waited to go out (ms), the source frames a 60 Hz display showed, and the
    /// frames sent in each 5 s of the run.
    #[derive(Default)]
    struct SimRun {
        frames: u32,
        painted: u32,
        src_wait: Vec<f64>,
        key_wait: Vec<f64>,
        src_frames: u32,
        src_shown: u32,
        buckets: Vec<u32>,
        secs: f64,
    }

    impl SimRun {
        fn add(&mut self, other: SimRun) {
            self.frames += other.frames;
            self.painted += other.painted;
            self.src_wait.extend(other.src_wait);
            self.key_wait.extend(other.key_wait);
            self.src_frames += other.src_frames;
            self.src_shown += other.src_shown;
            self.buckets.extend(other.buckets);
            self.secs += other.secs;
        }

        fn fps(&self) -> f64 {
            f64::from(self.frames) / self.secs
        }

        fn quantile(v: &[f64], q: f64) -> f64 {
            let mut v = v.to_vec();
            v.sort_by(f64::total_cmp);
            v.get(((v.len().max(1) - 1) as f64 * q).round() as usize)
                .copied()
                .unwrap_or(0.0)
        }

        fn src(&self, q: f64) -> f64 {
            Self::quantile(&self.src_wait, q)
        }

        fn key(&self, q: f64) -> f64 {
            Self::quantile(&self.key_wait, q)
        }

        /// The highest rate any 5 s of the run sent at.
        fn peak_fps(&self) -> f64 {
            self.buckets
                .iter()
                .copied()
                .max()
                .map_or(0.0, |n| f64::from(n) / 5.0)
        }
    }

    /// A deterministic uniform draw in [-1, 1).
    fn wobble(seed: &mut u64) -> f64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    }

    /// Drive a capture paced in windows through `sim` in 0.1 ms steps of virtual time, as the
    /// X11 capture loop drives it (`x11::wait_for_frame`): a change pending once its pull comes
    /// goes out at once, unless the pacing holds it for a source's next frame
    /// (`FramePace::merge_until`), in which case it goes out with the next change or at the
    /// hold's end, whichever comes first; with nothing pending the timer ticks at its due time,
    /// and every tick is published (XShm). A 60 Hz display shows the last frame to arrive
    /// before each vblank, 5 ms after the frame is sent.
    fn simulate(sim: Sim) -> SimRun {
        let base = Instant::now();
        let period = Duration::from_secs_f64(1.0 / sim.cap_fps);
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, period, base, true);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ sim.phase.to_bits();
        let src_at =
            |k: f64, seed: &mut u64| sim.phase + k / sim.src_hz + sim.src_jitter * wobble(seed);
        let mut src_k = 0.0;
        let mut next_src = if sim.src_hz > 0.0 {
            src_at(0.0, &mut seed).max(0.0)
        } else {
            f64::MAX
        };
        let mut next_key = if sim.key_every > 0.0 { 0.2 } else { f64::MAX };
        let (mut src, mut keys, mut drawn): (Vec<(f64, u32)>, Vec<f64>, Vec<f64>) =
            Default::default();
        let mut run = SimRun {
            secs: sim.secs,
            ..SimRun::default()
        };
        // Each sent frame's time, and the newest source frame it carries.
        let mut sent_frames: Vec<(f64, Option<u32>)> = Vec::new();
        let mut hold: Option<(f64, Instant)> = None;
        let host = sim.trigger == TickTrigger::HostFrame;
        let mut retained: Vec<(f64, u32)> = Vec::new();
        let mut retain_until: Option<Instant> = None;
        let mut busy_until = 0.0;
        for i in 1..=(sim.secs / 1e-4) as u32 {
            let t = f64::from(i) * 1e-4;
            let now = base + Duration::from_micros(100) * i;
            while t >= next_src {
                // A host capture copies into two buffers, one the frame on screen: while a frame
                // it delivered waits untaken it copies nothing, and the host's frames go by.
                if !(host && !src.is_empty()) {
                    src.push((next_src, run.src_frames));
                }
                run.src_frames += 1;
                src_k += 1.0;
                next_src = src_at(src_k, &mut seed).max(next_src);
            }
            while t >= next_key {
                drawn.push(next_key + 0.002);
                next_key += sim.key_every * (1.0 + sim.key_jitter * wobble(&mut seed));
            }
            drawn.retain(|&d| {
                (t < d) || {
                    keys.push(d);
                    false
                }
            });
            if t < busy_until {
                continue;
            }
            let pending = !src.is_empty() || !keys.is_empty();
            let pulled = pending && now >= pace.pull_at(sim.trigger, period, now);
            // Under host capture a frame is rendered as a host frame as it arrives where its
            // window allows, and otherwise served later as a change (`serve_changes`), which
            // alone may be held.
            let arriving = host && src.first().is_some_and(|f| t - f.0 < 1e-4 - 1e-9);
            let trigger = if host && !arriving {
                TickTrigger::Damage
            } else {
                sim.trigger
            };
            if sim.retain && arriving && !pulled {
                let due = pace.next_due(period, now);
                if let Some(until) = pace.merge_until(period, now) {
                    retained.append(&mut src);
                    retain_until = Some(retain_until.unwrap_or(until.min(due)));
                }
            }
            let pending = !src.is_empty() || !keys.is_empty();
            let pulled = pulled && pending;
            let publish = !retained.is_empty()
                && (retain_until.is_some_and(|until| now >= until)
                    || now >= pace.next_due(period, now));
            if pulled && hold.is_none() && !arriving && !(host && sim.retain) {
                let due = pace.next_due(period, now);
                hold = pace
                    .merge_until(period, now)
                    .map(|until| (t, until.min(due)));
            }
            let held = hold.is_some_and(|(since, until)| {
                now < until
                    && !src
                        .iter()
                        .map(|s| s.0)
                        .chain(keys.iter().copied())
                        .any(|a| a > since)
            });
            let sent = if pulled && (arriving || !held) {
                pace.record_tick(trigger, period, now, true);
                true
            } else if publish {
                pace.record_tick(sim.trigger, period, now, true);
                true
            } else if !pending && now >= pace.next_due(period, now) {
                pace.record_tick(TickTrigger::Timer, period, now, true);
                false
            } else {
                false
            };
            if sent {
                busy_until = t + sim.busy;
                hold = None;
                retain_until = None;
                src.splice(0..0, retained.drain(..));
                run.frames += 1;
                let bucket = (t / 5.0) as usize;
                if run.buckets.len() <= bucket {
                    run.buckets.resize(bucket + 1, 0);
                }
                run.buckets[bucket] += 1;
                sent_frames.push((t, src.last().map(|s| s.1)));
                run.src_wait.extend(src.drain(..).map(|s| (t - s.0) * 1e3));
                run.key_wait.extend(keys.drain(..).map(|k| (t - k) * 1e3));
            }
        }
        // Whole 5 s buckets only.
        run.buckets.truncate((sim.secs / 5.0) as usize);
        let display = 1.0 / 60.0;
        let slot = |t: f64| ((t + 0.005 - 0.0037) / display).floor() as i64;
        for (i, &(t, newest)) in sent_frames.iter().enumerate() {
            if sent_frames
                .get(i + 1)
                .is_none_or(|next| slot(next.0) != slot(t))
            {
                run.painted += 1;
                run.src_shown += u32::from(newest.is_some());
            }
        }
        run
    }

    /// `simulate` at each of three phases of the source against the windows, pooled.
    fn simulate_phases(sim: Sim) -> SimRun {
        let mut run = SimRun::default();
        for phase in [0.0031, 0.008, 0.014] {
            run.add(simulate(Sim { phase, ..sim }));
        }
        run
    }

    /// What a source drawing at `src_hz` and keystrokes every `key_every` seconds get from a
    /// capture paced in windows at `cap_fps` (`simulate`): the frames sent a second, and the
    /// median wait of the source's frames and of the keystrokes, in milliseconds.
    fn drive(src_hz: f64, cap_fps: f64, key_every: f64, phase: f64, secs: f64) -> (f64, f64, f64) {
        let run = simulate(Sim {
            phase,
            secs,
            ..Sim::new(src_hz, cap_fps, key_every)
        });
        (run.fps(), run.src(0.5), run.key(0.5))
    }

    /// The table the windowed pacer's extra-frame reserve is weighed by: run with
    /// `cargo test -p pixelflux --lib pace_report -- --ignored --nocapture`. Each row pools the
    /// source at three phases against the windows, 60 s each; "keys ±25 %" stretches or shrinks
    /// each interval between keystrokes by up to a quarter, so they land at every phase of the
    /// source.
    #[test]
    #[ignore = "a report, not a check"]
    fn pace_report() {
        let host = |sim: Sim| Sim {
            trigger: TickTrigger::HostFrame,
            ..sim
        };
        let rows: [(&str, Sim); 30] = [
            ("60 Hz at 60, keys 0.7 s", Sim::new(60.0, 60.0, 0.7)),
            (
                "60 Hz at 60, keys 0.7 s ±25 %",
                Sim {
                    key_jitter: 0.25,
                    ..Sim::new(60.0, 60.0, 0.7)
                },
            ),
            ("60 Hz at 60, keys 0.15 s", Sim::new(60.0, 60.0, 0.15)),
            (
                "60 Hz at 60, keys 0.15 s ±25 %",
                Sim {
                    key_jitter: 0.25,
                    ..Sim::new(60.0, 60.0, 0.15)
                },
            ),
            (
                "60 Hz ±1 ms at 60, keys 0.7 s ±25 %",
                Sim {
                    src_jitter: 0.001,
                    key_jitter: 0.25,
                    ..Sim::new(60.0, 60.0, 0.7)
                },
            ),
            ("60 Hz over 57", Sim::new(60.0, 57.0, 0.0)),
            (
                "60 Hz ±1 ms over 57",
                Sim {
                    src_jitter: 0.001,
                    ..Sim::new(60.0, 57.0, 0.0)
                },
            ),
            (
                "60 Hz over 57, keys 0.7 s ±25 %",
                Sim {
                    key_jitter: 0.25,
                    ..Sim::new(60.0, 57.0, 0.7)
                },
            ),
            (
                "host, held queued, 60 Hz over 57",
                host(Sim::new(60.0, 57.0, 0.0)),
            ),
            (
                "host, held queued, 60 Hz ±1 ms over 57",
                host(Sim {
                    src_jitter: 0.001,
                    ..Sim::new(60.0, 57.0, 0.0)
                }),
            ),
            (
                "host, held queued, 60 Hz at 60",
                host(Sim::new(60.0, 60.0, 0.0)),
            ),
            (
                "host, held queued, 60 Hz ±1 ms at 60",
                host(Sim {
                    src_jitter: 0.001,
                    ..Sim::new(60.0, 60.0, 0.0)
                }),
            ),
            (
                "host, held queued, 60 Hz over 50",
                host(Sim::new(60.0, 50.0, 0.0)),
            ),
            (
                "host, retained, 60 Hz over 57",
                Sim {
                    retain: true,
                    ..host(Sim::new(60.0, 57.0, 0.0))
                },
            ),
            (
                "host, retained, 60 Hz ±1 ms over 57",
                Sim {
                    retain: true,
                    ..host(Sim {
                        src_jitter: 0.001,
                        ..Sim::new(60.0, 57.0, 0.0)
                    })
                },
            ),
            (
                "host, retained, 60 Hz at 60",
                Sim {
                    retain: true,
                    ..host(Sim::new(60.0, 60.0, 0.0))
                },
            ),
            (
                "host, retained, 60 Hz ±1 ms at 60",
                Sim {
                    retain: true,
                    ..host(Sim {
                        src_jitter: 0.001,
                        ..Sim::new(60.0, 60.0, 0.0)
                    })
                },
            ),
            (
                "host, retained, 60 Hz over 50",
                Sim {
                    retain: true,
                    ..host(Sim::new(60.0, 50.0, 0.0))
                },
            ),
            (
                "host, retained, busy 21 ms, 60 Hz over 50",
                Sim {
                    retain: true,
                    busy: 0.021,
                    ..host(Sim::new(60.0, 50.0, 0.0))
                },
            ),
            (
                "host, busy 21 ms, held queued, 60 Hz over 50",
                Sim {
                    busy: 0.021,
                    ..host(Sim::new(60.0, 50.0, 0.0))
                },
            ),
            (
                "busy 21 ms, 60 Hz over 50",
                Sim {
                    busy: 0.021,
                    ..Sim::new(60.0, 50.0, 0.0)
                },
            ),
            (
                "busy 15 ms, 60 Hz over 57",
                Sim {
                    busy: 0.015,
                    ..Sim::new(60.0, 57.0, 0.0)
                },
            ),
            (
                "host, retained, busy 15 ms, 60 Hz over 57",
                Sim {
                    retain: true,
                    busy: 0.015,
                    ..host(Sim::new(60.0, 57.0, 0.0))
                },
            ),
            (
                "host, retained, 60.06 Hz ±1 ms at 60",
                Sim {
                    retain: true,
                    ..host(Sim {
                        src_jitter: 0.001,
                        ..Sim::new(60.06, 60.0, 0.0)
                    })
                },
            ),
            ("60 Hz over 30", Sim::new(60.0, 30.0, 0.0)),
            ("60.06 Hz at 60 (drift)", Sim::new(60.06, 60.0, 0.0)),
            (
                "60 Hz ±1 ms at 60",
                Sim {
                    src_jitter: 0.001,
                    ..Sim::new(60.0, 60.0, 0.0)
                },
            ),
            (
                "60.06 Hz ±1 ms at 60, keys 0.7 s ±25 %",
                Sim {
                    src_jitter: 0.001,
                    key_jitter: 0.25,
                    ..Sim::new(60.06, 60.0, 0.7)
                },
            ),
            (
                "60.06 Hz ±1 ms at 60, keys 0.15 s ±25 %",
                Sim {
                    src_jitter: 0.001,
                    key_jitter: 0.25,
                    ..Sim::new(60.06, 60.0, 0.15)
                },
            ),
            (
                "still, keys 0.3 s ±25 %",
                Sim {
                    key_jitter: 0.25,
                    ..Sim::new(0.0, 60.0, 0.3)
                },
            ),
        ];
        println!(
            "| scenario | sent fps | peak 5 s fps | painted fps | source shown | source wait p50 / p90 ms | key wait p50 / p90 ms |"
        );
        println!("|---|---|---|---|---|---|---|");
        for (name, sim) in rows {
            let run = simulate_phases(Sim { secs: 60.0, ..sim });
            let shown = if run.src_frames > 0 {
                format!(
                    "{:.1} %",
                    100.0 * f64::from(run.src_shown) / f64::from(run.src_frames)
                )
            } else {
                "–".into()
            };
            let src = if run.src_wait.is_empty() {
                "–".into()
            } else {
                format!("{:.2} / {:.2}", run.src(0.5), run.src(0.9))
            };
            let key = if run.key_wait.is_empty() {
                "–".into()
            } else {
                format!("{:.2} / {:.2}", run.key(0.5), run.key(0.9))
            };
            println!(
                "| {name} | {:.2} | {:.2} | {:.2} | {shown} | {src} | {key} |",
                run.fps(),
                run.peak_fps(),
                f64::from(run.painted) / run.secs,
            );
        }
    }

    /// Typing faster than the reserve refills over a 60 Hz animation at the cadence leaves the
    /// animation on its own windows at every phase, the keystrokes going out with its frames,
    /// and the rate within the refill of the cadence.
    #[test]
    fn fast_typing_over_an_animation_at_the_cadence_keeps_the_animation_on_its_windows() {
        for phase in [0.0031, 0.008, 0.014] {
            let (fps, src, key) = drive(60.0, 60.0, 0.15, phase, 10.0);
            assert!(src < 1.0, "phase {phase}: the animation waited {src:.2} ms");
            assert!(
                key < 1.0,
                "phase {phase}: the keystrokes waited {key:.2} ms"
            );
            let bound = 60.0 * (1.0 + EXTRA_REFILL) + EXTRA_CAP / 10.0 + 0.02;
            assert!(fps <= bound, "phase {phase}: {fps:.2} fps");
        }
    }

    /// The keystroke every 0.7 s `EXTRA_REFILL` was tuned with goes out on an extra frame, at
    /// every phase of the keystrokes against the animation.
    #[test]
    fn slow_typing_over_an_animation_at_the_cadence_keeps_its_extras() {
        let (_, src, key) = drive(60.0, 60.0, 0.7, 0.0031, 10.0);
        assert!(src < 0.2 && key < 0.2, "{src:.2} and {key:.2} ms");
        // A keystroke less than `EXTRA_MIN_FRACTION` of a period after the animation's frame
        // waits until then.
        let run = simulate(Sim {
            key_jitter: 0.25,
            secs: 30.0,
            ..Sim::new(60.0, 60.0, 0.7)
        });
        let most = 1e3 / 60.0 * EXTRA_MIN_FRACTION + 0.2;
        assert!(
            run.key(0.5) < 0.2,
            "keystrokes waited {:.2} ms",
            run.key(0.5)
        );
        assert!(
            run.key(0.9) < most,
            "keystrokes waited {:.2} ms at p90",
            run.key(0.9)
        );
        assert!(
            run.src(0.9) < 0.2,
            "the animation waited {:.2} ms at p90",
            run.src(0.9)
        );
    }

    /// A source drawing faster than the cadence earns no extra frames: every 5 s of it sends
    /// the cadence's frames, whether its frames come on time or a millisecond either side, and
    /// its frames that land in a window a frame already took go out with its next frame rather
    /// than waiting a window.
    #[test]
    fn a_source_faster_than_the_cadence_is_held_to_it() {
        for sim in [
            Sim::new(60.0, 57.0, 0.0),
            Sim {
                src_jitter: 0.001,
                ..Sim::new(60.0, 57.0, 0.0)
            },
            Sim::new(75.0, 60.0, 0.0),
        ] {
            let run = simulate(Sim { secs: 60.0, ..sim });
            // The first 5 s include the reserve a fresh capture holds.
            let late = &run.buckets[1..];
            let most = late.iter().copied().max().unwrap_or(0);
            let lock = sim.cap_fps * 5.0;
            assert!(
                f64::from(most) <= lock + 1.0,
                "{} Hz over {} fps: {most} frames in 5 s",
                sim.src_hz,
                sim.cap_fps,
            );
            // Of a source a share faster than the cadence, that share of its frames go out with
            // the next one; the rest go as they land.
            let q = 1.0 - 2.0 * (1.0 - sim.cap_fps / sim.src_hz);
            assert!(
                run.src(q) < 1.0,
                "{} Hz: waited {:.2} ms at the {q:.2} quantile",
                sim.src_hz,
                run.src(q)
            );
        }
    }

    /// A capture keeps up with the cadence while it sends a frame a period, and falls behind once
    /// it sends a tenth fewer, whether its frames come evenly or in runs at a source's pace between
    /// encodes that run long.
    #[test]
    fn a_capture_sending_fewer_frames_than_the_cadence_falls_behind() {
        let base = Instant::now();
        let runs: [&[u64]; 4] = [
            &[20_000],
            &[22_000],
            &[17_000, 17_000, 17_000, 17_000, 41_000],
            // Behind, then a hair under the cadence: still behind until it is over it.
            &[22_000, 20_300],
        ];
        for (spacings, keeps) in runs.into_iter().zip([true, false, false, false]) {
            let mut pace = FramePace::windowed();
            pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
            let mut t = base;
            for k in 0..400 {
                let i = if spacings.len() == 2 {
                    usize::from(k >= 200)
                } else {
                    k % spacings.len()
                };
                t += Duration::from_micros(spacings[i]);
                pace.record_tick(TickTrigger::HostFrame, PERIOD, t, true);
            }
            assert_eq!(
                pace.keeps_up(PERIOD, t),
                keeps,
                "frames {spacings:?} us apart"
            );
        }
    }

    /// A host compositor drawing faster than the cadence is held to it too, its frames that land
    /// in a taken window taken as the display's content and published with the next one, so the
    /// host is never left without a buffer to copy into; one at the cadence keeps every frame.
    #[test]
    fn a_host_faster_than_the_cadence_is_held_to_it() {
        let host = |src_hz: f64, cap_fps: f64, src_jitter: f64| Sim {
            trigger: TickTrigger::HostFrame,
            retain: true,
            src_jitter,
            secs: 60.0,
            ..Sim::new(src_hz, cap_fps, 0.0)
        };
        for sim in [
            host(60.0, 57.0, 0.0),
            host(60.0, 57.0, 0.001),
            host(60.0, 50.0, 0.0),
        ] {
            let run = simulate(sim);
            let most = run.buckets[1..].iter().copied().max().unwrap_or(0);
            assert!(
                f64::from(most) <= sim.cap_fps * 5.0 + 1.0,
                "{} Hz over {} fps: {most} frames in 5 s",
                sim.src_hz,
                sim.cap_fps,
            );
            let q = 1.0 - 2.0 * (1.0 - sim.cap_fps / sim.src_hz);
            assert!(
                run.src(q) < 1.0,
                "{} Hz over {} fps: waited {:.2} ms",
                sim.src_hz,
                sim.cap_fps,
                run.src(q)
            );
        }
        for jitter in [0.0, 0.001] {
            let run = simulate(host(60.0, 60.0, jitter));
            assert!(
                (run.fps() - 60.0).abs() < 0.1,
                "{:.2} fps at the cadence",
                run.fps()
            );
            assert!(
                run.src(0.9) < 0.2,
                "waited {:.2} ms at the cadence",
                run.src(0.9)
            );
        }
    }

    /// A source drawing at the cadence, or one a hair faster, keeps the extra frames for a
    /// change beside it, its frames a millisecond either side of their slots or not, and one
    /// faster than the cadence by more than the refill does not. A change landing where no
    /// frame may go is left out, as the source's next frame carries it.
    #[test]
    fn only_a_source_faster_than_the_cadence_outpaces_it() {
        let base = Instant::now();
        for (spacing_us, jitter_us, outpaced) in [
            (20_000, 0, false),
            (20_000, 1_000, false),
            (19_800, 1_000, false),
            (19_000, 0, true),
        ] {
            let mut pace = FramePace::windowed();
            pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
            let mut seed = 7u64;
            for k in 1..200u64 {
                let jitter = (wobble(&mut seed) * f64::from(jitter_us)) as i64 + 1_000;
                let t = base
                    + Duration::from_micros((2_000 + k * spacing_us).saturating_add_signed(jitter));
                if t >= pace.pull_at(TickTrigger::Damage, PERIOD, t) {
                    pace.record_tick(TickTrigger::Damage, PERIOD, t, true);
                }
            }
            assert_eq!(
                pace.outpaced(PERIOD, pace.last_tick.unwrap_or(base)),
                outpaced,
                "changes every {spacing_us} us, {jitter_us} us either side"
            );
        }
    }

    /// A still screen's keystrokes each take their window as they land.
    #[test]
    fn keystrokes_on_a_still_screen_go_out_as_they_land() {
        let run = simulate(Sim {
            key_jitter: 0.25,
            ..Sim::new(0.0, 60.0, 0.3)
        });
        assert!(
            run.key(1.0) < 0.2,
            "a keystroke waited {:.2} ms",
            run.key(1.0)
        );
    }

    /// A change in a window a source at the cadence took is held for the source's next frame
    /// once the reserve is spent, and a change in an open window is not.
    #[test]
    fn only_a_change_beside_a_source_at_the_cadence_is_held() {
        let base = Instant::now();
        let mut pace = FramePace::windowed();
        pace.record_tick(TickTrigger::Timer, PERIOD, base, true);
        for k in 0..20 {
            pace.record_tick(TickTrigger::Damage, PERIOD, at(base, 20 * k + 3), true);
        }
        for ms in [403, 413, 423, 433] {
            pace.record_tick(TickTrigger::Damage, PERIOD, at(base, ms), true);
        }
        assert_eq!(
            pace.merge_until(PERIOD, at(base, 435)),
            Some(at(base, 433) + PERIOD.mul_f64(PACED_INPUT_MAX_FRACTION)),
            "the source took this window and the extras went on the two before"
        );
        assert_eq!(
            pace.merge_until(PERIOD, at(base, 441)),
            None,
            "an open window takes it"
        );
    }
}
