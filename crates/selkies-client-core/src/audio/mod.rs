/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The sound of a session: its decoding, what is held of it against a path that is not even, the
//! speakers it is laid on, the conversion to a device's rate, and the microphone's encoding.

pub mod ear;
pub mod opus;
pub mod player;
pub mod resample;
mod ring;
pub mod speakers;
pub mod speaking;

pub use ear::Ear;
pub use opus::{
    OPUS_BITRATE_MAX, OPUS_BITRATE_MIN, OPUS_DEFAULT_MIC_BITRATE, OPUS_FRAME_SAMPLES_20MS,
    OPUS_MAX_FRAME_SAMPLES, OPUS_MAX_PACKET_BYTES, OPUS_SAMPLE_RATE, OpusAudioDecoder,
    OpusMicEncoder,
};
pub use player::{Player, PlayerStats, SoundPath};
pub use resample::Resampler;
pub use speakers::{Order, Speakers};
pub use speaking::Speaking;
