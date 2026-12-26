/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Sliding-window live stream telemetry tracker for the WebSockets transport.
//!
//! [`TelemetryTracker`] aggregates incoming video frame IDs (deduplicated so multi-stripe JPEG
//! frames count once per frame), video and audio byte rates, RTT and jitter from ping/pong or
//! ack timing, exponential moving average decode duration, and realized stream resolution into
//! [`selkies_ui::contract::TelemetrySnapshot`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use selkies_ui::contract::TelemetrySnapshot;

/// Default sliding measurement window for FPS and bitrate estimation.
pub const DEFAULT_TELEMETRY_WINDOW: Duration = Duration::from_secs(1);

/// Minimum effective elapsed duration (seconds) used when computing rates from a fresh window.
const MIN_RATE_ELAPSED_SECS: f64 = 0.05;

/// Smoothing factor for RTT EMA updates.
const RTT_EMA_ALPHA: f32 = 0.25;

/// Smoothing factor for inter-sample RTT jitter EMA updates.
const JITTER_EMA_ALPHA: f32 = 0.25;

/// Smoothing factor for client decode duration EMA updates.
const DECODE_EMA_ALPHA: f32 = 0.20;

/// Maximum number of in-flight ping probes tracked simultaneously.
const MAX_PENDING_PINGS: usize = 64;

/// Maximum number of recent frame arrival timestamps remembered for fallback ack latency.
const MAX_TRACKED_FRAMES: usize = 128;

/// Sliding-window telemetry tracker emitting [`TelemetrySnapshot`] readings.
#[derive(Clone, Debug)]
pub struct TelemetryTracker {
    window: Duration,
    started_at: Instant,
    video_samples: VecDeque<(Instant, u16, usize)>,
    audio_samples: VecDeque<(Instant, usize)>,
    pending_pings: HashMap<u64, Instant>,
    frame_arrivals: HashMap<u16, Instant>,
    frame_arrival_order: VecDeque<u16>,
    rtt_ms: Option<f32>,
    last_rtt_sample_ms: Option<f32>,
    jitter_ms: f32,
    decode_ms: Option<f32>,
    packet_loss_pct: f32,
    width: u32,
    height: u32,
}

impl Default for TelemetryTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryTracker {
    /// Creates a telemetry tracker with the default 1-second sliding window.
    #[must_use]
    pub fn new() -> Self {
        Self::with_window_at(DEFAULT_TELEMETRY_WINDOW, Instant::now())
    }

    /// Creates a telemetry tracker with a custom sliding window duration.
    #[must_use]
    pub fn with_window(window: Duration) -> Self {
        Self::with_window_at(window, Instant::now())
    }

    /// Creates a telemetry tracker anchored at a caller-supplied timestamp (for deterministic
    /// tests).
    #[must_use]
    pub fn with_window_at(window: Duration, now: Instant) -> Self {
        let clamped_window = if window.is_zero() {
            DEFAULT_TELEMETRY_WINDOW
        } else {
            window
        };
        Self {
            window: clamped_window,
            started_at: now,
            video_samples: VecDeque::new(),
            audio_samples: VecDeque::new(),
            pending_pings: HashMap::new(),
            frame_arrivals: HashMap::new(),
            frame_arrival_order: VecDeque::new(),
            rtt_ms: None,
            last_rtt_sample_ms: None,
            jitter_ms: 0.0,
            decode_ms: None,
            packet_loss_pct: 0.0,
            width: 0,
            height: 0,
        }
    }

    /// Records an inbound video frame or stripe at the current monotonic instant.
    pub fn note_video_frame(
        &mut self,
        frame_id: u16,
        byte_len: usize,
        width: Option<u32>,
        height: Option<u32>,
    ) {
        self.note_video_frame_at(frame_id, byte_len, width, height, Instant::now());
    }

    /// Records an inbound video frame or stripe at explicit timestamp `now`.
    pub fn note_video_frame_at(
        &mut self,
        frame_id: u16,
        byte_len: usize,
        width: Option<u32>,
        height: Option<u32>,
        now: Instant,
    ) {
        self.prune(now);
        self.video_samples.push_back((now, frame_id, byte_len));
        if let (Some(w), Some(h)) = (width, height)
            && w > 0
            && h > 0
        {
            self.width = w;
            self.height = h;
        }
        if !self.frame_arrivals.contains_key(&frame_id) {
            if self.frame_arrival_order.len() >= MAX_TRACKED_FRAMES
                && let Some(evicted) = self.frame_arrival_order.pop_front()
            {
                self.frame_arrivals.remove(&evicted);
            }
            self.frame_arrival_order.push_back(frame_id);
            self.frame_arrivals.insert(frame_id, now);
        }
    }

    /// Records an inbound audio payload of `byte_len` bytes at the current monotonic instant.
    pub fn note_audio_bytes(&mut self, byte_len: usize) {
        self.note_audio_bytes_at(byte_len, Instant::now());
    }

    /// Records an inbound audio payload of `byte_len` bytes at explicit timestamp `now`.
    pub fn note_audio_bytes_at(&mut self, byte_len: usize, now: Instant) {
        self.prune(now);
        if byte_len > 0 {
            self.audio_samples.push_back((now, byte_len));
        }
    }

    /// Updates the reported stream resolution when both dimensions are non-zero.
    pub fn set_resolution(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.width = width;
            self.height = height;
        }
    }

    /// Records an outbound ping sequence number for RTT measurement.
    pub fn note_ping_sent(&mut self, seq: u64) {
        self.note_ping_sent_at(seq, Instant::now());
    }

    /// Records an outbound ping sequence number at explicit timestamp `now`.
    pub fn note_ping_sent_at(&mut self, seq: u64, now: Instant) {
        if self.pending_pings.len() >= MAX_PENDING_PINGS {
            let cutoff = now.checked_sub(Duration::from_secs(30)).unwrap_or(now);
            self.pending_pings.retain(|_, sent_at| *sent_at >= cutoff);
            if self.pending_pings.len() >= MAX_PENDING_PINGS {
                self.pending_pings.clear();
            }
        }
        self.pending_pings.insert(seq, now);
    }

    /// Completes a tracked ping probe upon receiving its matching pong/echo, returning the
    /// measured round-trip time in milliseconds when `seq` was pending.
    pub fn note_pong_received(&mut self, seq: u64) -> Option<f32> {
        self.note_pong_received_at(seq, Instant::now())
    }

    /// Completes a tracked ping probe at explicit timestamp `now`.
    pub fn note_pong_received_at(&mut self, seq: u64, now: Instant) -> Option<f32> {
        let sent_at = self.pending_pings.remove(&seq)?;
        let rtt_ms = now.saturating_duration_since(sent_at).as_secs_f32() * 1000.0;
        self.record_rtt_ms(rtt_ms);
        Some(rtt_ms)
    }

    /// Feeds one RTT sample (in milliseconds) into the smoothed RTT and jitter estimators.
    pub fn record_rtt_ms(&mut self, rtt_ms: f32) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        if let Some(prev) = self.last_rtt_sample_ms {
            let delta = (rtt_ms - prev).abs();
            self.jitter_ms = if self.jitter_ms == 0.0 {
                delta
            } else {
                self.jitter_ms + JITTER_EMA_ALPHA * (delta - self.jitter_ms)
            };
        }
        self.last_rtt_sample_ms = Some(rtt_ms);
        self.rtt_ms = Some(match self.rtt_ms {
            Some(current) => current + RTT_EMA_ALPHA * (rtt_ms - current),
            None => rtt_ms,
        });
    }

    /// Records a frame acknowledgment and updates the client decode time EMA.
    ///
    /// When no ping/pong RTT has been observed yet and the frame's receive timestamp was
    /// tracked, also seeds a conservative local turnaround estimate without overriding real
    /// ping RTT samples once available.
    pub fn note_frame_acked(&mut self, frame_id: u16, decode_ms: f32) {
        self.note_frame_acked_at(frame_id, decode_ms, Instant::now());
    }

    /// Records a frame acknowledgment at explicit timestamp `now`.
    pub fn note_frame_acked_at(&mut self, frame_id: u16, decode_ms: f32, now: Instant) {
        if decode_ms.is_finite() && decode_ms >= 0.0 {
            self.decode_ms = Some(match self.decode_ms {
                Some(current) => current + DECODE_EMA_ALPHA * (decode_ms - current),
                None => decode_ms,
            });
        }
        if let Some(arrived_at) = self.frame_arrivals.remove(&frame_id)
            && self.rtt_ms.is_none()
        {
            let turnaround_ms = now.saturating_duration_since(arrived_at).as_secs_f32() * 1000.0;
            if turnaround_ms.is_finite() && turnaround_ms >= 0.0 {
                self.record_rtt_ms(turnaround_ms);
            }
        }
    }

    /// Updates observed packet loss percentage (clamped to `0.0..=100.0`).
    pub fn set_packet_loss_pct(&mut self, pct: f32) {
        if pct.is_finite() {
            self.packet_loss_pct = pct.clamp(0.0, 100.0);
        }
    }

    /// Computes a [`TelemetrySnapshot`] at the current monotonic instant.
    #[must_use]
    pub fn snapshot(&mut self) -> TelemetrySnapshot {
        self.snapshot_at(Instant::now())
    }

    /// Computes a [`TelemetrySnapshot`] at explicit timestamp `now`.
    #[must_use]
    pub fn snapshot_at(&mut self, now: Instant) -> TelemetrySnapshot {
        self.prune(now);

        let window_secs = self.window.as_secs_f64();
        let since_start = now.saturating_duration_since(self.started_at).as_secs_f64();
        let elapsed_secs = since_start.clamp(MIN_RATE_ELAPSED_SECS, window_secs);

        let mut unique_ids = HashSet::with_capacity(self.video_samples.len());
        let mut video_bytes: u64 = 0;
        for &(_, frame_id, len) in &self.video_samples {
            unique_ids.insert(frame_id);
            video_bytes = video_bytes.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
        }

        let mut audio_bytes: u64 = 0;
        for &(_, len) in &self.audio_samples {
            audio_bytes = audio_bytes.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
        }

        let fps = (unique_ids.len() as f64 / elapsed_secs) as f32;
        let video_bitrate_kbps = bytes_to_kbps(video_bytes, elapsed_secs);
        let audio_bitrate_kbps = bytes_to_kbps(audio_bytes, elapsed_secs);

        TelemetrySnapshot {
            rtt_ms: self.rtt_ms.unwrap_or(0.0),
            jitter_ms: self.jitter_ms,
            decode_ms: self.decode_ms.unwrap_or(0.0),
            fps,
            video_bitrate_kbps,
            audio_bitrate_kbps,
            packet_loss_pct: self.packet_loss_pct,
            width: self.width,
            height: self.height,
        }
    }

    fn prune(&mut self, now: Instant) {
        let Some(cutoff) = now.checked_sub(self.window) else {
            return;
        };
        while let Some(&(ts, _, _)) = self.video_samples.front() {
            if ts < cutoff {
                self.video_samples.pop_front();
            } else {
                break;
            }
        }
        while let Some(&(ts, _)) = self.audio_samples.front() {
            if ts < cutoff {
                self.audio_samples.pop_front();
            } else {
                break;
            }
        }
    }
}

fn bytes_to_kbps(bytes: u64, elapsed_secs: f64) -> u32 {
    if bytes == 0 || elapsed_secs <= 0.0 {
        return 0;
    }
    let kbps = ((bytes as f64) * 8.0 / elapsed_secs / 1000.0).round();
    if !kbps.is_finite() || kbps <= 0.0 {
        return 0;
    }
    if kbps >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        kbps as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_counts_unique_frame_ids_and_bitrates() {
        let t0 = Instant::now();
        let mut tracker = TelemetryTracker::with_window_at(Duration::from_secs(1), t0);

        // Emit 30 unique frames over 1 second, each split into 2 stripes of 5000 bytes
        // (10_000 bytes/frame * 30 = 300_000 bytes/s = 2400 kbps).
        for i in 0..30u16 {
            let at = t0 + Duration::from_millis(u64::from(i) * 33 + 10);
            tracker.note_video_frame_at(i, 5_000, Some(1920), Some(1080), at);
            tracker.note_video_frame_at(i, 5_000, Some(1920), Some(1080), at);
        }

        // Emit 50 audio packets of 320 bytes over 1 second (16_000 bytes/s = 128 kbps).
        for i in 0..50u64 {
            let at = t0 + Duration::from_millis(i * 20 + 5);
            tracker.note_audio_bytes_at(320, at);
        }

        let snap = tracker.snapshot_at(t0 + Duration::from_secs(1));
        assert!(
            (snap.fps - 30.0).abs() < 0.01,
            "expected 30 fps, got {}",
            snap.fps
        );
        assert_eq!(snap.video_bitrate_kbps, 2400);
        assert_eq!(snap.audio_bitrate_kbps, 128);
        assert_eq!(snap.width, 1920);
        assert_eq!(snap.height, 1080);

        // Advance past the entire 1-second window: samples expire to 0.
        let expired = tracker.snapshot_at(t0 + Duration::from_secs(3));
        assert_eq!(expired.fps, 0.0);
        assert_eq!(expired.video_bitrate_kbps, 0);
        assert_eq!(expired.audio_bitrate_kbps, 0);
        // Resolution persists across idle gaps.
        assert_eq!(expired.width, 1920);
        assert_eq!(expired.height, 1080);
    }

    #[test]
    fn rtt_jitter_and_decode_ema_track_samples() {
        let t0 = Instant::now();
        let mut tracker = TelemetryTracker::with_window_at(Duration::from_secs(1), t0);

        tracker.note_ping_sent_at(1, t0);
        let rtt1 = tracker
            .note_pong_received_at(1, t0 + Duration::from_millis(20))
            .expect("pong 1 matched");
        assert!((rtt1 - 20.0).abs() < 0.1);

        tracker.note_ping_sent_at(2, t0 + Duration::from_millis(100));
        let rtt2 = tracker
            .note_pong_received_at(2, t0 + Duration::from_millis(132))
            .expect("pong 2 matched");
        assert!((rtt2 - 32.0).abs() < 0.1);

        tracker.note_frame_acked_at(10, 4.0, t0 + Duration::from_millis(150));
        tracker.note_frame_acked_at(11, 9.0, t0 + Duration::from_millis(166));

        let snap = tracker.snapshot_at(t0 + Duration::from_millis(200));
        // RTT EMA: 20 + 0.25 * (32 - 20) = 23.0 ms.
        assert!((snap.rtt_ms - 23.0).abs() < 0.2, "got rtt {}", snap.rtt_ms);
        // Jitter seeded by |32 - 20| = 12.0 ms.
        assert!(
            (snap.jitter_ms - 12.0).abs() < 0.2,
            "got jitter {}",
            snap.jitter_ms
        );
        // Decode EMA: 4.0 + 0.2 * (9.0 - 4.0) = 5.0 ms.
        assert!(
            (snap.decode_ms - 5.0).abs() < 0.05,
            "got decode {}",
            snap.decode_ms
        );
    }

    #[test]
    fn ack_turnaround_seeds_rtt_when_no_ping_observed() {
        let t0 = Instant::now();
        let mut tracker = TelemetryTracker::with_window_at(Duration::from_secs(1), t0);
        tracker.note_video_frame_at(7, 1024, Some(1280), Some(720), t0);
        tracker.note_frame_acked_at(7, 3.5, t0 + Duration::from_millis(15));
        let snap = tracker.snapshot_at(t0 + Duration::from_millis(100));
        assert!((snap.rtt_ms - 15.0).abs() < 0.1);
        assert!((snap.decode_ms - 3.5).abs() < 0.01);
    }
}
