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
//! found), and a display's next file opens when its picture changes size or its screen is
//! destroyed and created again. pixelflux creates every one of them in the directory of the
//! confined path, held by the descriptor [`FileRoot::pin_parent`] opened, so a link swapped
//! into that path after the check moves no file out of the root. A recording never writes over
//! a file: each of its files is created new (`O_EXCL`), and where the name is taken the
//! recording goes by the first free one of `-2`, `-3` before the extension, the name its
//! `path`, its `files`, and the `recording.start` audit event carry. A start refused after its
//! file was made leaves that new file, empty, and every other as it was. The audio track is
//! read from an Ogg Opus socket served by a pcmflux capture of the session's sink that runs for
//! the recorder alone, on Windows from that capture itself; unlike the live streams' captures it
//! encodes silence rather than gating it, so the track spans the recording instead of stopping
//! at every silence. A capture that does not start leaves the recording video-only.
//!
//! A screenshot is a PNG of one display by pixelflux: on X11 the root (cropped to the user
//! desktop bounding box when `--agent-screen` is active so the reserved agent screen is
//! excluded), with the cursor drawn in; on Wayland the output, with the cursor where the stream
//! draws it into the picture. A display pixelflux does not know is not found; a screenshot it is
//! too busy for (including a concurrent resize) or that timed out is a 503 to retry. A
//! screenshot handed out is on the audit trail with the role that took it; the refusals are not.

use std::path::Path;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value as Json, json};

use pixelflux::computer_use::mp4_name;

use super::confine::{Confined, FileRoot, WalkError};
use super::recorder::{display_name, requested_screen, start_recording_audio, start_screens};
use super::{FilesState, body_bytes, query_param, text};
use crate::http::auth::{Grant, Principal};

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

/// `GET /api/recording`: the recording in progress or last finished.
pub async fn handle_recording_status() -> Response {
    match pixelflux::recording_status() {
        Some(status) => axum::Json(status_json(&status)).into_response(),
        None => axum::Json(json!({"active": false})).into_response(),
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
    let display_id = requested_screen(&state, &display);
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
    let mut audio = state.recording_audio.lock().await;
    if pixelflux::recording_status().is_some_and(|s| s.active) {
        return refused("a recording is already active");
    }
    let track = start_recording_audio(&state, &mut audio).await;
    let path = target.as_path().to_string_lossy().into_owned();
    let started = {
        let (root, path) = (state.root.clone(), path.clone());
        tokio::task::spawn_blocking(move || {
            let dir = root.pin_parent(&target).map_err(walk_error);
            start_screens(dir, path, display_id, track)
        })
        .await
    };
    let status = match started {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            stop_recording_audio(&mut audio).await;
            let reason = e.to_string();
            if reason.starts_with("no wayland output") || reason.starts_with("no Windows display") {
                log::warn!(target: "server", "Recording of display {display:?} refused: {reason}");
                return text(StatusCode::NOT_FOUND, "No such display");
            }
            return refused(&reason);
        }
        Err(e) => {
            stop_recording_audio(&mut audio).await;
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
    let mut audio = state.recording_audio.lock().await;
    let stopped = tokio::task::spawn_blocking(pixelflux::stop_recording).await;
    stop_recording_audio(&mut audio).await;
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

/// Stop the recording's audio capture, if one runs.
async fn stop_recording_audio(audio: &mut Option<pcmflux::AudioCapture>) {
    if let Some(capture) = audio.take() {
        let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
    }
}

enum ScreenshotTaskError {
    Capture(pixelflux::Error),
    Busy,
    Crop(String),
}

/// Crop `png` to the streamed user desktop bounding box when `--agent-screen` is active on X11.
/// Fails closed if `agent` does not fit the captured PNG or `expected_root` mismatches.
fn crop_screenshot_for_agent_screen_checked(
    png: Vec<u8>,
    agent: Option<crate::display::Rect>,
    expected_root: Option<(i32, i32)>,
) -> Result<Vec<u8>, ScreenshotTaskError> {
    let Some(agent_rect @ (ax, ay, aw, ah)) = agent else {
        return Ok(png);
    };
    let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .map_err(|e| ScreenshotTaskError::Crop(format!("decode screenshot png: {e}")))?;
    let (w, h) = (img.width() as i32, img.height() as i32);
    if expected_root.is_some_and(|er| er != (w, h)) {
        return Err(ScreenshotTaskError::Busy);
    }
    let dead_zone = crate::display::AGENT_SCREEN_DEAD_ZONE;
    if ax <= dead_zone
        || ay <= dead_zone
        || aw <= 0
        || ah <= 0
        || w < ax.saturating_add(aw)
        || h < ay.saturating_add(ah)
    {
        return Err(ScreenshotTaskError::Crop(format!(
            "agent screen {agent_rect:?} does not fit screenshot {w}x{h}"
        )));
    }
    let (cw, ch) = crate::display::crop_root_for_agent_screen((w, h), Some(agent_rect));
    if cw <= 0 || ch <= 0 || cw >= w || ch >= h || cw > ax - dead_zone || ch > ay - dead_zone {
        return Err(ScreenshotTaskError::Crop(format!(
            "agent screen crop {cw}x{ch} from {w}x{h} failed to exclude {agent_rect:?}"
        )));
    }
    let cropped = img.crop_imm(0, 0, cw as u32, ch as u32);
    let mut out = Vec::new();
    cropped
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|e| ScreenshotTaskError::Crop(format!("encode cropped screenshot png: {e}")))?;
    Ok(out)
}

#[cfg(test)]
fn crop_screenshot_for_agent_screen(
    png: Vec<u8>,
    agent: Option<crate::display::Rect>,
) -> Result<Vec<u8>, String> {
    crop_screenshot_for_agent_screen_checked(png, agent, None).map_err(|e| match e {
        ScreenshotTaskError::Crop(msg) => msg,
        ScreenshotTaskError::Busy => "screenshot busy".into(),
        ScreenshotTaskError::Capture(err) => err.to_string(),
    })
}

/// Capture and (on X11) crop a screenshot against the live `_SELKIES_AGENT_SCREEN` X property.
fn capture_screenshot_blocking(output: u32, wayland: bool) -> Result<Vec<u8>, ScreenshotTaskError> {
    #[cfg(target_os = "linux")]
    if !wayland {
        for _ in 0..3 {
            let before = crate::display::x11::live_screenshot_bounds()
                .map_err(|e| ScreenshotTaskError::Crop(format!("read live X11 bounds: {e}")))?;
            let png = pixelflux::screenshot_png(output).map_err(ScreenshotTaskError::Capture)?;
            let after = crate::display::x11::live_screenshot_bounds()
                .map_err(|e| ScreenshotTaskError::Crop(format!("read live X11 bounds: {e}")))?;
            if before != after {
                continue;
            }
            match crop_screenshot_for_agent_screen_checked(png, after.agent_rect, Some(after.root))
            {
                Ok(out) => return Ok(out),
                Err(ScreenshotTaskError::Busy) => continue,
                Err(e) => return Err(e),
            }
        }
        return Err(ScreenshotTaskError::Busy);
    }
    let _ = wayland;
    pixelflux::screenshot_png(output).map_err(ScreenshotTaskError::Capture)
}

/// `GET /api/screenshot?display=<name>` (module docs).
pub async fn handle_screenshot(
    State(state): State<Arc<FilesState>>,
    principal: Principal,
    request: Request,
) -> Response {
    let display = query_param(request.uri(), "display").unwrap_or_else(|| "primary".to_string());
    let wayland = state.config.wayland;
    let output = if wayland && display != "primary" {
        state
            .hooks
            .lock()
            .wayland_output_id
            .map(|f| f(&display))
            .unwrap_or(0)
    } else {
        0
    };
    let shot =
        tokio::task::spawn_blocking(move || capture_screenshot_blocking(output, wayland)).await;
    let png = match shot {
        Ok(Ok(png)) => png,
        Ok(Err(ScreenshotTaskError::Capture(e))) => {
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
        Ok(Err(ScreenshotTaskError::Busy)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, "1")],
                "Screenshot busy",
            )
                .into_response();
        }
        Ok(Err(ScreenshotTaskError::Crop(e))) => {
            log::warn!(target: "server", "Screenshot crop for {display:?} failed: {e}");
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
        #[cfg(target_os = "linux")]
        {
            std::os::unix::fs::symlink(base.parent().unwrap(), base.join("away")).unwrap();
            assert_eq!(
                target("away/take.mp4"),
                None,
                "a symlinked parent pointing outside"
            );
        }
        assert_eq!(
            target("gone/../../take.mp4"),
            None,
            "a traversal past a directory that does not exist yet, which would lead out once it does"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn screenshot_crop_excludes_agent_screen_rectangle() {
        let mut img = image::RgbaImage::from_pixel(200, 120, image::Rgba([0, 0, 255, 255]));
        // Paint the agent-screen rectangle (starting at 100 + 8 = 108, 60 + 8 = 68) red.
        for y in 68..120 {
            for x in 108..200 {
                img.put_pixel(x, y, image::Rgba([255, 0, 0, 255]));
            }
        }
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");

        let uncropped = crop_screenshot_for_agent_screen(png.clone(), None).expect("no-op crop");
        assert_eq!(uncropped, png);

        let cropped_bytes = crop_screenshot_for_agent_screen(png.clone(), Some((108, 68, 92, 52)))
            .expect("crop agent");
        let cropped = image::load_from_memory_with_format(&cropped_bytes, image::ImageFormat::Png)
            .expect("decode cropped")
            .to_rgba8();
        assert_eq!(cropped.dimensions(), (100, 60));
        assert!(
            cropped
                .pixels()
                .all(|p| *p == image::Rgba([0, 0, 255, 255])),
            "cropped screenshot must exclude the agent screen"
        );

        // Mismatched/stale rectangles must fail closed rather than returning the uncropped root.
        assert!(
            crop_screenshot_for_agent_screen(png.clone(), Some((250, 150, 92, 52))).is_err(),
            "root smaller than stale agent offset must fail closed"
        );
        assert!(
            crop_screenshot_for_agent_screen(png.clone(), Some((108, 68, 120, 52))).is_err(),
            "agent rect extending past root width must fail closed"
        );
        assert!(
            crop_screenshot_for_agent_screen(png.clone(), Some((4, 68, 92, 52))).is_err(),
            "agent rect inside dead zone must fail closed"
        );
        assert!(matches!(
            crop_screenshot_for_agent_screen_checked(
                png,
                Some((108, 68, 92, 52)),
                Some((300, 200)),
            ),
            Err(ScreenshotTaskError::Busy)
        ));
    }
}
