/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Opus audio decoding, microphone encoding, and adaptive low-latency jitter buffering.

pub mod jitter;
pub mod opus;

pub use jitter::{AudioJitterBuffer, AudioJitterConfig, JitterPop, JitterStats};
pub use opus::{
    OPUS_BITRATE_MAX, OPUS_BITRATE_MIN, OPUS_DEFAULT_MIC_BITRATE, OPUS_FRAME_SAMPLES_20MS,
    OPUS_MAX_FRAME_SAMPLES, OPUS_MAX_PACKET_BYTES, OPUS_SAMPLE_RATE, OpusAudioDecoder,
    OpusMicEncoder,
};
