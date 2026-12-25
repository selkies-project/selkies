/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a recording takes of the session on Windows: the monitor a request names, and in place of
//! an Ogg Opus socket the packets of a pcmflux capture that runs for the recorder alone, handed to
//! it as they are encoded ([`super::recording`]).

use std::sync::Arc;

use pixelflux::recorder::ogg::OpusHead;
use selkies_confine::Handle;

use super::FilesState;

/// The display name a recorded monitor goes by, the screenshot query's: `primary` for the first
/// Windows lists, `display2` for the next.
pub(super) fn display_name(display_id: u32) -> String {
    match display_id {
        0 => "primary".to_string(),
        id => format!("display{}", id + 1),
    }
}

/// The monitor a request names, `None` for all of them. A name that is none is past every
/// monitor's number, and refused as one that is not there.
pub(super) fn requested_screen(_state: &FilesState, display: &str) -> Option<u32> {
    match display {
        "" => None,
        "primary" => Some(0),
        name => Some(
            name.strip_prefix("display")
                .and_then(|id| id.parse::<u32>().ok())
                .and_then(|id| id.checked_sub(1))
                .unwrap_or(u32::MAX),
        ),
    }
}

/// The audio track of a recording, `None` for one of video only.
pub(super) type Track = Option<OpusHead>;

/// Start the recording in the directory `dir` holds ([`pixelflux::start_recording_screens`]).
pub(super) fn start_screens(
    dir: std::io::Result<Handle>,
    path: String,
    display_id: Option<u32>,
    track: Track,
) -> Result<pixelflux::recorder::RecordingStatus, pixelflux::Error> {
    pixelflux::start_recording_screens(dir.map(Into::into), path, display_id, track)
}

/// Start the capture of the session's sound, left in `audio`, and say what its packets are; `None`
/// where audio is off or the capture does not start. Silence is encoded rather than gated, so the
/// track spans the recording. A packet that comes before the recorder runs is dropped by it.
pub(super) async fn start_recording_audio(
    state: &Arc<FilesState>,
    audio: &mut Option<pcmflux::AudioCapture>,
) -> Track {
    let config = &state.config;
    if !config.audio_enabled {
        return None;
    }
    let settings = pcmflux::AudioCaptureSettings {
        device_name: (!config.audio_device_name.is_empty())
            .then(|| config.audio_device_name.clone()),
        sample_rate: 48_000,
        channels: config.audio_channels,
        opus_bitrate: config.audio_bitrate,
        frame_duration_ms: 20.0,
        use_vbr: true,
        use_silence_gate: false,
        latency_ms: 10,
        omit_audio_header: true,
        ..pcmflux::AudioCaptureSettings::default()
    };
    let started = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let info = pcmflux::opus_stream_info(&settings).map_err(|e| e.to_string())?;
        let capture = pcmflux::AudioCapture::new();
        let sink = |frame: pcmflux::AudioFrame| {
            pixelflux::recorder::write_audio_frame(frame.as_bytes(), frame.pts(), frame.channels());
        };
        capture
            .start(&settings, Some(Arc::new(sink)))
            .map_err(|e| e.to_string())?;
        if let Some(reason) = capture.last_error() {
            capture.stop();
            return Err(reason);
        }
        Ok((capture, info))
    })
    .await;
    match started {
        Ok(Ok((capture, info))) => {
            *audio = Some(capture);
            Some(OpusHead {
                channels: info.channels,
                pre_skip: info.pre_skip,
                input_sample_rate: info.input_sample_rate,
                output_gain: 0,
                mapping_family: info.mapping_family,
                mapping: info.mapping,
            })
        }
        Ok(Err(reason)) => {
            log::warn!(target: "server", "Recording without audio: {reason}");
            None
        }
        Err(_) => None,
    }
}
