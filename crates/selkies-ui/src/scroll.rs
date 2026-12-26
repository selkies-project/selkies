/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Mobile-grade kinetic velocity scrolling and progressive rubber-band overscroll physics.
//!
//! [`Overscroll`] tracks recent pointer/touch drag deltas in a sliding window, launches
//! exponentially decelerating inertial flings on release, supports chained rapid flicks that
//! stack momentum in the same direction, freezes active coasts on finger-down, transfers damped
//! elastic bounce impulses when a fling strikes `0.0` or `max`, and springs smoothly back to rest
//! with strict zero-poll idle guarantees once settled.
//!
//! All timestamps use monotonic `u64` milliseconds supplied by the runtime clock so the physics
//! remain 100% deterministic across desktop, mobile, WebAssembly (`wasm32-unknown-unknown`), and
//! headless unit tests.

/// Number of recent drag delta samples tracked for fling velocity estimation.
const VEL_HISTORY: usize = 6;
/// Sliding window (ms) of drag samples averaged on release to compute fling velocity.
const VEL_WINDOW_MS: u64 = 95;
/// If the finger rests longer than this (ms) before lifting, release cleanly with zero fling.
const PAUSE_CUTOFF_MS: u64 = 85;
/// Window (ms) during which a quick follow-up flick in the same direction stacks onto the coast.
const CHAIN_WINDOW_MS: u64 = 240;
/// Exponential deceleration rate (`1/s`) while coasting (~1.0-1.4 s natural mobile glide).
const FLING_FRICTION: f32 = 2.8;
/// Default maximum rubber-band overscroll pull distance in logical pixels.
pub const DEFAULT_MAX_PULL: f32 = 64.0;

/// Elastic rubber-band overscroll and inertial fling state for any 1D scrollable axis.
///
/// Sign convention matches scroll offset:
/// - Negative `offset`: pulled past the start (`0.0`) edge (content shifts downward/rightward).
/// - Positive `offset`: pulled past the end (`max`) edge (content shifts upward/leftward).
///
/// Renderers simply use `pos + overscroll.offset` as the visual scroll coordinate.
#[derive(Clone, Debug, PartialEq)]
pub struct Overscroll {
    /// Current elastic overscroll displacement in logical pixels.
    pub offset: f32,
    /// Active inertial coasting velocity in logical pixels per second.
    pub velocity: f32,
    /// Velocity caught when a finger touches down mid-coast, used to boost chained flings.
    carried_velocity: f32,
    /// Timestamp (ms) when `carried_velocity` was captured.
    carried_at: Option<u64>,
    /// Last `max_pull` passed to [`Self::apply_at`], scaling velocity thresholds cleanly.
    max_pull: f32,
    /// `true` while the user's finger is actively dragging.
    pulling: bool,
    /// Last animation tick timestamp in milliseconds.
    last_ms: Option<u64>,
    /// Ring buffer of recent `(timestamp_ms, delta_px)` drag samples.
    samples: [(Option<u64>, f32); VEL_HISTORY],
    /// Next write index into [`Self::samples`].
    sample_next: usize,
}

impl Default for Overscroll {
    fn default() -> Self {
        Self {
            offset: 0.0,
            velocity: 0.0,
            carried_velocity: 0.0,
            carried_at: None,
            max_pull: DEFAULT_MAX_PULL,
            pulling: false,
            last_ms: None,
            samples: [(None, 0.0); VEL_HISTORY],
            sample_next: 0,
        }
    }
}

impl Overscroll {
    /// Catches any active inertial coast when a finger touches down, preserving the caught
    /// velocity briefly so an immediate follow-up flick in the same direction accelerates faster.
    pub fn touch_down_at(&mut self, now_ms: u64) {
        if self.velocity != 0.0 {
            self.carried_velocity = self.velocity;
            self.carried_at = Some(now_ms);
            self.velocity = 0.0;
            if self.offset == 0.0 {
                self.last_ms = None;
            }
        }
    }

    /// Immediately stops inertial coasting (for example on tap or keyboard input) without snapping
    /// active rubber-band spring-back.
    pub fn stop_fling(&mut self) {
        self.velocity = 0.0;
        self.carried_velocity = 0.0;
        self.carried_at = None;
        if self.offset == 0.0 {
            self.last_ms = None;
        }
    }

    /// Applies a raw scroll delta `by` (in logical pixels) to `pos` bounded by `0.0..=max`.
    ///
    /// Any overflow beyond `0.0` or `max` stretches `self.offset` with progressive rubber-band
    /// resistance up to `max_pull` logical pixels.
    pub fn apply_at(&mut self, pos: &mut f32, max: f32, by: f32, max_pull: f32, now_ms: u64) {
        if !by.is_finite() || by == 0.0 {
            return;
        }
        let max = max.max(0.0);
        let max_pull = max_pull.max(12.0);
        self.max_pull = max_pull;

        if !self.pulling {
            if self.velocity != 0.0 {
                self.carried_velocity = self.velocity;
                self.carried_at = Some(now_ms);
                self.velocity = 0.0;
            }
            if self
                .carried_at
                .is_some_and(|at| now_ms.saturating_sub(at) > CHAIN_WINDOW_MS)
            {
                self.carried_velocity = 0.0;
                self.carried_at = None;
            }
            self.samples = [(None, 0.0); VEL_HISTORY];
            self.sample_next = 0;
        }
        if self.carried_velocity != 0.0 && self.carried_velocity.signum() != by.signum() {
            self.carried_velocity = 0.0;
            self.carried_at = None;
        }
        self.samples[self.sample_next] = (Some(now_ms), by);
        self.sample_next = (self.sample_next + 1) % VEL_HISTORY;
        self.pulling = true;
        self.last_ms = None;

        let mut rem = by;
        // Unwind active overscroll 1:1 when reversing direction toward valid bounds.
        if self.offset != 0.0 && self.offset.signum() != rem.signum() {
            let next = self.offset + rem;
            if next.signum() == self.offset.signum() {
                self.offset = next;
                return;
            }
            rem = next;
            self.offset = 0.0;
        }

        let target = *pos + rem;
        if target < 0.0 {
            let over = target;
            *pos = 0.0;
            let resist = 1.0 / (1.0 + (self.offset.abs() / max_pull) * 2.4);
            self.offset = (self.offset + over * resist * 0.55).clamp(-max_pull, max_pull);
        } else if target > max {
            let over = target - max;
            *pos = max;
            let resist = 1.0 / (1.0 + (self.offset.abs() / max_pull) * 2.4);
            self.offset = (self.offset + over * resist * 0.55).clamp(-max_pull, max_pull);
        } else {
            *pos = target;
        }
    }

    /// Releases the active pull so overscroll springs back and a fast flick coasts with inertia.
    pub fn release_at(&mut self, now_ms: u64) {
        let was_pulling = self.pulling;
        self.pulling = false;
        if was_pulling && self.offset == 0.0 {
            let mut sum = 0.0_f32;
            let mut oldest: Option<u64> = None;
            let mut newest: Option<u64> = None;
            let mut count = 0_usize;
            for (ts, delta) in self.samples {
                let Some(ts) = ts else { continue };
                if now_ms.saturating_sub(ts) <= VEL_WINDOW_MS {
                    sum += delta;
                    count += 1;
                    oldest = Some(oldest.map_or(ts, |o| o.min(ts)));
                    newest = Some(newest.map_or(ts, |n| n.max(ts)));
                }
            }
            if let (Some(o), Some(n)) = (oldest, newest)
                && now_ms.saturating_sub(n) <= PAUSE_CUTOFF_MS
            {
                let span = if count >= 2 {
                    ((n.saturating_sub(o) as f32) / 1000.0).max(0.016)
                } else {
                    0.028
                };
                let raw_vel = sum / span;
                let min_vel = (self.max_pull * 2.2).max(140.0);
                let max_vel = (self.max_pull * 150.0).max(4000.0);
                if raw_vel.abs() >= min_vel {
                    let boost = if self.carried_velocity != 0.0
                        && self.carried_velocity.signum() == raw_vel.signum()
                        && self
                            .carried_at
                            .is_none_or(|at| now_ms.saturating_sub(at) <= CHAIN_WINDOW_MS)
                    {
                        self.carried_velocity * 0.72
                    } else {
                        0.0
                    };
                    self.velocity = (raw_vel + boost).clamp(-max_vel, max_vel);
                }
            }
        }
        self.samples = [(None, 0.0); VEL_HISTORY];
        self.sample_next = 0;
        self.carried_velocity = 0.0;
        self.carried_at = None;
        if self.offset != 0.0 || self.velocity != 0.0 {
            self.last_ms = Some(now_ms);
        }
    }

    /// Immediately cancels any elastic displacement and inertial coasting.
    pub fn reset(&mut self) {
        self.offset = 0.0;
        self.velocity = 0.0;
        self.carried_velocity = 0.0;
        self.carried_at = None;
        self.pulling = false;
        self.last_ms = None;
        self.samples = [(None, 0.0); VEL_HISTORY];
        self.sample_next = 0;
    }

    /// Returns `true` when rubber-band spring-back or inertial coasting is actively running.
    #[must_use]
    pub const fn is_animating(&self) -> bool {
        !self.pulling && (self.offset != 0.0 || self.velocity != 0.0)
    }

    /// Advances inertial coasting (updating `pos` within `0.0..=max`) and rubber-band spring-back
    /// by `dt_ms` at `now_ms`.
    ///
    /// On non-GPU software canvases (`is_gpu == false`), settles immediately with zero wakeups.
    pub fn tick_pos(
        &mut self,
        pos: &mut f32,
        max: f32,
        dt_ms: u32,
        now_ms: u64,
        is_gpu: bool,
    ) -> bool {
        if self.pulling || (self.offset == 0.0 && self.velocity == 0.0) {
            return false;
        }
        let max = max.max(0.0);
        if !is_gpu {
            *pos = pos.clamp(0.0, max);
            self.offset = 0.0;
            self.velocity = 0.0;
            self.last_ms = None;
            return true;
        }

        let dt = if dt_ms > 0 {
            ((dt_ms as f32) / 1000.0).clamp(0.001, 0.05)
        } else {
            self.last_ms
                .map_or(0.016, |prev| (now_ms.saturating_sub(prev) as f32) / 1000.0)
                .clamp(0.001, 0.05)
        };
        self.last_ms = Some(now_ms);

        if self.velocity != 0.0 {
            let next = *pos + self.velocity * dt;
            if next < 0.0 || next > max {
                *pos = next.clamp(0.0, max);
                let bounce_cap = self.max_pull * 0.55;
                let impulse = (self.velocity * 0.045).clamp(-bounce_cap, bounce_cap);
                self.offset = (self.offset + impulse).clamp(-bounce_cap, bounce_cap);
                self.velocity = 0.0;
            } else {
                *pos = next;
                self.velocity *= (-FLING_FRICTION * dt).exp();
                let stop_vel = (self.max_pull * 0.25).max(16.0);
                if self.velocity.abs() < stop_vel {
                    self.velocity = 0.0;
                }
            }
        }
        if self.offset != 0.0 && self.velocity == 0.0 {
            // Smooth exponential spring (~160 ms settle time).
            self.offset *= (-16.0 * dt).exp();
            if self.offset.abs() < 0.45 {
                self.offset = 0.0;
            }
        }
        if self.offset == 0.0 && self.velocity == 0.0 {
            self.last_ms = None;
        }
        true
    }
}

/// Complete 1D scrollable axis combining clamped scroll position, maximum extent, and
/// [`Overscroll`] kinetic fling + rubber-band bounce physics.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScrollAxis {
    /// Logical scroll offset clamped in `0.0..=max`.
    pub pos: f32,
    /// Maximum scroll extent (`(content_height - viewport_height).max(0.0)`).
    pub max: f32,
    /// Elastic overscroll and inertial fling state.
    pub overscroll: Overscroll,
}

impl ScrollAxis {
    /// Returns the combined visual scroll offset (`pos + overscroll.offset`) to subtract from
    /// content coordinates.
    #[must_use]
    pub fn visual_offset(&self) -> f32 {
        self.pos + self.overscroll.offset
    }

    /// Updates `max` from the latest measured layout and clamps `pos` without canceling active
    /// spring-back animations.
    pub fn set_max(&mut self, max: f32) {
        let next = if max.is_finite() { max.max(0.0) } else { 0.0 };
        self.max = next;
        if self.pos > next {
            self.pos = next;
        }
        if self.pos < 0.0 || !self.pos.is_finite() {
            self.pos = 0.0;
        }
    }

    /// Catches an active kinetic coast on finger-down so tapping a scrolling list freezes cleanly.
    pub fn touch_down(&mut self, now_ms: u64) {
        self.overscroll.touch_down_at(now_ms);
    }

    /// Applies a direct touch drag delta (`dy > 0` scrolls downward through content).
    pub fn apply_touch_delta(&mut self, dy: f32, now_ms: u64) {
        self.overscroll
            .apply_at(&mut self.pos, self.max, dy, DEFAULT_MAX_PULL, now_ms);
    }

    /// Applies a mouse wheel or trackpad delta directly without leaving `pulling = true`.
    pub fn apply_wheel_delta(&mut self, dy: f32) {
        if !dy.is_finite() || dy == 0.0 {
            return;
        }
        self.overscroll.stop_fling();
        self.overscroll.offset = 0.0;
        self.pos = (self.pos + dy).clamp(0.0, self.max.max(0.0));
    }

    /// Ends a touch scroll drag, launching kinetic velocity coasting or rubber-band spring-back.
    pub fn release(&mut self, now_ms: u64) {
        self.overscroll.release_at(now_ms);
    }

    /// Advances active coasting and bounce physics by `dt_ms` at `now_ms`.
    pub fn tick(&mut self, dt_ms: u32, now_ms: u64, is_gpu: bool) -> bool {
        self.overscroll
            .tick_pos(&mut self.pos, self.max, dt_ms, now_ms, is_gpu)
    }

    /// Returns `true` when kinetic coasting or rubber-band bounce is actively animating.
    #[must_use]
    pub const fn is_animating(&self) -> bool {
        self.overscroll.is_animating()
    }

    /// Resets position, velocity, and overscroll immediately (for example on tab or shell switch).
    pub fn reset(&mut self) {
        self.pos = 0.0;
        self.overscroll.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overscroll_resists_past_edges_and_springs_back_to_zero() {
        let mut axis = ScrollAxis {
            pos: 0.0,
            max: 300.0,
            overscroll: Overscroll::default(),
        };

        // Pull past top edge (negative delta).
        axis.apply_touch_delta(-80.0, 10);
        assert_eq!(axis.pos, 0.0);
        assert!(axis.overscroll.offset < 0.0 && axis.overscroll.offset > -DEFAULT_MAX_PULL);
        let first = axis.overscroll.offset;

        // Pulling further encounters progressive resistance and stays bounded.
        axis.apply_touch_delta(-400.0, 26);
        assert!(axis.overscroll.offset < first && axis.overscroll.offset >= -DEFAULT_MAX_PULL);
        assert!(!axis.is_animating());

        // Release starts spring-back and settles completely to zero idle wakeups.
        axis.release(30);
        assert!(axis.is_animating());
        let mut t = 30_u64;
        for _ in 0..40 {
            t += 16;
            axis.tick(16, t, true);
        }
        assert_eq!(axis.overscroll.offset, 0.0);
        assert!(!axis.is_animating());

        // Bottom overscroll works symmetrically even when content does not overflow (max == 0).
        axis.set_max(0.0);
        axis.apply_touch_delta(120.0, t + 16);
        assert_eq!(axis.pos, 0.0);
        assert!(axis.overscroll.offset > 0.0 && axis.overscroll.offset <= DEFAULT_MAX_PULL);
    }

    #[test]
    fn kinetic_fling_coasts_chains_pauses_cleanly_and_bounces_at_list_ends() {
        let mut axis = ScrollAxis {
            pos: 0.0,
            max: 4000.0,
            overscroll: Overscroll::default(),
        };

        // 1. Fast flick across 3 frames launches inertial coasting.
        axis.apply_touch_delta(30.0, 100);
        axis.apply_touch_delta(30.0, 120);
        axis.apply_touch_delta(30.0, 140);
        let pos_at_release = axis.pos;
        axis.release(145);
        assert!(axis.is_animating());
        let first_vel = axis.overscroll.velocity;
        assert!(first_vel > 1000.0, "expected strong fling, got {first_vel}");

        let mut t = 145_u64;
        for _ in 0..4 {
            t += 16;
            assert!(axis.tick(16, t, true));
        }
        assert!(axis.pos > pos_at_release + 60.0);

        // 2. Finger-down catches active coast, and a follow-up flick in the same direction chains.
        t += 10;
        axis.touch_down(t);
        assert_eq!(axis.overscroll.velocity, 0.0);
        axis.apply_touch_delta(30.0, t + 16);
        axis.apply_touch_delta(30.0, t + 32);
        axis.apply_touch_delta(30.0, t + 48);
        axis.release(t + 52);
        assert!(
            axis.overscroll.velocity > first_vel * 1.25,
            "chained flick should accelerate ({} vs {})",
            axis.overscroll.velocity,
            first_vel
        );

        // 3. Pausing finger before lift produces zero fling.
        let mut paused = ScrollAxis {
            pos: 100.0,
            max: 2000.0,
            overscroll: Overscroll::default(),
        };
        paused.apply_touch_delta(40.0, 100);
        paused.apply_touch_delta(40.0, 120);
        paused.release(260);
        assert_eq!(paused.overscroll.velocity, 0.0);
        assert!(!paused.is_animating());

        // 4. Flinging into the bottom boundary transfers a damped elastic bounce and settles.
        let mut edge = ScrollAxis {
            pos: 3960.0,
            max: 4000.0,
            overscroll: Overscroll::default(),
        };
        edge.apply_touch_delta(18.0, 100);
        edge.apply_touch_delta(18.0, 116);
        edge.release(120);
        assert!(edge.overscroll.velocity > 0.0);
        let mut end = 120_u64;
        let mut saw_bounce = false;
        for _ in 0..80 {
            end += 16;
            edge.tick(16, end, true);
            if edge.overscroll.offset > 0.0 {
                saw_bounce = true;
            }
        }
        assert!(saw_bounce, "hitting boundary during fling must bounce");
        assert_eq!(edge.pos, 4000.0);
        assert_eq!(edge.overscroll.offset, 0.0);
        assert!(!edge.is_animating());
    }

    #[test]
    fn cpu_mode_snaps_overscroll_without_scheduling_animations() {
        let mut axis = ScrollAxis {
            pos: 0.0,
            max: 500.0,
            overscroll: Overscroll::default(),
        };
        axis.apply_touch_delta(-60.0, 10);
        axis.release(20);
        assert!(axis.tick(16, 36, false));
        assert_eq!(axis.overscroll.offset, 0.0);
        assert_eq!(axis.overscroll.velocity, 0.0);
        assert!(!axis.is_animating());
    }
}
