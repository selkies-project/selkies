/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Virtual Display Driver itself: its control pipe, the reload of its device, and its state for
//! the display manager.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use selkies_winsec::pipe;
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::w;

use super::vdd::*;
use super::vdd_device;

/// The driver's control pipe.
const PIPE_PATH: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
/// The account the host process of a user-mode driver runs as, LocalService, whose pipe it is.
const DRIVER_ACCOUNT: &str = "S-1-5-19";

/// The driver's settings file, in the folder its installer wrote to the registry
/// ([`settings_path`]). Only an administrator writes that key.
fn settings_file() -> PathBuf {
    let mut folder = [0u16; 260];
    let mut bytes = size_of_val(&folder) as u32;
    // SAFETY: the buffer's own size goes with it, and the call ends the text it writes.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\MikeTheTech\VirtualDisplayDriver"),
            w!("VDDPATH"),
            RRF_RT_REG_SZ,
            None,
            Some(folder.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    let folder = read.is_ok().then(|| {
        let end = folder.iter().position(|unit| *unit == 0);
        String::from_utf16_lossy(&folder[..end.unwrap_or(folder.len())])
    });
    settings_path(folder.as_deref())
}

/// Whether the configured EDID profile exists under the settings folder.
fn edid_profile_exists(settings_path: &Path, profile_path: &str) -> bool {
    edid_profile_file(settings_path, profile_path).is_some_and(|file| file.is_file())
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
/// closed handle triggers on older Virtual Display Driver builds. The pipe's name is free for any
/// program while the driver is not running, so nothing is said to one the driver's account does not
/// serve, and that end learns who calls without acting as the caller.
fn pipe_exchange(command: &str, timeout: Duration) -> Result<(), String> {
    let by = Instant::now() + timeout;
    let driver = pipe::connect(PIPE_PATH, &[DRIVER_ACCOUNT], by)
        .map_err(|error| format!("Virtual Display Driver pipe unavailable: {error}"))?;
    driver
        .write(&pipe_bytes(command), by)
        .map_err(|error| format!("Virtual Display Driver pipe write failed: {error}"))?;
    let mut said = [0u8; 1024];
    loop {
        match driver.read(&mut said, by) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            // A longer message is read on in pieces.
            Err(error) if error.kind() == ErrorKind::InvalidData => {}
            Err(error) if error.kind() == ErrorKind::TimedOut => {
                return Err(format!(
                    "The Virtual Display Driver did not finish the pipe command in {} s.",
                    timeout.as_secs()
                ));
            }
            Err(error) => {
                return Err(format!("Virtual Display Driver pipe read failed: {error}"));
            }
        }
    }
}

/// Send one command and drain the pipe until the driver disconnects it, bounded so a hung
/// driver cannot block the display-manager route.
fn pipe_command(command: &str) -> Result<(), String> {
    pipe_exchange(command, Duration::from_secs(2))
}

/// Send a reload-triggering command and wait for the driver to disconnect it, bounded so a
/// hung driver cannot hold up the route forever.
fn pipe_reload_command(command: &str) -> Result<(), String> {
    pipe_exchange(command, Duration::from_secs(45))
}

/// Restart the installed Virtual Display Driver's device so it rereads `vdd_settings.xml`. Only an
/// elevated server may; where it cannot, the driver's `SETDISPLAYCOUNT` pipe command is the
/// fallback.
fn reload_driver(count: u32) -> Result<(), String> {
    match vdd_device::restart() {
        Ok(()) => return Ok(()),
        Err(error) => log::warn!(
            target: "display",
            "The Virtual Display Driver's device could not be restarted ({error}); using SETDISPLAYCOUNT."
        ),
    }
    pipe_reload_command(&format!("SETDISPLAYCOUNT {count}"))
}

/// Whether this server writes with administrator rights, for others where it cannot tell.
fn guarded() -> bool {
    selkies_winsec::acl::is_elevated().unwrap_or(true)
}

/// Whether the driver pipe answers.
fn pipe_online() -> bool {
    pipe_command("PING").is_ok()
}

/// The current VDD state: installed where its device is, online where its pipe answers, and set as its
/// settings file says.
fn read_state() -> VddState {
    let mut state = VddState::unsupported();
    state.supported = true;
    let path = &settings_file();
    let text = read_settings(path);
    state.installed = vdd_device::present();
    state.online = state.installed && pipe_online();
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
            if state.installed {
                state.message = Some(error);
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
async fn wait_for_reload(expected_count: u32, timeout: Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let online = match tokio::time::timeout(
            Duration::from_secs(5),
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
        tokio::time::sleep(Duration::from_millis(250)).await;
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
        tokio::time::sleep(Duration::from_millis(300)).await;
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
    let path = settings_file();
    let prepared = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || {
            let next = apply_settings_at(&path, guarded(), count, resolutions.as_deref(), mode)?;
            reload_driver(next.count)?;
            Ok::<_, String>(next)
        })
        .await
        .map_err(|error| format!("VDD settings task failed: {error}"))??
    };
    if let Err(error) = wait_for_reload(prepared.count, Duration::from_secs(30)).await {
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
