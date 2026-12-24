/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Virtual Display Driver itself: its control pipe, the reload of its device, and its state for
//! the display manager.

use std::path::{Path, PathBuf};

use super::vdd::*;

/// The driver's control pipe.
const PIPE_PATH: &str = r"\\.\pipe\MTTVirtualDisplayPipe";

/// Whether the configured EDID profile exists under the settings folder.
fn edid_profile_exists(settings_path: &Path, profile_path: &str) -> bool {
    edid_profile_file(settings_path, profile_path).is_some_and(|file| file.is_file())
}

/// Open the control pipe, retrying while the single-instance driver serves the previous command.
#[expect(
    clippy::disallowed_methods,
    reason = "the fixed Virtual Display Driver named pipe, not a request-named path"
)]
fn open_pipe() -> Result<std::fs::File, String> {
    let mut last_error = None;
    for attempt in 0..20u32 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(PIPE_PATH)
        {
            Ok(pipe) => return Ok(pipe),
            Err(error) if error.raw_os_error() == Some(231) && attempt < 19 => {
                last_error = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(error) => return Err(format!("Virtual Display Driver pipe unavailable: {error}")),
        }
    }
    Err(format!(
        "Virtual Display Driver pipe stayed busy: {}",
        last_error.map_or_else(|| "unknown error".to_string(), |error| error.to_string())
    ))
}

/// Encode a command as the UTF-16LE bytes the driver pipe reads.
fn pipe_bytes(command: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(command.len() * 2);
    for unit in command.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Send one UTF-16LE command and drain the pipe until the driver disconnects it. Keeping the
/// client handle open while the driver handles a reload avoids the user-mode driver crash a
/// closed handle triggers on older Virtual Display Driver builds. The drain polls with
/// `PeekNamedPipe` so a driver holding the pipe open cannot block the caller past `timeout`.
fn pipe_exchange(command: &str, timeout: std::time::Duration) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::PeekNamedPipe;

    let mut pipe = open_pipe()?;
    pipe.write_all(&pipe_bytes(command))
        .map_err(|error| format!("Virtual Display Driver pipe write failed: {error}"))?;
    pipe.flush()
        .map_err(|error| format!("Virtual Display Driver pipe flush failed: {error}"))?;
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 1024];
    loop {
        let mut available = 0u32;
        let peeked = unsafe {
            PeekNamedPipe(
                HANDLE(pipe.as_raw_handle().cast()),
                None,
                0,
                None,
                Some(&mut available),
                None,
            )
        };
        if peeked.is_err() {
            return Ok(());
        }
        if available > 0 {
            let want = usize::try_from(available)
                .unwrap_or(buf.len())
                .min(buf.len());
            match pipe.read(&mut buf[..want]) {
                Ok(0) => return Ok(()),
                Ok(_) => continue,
                Err(error) if matches!(error.raw_os_error(), Some(109) | Some(232) | Some(233)) => {
                    return Ok(());
                }
                Err(error) => {
                    return Err(format!("Virtual Display Driver pipe read failed: {error}"));
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "The Virtual Display Driver did not finish the pipe command in {} s.",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Send one command and drain the pipe until the driver disconnects it, bounded so a hung
/// driver cannot block the display-manager route.
fn pipe_command(command: &str) -> Result<(), String> {
    pipe_exchange(command, std::time::Duration::from_secs(2))
}

/// Send a reload-triggering command and wait for the driver to disconnect it, bounded so a
/// hung driver cannot hold up the route forever.
fn pipe_reload_command(command: &str) -> Result<(), String> {
    pipe_exchange(command, std::time::Duration::from_secs(45))
}

/// Find the installed Virtual Display Driver's PnP instance id through `pnputil`'s display list.
#[expect(
    clippy::disallowed_methods,
    reason = "fixed pnputil program reads the installed display devices"
)]
fn virtual_display_instance() -> Result<String, String> {
    let output = std::process::Command::new("pnputil")
        .args(["/enum-devices", "/class", "Display"])
        .output()
        .map_err(|error| format!("pnputil could not run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "pnputil enum-devices exited with {}",
            output.status
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut id: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Instance ID:") {
            id = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("Device Description:")
            && rest.trim().eq_ignore_ascii_case("Virtual Display Driver")
            && let Some(found) = id.take()
        {
            return Ok(found);
        }
    }
    Err("no Virtual Display Driver device is installed".to_string())
}

/// Restart the installed Virtual Display Driver's device so it rereads `vdd_settings.xml`.
/// `pnputil` restarts the device cleanly under an elevated server; where it cannot, the
/// driver's `SETDISPLAYCOUNT` pipe command is the fallback.
#[expect(
    clippy::disallowed_methods,
    reason = "fixed pnputil program restarts the installed Virtual Display Driver device"
)]
fn reload_driver(count: u32) -> Result<(), String> {
    match virtual_display_instance() {
        Ok(instance) => match std::process::Command::new("pnputil")
            .args(["/restart-device", instance.as_str()])
            .output()
        {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => {
                let detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let detail = if detail.is_empty() {
                    String::from_utf8_lossy(&output.stderr).trim().to_string()
                } else {
                    detail
                };
                log::warn!(
                    target: "display",
                    "pnputil could not restart the Virtual Display Driver ({detail}); using SETDISPLAYCOUNT."
                );
            }
            Err(error) => log::warn!(
                target: "display",
                "pnputil could not run ({error}); using SETDISPLAYCOUNT."
            ),
        },
        Err(error) => log::warn!(
            target: "display",
            "pnputil could not enumerate the Virtual Display Driver ({error}); using SETDISPLAYCOUNT."
        ),
    }
    pipe_reload_command(&format!("SETDISPLAYCOUNT {count}"))
}

/// Whether the driver pipe answers.
fn pipe_online() -> bool {
    pipe_command("PING").is_ok()
}

/// The current VDD state, read from its settings file and a live pipe probe.
fn read_state() -> VddState {
    let mut state = VddState::unsupported();
    state.supported = true;
    let path = Path::new(SETTINGS_PATH);
    let text = std::fs::read_to_string(path);
    let offline_or_missing = text.is_err();
    state.online = pipe_online();
    state.installed = state.online || !offline_or_missing;
    match text {
        Ok(xml) => match parse_vdd_xml(&xml) {
            Ok(config) => {
                state.count = config.count;
                state.resolutions = config.manual_resolutions;
                state.edid = VddEdidState {
                    supported: config.edid.supported,
                    mode: config.edid.mode,
                    profile_available: config.edid.supported
                        && edid_profile_exists(path, &config.edid.profile_path),
                    profile_path: config.edid.profile_path,
                };
                state.editable = true;
            }
            Err(error) => {
                state.editable = false;
                state.message = Some(error);
            }
        },
        Err(error) => {
            state.editable = false;
            if state.online {
                state.message = Some(format!("Could not read {SETTINGS_PATH}: {error}"));
            }
        }
    }
    state
}

/// The VDD state on a blocking thread, for the HTTP display-manager route.
pub async fn snapshot() -> VddState {
    tokio::task::spawn_blocking(read_state)
        .await
        .unwrap_or_else(|error| VddState {
            message: Some(format!(
                "Virtual Display Driver state query failed: {error}"
            )),
            ..VddState::unsupported()
        })
}

/// Wait until the driver pipe answers again and the expected number of virtual outputs
/// enumerates, up to `timeout`.
async fn wait_for_reload(expected_count: u32, timeout: std::time::Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let online = match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(pipe_online),
        )
        .await
        {
            Ok(Ok(online)) => online,
            _ => false,
        };
        if online {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("The Virtual Display Driver did not come back after reload.".to_string());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    loop {
        let count = tokio::task::spawn_blocking(|| {
            super::win32_display::outputs()
                .iter()
                .filter(|output| super::win32_display::is_dynamic_output(&output.name))
                .count() as u32
        })
        .await
        .unwrap_or(0);
        if count == expected_count {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "The driver reloaded but Windows reports {count} virtual output(s), expected {expected_count}."
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

/// Apply a virtual monitor count and/or resolution list: back up and rewrite the settings file,
/// send `SETDISPLAYCOUNT` so the driver reloads safely, then wait for the driver to return.
/// Saves are serialized so concurrent controller tabs cannot race on the settings file or its
/// temporary file.
pub async fn apply(
    count: Option<u32>,
    resolutions: Option<Vec<VddResolution>>,
    mode: Option<VddMode>,
) -> Result<VddState, String> {
    if count.is_none() && resolutions.is_none() && mode.is_none() {
        return Err("No Virtual Display Driver change was requested.".to_string());
    }
    static APPLY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = APPLY_LOCK.lock().await;
    let path = PathBuf::from(SETTINGS_PATH);
    let prepared = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || {
            let next = apply_settings_at(&path, count, resolutions.as_deref(), mode)?;
            reload_driver(next.count)?;
            Ok::<_, String>(next)
        })
        .await
        .map_err(|error| format!("VDD settings task failed: {error}"))??
    };
    if let Err(error) = wait_for_reload(prepared.count, std::time::Duration::from_secs(30)).await {
        log::warn!(
            target: "display",
            "Virtual Display Driver reload did not finish cleanly: {error}"
        );
        return Err(error);
    }
    log::info!(
        target: "display",
        "Virtual Display Driver updated: {} virtual display(s), {} resolution(s), {} mode.",
        prepared.count,
        prepared.resolutions.len(),
        prepared.edid.mode.as_str()
    );
    let mut state = snapshot().await;
    state.online = true;
    state.editable = true;
    state.count = prepared.count;
    state.resolutions = prepared.resolutions;
    state.edid = VddEdidState {
        supported: prepared.edid.supported,
        mode: prepared.edid.mode,
        profile_available: prepared.edid.supported
            && edid_profile_exists(&path, &prepared.edid.profile_path),
        profile_path: prepared.edid.profile_path,
    };
    Ok(state)
}
