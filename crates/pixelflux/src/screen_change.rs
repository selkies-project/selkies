/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Per-display screen change counter and quiet-settling waiter shared by the Wayland compositor
//! and the X11 DAMAGE watcher.
//!
//! Both backends feed significant visual damage into the same [`ScreenChangeTracker`] whether
//! or not any capture stream is running:
//!
//! - On Wayland, `CompositorHandler::commit`, window unmaps, WM redraws, and host-capture frames
//!   report damaged rectangles or full-screen changes directly to [`global`].
//! - On X11, a lightweight background watcher subscribes to `DAMAGE` on the root window and
//!   feeds each non-empty damage region to [`global`].
//!
//! Tiny-pixel churn (such as a blinking text caret below [`MIN_SIGNIFICANT_PIXELS`]) is ignored
//! so a cursor blink never tricks a waiter into thinking the screen updated. Waiters block on a
//! [`Condvar`] until a significant change lands and the screen holds still for a quiet period,
//! return immediately if the counter already moved past `since`, or report
//! [`WaitOutcome::ContinuousChange`] when an animation (spinner, video) keeps redrawing without
//! settling.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Minimum damaged pixel area required to advance the screen change counter.
///
/// A blinking text caret (~2×18 = 36 px²) or small cursor artifact falls below this threshold
/// and does not wake waiters; a drawn button, text line, dialog, or spinner (≥ 16×16) counts.
pub const MIN_SIGNIFICANT_PIXELS: u64 = 256;

/// Default quiet period after the last significant change before a wait concludes the screen
/// has settled.
pub const DEFAULT_QUIET_MS: u64 = 200;

/// Minimum continuous animation span (milliseconds) and update count before a non-settling
/// wait stops early and reports [`WaitOutcome::ContinuousChange`] rather than burning the full
/// timeout on a spinner or video.
const CONTINUOUS_CHANGE_MIN_MS: u64 = 1200;
const CONTINUOUS_CHANGE_MIN_UPDATES: u64 = 4;

/// Maximum number of recent change rectangles retained per display for `since` union queries.
const RECENT_REGIONS_CAP: usize = 32;

/// How often a wait asks whether it is wanted still ([`ScreenChangeTracker::wait_while`]).
const ASKED_EVERY: Duration = Duration::from_millis(250);

/// Axis-aligned rectangle in display logical/framebuffer coordinates describing where a screen
/// change occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangeRect {
    /// Left coordinate.
    pub x: i32,
    /// Top coordinate.
    pub y: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl ChangeRect {
    /// Pixel area of this rectangle, using widening multiplication so it cannot overflow.
    pub fn area(self) -> u64 {
        u64::from(self.width).saturating_mul(u64::from(self.height))
    }

    /// Damage given at `scale` (buffer pixels; 1 for surface coordinates), rounded out to the
    /// surface's coordinates. Whole-surface damage (`i32::MAX` wide, as clients send it) stays
    /// positive.
    pub fn from_damage(x: i32, y: i32, w: i32, h: i32, scale: i32) -> Option<Self> {
        let scale = i64::from(scale.max(1));
        let len = |v: i32| u32::try_from((i64::from(v) + scale - 1) / scale).ok();
        let (width, height) = (len(w)?, len(h)?);
        (width > 0 && height > 0).then(|| Self {
            x: i32::try_from(i64::from(x).div_euclid(scale)).unwrap_or(i32::MIN),
            y: i32::try_from(i64::from(y).div_euclid(scale)).unwrap_or(i32::MIN),
            width,
            height,
        })
    }

    /// The part of `self` inside `bounds`, if any.
    pub fn clipped(self, bounds: Self) -> Option<Self> {
        let x0 = i64::from(self.x).max(i64::from(bounds.x));
        let y0 = i64::from(self.y).max(i64::from(bounds.y));
        let x1 = (i64::from(self.x) + i64::from(self.width))
            .min(i64::from(bounds.x) + i64::from(bounds.width));
        let y1 = (i64::from(self.y) + i64::from(self.height))
            .min(i64::from(bounds.y) + i64::from(bounds.height));
        (x1 > x0 && y1 > y0).then(|| Self {
            x: i32::try_from(x0).unwrap_or(i32::MAX),
            y: i32::try_from(y0).unwrap_or(i32::MAX),
            width: u32::try_from(x1 - x0).unwrap_or(u32::MAX),
            height: u32::try_from(y1 - y0).unwrap_or(u32::MAX),
        })
    }

    /// Smallest rectangle enclosing both `self` and `other`.
    pub fn union(self, other: Self) -> Self {
        if self.width == 0 || self.height == 0 {
            return other;
        }
        if other.width == 0 || other.height == 0 {
            return self;
        }
        let x0 = i64::from(self.x).min(i64::from(other.x));
        let y0 = i64::from(self.y).min(i64::from(other.y));
        let x1 = (i64::from(self.x) + i64::from(self.width))
            .max(i64::from(other.x) + i64::from(other.width));
        let y1 = (i64::from(self.y) + i64::from(self.height))
            .max(i64::from(other.y) + i64::from(other.height));
        let x = i32::try_from(x0).unwrap_or(i32::MIN);
        let y = i32::try_from(y0).unwrap_or(i32::MIN);
        let width = u32::try_from(x1.saturating_sub(x0).max(0)).unwrap_or(u32::MAX);
        let height = u32::try_from(y1.saturating_sub(y0).max(0)).unwrap_or(u32::MAX);
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Outcome of a change-driven wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// At least one significant change landed and the screen then held still for the quiet
    /// window (or the counter had already moved past `since`).
    Changed,
    /// Significant changes kept arriving without settling (for example a spinner or video).
    ContinuousChange,
    /// No significant change occurred before the timeout expired.
    Unchanged,
}

impl WaitOutcome {
    /// Wire/JSON status string for this outcome.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::ContinuousChange => "continuous_change",
            Self::Unchanged => "unchanged",
        }
    }
}

/// Result returned by [`ScreenChangeTracker::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitResult {
    /// Why the wait finished.
    pub outcome: WaitOutcome,
    /// Current screen change counter when the wait returned.
    pub counter: u64,
    /// Number of significant changes observed since the baseline (`since` or start counter).
    pub changes: u64,
    /// Wall-clock duration spent waiting (`Duration::ZERO` when `since` was already passed).
    pub elapsed: Duration,
    /// Bounding rectangle enclosing the changes observed, if coordinates were reported.
    pub region: Option<ChangeRect>,
}

#[derive(Default)]
struct DisplayState {
    counter: u64,
    last_change_at: Option<Instant>,
    recent_regions: VecDeque<(u64, ChangeRect)>,
}

impl DisplayState {
    fn union_since(&self, since: u64) -> Option<ChangeRect> {
        let mut acc: Option<ChangeRect> = None;
        for &(seq, rect) in &self.recent_regions {
            if seq > since {
                acc = Some(match acc {
                    Some(prev) => prev.union(rect),
                    None => rect,
                });
            }
        }
        acc
    }

    fn record(&mut self, now: Instant, region: Option<ChangeRect>) {
        self.counter = self.counter.saturating_add(1);
        self.last_change_at = Some(now);
        if let Some(rect) = region
            && rect.width > 0
            && rect.height > 0
        {
            if self.recent_regions.len() >= RECENT_REGIONS_CAP {
                self.recent_regions.pop_front();
            }
            self.recent_regions.push_back((self.counter, rect));
        }
    }
}

struct DisplayTracker {
    state: Mutex<DisplayState>,
    cvar: Condvar,
}

impl DisplayTracker {
    fn new() -> Self {
        Self {
            state: Mutex::new(DisplayState::default()),
            cvar: Condvar::new(),
        }
    }
}

type WakeFn = Box<dyn Fn() + Send + Sync>;

/// Per-display change counter registry and waiter coordinator.
pub struct ScreenChangeTracker {
    displays: Mutex<HashMap<u32, Arc<DisplayTracker>>>,
    active_waiters: AtomicUsize,
    waiter_wake: Mutex<Option<WakeFn>>,
}

impl Default for ScreenChangeTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenChangeTracker {
    /// Creates an empty tracker with no displays or active waiters.
    pub fn new() -> Self {
        Self {
            displays: Mutex::new(HashMap::new()),
            active_waiters: AtomicUsize::new(0),
            waiter_wake: Mutex::new(None),
        }
    }

    /// Registers a wakeup callback invoked whenever a waiter begins waiting (used by the
    /// Wayland compositor so an idle 250 ms timer immediately steps down to 16 ms frame
    /// callbacks while a change-waiter is waiting).
    pub fn set_waiter_wake(&self, wake: Option<WakeFn>) {
        *self.waiter_wake.lock().unwrap_or_else(|p| p.into_inner()) = wake;
    }

    /// True while at least one thread is actively waiting in [`Self::wait`].
    pub fn has_active_waiters(&self) -> bool {
        self.active_waiters.load(Ordering::Relaxed) > 0
    }

    fn tracker_for(&self, display: u32) -> Arc<DisplayTracker> {
        let mut map = self.displays.lock().unwrap_or_else(|p| p.into_inner());
        map.entry(display)
            .or_insert_with(|| Arc::new(DisplayTracker::new()))
            .clone()
    }

    /// Current change counter for `display`.
    pub fn counter(&self, display: u32) -> u64 {
        let tracker = self.tracker_for(display);
        let state = tracker.state.lock().unwrap_or_else(|p| p.into_inner());
        state.counter
    }

    /// Records damage rectangles on `display`.
    ///
    /// Ignores damage whose summed pixel area is smaller than [`MIN_SIGNIFICANT_PIXELS`] so a
    /// blinking text caret does not advance the counter. Returns `true` if the counter moved.
    pub fn note_damage(&self, display: u32, rects: &[ChangeRect]) -> bool {
        let mut total_area = 0u64;
        let mut bounds: Option<ChangeRect> = None;
        for &rect in rects {
            let area = rect.area();
            if area == 0 {
                continue;
            }
            total_area = total_area.saturating_add(area);
            bounds = Some(match bounds {
                Some(acc) => acc.union(rect),
                None => rect,
            });
        }
        if total_area < MIN_SIGNIFICANT_PIXELS {
            return false;
        }
        self.note_change(display, bounds);
        true
    }

    /// Unconditionally records a significant visual change on `display` (for example a window
    /// unmap, WM redraw, or full-screen damage where exact rectangles were unavailable).
    pub fn note_change(&self, display: u32, region: Option<ChangeRect>) {
        let tracker = self.tracker_for(display);
        let mut state = tracker.state.lock().unwrap_or_else(|p| p.into_inner());
        state.record(Instant::now(), region);
        tracker.cvar.notify_all();
    }

    /// Waits for `display` to change and hold still for `quiet`, bounded by `timeout`.
    ///
    /// - If `since` is `Some(s)` and the counter has already advanced past `s`, returns
    ///   immediately with [`WaitOutcome::Changed`] and `elapsed == Duration::ZERO`.
    /// - Once a significant change arrives, waits until `quiet` elapses with no further
    ///   significant change, returning [`WaitOutcome::Changed`].
    /// - If changes continue arriving without settling past the continuous-animation cap (or
    ///   until `timeout` expires with repeated updates), returns
    ///   [`WaitOutcome::ContinuousChange`].
    /// - If no significant change arrives before `timeout`, returns [`WaitOutcome::Unchanged`].
    pub fn wait(
        &self,
        display: u32,
        since: Option<u64>,
        timeout: Duration,
        quiet: Duration,
    ) -> WaitResult {
        self.wait_while(display, since, timeout, quiet, None)
    }

    /// As [`Self::wait`], for as long as it is `wanted`: a wait nobody is there for any more ends
    /// within [`ASKED_EVERY`], and what it returns is of no use.
    pub fn wait_while(
        &self,
        display: u32,
        since: Option<u64>,
        timeout: Duration,
        quiet: Duration,
        wanted: Option<&dyn Fn() -> bool>,
    ) -> WaitResult {
        let at_most = wanted.map_or(Duration::MAX, |_| ASKED_EVERY);
        let tracker = self.tracker_for(display);
        let start = Instant::now();
        let deadline = start + timeout;

        // Fast path before registering an active waiter: if the screen already moved past
        // `since`, return at once without waking the compositor or sleeping.
        {
            let state = tracker.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(s) = since
                && state.counter > s
            {
                return WaitResult {
                    outcome: WaitOutcome::Changed,
                    counter: state.counter,
                    changes: state.counter - s,
                    elapsed: Duration::ZERO,
                    region: state.union_since(s),
                };
            }
        }

        struct ActiveGuard<'a>(&'a AtomicUsize);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.active_waiters.fetch_add(1, Ordering::Relaxed);
        let _active = ActiveGuard(&self.active_waiters);
        if let Some(wake) = self
            .waiter_wake
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            wake();
        }

        let mut state = tracker.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = since
            && state.counter > s
        {
            return WaitResult {
                outcome: WaitOutcome::Changed,
                counter: state.counter,
                changes: state.counter - s,
                elapsed: Duration::ZERO,
                region: state.union_since(s),
            };
        }

        let base = since.unwrap_or(state.counter);
        let mut seen_counter = state.counter;
        let mut first_change_at: Option<Instant> = None;
        let mut accum_region: Option<ChangeRect> = None;
        let continuous_cap =
            Duration::from_millis(CONTINUOUS_CHANGE_MIN_MS).max(quiet.saturating_mul(4));

        loop {
            let now = Instant::now();
            // One that is not wanted is over now, whatever it has seen.
            let deadline = if wanted.is_none_or(|wanted| wanted()) {
                deadline
            } else {
                now
            };
            if state.counter > seen_counter {
                if let Some(rect) = state.union_since(seen_counter) {
                    accum_region = Some(match accum_region {
                        Some(prev) => prev.union(rect),
                        None => rect,
                    });
                }
                seen_counter = state.counter;
                if first_change_at.is_none() {
                    first_change_at = Some(now);
                }
            }

            if seen_counter > base {
                let changes = seen_counter - base;
                let since_last = state
                    .last_change_at
                    .map_or(quiet, |t| now.saturating_duration_since(t));
                if since_last >= quiet {
                    return WaitResult {
                        outcome: WaitOutcome::Changed,
                        counter: seen_counter,
                        changes,
                        elapsed: now.saturating_duration_since(start),
                        region: accum_region,
                    };
                }
                let continuous_span =
                    first_change_at.map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
                if changes >= CONTINUOUS_CHANGE_MIN_UPDATES && continuous_span >= continuous_cap {
                    return WaitResult {
                        outcome: WaitOutcome::ContinuousChange,
                        counter: seen_counter,
                        changes,
                        elapsed: now.saturating_duration_since(start),
                        region: accum_region,
                    };
                }
                if now >= deadline {
                    return WaitResult {
                        outcome: if changes >= 2 {
                            WaitOutcome::ContinuousChange
                        } else {
                            WaitOutcome::Changed
                        },
                        counter: seen_counter,
                        changes,
                        elapsed: now.saturating_duration_since(start),
                        region: accum_region,
                    };
                }
                let wait_for = quiet
                    .saturating_sub(since_last)
                    .min(deadline.saturating_duration_since(now))
                    .min(at_most);
                let (next_state, _) = tracker
                    .cvar
                    .wait_timeout(state, wait_for)
                    .unwrap_or_else(|p| p.into_inner());
                state = next_state;
            } else {
                if now >= deadline {
                    return WaitResult {
                        outcome: WaitOutcome::Unchanged,
                        counter: seen_counter,
                        changes: 0,
                        elapsed: now.saturating_duration_since(start),
                        region: None,
                    };
                }
                let wait_for = deadline.saturating_duration_since(now).min(at_most);
                let (next_state, _) = tracker
                    .cvar
                    .wait_timeout(state, wait_for)
                    .unwrap_or_else(|p| p.into_inner());
                state = next_state;
            }
        }
    }
}

static GLOBAL_TRACKER: LazyLock<ScreenChangeTracker> = LazyLock::new(ScreenChangeTracker::new);

/// Process-wide screen change tracker fed by both Wayland and X11 backends.
pub fn global() -> &'static ScreenChangeTracker {
    &GLOBAL_TRACKER
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn a_wait_nobody_is_there_for_ends() {
        let tracker = ScreenChangeTracker::new();
        let began = Instant::now();
        let wanted = || began.elapsed() < Duration::from_millis(400);
        let quiet = Duration::from_millis(200);
        let result = tracker.wait_while(0, None, Duration::from_secs(30), quiet, Some(&wanted));
        assert_eq!(result.outcome, WaitOutcome::Unchanged);
        assert!(began.elapsed() < Duration::from_secs(10));
    }

    /// Whole-buffer damage at any scale converts without overflow and, clipped to a display,
    /// covers that display.
    #[test]
    fn whole_buffer_damage_counts_as_the_display_it_covers() {
        let display = ChangeRect {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        for scale in [1, 2, 3] {
            let whole = ChangeRect::from_damage(0, 0, i32::MAX, i32::MAX, scale).unwrap();
            assert!(
                whole.width > 0 && whole.height > 0,
                "scale {scale}: {whole:?}"
            );
            let placed = ChangeRect {
                x: 1900,
                y: -10,
                ..whole
            };
            assert_eq!(
                placed.clipped(display),
                Some(display),
                "scale {scale}: {placed:?}"
            );
            let tracker = ScreenChangeTracker::new();
            assert!(tracker.note_damage(2, &[placed.clipped(display).unwrap()]));
            assert_eq!(tracker.counter(2), 1);
        }
        assert_eq!(
            ChangeRect::from_damage(3, 5, 3, 3, 2),
            Some(ChangeRect {
                x: 1,
                y: 2,
                width: 2,
                height: 2
            })
        );
        assert_eq!(ChangeRect::from_damage(0, 0, 0, 4, 2), None);
        assert_eq!(ChangeRect::from_damage(0, 0, -4, 4, 1), None);
        let beside = ChangeRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(beside.clipped(display), None);
    }

    /// A tiny blinking caret below the pixel threshold never moves the counter or wakes wait.
    #[test]
    fn blinking_caret_damage_is_ignored() {
        let tracker = ScreenChangeTracker::new();
        let caret = ChangeRect {
            x: 100,
            y: 200,
            width: 2,
            height: 18,
        };
        assert!(!tracker.note_damage(0, &[caret]));
        assert_eq!(tracker.counter(0), 0);

        let result = tracker.wait(
            0,
            Some(0),
            Duration::from_millis(80),
            Duration::from_millis(30),
        );
        assert_eq!(result.outcome, WaitOutcome::Unchanged);
        assert_eq!(result.counter, 0);
        assert!(result.elapsed >= Duration::from_millis(70));
    }

    /// A change that landed between an action and its wait returns at once without sleeping.
    #[test]
    fn change_before_wait_returns_at_once() {
        let tracker = ScreenChangeTracker::new();
        let before = tracker.counter(0);
        let dialog = ChangeRect {
            x: 200,
            y: 150,
            width: 400,
            height: 300,
        };
        assert!(tracker.note_damage(0, &[dialog]));

        let result = tracker.wait(
            0,
            Some(before),
            Duration::from_secs(5),
            Duration::from_millis(200),
        );
        assert_eq!(result.outcome, WaitOutcome::Changed);
        assert_eq!(result.elapsed, Duration::ZERO);
        assert_eq!(result.counter, before + 1);
        assert_eq!(result.changes, 1);
        assert_eq!(result.region, Some(dialog));
    }

    /// A draw landing mid-wait returns promptly after the quiet window rather than sleeping the
    /// full timeout.
    #[test]
    fn delayed_draw_returns_within_quiet_window() {
        let tracker = Arc::new(ScreenChangeTracker::new());
        let since = tracker.counter(0);
        let writer = {
            let tracker = Arc::clone(&tracker);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(120));
                tracker.note_damage(
                    0,
                    &[ChangeRect {
                        x: 50,
                        y: 60,
                        width: 300,
                        height: 200,
                    }],
                );
            })
        };

        let result = tracker.wait(
            0,
            Some(since),
            Duration::from_secs(5),
            Duration::from_millis(80),
        );
        writer.join().unwrap();

        assert_eq!(result.outcome, WaitOutcome::Changed);
        assert_eq!(result.changes, 1);
        assert!(
            result.elapsed >= Duration::from_millis(180)
                && result.elapsed < Duration::from_millis(800),
            "expected return right after draw + quiet, got {:?}",
            result.elapsed
        );
        assert_eq!(
            result.region,
            Some(ChangeRect {
                x: 50,
                y: 60,
                width: 300,
                height: 200,
            })
        );
    }

    /// Continuous redraws (such as a spinner or video) are reported as continuous change
    /// instead of holding a long timeout without a word. The quiet window is many spinner
    /// periods long, so a busy host's scheduling delay does not read as the screen settling.
    #[test]
    fn continuous_spinner_reports_continuous_change_before_long_timeout() {
        let tracker = Arc::new(ScreenChangeTracker::new());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spinner_rect = ChangeRect {
            x: 600,
            y: 300,
            width: 32,
            height: 32,
        };
        let spinner = {
            let tracker = Arc::clone(&tracker);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    tracker.note_damage(0, &[spinner_rect]);
                    thread::sleep(Duration::from_millis(30));
                }
            })
        };

        let result = tracker.wait(0, None, Duration::from_secs(10), Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        spinner.join().unwrap();

        assert_eq!(result.outcome, WaitOutcome::ContinuousChange);
        assert!(result.changes >= CONTINUOUS_CHANGE_MIN_UPDATES);
        assert!(
            result.elapsed < Duration::from_secs(5),
            "spinner should report early instead of burning 10 s timeout: {:?}",
            result.elapsed
        );
        assert_eq!(result.region, Some(spinner_rect));
    }

    /// Separate displays maintain independent counters and wakeups.
    #[test]
    fn displays_track_changes_independently() {
        let tracker = ScreenChangeTracker::new();
        assert!(tracker.note_damage(
            1,
            &[ChangeRect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            }]
        ));
        assert_eq!(tracker.counter(0), 0);
        assert_eq!(tracker.counter(1), 1);
    }
}
