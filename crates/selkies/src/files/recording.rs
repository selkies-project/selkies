/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `GET|POST|DELETE /api/recording` and `GET /api/screenshot`.
//!
//! The recording is the MP4 pixelflux makes of the session, H.264 with the session's audio as
//! an Opus track when audio is on: POST starts one into the file-manager directory unless the
//! body names a path, an MP4's (`.mp4` in any case, which the file it resolves to has too),
//! DELETE stops it, and GET reports on the current or last one. One
//! recording at a time; starting a second or stopping none is a conflict. A recording is a set
//! of files, listed in `files`: on Wayland each display that streams is recorded into files of
//! its own unless the body names one `display` (a display the compositor does not have is not
//! found), and on Windows each real monitor is recorded into files of its own unless one is
//! named. A display's next file opens when its picture changes size or its screen is destroyed
//! and created again. pixelflux creates every one of them in the directory of the confined path,
//! held by the descriptor [`FileRoot::pin_parent`] opened, so a link swapped into that path after
//! the check moves no file out of the root. A recording never writes over a file: each of its
//! files is created new (`O_EXCL`), and where the name is taken the recording goes by the first
//! free one of `-2`, `-3` before the extension, the name its `path`, its `files`, and the
//! `recording.start` audit event carry. A start refused after its file was made leaves that new
//! file, empty, and every other as it was. Linux reads an Ogg Opus socket served by a pcmflux
//! capture that runs for the recorder alone; Windows feeds Opus straight from a server-owned
//! WASAPI capture. Unlike the live streams' captures, both encode silence rather than gating it,
//! so the track spans the recording instead of stopping at every silence. An audio capture that
//! does not start leaves the recording video-only.
//!
//! A screenshot is a PNG of one display by pixelflux: on X11 the root, which holds every
//! display, with the cursor drawn in; on Wayland the output, with the cursor where the stream
//! draws it into the picture. A display pixelflux does not know is not found; a screenshot it is
//! too busy for or that timed out is a 503 to retry. A screenshot handed out is on the audit
//! trail with the role that took it; the refusals are not.

use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value as Json, json};

use pixelflux::computer_use::mp4_name;

use super::confine::{Confined, FileRoot, WalkError};
use super::{FilesState, body_bytes, query_param, text};
use crate::http::auth::{Grant, Principal};

/// The display name a recorded screen goes by, the screenshot query's: `primary` for the
/// session's screen (and the view of it the primary streams), `display<id>` for the others.
fn display_name(display_id: u32) -> String {
    #[cfg(target_os = "windows")]
    let primary = display_id == 0;
    #[cfg(not(target_os = "windows"))]
    let primary = display_id <= 1;
    if primary {
        "primary".to_string()
    } else {
        #[cfg(target_os = "windows")]
        {
            format!("display{}", display_id + 1)
        }
        #[cfg(not(target_os = "windows"))]
        {
            format!("display{display_id}")
        }
    }
}

/// Resolve a requested display without changing X11's whole-root behavior. Windows uses its
/// enumerated monitor index; Wayland continues through its output-name hook.
fn requested_display_id(state: &FilesState, display: &str) -> Option<u32> {
    if display.is_empty() {
        return None;
    }
    if state.config.wayland {
        if display == "primary" {
            Some(0)
        } else {
            state.hooks.lock().wayland_output_id.map(|f| f(display))
        }
    } else {
        windows_display_id(display)
    }
}

#[cfg(target_os = "windows")]
fn windows_display_id(display: &str) -> Option<u32> {
    if display == "primary" {
        return Some(0);
    }
    display
        .strip_prefix("display")
        .and_then(|id| id.parse::<u32>().ok())
        .and_then(|id| id.checked_sub(1))
}

#[cfg(not(target_os = "windows"))]
fn windows_display_id(_display: &str) -> Option<u32> {
    None
}

/// The audio channel established for a recording: Linux's Ogg socket, or Windows' native
/// Opus description with the server-owned WASAPI capture retained in `FilesState`.
#[derive(Default)]
struct RecordingAudio {
    #[cfg(not(target_os = "windows"))]
    socket: String,
    #[cfg(target_os = "windows")]
    info: Option<pixelflux::recorder::ogg::OpusHead>,
}

/// One file of a recording as JSON.
fn file_json(f: &pixelflux::recorder::RecordedFile) -> Json {
    json!({
        "path": f.path,
        "display": display_name(f.display_id),
        "start_s": f.start_s,
        "frames": f.frames,
        "audio_frames": f.audio_frames,
        "bytes": f.bytes,
        "duration_s": f.duration_s,
        "width": f.width,
        "height": f.height,
    })
}

/// A recorder status as JSON, one shape for status, start, and stop.
pub fn status_json(s: &pixelflux::recorder::RecordingStatus) -> Json {
    json!({
        "active": s.active,
        "path": s.path,
        "backend": s.backend,
        "mode": s.mode,
        "frames": s.frames,
        "sync_frames": s.sync_frames,
        "audio_frames": s.audio_frames,
        "dropped": s.dropped,
        "skipped_non_h264": s.skipped_non_h264,
        "bytes": s.bytes,
        "duration_s": s.duration_s,
        "width": s.width,
        "height": s.height,
        "error": s.error,
        "display": display_name(s.display_id),
        "files": s.files.iter().map(file_json).collect::<Vec<_>>(),
    })
}

/// Where a requested recording name writes, or `None` when it leaves the file-manager
/// directory. The name is a path relative to that directory: an absolute path, a traversal,
/// a symlinked parent pointing outside, and the directory itself are all refused, since the
/// session token that reaches this endpoint carries no authority over the rest of the
/// filesystem.
pub fn recording_target(root: &FileRoot, name: &str) -> Option<Confined> {
    if Path::new(name).has_root() {
        return None;
    }
    let target = root.resolve_file_path(name)?;
    (!root.at_file_root(target.as_path())).then_some(target)
}

/// The walk to a recording's directory as the error pixelflux reports where it creates the file.
fn walk_error(e: WalkError) -> std::io::Error {
    match e {
        WalkError::Io(e) => e,
        escape @ WalkError::Escape(_) => {
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, escape.to_string())
        }
    }
}

/// `GET /api/recording`: the recording in progress or last finished. Startup and capture
/// health reads belong on a blocking worker, not a tokio core worker.
pub async fn handle_recording_status(State(state): State<Arc<FilesState>>) -> Response {
    report_audio_failure(&state).await;
    match tokio::task::spawn_blocking(pixelflux::recording_status).await {
        Ok(Some(status)) => axum::Json(status_json(&status)).into_response(),
        Ok(None) => axum::Json(json!({"active": false})).into_response(),
        Err(_) => text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Recording status unavailable",
        ),
    }
}

/// `POST /api/recording` with an optional body `{"path": "<relative>", "display": "<name>"}`.
pub async fn handle_recording_start(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
    request: Request,
) -> Response {
    let body = body_bytes(request.into_body(), 1 << 20)
        .await
        .unwrap_or_default();
    let field = |map: &serde_json::Map<String, Json>, key: &str| match map.get(key) {
        None | Some(Json::Null) => String::new(),
        Some(Json::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let (requested, display) = if body.is_empty() {
        (String::new(), String::new())
    } else {
        match serde_json::from_slice::<Json>(&body) {
            Ok(Json::Object(map)) => (field(&map, "path"), field(&map, "display")),
            Ok(_) => (String::new(), String::new()),
            Err(_) => return text(StatusCode::BAD_REQUEST, "Body is not JSON"),
        }
    };
    // The screenshot query's names; X11 records the root, which holds every display.
    let display_id = requested_display_id(&state, &display);
    if (state.config.wayland || cfg!(target_os = "windows"))
        && !display.is_empty()
        && display_id.is_none()
    {
        return text(StatusCode::NOT_FOUND, "No such display");
    }
    let name = if requested.is_empty() {
        format!(
            "recording-{}.mp4",
            jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ")
        )
    } else {
        requested
    };
    let Some(target) = recording_target(&state.root, &name) else {
        log::warn!(target: "server", "Refused a recording outside the file-manager directory: {name:?}");
        return text(
            StatusCode::BAD_REQUEST,
            "Recording path leaves the file-manager directory",
        );
    };
    if !mp4_name(&name) || !mp4_name(&target.as_path().to_string_lossy()) {
        log::warn!(target: "server", "Refused a recording not named as an MP4: {name:?}");
        return text(StatusCode::BAD_REQUEST, "Recording name must end in .mp4");
    }
    #[cfg(target_os = "windows")]
    let _recording_guard = state.recording_lifecycle.lock().await;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    let mut audio = state.recording_audio.lock().await;
    if pixelflux::recording_status().is_some_and(|s| s.active) {
        return refused("a recording is already active");
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    let recording_audio = start_recording_audio(&state, &mut audio).await;
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let recording_audio = start_recording_audio(&state).await;
    let path = target.as_path().to_string_lossy().into_owned();
    let started = {
        let (root, path, audio) = (state.root.clone(), path.clone(), recording_audio);
        tokio::task::spawn_blocking(move || {
            let dir = root.pin_parent(&target).map_err(walk_error);
            #[cfg(target_os = "linux")]
            let result = pixelflux::start_recording_screens(dir, path, display_id, &audio.socket);
            #[cfg(target_os = "windows")]
            let result = pixelflux::start_recording_screens(dir, path, display_id, audio.info);
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            let result: Result<pixelflux::recorder::RecordingStatus, String> = {
                let _ = (dir, path, display_id, audio);
                Err("recording is not supported on this platform".to_string())
            };
            result.map_err(|error| error.to_string())
        })
        .await
    };
    let status = match started {
        Ok(Ok(status)) => status,
        Ok(Err(reason)) => {
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            stop_recording_audio(&mut audio).await;
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            stop_recording_audio(&state).await;
            if reason.starts_with("no wayland output") || reason.starts_with("no Windows display") {
                log::warn!(target: "server", "Recording of display {display:?} refused: {reason}");
                return text(StatusCode::NOT_FOUND, "No such display");
            }
            return refused(&reason);
        }
        Err(e) => {
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            stop_recording_audio(&mut audio).await;
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            stop_recording_audio(&state).await;
            return refused(&e.to_string());
        }
    };
    let filename = if status.path.is_empty() {
        path
    } else {
        status.path.clone()
    };
    state.audit("recording.start", json!({"filename": filename}));
    axum::Json(status_json(&status)).into_response()
}

/// `DELETE /api/recording`: stop the recording and report what it wrote. Its audio capture ends
/// with it whatever the stop answers, one refused because nothing was recorded among them.
pub async fn handle_recording_stop(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
) -> Response {
    #[cfg(target_os = "windows")]
    let _recording_guard = state.recording_lifecycle.lock().await;
    report_audio_failure(&state).await;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    let mut audio = state.recording_audio.lock().await;
    let stopped = tokio::task::spawn_blocking(pixelflux::stop_recording).await;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    stop_recording_audio(&mut audio).await;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    drop(audio);
    let status = match stopped {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return refused(&e.to_string()),
        Err(e) => return refused(&e.to_string()),
    };
    let files: Vec<Json> = status
        .files
        .iter()
        .map(|f| {
            json!({"filename": f.path, "display": display_name(f.display_id), "size_bytes": f.bytes,
                "duration_s": f.duration_s, "frames": f.frames, "width": f.width, "height": f.height})
        })
        .collect();
    state.audit(
        "recording.stop",
        json!({"filename": status.path, "size_bytes": status.bytes, "duration_s": status.duration_s,
            "frames": status.frames, "files": files}),
    );
    axum::Json(status_json(&status)).into_response()
}

/// The 409 for a recording request pixelflux refused; the log names the reason.
fn refused(reason: &str) -> Response {
    log::warn!(target: "server", "Recording request refused: {reason}");
    text(
        StatusCode::CONFLICT,
        "Recording request refused; the server log names the reason",
    )
}

/// Forward a server-owned WASAPI failure, including one discovered on DELETE without a GET.
#[cfg(target_os = "windows")]
async fn report_audio_failure(state: &Arc<FilesState>) {
    let error = state
        .recording_audio
        .lock()
        .await
        .as_ref()
        .and_then(pcmflux::AudioCapture::last_error);
    if let Some(error) = error {
        pixelflux::recorder::write_audio_error(&error);
    }
}

/// Other backends report capture startup failures directly and have no later feed error.
#[cfg(not(target_os = "windows"))]
async fn report_audio_failure(_state: &Arc<FilesState>) {}

/// Audio settings common to socket-fed Linux recordings and direct Windows WASAPI recordings.
/// Both encode silence so the track spans the recording rather than breaking at quiet periods.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn recording_audio_settings(
    config: &super::FilesConfig,
    output_socket: String,
) -> pcmflux::AudioCaptureSettings {
    pcmflux::AudioCaptureSettings {
        device_name: (!config.audio_device_name.is_empty())
            .then(|| config.audio_device_name.clone()),
        sample_rate: 48_000,
        channels: config.audio_channels,
        opus_bitrate: config.audio_bitrate,
        frame_duration_ms: 20.0,
        use_vbr: true,
        use_silence_gate: false,
        latency_ms: 10,
        output_socket,
        ..pcmflux::AudioCaptureSettings::default()
    }
}

/// The Ogg Opus socket a recording's audio track is read from, served by a pcmflux capture of
/// the session's sink with no sink callback, so no frame passes through this process; empty
/// for a video-only recording: audio off, or a capture that does not start. The capture is left
/// in `audio`, the locked [`FilesState::recording_audio`].
#[cfg(target_os = "linux")]
async fn start_recording_audio(
    state: &Arc<FilesState>,
    audio: &mut Option<pcmflux::AudioCapture>,
) -> RecordingAudio {
    let config = &state.config;
    if !config.audio_enabled {
        return RecordingAudio::default();
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|r| !r.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let socket = runtime.join(format!("selkies-record-audio-{}.sock", std::process::id()));
    let settings = recording_audio_settings(config, socket.to_string_lossy().into_owned());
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
        return RecordingAudio::default();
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
        return RecordingAudio::default();
    }
    *audio = Some(capture);
    RecordingAudio { socket }
}

/// Stop the recording's audio capture, if one runs.
#[cfg(any(target_os = "linux", target_os = "windows"))]
async fn stop_recording_audio(audio: &mut Option<pcmflux::AudioCapture>) {
    if let Some(capture) = audio.take() {
        let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
    }
}

/// Start the server-owned WASAPI capture that feeds raw Opus into the selected recording.
/// Early packets before the recorder installs its queue are dropped rather than carried into a
/// recording that has not started. A device failure leaves the recording video-only.
#[cfg(target_os = "windows")]
async fn start_recording_audio(
    state: &Arc<FilesState>,
    audio: &mut Option<pcmflux::AudioCapture>,
) -> RecordingAudio {
    if !state.config.audio_enabled {
        return RecordingAudio::default();
    }
    let mut settings = recording_audio_settings(&state.config, String::new());
    let info = match pcmflux::opus_stream_info(&settings) {
        Ok(info) => info,
        Err(error) => {
            log::warn!(target: "server", "Recording without audio: {error}");
            return RecordingAudio::default();
        }
    };
    let head = pixelflux::recorder::ogg::OpusHead {
        channels: info.channels,
        pre_skip: info.pre_skip,
        input_sample_rate: info.input_sample_rate,
        output_gain: 0,
        mapping_family: info.mapping_family,
        mapping: info.mapping,
    };
    settings.omit_audio_header = true;
    settings.red_distance = 0;
    let started = tokio::task::spawn_blocking(move || {
        let capture = pcmflux::AudioCapture::new();
        let sink = move |frame: pcmflux::AudioFrame| {
            pixelflux::recorder::write_audio_frame(frame.as_bytes(), frame.pts(), frame.channels());
        };
        let result = capture.start(&settings, Some(Arc::new(sink)));
        (capture, result)
    })
    .await;
    let Ok((capture, result)) = started else {
        return RecordingAudio::default();
    };
    let failure = match result {
        Err(error) => Some(error.to_string()),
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
        return RecordingAudio::default();
    }
    *audio = Some(capture);
    RecordingAudio { info: Some(head) }
}

/// Where neither native backend runs, the recording starts video-only if its capture exists.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
async fn start_recording_audio(state: &Arc<FilesState>) -> RecordingAudio {
    if state.config.audio_enabled {
        log::warn!(
            target: "server",
            "Recording without audio: no audio backend is wired for this OS"
        );
    }
    RecordingAudio::default()
}

/// No server-owned audio exists on an unsupported host.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
async fn stop_recording_audio(_state: &Arc<FilesState>) {}

/// `GET /api/screenshot?display=<name>` (module docs).
pub async fn handle_screenshot(
    State(state): State<Arc<FilesState>>,
    principal: Principal,
    request: Request,
) -> Response {
    let display = query_param(request.uri(), "display").unwrap_or_else(|| "primary".to_string());
    let output = if state.config.wayland && display != "primary" {
        state
            .hooks
            .lock()
            .wayland_output_id
            .map(|f| f(&display))
            .unwrap_or(0)
    } else {
        0
    };
    let shot = tokio::task::spawn_blocking(move || pixelflux::screenshot_png(output)).await;
    let png = match shot {
        Ok(Ok(png)) => png,
        Ok(Err(e)) => {
            log::warn!(target: "server", "Screenshot of display {display:?} refused: {e}");
            let reason = e.to_string();
            if reason.starts_with("Unknown display") || reason == "Screenshot output was removed" {
                return text(StatusCode::NOT_FOUND, "No such display");
            }
            if reason.starts_with("Screenshot busy") || reason == "Screenshot timed out" {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "1")],
                    "Screenshot busy",
                )
                    .into_response();
            }
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Screenshot failed");
        }
        Err(e) => {
            log::warn!(target: "server", "Screenshot of display {display:?} refused: {e}");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Screenshot failed");
        }
    };
    state.audit(
        "screenshot",
        json!({"display": display, "size_bytes": png.len(), "role": if principal.grant().is_some() { "controller" } else { "viewer" }}),
    );
    (StatusCode::OK, [(header::CONTENT_TYPE, "image/png")], png).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "windows")]
    #[test]
    fn recording_display_names_resolve_to_native_monitor_ids() {
        assert_eq!(windows_display_id("primary"), Some(0));
        assert_eq!(windows_display_id("display1"), Some(0));
        assert_eq!(windows_display_id("display2"), Some(1));
        assert_eq!(windows_display_id("display3"), Some(2));
        assert_eq!(windows_display_id("display0"), None);
        assert_eq!(windows_display_id("display"), None);
        assert_eq!(windows_display_id("other"), None);
        assert_eq!(display_name(0), "primary");
        assert_eq!(display_name(1), "display2");
        assert_eq!(display_name(2), "display3");
    }

    #[test]
    fn a_recording_stays_under_the_file_manager_directory() {
        let base = super::super::testing::scratch("selkies-recording");
        let root = FileRoot::new(base.clone());
        let target = |name: &str| recording_target(&root, name).map(|t| t.as_path().to_path_buf());
        assert_eq!(target("/etc/passwd"), None, "an absolute path is refused");
        assert_eq!(target("../out.mp4"), None, "a traversal is refused");
        assert_eq!(target("take.mp4"), Some(base.join("take.mp4")));
        assert_eq!(target("sub/take.mp4"), Some(base.join("sub/take.mp4")));
        for name in ["", ".", "sub/.."] {
            assert_eq!(target(name), None, "the directory itself: {name:?}");
        }
        assert_eq!(
            target("gone/../../take.mp4"),
            None,
            "a traversal past a directory that does not exist yet, which would lead out once it does"
        );
        #[cfg(target_os = "windows")]
        {
            assert_eq!(target("C:take.mp4"), None);
            assert_eq!(target("NUL"), None);
            assert_eq!(target("COM0.mp4"), None);
            assert_eq!(target("LPT¹.mp4"), None);
            assert_eq!(target("sub/con.txt"), None);
            assert_eq!(target("take.mp4:stream"), None);
            assert_eq!(target("bad?.mp4"), None);
            assert_eq!(target("trailing.mp4. "), None);
            assert_eq!(target("take.mp4.txt"), Some(base.join("take.mp4.txt")));
        }
        #[cfg(target_os = "linux")]
        {
            std::os::unix::fs::symlink(base.parent().unwrap(), base.join("away")).unwrap();
            assert_eq!(
                target("away/take.mp4"),
                None,
                "a symlinked parent pointing outside"
            );
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
