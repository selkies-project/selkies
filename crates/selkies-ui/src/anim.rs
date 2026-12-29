/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Deterministic UI animation primitives with a strict zero-poll idle clock.
//!
//! Springs and opacity fades run smoothly on GPU-accelerated surfaces while snapping immediately
//! to their target state on CPU software renderers so software mode never burns frame time on
//! motion. [`AnimClock::next_wake_ms`] returns `Some(16)` only while an animation is actively
//! moving on a GPU surface and `None` once settled or on CPU mode.

use serde::{Deserialize, Serialize};

/// Default frame cadence in milliseconds (~60 Hz) while a GPU animation is active.
pub const DEFAULT_ANIM_FRAME_MS: u32 = 16;

/// Default spring stiffness chosen for snappy, critically damped UI motion.
const DEFAULT_STIFFNESS: f32 = 260.0;

/// Default critically damped friction (`2 * sqrt(DEFAULT_STIFFNESS)`).
const DEFAULT_DAMPING: f32 = 32.249_03;

/// Convergence threshold for spring position and velocity.
const SETTLE_EPSILON: f32 = 0.001;

/// The same as a share of the target, for springs that hold pixels. The last steps toward 640 are
/// smaller than an `f32` of that size can take, so the threshold above would never be met.
const SETTLE_SHARE: f32 = 0.000_1;

/// Maximum per-tick simulated time slice in seconds to keep integration stable after frame stalls.
const MAX_STEP_SECS: f32 = 0.05;

/// Fixed integration sub-step ceiling in seconds for unconditional semi-implicit Euler stability.
const SUBSTEP_SECS: f32 = 0.008;

/// Critically damped scalar spring for drawer slides, pill expansions, and focus motion.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spring {
    /// Current animated scalar value.
    pub current: f32,
    /// Destination scalar value.
    pub target: f32,
    /// Current velocity in units per second.
    pub velocity: f32,
    /// Hookean stiffness constant.
    stiffness: f32,
    /// Viscous damping constant.
    damping: f32,
}

impl Default for Spring {
    fn default() -> Self {
        Self::new(0.0)
    }
}

impl Spring {
    /// Creates a settled spring initialized at `initial` with default critically damped tuning.
    pub const fn new(initial: f32) -> Self {
        Self {
            current: initial,
            target: initial,
            velocity: 0.0,
            stiffness: DEFAULT_STIFFNESS,
            damping: DEFAULT_DAMPING,
        }
    }

    /// Creates a settled spring with custom stiffness and damping constants.
    pub fn with_tuning(initial: f32, stiffness: f32, damping: f32) -> Self {
        Self {
            current: initial,
            target: initial,
            velocity: 0.0,
            stiffness: stiffness.max(1.0),
            damping: damping.max(0.1),
        }
    }

    /// Updates the destination value without resetting momentum.
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// Immediately jumps both current and target values to `value` and zeroes velocity.
    pub fn snap(&mut self, value: f32) {
        self.current = value;
        self.target = value;
        self.velocity = 0.0;
    }

    /// Advances the spring by `dt_ms` milliseconds and returns `true` while motion continues.
    ///
    /// When `is_gpu` is `false`, the spring snaps straight to [`Self::target`] and returns `false`
    /// so software renderers never poll for animation frames.
    pub fn tick(&mut self, dt_ms: f32, is_gpu: bool) -> bool {
        if !is_gpu {
            self.current = self.target;
            self.velocity = 0.0;
            return false;
        }
        if self.is_settled() {
            self.current = self.target;
            self.velocity = 0.0;
            return false;
        }
        let mut remaining = (dt_ms.max(0.0) / 1000.0).min(MAX_STEP_SECS);
        while remaining > 0.0 {
            let step = remaining.min(SUBSTEP_SECS);
            let force = (self.target - self.current) * self.stiffness;
            let drag = self.velocity * self.damping;
            self.velocity += (force - drag) * step;
            self.current += self.velocity * step;
            remaining -= step;
        }
        if self.is_settled() {
            self.current = self.target;
            self.velocity = 0.0;
            false
        } else {
            true
        }
    }

    /// Returns `true` when both displacement and velocity are within the settle epsilon.
    pub fn is_settled(&self) -> bool {
        let near = SETTLE_EPSILON.max(self.target.abs() * SETTLE_SHARE);
        (self.target - self.current).abs() <= near && self.velocity.abs() <= near
    }
}

/// Linear opacity transition for overlays, toasts, and beacons.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fade {
    /// Current opacity in `[0.0, 1.0]`.
    pub alpha: f32,
    /// Target opacity in `[0.0, 1.0]`.
    pub target: f32,
    /// Full `0.0 -> 1.0` transition duration in milliseconds.
    pub duration_ms: u32,
}

impl Fade {
    /// Creates a settled fade at `initial` opacity with the given transition duration.
    pub fn new(initial: f32, duration_ms: u32) -> Self {
        let clamped = initial.clamp(0.0, 1.0);
        Self {
            alpha: clamped,
            target: clamped,
            duration_ms,
        }
    }

    /// Sets the target opacity, clamped to `[0.0, 1.0]`.
    pub fn set_target(&mut self, target: f32) {
        self.target = target.clamp(0.0, 1.0);
    }

    /// Immediately sets both current and target opacity to `alpha`.
    pub fn snap(&mut self, alpha: f32) {
        let clamped = alpha.clamp(0.0, 1.0);
        self.alpha = clamped;
        self.target = clamped;
    }

    /// Advances the fade by `dt_ms` milliseconds and returns `true` while opacity is still moving.
    ///
    /// When `is_gpu` is `false` or `duration_ms == 0`, opacity snaps immediately to
    /// [`Self::target`] and returns `false`.
    pub fn tick(&mut self, dt_ms: f32, is_gpu: bool) -> bool {
        if !is_gpu || self.duration_ms == 0 {
            self.alpha = self.target;
            return false;
        }
        if self.is_settled() {
            self.alpha = self.target;
            return false;
        }
        let step = dt_ms.max(0.0) / (self.duration_ms as f32);
        if self.alpha < self.target {
            self.alpha = (self.alpha + step).min(self.target);
        } else {
            self.alpha = (self.alpha - step).max(self.target);
        }
        if self.is_settled() {
            self.alpha = self.target;
            false
        } else {
            true
        }
    }

    /// Returns `true` when opacity has reached [`Self::target`].
    pub fn is_settled(&self) -> bool {
        (self.target - self.alpha).abs() <= SETTLE_EPSILON
    }
}

/// Frame-level animation scheduler enforcing the zero-poll idle invariant.
///
/// Shells call [`AnimClock::begin_frame`], tick their [`Spring`] and [`Fade`] states through
/// [`AnimClock::track_spring`] and [`AnimClock::track_fade`], and query
/// [`AnimClock::next_wake_ms`] to decide whether the host event loop should schedule another
/// repaint timer or stay completely idle until the next user or network event.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AnimClock {
    is_gpu: bool,
    active: bool,
    frame_ms: u32,
}

impl Default for AnimClock {
    fn default() -> Self {
        Self::new(true)
    }
}

impl AnimClock {
    /// Creates an idle clock configured for either GPU (`is_gpu == true`) or CPU software mode.
    pub const fn new(is_gpu: bool) -> Self {
        Self {
            is_gpu,
            active: false,
            frame_ms: DEFAULT_ANIM_FRAME_MS,
        }
    }

    /// Updates whether the host renders through a GPU backend.
    ///
    /// Switching to CPU mode clears any active wake flag immediately.
    pub fn set_gpu(&mut self, is_gpu: bool) {
        self.is_gpu = is_gpu;
        if !is_gpu {
            self.active = false;
        }
    }

    /// Returns `true` when the clock is running in GPU mode.
    pub const fn is_gpu(self) -> bool {
        self.is_gpu
    }

    /// Resets per-frame activity tracking before ticking animations.
    pub fn begin_frame(&mut self) {
        self.active = false;
    }

    /// Advances `spring` and marks the clock active if it has not yet settled on a GPU surface.
    pub fn track_spring(&mut self, spring: &mut Spring, dt_ms: f32) {
        if spring.tick(dt_ms, self.is_gpu) {
            self.active = true;
        }
    }

    /// Advances `fade` and marks the clock active if it has not yet settled on a GPU surface.
    pub fn track_fade(&mut self, fade: &mut Fade, dt_ms: f32) {
        if fade.tick(dt_ms, self.is_gpu) {
            self.active = true;
        }
    }

    /// Marks the clock as needing another frame when running on a GPU surface.
    pub fn mark_active(&mut self) {
        if self.is_gpu {
            self.active = true;
        }
    }

    /// Returns `true` when at least one animation is still running.
    pub const fn is_active(self) -> bool {
        self.is_gpu && self.active
    }

    /// Returns `Some(16)` while animations are active on GPU, or `None` when settled or on CPU.
    pub const fn next_wake_ms(self) -> Option<u32> {
        if self.is_gpu && self.active {
            Some(self.frame_ms)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_converges_on_gpu_and_snaps_on_cpu() {
        let mut gpu_spring = Spring::new(0.0);
        gpu_spring.set_target(1.0);
        assert!(!gpu_spring.is_settled());

        let mut clock = AnimClock::new(true);
        let mut ticks = 0_u32;
        while !gpu_spring.is_settled() && ticks < 200 {
            clock.begin_frame();
            clock.track_spring(&mut gpu_spring, 16.0);
            ticks += 1;
        }
        assert!(gpu_spring.is_settled());
        assert!((gpu_spring.current - 1.0).abs() <= SETTLE_EPSILON);
        assert_eq!(clock.next_wake_ms(), None);

        let mut cpu_spring = Spring::new(0.0);
        cpu_spring.set_target(1.0);
        let mut cpu_clock = AnimClock::new(false);
        cpu_clock.begin_frame();
        cpu_clock.track_spring(&mut cpu_spring, 16.0);
        assert!(cpu_spring.is_settled());
        assert_eq!(cpu_spring.current, 1.0);
        assert_eq!(cpu_clock.next_wake_ms(), None);
    }

    #[test]
    fn fade_advances_on_gpu_and_respects_zero_poll_idle_invariant() {
        let mut fade = Fade::new(0.0, 160);
        fade.set_target(1.0);

        let mut clock = AnimClock::new(true);
        clock.begin_frame();
        clock.track_fade(&mut fade, 16.0);
        assert!(!fade.is_settled());
        assert_eq!(clock.next_wake_ms(), Some(16));

        for _ in 0..12 {
            clock.begin_frame();
            clock.track_fade(&mut fade, 16.0);
        }
        assert!(fade.is_settled());
        assert_eq!(fade.alpha, 1.0);
        assert_eq!(clock.next_wake_ms(), None);

        let mut cpu_fade = Fade::new(0.0, 160);
        cpu_fade.set_target(1.0);
        let mut cpu_clock = AnimClock::new(false);
        cpu_clock.begin_frame();
        cpu_clock.track_fade(&mut cpu_fade, 16.0);
        assert!(cpu_fade.is_settled());
        assert_eq!(cpu_fade.alpha, 1.0);
        assert_eq!(cpu_clock.next_wake_ms(), None);
    }
}
