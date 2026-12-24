/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's own compositor as [`super::SessionScreens`] reaches it: its control socket, and
//! pixelflux's client of its screens.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use log::debug;
use pixelflux::ScreenCapture;
pub use pixelflux::wayland::AppScreen;
use serde_json::Value as Json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::AppScreens;

/// How long a probe of the control socket waits on the connect.
const IPC_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a command waits on the connect.
const IPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a command waits on the compositor's reply.
const IPC_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// pixelflux's client of the session compositor.
pub fn backend() -> Option<Arc<dyn AppScreens>> {
    Some(Arc::new(ScreenCapture::new()))
}

/// Whether the control socket at `path` accepts a connection.
pub async fn answers(path: &Path) -> bool {
    matches!(
        tokio::time::timeout(IPC_PROBE_TIMEOUT, UnixStream::connect(path)).await,
        Ok(Ok(_))
    )
}

/// The inode and creation time of the socket at `path`, zeros where none is.
pub fn socket_identity(path: &Path) -> (u64, i128) {
    std::fs::metadata(path).map_or((0, 0), |meta| {
        (
            meta.ino(),
            i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        )
    })
}

/// One command over the control socket at `path`: a fresh connection, a newline-terminated
/// command, a JSON line back. Bounded; an unreachable or silent compositor yields an empty object.
pub async fn command(path: &Path, command: &str) -> Json {
    let empty = Json::Object(Default::default());
    let stream = match tokio::time::timeout(IPC_CONNECT_TIMEOUT, UnixStream::connect(path)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            debug!(target: "input", "Session IPC connect failed: {e}");
            return empty;
        }
        Err(e) => {
            debug!(target: "input", "Session IPC connect failed: {e}");
            return empty;
        }
    };
    let (reader, mut writer) = stream.into_split();
    if let Err(e) = writer.write_all(format!("{command}\n").as_bytes()).await {
        debug!(target: "input", "Session IPC '{command}' failed: {e}");
        return empty;
    }
    let mut line = String::new();
    let mut reader = BufReader::new(reader);
    match tokio::time::timeout(IPC_REPLY_TIMEOUT, reader.read_line(&mut line)).await {
        Ok(Ok(_)) => serde_json::from_str(&line).unwrap_or_else(|e| {
            debug!(target: "input", "Session IPC '{command}' failed: {e}");
            empty
        }),
        Ok(Err(e)) => {
            debug!(target: "input", "Session IPC '{command}' failed: {e}");
            empty
        }
        Err(e) => {
            debug!(target: "input", "Session IPC '{command}' failed: {e}");
            empty
        }
    }
}

fn text<T>(result: Result<T, pixelflux::Error>) -> Result<T, String> {
    result.map_err(|e| e.to_string())
}

impl AppScreens for ScreenCapture {
    fn set_app_output_scale(
        &self,
        display: &str,
        scale: f64,
        index: usize,
    ) -> Result<bool, String> {
        text(ScreenCapture::set_app_output_scale(
            self, display, scale, index,
        ))
    }

    fn set_app_screen_geometry(
        &self,
        display: &str,
        width: i32,
        height: i32,
        scale: f64,
        index: usize,
    ) -> Result<bool, String> {
        text(ScreenCapture::set_app_screen_geometry(
            self, display, width, height, scale, index,
        ))
    }

    fn set_app_screen_layout(
        &self,
        display: &str,
        rects: Vec<(i32, i32, i32, i32)>,
    ) -> Result<usize, String> {
        text(ScreenCapture::set_app_screen_layout(self, display, rects))
    }

    fn list_app_screens(&self, display: &str) -> Result<Vec<AppScreen>, String> {
        text(ScreenCapture::list_app_screens(self, display))
    }

    fn app_screen_control_offered(&self, display: &str) -> Result<bool, String> {
        text(ScreenCapture::app_screen_control_offered(self, display))
    }

    fn add_app_screen(
        &self,
        display: &str,
        name: &str,
        width: i32,
        height: i32,
        scale: f64,
    ) -> Result<(), String> {
        text(ScreenCapture::add_app_screen(
            self, display, name, width, height, scale,
        ))
    }

    fn remove_app_screen(&self, name: &str) -> Result<bool, String> {
        text(ScreenCapture::remove_app_screen(self, name))
    }

    fn hold_spare_app_screens(
        &self,
        display: &str,
        keep: usize,
        width: i32,
        height: i32,
    ) -> Result<usize, String> {
        text(ScreenCapture::hold_spare_app_screens(
            self, display, keep, width, height,
        ))
    }

    fn parked_windows(&self) -> Result<usize, String> {
        Ok(text(ScreenCapture::list_windows(self))?
            .iter()
            .filter(|window| window.4)
            .count())
    }

    fn capture_output_ids(&self) -> Result<Vec<u32>, String> {
        Ok(text(ScreenCapture::list_outputs(self))?
            .iter()
            .map(|output| output.0)
            .collect())
    }
}
