/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a recording takes of the session on Linux: the screen a request names, and the sound as an
//! Ogg Opus socket ([`super::recording`]).

use std::path::PathBuf;
use std::sync::Arc;

use selkies_confine::Handle;

use super::FilesState;

/// Start the recording in the directory `dir` holds ([`pixelflux::start_recording_screens`]).
pub(super) fn start_screens(
    dir: std::io::Result<Handle>,
    path: String,
    display_id: Option<u32>,
    socket: String,
) -> Result<pixelflux::recorder::RecordingStatus, pixelflux::Error> {
    pixelflux::start_recording_screens(dir, path, display_id, &socket)
}

/// The display name a recorded screen goes by, the screenshot query's: `primary` for the
/// session's screen (and the view of it the primary streams), `display<id>` for the others.
pub(super) fn display_name(display_id: u32) -> String {
    if display_id <= 1 {
        "primary".to_string()
    } else {
        format!("display{display_id}")
    }
}

/// The screen a request names, `None` for all of them. X11 records the root, which holds every
/// display.
pub(super) fn requested_screen(state: &FilesState, display: &str) -> Option<u32> {
    if !state.config.wayland || display.is_empty() {
        None
    } else if display == "primary" {
        Some(0)
    } else {
        state.hooks.lock().wayland_output_id.map(|f| f(display))
    }
}

/// The Ogg Opus socket a recording's audio track is read from, served by a pcmflux capture of
/// the session's sink with no sink callback, so no frame passes through this process; empty
/// for a video-only recording: audio off, or a capture that does not start. The capture is left
/// in `audio`, the locked [`FilesState::recording_audio`].
pub(super) async fn start_recording_audio(
    state: &Arc<FilesState>,
    audio: &mut Option<pcmflux::AudioCapture>,
) -> String {
    let config = &state.config;
    if !config.audio_enabled {
        return String::new();
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|r| !r.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let socket = runtime.join(format!("selkies-record-audio-{}.sock", std::process::id()));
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
        output_socket: socket.to_string_lossy().into_owned(),
        ..pcmflux::AudioCaptureSettings::default()
    };
    let provisioner = state.hooks.lock().capture_sink.clone();
    if let Some(provisioner) = provisioner {
        provisioner
            .ensure_capture_sink(&config.audio_device_name)
            .await;
    }
    let started = tokio::task::spawn_blocking(move || {
        let capture = pcmflux::AudioCapture::new();
        let result = capture.start(&settings, None);
        (capture, result, settings.output_socket)
    })
    .await;
    let Ok((capture, result, socket)) = started else {
        return String::new();
    };
    let failure = match result {
        Err(e) => Some(e.to_string()),
        Ok(()) if capture.state() == pcmflux::State::Failed || capture.last_error().is_some() => {
            Some(format!(
                "capture {}: {}",
                capture.state().as_str(),
                capture.last_error().unwrap_or_default()
            ))
        }
        Ok(()) => None,
    };
    if let Some(reason) = failure {
        log::warn!(target: "server", "Recording without audio: {reason}");
        let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
        return String::new();
    }
    *audio = Some(capture);
    socket
}
