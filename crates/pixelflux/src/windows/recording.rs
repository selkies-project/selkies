/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The recorder's commands on Windows (`recorder`).

use std::sync::Arc;

use crate::encoders::Codec;
use crate::recorder::{
    DirHandle, Existing, RecordDir, RecordOptions, RecordingStatus, ogg::OpusHead,
};
use crate::{CaptureSettings, Error};

/// Start the built-in MP4 recorder on `path`: with `settings`, an H.264 capture of the monitor
/// they name (any other codec is refused); without, the capture the `PIXELFLUX_RECORD_*`
/// environment describes. `audio_socket` names a socket the Linux recorder reads its sound from,
/// which is recorded without any here.
pub fn start_recording(
    path: String,
    settings: Option<CaptureSettings>,
    audio_socket: &str,
) -> Result<RecordingStatus, Error> {
    let mut opts = RecordOptions::from_env(path);
    if !audio_socket.is_empty() {
        opts.audio_socket = audio_socket.to_string();
    }
    if let Some(settings) = settings {
        if settings.codec != Codec::H264 {
            return Err(Error::Settings(
                "recording requires H.264 capture settings (codec='h264')".into(),
            ));
        }
        opts.display_id = settings.display_id;
        // Explicit settings are authoritative over the environment's they subsume.
        opts.fps = 0.0;
        opts.bitrate_kbps = 0;
        opts.capture = Some(settings);
    }
    crate::recorder::start(opts).map_err(Error::Capture)
}

/// Start the built-in MP4 recorder on `path` with the capture the `PIXELFLUX_RECORD_*`
/// environment describes, on display `display_id` alone when given; without one, every
/// monitor, each into files of its own, the selected one's file carrying the audio.
///
/// `dir` is the directory `path` names, as the caller opened it: every file of the recording
/// is created there by its last component, against that handle and never through a reparse
/// point, so a link swapped into `path` after the caller checked it cannot move a file
/// elsewhere, and the status reports each by its name under `path`'s directory. A directory
/// the caller could not open is the failure creating the named file reports, in turn with the
/// recorder's other refusals.
///
/// No file already in `dir` is written over: every file of the recording is created new, the
/// first at `path` or, where that is taken, at the first free name of `-2`, `-3` before the
/// extension, which the status reports as the recording's path and its next files are named
/// after, a name taken meanwhile skipped too. `audio` declares the track for the raw Opus
/// packets the host delivers through [`crate::recorder::write_audio_frame`]; `None` is
/// video-only.
pub fn start_recording_screens(
    dir: std::io::Result<DirHandle>,
    path: String,
    display_id: Option<u32>,
    audio: Option<OpusHead>,
) -> Result<RecordingStatus, Error> {
    let mut opts = RecordOptions::from_env(path);
    opts.dir = match dir {
        Ok(dir) => RecordDir::Held(Arc::new(dir)),
        Err(e) => RecordDir::Unopened(Arc::new(e)),
    };
    opts.existing = Existing::Keep;
    opts.audio = audio;
    match display_id {
        Some(id) => opts.display_id = id,
        None => opts.all_screens = true,
    }
    crate::recorder::start(opts).map_err(Error::Capture)
}

/// Finalize the recording in progress and report what it wrote.
pub fn stop_recording() -> Result<RecordingStatus, Error> {
    crate::recorder::stop().map_err(Error::Capture)
}

/// The recording in progress or last finished, `None` where none was started.
pub fn recording_status() -> Option<RecordingStatus> {
    crate::recorder::status()
}
