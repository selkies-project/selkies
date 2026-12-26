/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Adaptive low-latency Opus jitter buffer for Selkies audio playback.
//!
//! Absorbs network arrival jitter with a 40 ms (2-frame) default target depth, dynamically
//! widens its target depth when `0x09` video-piece fragmentation flags report audio starvation
//! or a narrowed path ([`PathPacingHint`]), relaxes smoothly back to baseline once hints stop,
//! and drains cleanly to silence on server `WS_QUIET` (`0x80`) marks without triggering false
//! packet-loss concealment (PLC).

use std::collections::VecDeque;

use bytes::Bytes;

use crate::types::{AudioPacket, PathPacingHint};

/// Maximum consecutive PLC concealment pops before pausing playback to re-buffer cleanly.
const MAX_CONSECUTIVE_PLC: usize = 3;

/// Configuration governing [`AudioJitterBuffer`] latency targets and adaptation speed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioJitterConfig {
    /// Duration of one Opus frame in milliseconds (20 ms by default).
    pub frame_duration_ms: u32,
    /// Baseline target buffering depth in frames (default `2` = 40 ms).
    pub base_target_frames: usize,
    /// Minimum target depth in frames (default `1` = 20 ms).
    pub min_target_frames: usize,
    /// Maximum adaptive target depth in frames (default `12` = 240 ms).
    pub max_target_frames: usize,
    /// Hard queue ceiling in frames; oldest frames drop if exceeded (default `24` = 480 ms).
    pub max_queue_frames: usize,
    /// Frames added to target depth on a `PathPacingHint { audio_starves: true, .. }`.
    pub starve_widen_step: usize,
    /// Frames added to target depth on a `PathPacingHint { path_narrowed: true, .. }`.
    pub narrowed_widen_step: usize,
    /// Number of consecutive clean pops without pacing hints before stepping target depth down
    /// by one frame toward `base_target_frames` (default `25` = 500 ms at 20 ms/frame).
    pub relax_clean_pops: usize,
}

impl Default for AudioJitterConfig {
    fn default() -> Self {
        Self {
            frame_duration_ms: 20,
            base_target_frames: 2,
            min_target_frames: 1,
            max_target_frames: 12,
            max_queue_frames: 24,
            starve_widen_step: 1,
            narrowed_widen_step: 2,
            relax_clean_pops: 25,
        }
    }
}

/// Output of one playback-interval [`AudioJitterBuffer::pop_frame`] tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JitterPop {
    /// Encoded Opus packet ready for [`crate::audio::OpusAudioDecoder`].
    Packet(Bytes),
    /// Clean silence (idle, pre-buffering, or drained after a server quiet mark); play zeros.
    Silence,
    /// Unexpected mid-stream underrun; invoke Opus PLC (`decode_plc_f32` / `decode_plc_i16`).
    Conceal,
}

/// Diagnostic snapshot of [`AudioJitterBuffer`] state and counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JitterStats {
    /// Number of encoded Opus frames currently queued.
    pub queued_frames: usize,
    /// Active target buffering depth in frames.
    pub target_frames: usize,
    /// Active target buffering depth in milliseconds.
    pub target_ms: u32,
    /// Whether the buffer is actively playing out frames rather than pre-buffering.
    pub playing: bool,
    /// Whether the server flagged a quiet pause and queued tail frames are draining out.
    pub draining_quiet: bool,
    /// Total unexpected mid-stream underruns concealed via PLC.
    pub underruns: u64,
    /// Total oldest frames discarded to enforce `max_queue_frames`.
    pub dropped_overflow: u64,
    /// Total `audio_starves` pacing hints observed.
    pub starve_hints: u64,
    /// Total `path_narrowed` pacing hints observed.
    pub narrowed_hints: u64,
    /// Total duplicate RED-timestamped packets skipped.
    pub deduplicated: u64,
}

#[derive(Clone, Debug)]
struct QueuedFrame {
    opus: Bytes,
    quiet_tail: bool,
}

/// Adaptive Opus audio jitter buffer driven by inbound [`AudioPacket`]s and [`PathPacingHint`]s.
#[derive(Debug)]
pub struct AudioJitterBuffer {
    config: AudioJitterConfig,
    queue: VecDeque<QueuedFrame>,
    target_frames: usize,
    playing: bool,
    draining_quiet: bool,
    clean_pops_since_hint: usize,
    consecutive_plc: usize,
    last_timestamp: Option<u32>,
    underruns: u64,
    dropped_overflow: u64,
    starve_hints: u64,
    narrowed_hints: u64,
    deduplicated: u64,
}

impl Default for AudioJitterBuffer {
    fn default() -> Self {
        Self::new(AudioJitterConfig::default())
    }
}

impl AudioJitterBuffer {
    /// Creates a new jitter buffer with sanitized `config` bounds.
    #[must_use]
    pub fn new(mut config: AudioJitterConfig) -> Self {
        config.frame_duration_ms = config.frame_duration_ms.max(1);
        config.min_target_frames = config.min_target_frames.max(1);
        config.max_target_frames = config.max_target_frames.max(config.min_target_frames);
        config.base_target_frames = config
            .base_target_frames
            .clamp(config.min_target_frames, config.max_target_frames);
        config.max_queue_frames = config.max_queue_frames.max(config.max_target_frames + 2);
        config.relax_clean_pops = config.relax_clean_pops.max(1);

        Self {
            target_frames: config.base_target_frames,
            config,
            queue: VecDeque::with_capacity(config.max_queue_frames),
            playing: false,
            draining_quiet: false,
            clean_pops_since_hint: 0,
            consecutive_plc: 0,
            last_timestamp: None,
            underruns: 0,
            dropped_overflow: 0,
            starve_hints: 0,
            narrowed_hints: 0,
            deduplicated: 0,
        }
    }

    /// Returns the current adaptive target buffering depth in frames.
    #[must_use]
    pub const fn target_frames(&self) -> usize {
        self.target_frames
    }

    /// Returns the current adaptive target buffering depth in milliseconds.
    #[must_use]
    pub fn target_ms(&self) -> u32 {
        u32::try_from(self.target_frames)
            .unwrap_or(u32::MAX)
            .saturating_mul(self.config.frame_duration_ms)
    }

    /// Returns the number of queued Opus frames waiting to play.
    #[must_use]
    pub fn queued_frames(&self) -> usize {
        self.queue.len()
    }

    /// Returns a snapshot of buffer state and diagnostic counters.
    #[must_use]
    pub fn stats(&self) -> JitterStats {
        JitterStats {
            queued_frames: self.queue.len(),
            target_frames: self.target_frames,
            target_ms: self.target_ms(),
            playing: self.playing,
            draining_quiet: self.draining_quiet,
            underruns: self.underruns,
            dropped_overflow: self.dropped_overflow,
            starve_hints: self.starve_hints,
            narrowed_hints: self.narrowed_hints,
            deduplicated: self.deduplicated,
        }
    }

    /// Clears queued audio and restores the baseline target depth.
    pub fn reset(&mut self) {
        self.queue.clear();
        self.target_frames = self.config.base_target_frames;
        self.playing = false;
        self.draining_quiet = false;
        self.clean_pops_since_hint = 0;
        self.consecutive_plc = 0;
        self.last_timestamp = None;
    }

    /// Applies a `0x09` piece reassembly pacing hint, widening the target depth when the video
    /// path starves audio or narrows.
    pub fn on_pacing_hint(&mut self, hint: PathPacingHint) {
        if !hint.audio_starves && !hint.path_narrowed {
            return;
        }
        self.clean_pops_since_hint = 0;
        if hint.audio_starves {
            self.starve_hints = self.starve_hints.saturating_add(1);
        }
        if hint.path_narrowed {
            self.narrowed_hints = self.narrowed_hints.saturating_add(1);
        }
        let step = if hint.path_narrowed {
            self.config
                .narrowed_widen_step
                .max(self.config.starve_widen_step)
        } else {
            self.config.starve_widen_step
        };
        self.target_frames = self
            .target_frames
            .saturating_add(step)
            .min(self.config.max_target_frames);
    }

    /// Enqueues an inbound [`AudioPacket`] from the transport.
    ///
    /// Handles bare `quiet` silence markers (`opus.is_empty()`), trailing quiet tail frames,
    /// serial-number timestamp deduplication for RED recovery, and bounded overflow trimming.
    pub fn push_packet(&mut self, packet: AudioPacket) {
        if packet.quiet && packet.data.is_empty() {
            // Bare `[0x01, WS_QUIET]`: drain everything already queued without stalling for
            // target fill, and stop cleanly at silence once drained.
            self.draining_quiet = true;
            return;
        }

        // Samples that are not coded are nothing for the decoder these packets go to.
        if packet.pcm {
            self.draining_quiet |= packet.quiet;
            return;
        }

        if let Some(ts) = packet.timestamp {
            if let Some(last) = self.last_timestamp {
                let delta = ts.wrapping_sub(last).cast_signed();
                if delta <= 0 {
                    self.deduplicated = self.deduplicated.saturating_add(1);
                    return;
                }
            }
            self.last_timestamp = Some(ts);
        }

        if packet.data.is_empty() {
            return;
        }

        self.draining_quiet = packet.quiet;
        self.queue.push_back(QueuedFrame {
            opus: packet.data,
            quiet_tail: packet.quiet,
        });

        while self.queue.len() > self.config.max_queue_frames {
            let _ = self.queue.pop_front();
            self.dropped_overflow = self.dropped_overflow.saturating_add(1);
        }
    }

    /// Pops the next playback action for one audio frame interval (typically 20 ms).
    pub fn pop_frame(&mut self) -> JitterPop {
        if !self.playing {
            if self.queue.len() >= self.target_frames
                || (self.draining_quiet && !self.queue.is_empty())
            {
                self.playing = true;
                self.consecutive_plc = 0;
            } else {
                if self.queue.is_empty() {
                    self.draining_quiet = false;
                }
                return JitterPop::Silence;
            }
        }

        if let Some(frame) = self.queue.pop_front() {
            self.consecutive_plc = 0;
            if frame.quiet_tail {
                self.draining_quiet = true;
            }
            if self.target_frames > self.config.base_target_frames {
                self.clean_pops_since_hint = self.clean_pops_since_hint.saturating_add(1);
                if self.clean_pops_since_hint >= self.config.relax_clean_pops {
                    self.target_frames = self
                        .target_frames
                        .saturating_sub(1)
                        .max(self.config.base_target_frames);
                    self.clean_pops_since_hint = 0;
                }
            }
            return JitterPop::Packet(frame.opus);
        }

        if self.draining_quiet {
            // Reached the end of a sender-gated quiet pause: return to idle silence cleanly.
            self.playing = false;
            self.draining_quiet = false;
            self.consecutive_plc = 0;
            return JitterPop::Silence;
        }

        // Unexpected mid-stream underrun: conceal brief gaps with PLC and widen target depth.
        self.underruns = self.underruns.saturating_add(1);
        self.clean_pops_since_hint = 0;
        self.consecutive_plc = self.consecutive_plc.saturating_add(1);
        self.target_frames = self
            .target_frames
            .saturating_add(1)
            .min(self.config.max_target_frames);

        if self.consecutive_plc <= MAX_CONSECUTIVE_PLC {
            JitterPop::Conceal
        } else {
            self.playing = false;
            self.consecutive_plc = 0;
            JitterPop::Silence
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(id: u8, ts: Option<u32>, quiet: bool) -> AudioPacket {
        AudioPacket {
            quiet,
            timestamp: ts,
            pcm: false,
            data: Bytes::from(vec![id; 16]),
        }
    }

    #[test]
    fn jitter_buffer_waits_for_40ms_target_then_plays_in_order() {
        let mut jb = AudioJitterBuffer::default();
        assert_eq!(jb.target_frames(), 2);
        assert_eq!(jb.target_ms(), 40);

        // One frame is below the 2-frame (40 ms) target: emits silence while buffering.
        jb.push_packet(pkt(1, Some(960), false));
        assert_eq!(jb.pop_frame(), JitterPop::Silence);

        // Second frame meets target: playback starts immediately in FIFO order.
        jb.push_packet(pkt(2, Some(1920), false));
        assert_eq!(jb.pop_frame(), JitterPop::Packet(Bytes::from(vec![1; 16])));
        assert_eq!(jb.pop_frame(), JitterPop::Packet(Bytes::from(vec![2; 16])));
    }

    #[test]
    fn jitter_buffer_widens_on_pacing_hints_and_relaxes_smoothly() {
        let mut jb = AudioJitterBuffer::new(AudioJitterConfig {
            relax_clean_pops: 4,
            ..AudioJitterConfig::default()
        });
        assert_eq!(jb.target_frames(), 2);

        jb.on_pacing_hint(PathPacingHint {
            audio_starves: true,
            path_narrowed: false,
        });
        assert_eq!(jb.target_frames(), 3);

        jb.on_pacing_hint(PathPacingHint {
            audio_starves: true,
            path_narrowed: true,
        });
        assert_eq!(jb.target_frames(), 5);
        assert_eq!(jb.stats().starve_hints, 2);
        assert_eq!(jb.stats().narrowed_hints, 1);

        // Feed steady frames with no further hints and confirm smooth relaxation back to 2 frames.
        for i in 0..20u32 {
            jb.push_packet(pkt((i % 250) as u8, Some(i * 960), false));
            if jb.queued_frames() >= jb.target_frames() || jb.stats().playing {
                let popped = jb.pop_frame();
                assert!(matches!(popped, JitterPop::Packet(_)));
            }
        }
        assert_eq!(jb.target_frames(), 2);
        assert_eq!(jb.stats().underruns, 0);
    }

    #[test]
    fn jitter_buffer_drains_quiet_marker_cleanly_without_underrun() {
        let mut jb = AudioJitterBuffer::default();
        jb.push_packet(pkt(10, Some(960), false));
        // Bare WS_QUIET arrives while only 1 frame is queued: drain it cleanly instead of stalling.
        jb.push_packet(AudioPacket {
            quiet: true,
            timestamp: None,
            pcm: false,
            data: Bytes::new(),
        });

        assert_eq!(jb.pop_frame(), JitterPop::Packet(Bytes::from(vec![10; 16])));
        assert_eq!(jb.pop_frame(), JitterPop::Silence);
        assert_eq!(jb.stats().underruns, 0);
        assert!(!jb.stats().playing);
    }

    #[test]
    fn samples_that_are_not_coded_are_not_taken_for_opus() {
        let mut jb = AudioJitterBuffer::default();
        jb.push_packet(AudioPacket {
            pcm: true,
            ..pkt(1, None, false)
        });
        assert_eq!(jb.queued_frames(), 0);
        jb.push_packet(pkt(2, None, false));
        assert_eq!(jb.queued_frames(), 1);
    }

    #[test]
    fn jitter_buffer_conceals_brief_underrun_and_deduplicates_timestamps() {
        let mut jb = AudioJitterBuffer::default();
        jb.push_packet(pkt(1, Some(1000), false));
        jb.push_packet(pkt(1, Some(1000), false)); // duplicate RED copy
        assert_eq!(jb.stats().deduplicated, 1);
        assert_eq!(jb.queued_frames(), 1);

        jb.push_packet(pkt(2, Some(1960), false));
        assert!(matches!(jb.pop_frame(), JitterPop::Packet(_)));
        assert!(matches!(jb.pop_frame(), JitterPop::Packet(_)));

        // Mid-stream gap triggers PLC concealment up to MAX_CONSECUTIVE_PLC, then clean silence.
        assert_eq!(jb.pop_frame(), JitterPop::Conceal);
        assert_eq!(jb.pop_frame(), JitterPop::Conceal);
        assert_eq!(jb.pop_frame(), JitterPop::Conceal);
        assert_eq!(jb.pop_frame(), JitterPop::Silence);
        assert_eq!(jb.stats().underruns, 4);
    }
}
