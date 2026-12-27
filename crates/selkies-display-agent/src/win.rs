/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The agent's Win32 operations: enumerate outputs, promote one to primary, put a
//! saved layout back, and serve those operations on a named pipe.
//!
//! Promotion is one CCD apply (`SetDisplayConfig` on the queried paths and
//! modes): the new primary's source mode takes the desktop origin and every
//! other source shifts by its old offset. `ChangeDisplaySettingsEx` primary
//! switching does not take effect on current Windows, so it is not used here.
//! Nothing here installs a driver or touches an output's mode except to promote
//! the virtual display or to restore what the snapshot recorded.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_SAVE_TO_DATABASE, SDC_TOPOLOGY_CLONE,
    SDC_TOPOLOGY_EXTEND, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_RESTART,
    DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DM_DISPLAYFREQUENCY,
    DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, EnumDisplayDevicesW,
    EnumDisplaySettingsExW,
};
use windows::core::PCWSTR;

use selkies_winsec::pipe::{self, Connection, Listener, MESSAGE};
use selkies_winsec::{acl, files};

use crate::{OutputRec, Snapshot, find_virtual_display, same_device_name};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn current_devmode(name: &str) -> Option<DEVMODEW> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let name_wide = wide(name);
    // SAFETY: the name ends with its NUL and outlives the call, and the mode says how long it is.
    unsafe {
        EnumDisplaySettingsExW(
            PCWSTR::from_raw(name_wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            Default::default(),
        )
    }
    .as_bool()
    .then_some(mode)
}

/// Every output Windows currently offers, with its adapter hardware id.
pub fn enumerate() -> Vec<OutputRec> {
    let mut out = Vec::new();
    for index in 0.. {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: the structure says how long it is, and the call fills no more.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
            break;
        }
        let name = String::from_utf16_lossy(&device.DeviceName)
            .trim_end_matches('\0')
            .to_string();
        if name.is_empty() {
            continue;
        }
        let Some(mode) = current_devmode(&name) else {
            continue;
        };
        // SAFETY: the mode is a display's, for which the unions hold a position (wingdi.h, DEVMODEW);
        // every bit pattern of them is one.
        let position = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
        out.push(OutputRec {
            hardware_id: String::from_utf16_lossy(&device.DeviceID)
                .trim_end_matches('\0')
                .to_string(),
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            refresh_hz: mode.dmDisplayFrequency,
            x: position.x,
            y: position.y,
            primary: device.StateFlags.contains(DISPLAY_DEVICE_PRIMARY_DEVICE),
            name,
        });
    }
    out
}

/// Whether a display-change status applied the change: `DISP_CHANGE_RESTART` applied
/// it too, with a restart flagged for the driver to finish; callers that must know
/// the realized result re-enumerate instead of trusting either value.
fn applied(status: windows::Win32::Graphics::Gdi::DISP_CHANGE) -> bool {
    status == DISP_CHANGE_SUCCESSFUL || status == DISP_CHANGE_RESTART
}

/// Set one output's mode transiently (`CDS_FULLSCREEN`), reporting the Win32 status:
/// the form the virtual display driver accepts, where a persistent registry update
/// of the same mode is refused.
fn set_mode_transient(name: &str, width: u32, height: u32, refresh_hz: u32) -> Result<(), String> {
    let mut mode =
        current_devmode(name).ok_or_else(|| format!("{name} does not enumerate a current mode"))?;
    mode.dmPelsWidth = width;
    mode.dmPelsHeight = height;
    mode.dmDisplayFrequency = refresh_hz;
    mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    let name_wide = wide(name);
    // SAFETY: the name ends with its NUL, it and the mode outlive the call, and no window or
    // parameter goes with it.
    let status = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR::from_raw(name_wide.as_ptr()),
            Some(&mode),
            None,
            CDS_FULLSCREEN,
            Some(std::ptr::null()),
        )
    };
    if !applied(status) {
        return Err(format!(
            "ChangeDisplaySettingsExW({name}, {width}x{height}) status {status:?}"
        ));
    }
    Ok(())
}

/// The active display paths and modes, as `SetDisplayConfig` consumes them.
struct CcdConfig {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

fn query_ccd() -> Result<CcdConfig, String> {
    // Pre-sized buffers with preset capacities: null arrays are refused on
    // current Windows, and an undersized buffer reports the required counts.
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); 64];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); 256];
    for _ in 0..4 {
        let mut num_paths = paths.len() as u32;
        let mut num_modes = modes.len() as u32;
        // SAFETY: each array has as many elements as its count says, and the call writes no more and
        // the counts.
        let err = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                None,
            )
        };
        if err.0 == 0 {
            paths.truncate(num_paths as usize);
            modes.truncate(num_modes as usize);
            return Ok(CcdConfig { paths, modes });
        }
        if err.0 != 122 {
            return Err(format!(
                "QueryDisplayConfig failed with WIN32_ERROR {}",
                err.0
            ));
        }
        paths.resize(
            (num_paths as usize).max(paths.len() * 2),
            DISPLAYCONFIG_PATH_INFO::default(),
        );
        modes.resize(
            (num_modes as usize).max(modes.len() * 2),
            DISPLAYCONFIG_MODE_INFO::default(),
        );
    }
    Err("QueryDisplayConfig buffers kept coming back too small".to_string())
}

/// The GDI device name of one CCD source, where it has one.
fn source_gdi_name(adapter_id: LUID, id: u32) -> Option<String> {
    let mut packet = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: adapter_id,
            id,
        },
        viewGdiDeviceName: [0; 32],
    };
    // SAFETY: the pointer is to the whole packet, which starts with its header, and the header names
    // the packet's kind and length, past which the call does not write.
    let ret = unsafe { DisplayConfigGetDeviceInfo((&raw mut packet).cast()) };
    if ret != 0 {
        return None;
    }
    Some(
        String::from_utf16_lossy(&packet.viewGdiDeviceName)
            .trim_end_matches('\0')
            .to_string(),
    )
}

/// The GDI device name of the display an active path leads to `target` of the adapter `adapter` for,
/// its identifier's low part and high: a monitor just made is known by those alone.
pub fn display_of(adapter: (u32, i32), target: u32) -> Option<String> {
    let config = query_ccd().ok()?;
    let path = config.paths.iter().find(|path| {
        let id = path.targetInfo.adapterId;
        (id.LowPart, id.HighPart, path.targetInfo.id) == (adapter.0, adapter.1, target)
    })?;
    source_gdi_name(path.sourceInfo.adapterId, path.sourceInfo.id)
}

/// How long Windows keeps a layout.
#[derive(Clone, Copy, PartialEq)]
enum Keep {
    /// Until the user's session ends, however that and the program that applied it do: the sign-in
    /// screen and the next session have the layout Windows saved.
    Session,
    /// In its database, from which it arranges the same monitors again.
    Saved,
}

/// Move the named sources to the given desktop positions in one CCD apply.
fn set_positions(targets: &[(String, i32, i32)], keep: Keep) -> Result<(), String> {
    let mut config = query_ccd()?;
    let mut moved = false;
    for mode in &mut config.modes {
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            continue;
        }
        let Some(gdi) = source_gdi_name(mode.adapterId, mode.id) else {
            continue;
        };
        if let Some((_, x, y)) = targets
            .iter()
            .find(|(name, _, _)| same_device_name(name, &gdi))
        {
            let (x, y) = (*x, *y);
            mode.Anonymous.sourceMode.position.x = x;
            mode.Anonymous.sourceMode.position.y = y;
            moved = true;
        }
    }
    if !moved {
        return Err("no display paths matched the requested positions".to_string());
    }
    let mut flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG;
    // Windows gives a virtual monitor a size it remembers for it and the driver no longer offers,
    // and then refuses every layout with that monitor in it unless it may change the mode.
    flags |= match keep {
        Keep::Session => SDC_ALLOW_CHANGES,
        Keep::Saved => SDC_SAVE_TO_DATABASE,
    };
    // SAFETY: the call reads the two arrays, each passed with its length.
    let ret = unsafe { SetDisplayConfig(Some(&config.paths), Some(&config.modes), flags) };
    if ret != 0 {
        return Err(format!("SetDisplayConfig failed with WIN32_ERROR {ret}"));
    }
    Ok(())
}

/// Make `name` the primary display, at the desktop origin, and verify Win32 agrees.
///
/// One CCD apply: the new primary's source mode takes the origin and every other
/// source shifts by the new primary's old offset, so relative layout is preserved
/// and exactly one output sits at the origin — the primary.
fn promote(name: &str, keep: Keep) -> Result<(), String> {
    let outputs = enumerate();
    let new_primary = outputs
        .iter()
        .find(|o| same_device_name(&o.name, name))
        .cloned()
        .ok_or_else(|| format!("{name} does not enumerate"))?;
    // One that is to be saved is, even where it is on the screen already.
    if new_primary.primary && keep == Keep::Session {
        return Ok(());
    }
    let targets: Vec<(String, i32, i32)> = outputs
        .iter()
        .map(|o| {
            if same_device_name(&o.name, name) {
                (o.name.clone(), 0, 0)
            } else {
                (o.name.clone(), o.x - new_primary.x, o.y - new_primary.y)
            }
        })
        .collect();
    set_positions(&targets, keep)?;
    let after = enumerate();
    if after
        .iter()
        .find(|o| same_device_name(&o.name, name))
        .is_some_and(|o| o.primary)
    {
        Ok(())
    } else {
        Err(format!("{name} did not become primary"))
    }
}

/// Whether the active display paths form a clone topology: one source drives several targets.
pub fn is_cloned() -> bool {
    let Ok(config) = query_ccd() else {
        return false;
    };
    let mut sources = HashSet::new();
    config.paths.iter().any(|path| {
        let key = (
            path.sourceInfo.adapterId.HighPart,
            path.sourceInfo.adapterId.LowPart,
            path.sourceInfo.id,
        );
        !sources.insert(key)
    })
}

/// Switch Windows to the duplicate (clone) topology.
pub fn clone_topology() -> Result<(), String> {
    if is_cloned() {
        return Ok(());
    }
    // SAFETY: a topology is named by the flags alone; no array goes with it.
    let ret = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_CLONE) };
    if ret != 0 {
        return Err(format!(
            "SetDisplayConfig(clone) failed with WIN32_ERROR {ret:?}"
        ));
    }
    Ok(())
}

/// Switch Windows to the extend topology.
pub fn extend_topology() -> Result<(), String> {
    // SAFETY: as in `clone_topology`.
    let ret = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
    if ret != 0 {
        return Err(format!(
            "SetDisplayConfig(extend) failed with WIN32_ERROR {ret:?}"
        ));
    }
    Ok(())
}

/// One line per output, plus what snapshot state the agent holds.
pub fn status(state_path: &Path) -> String {
    let mut lines: Vec<String> = enumerate()
        .iter()
        .map(|o| {
            format!(
                "{} {} {}x{}@{}Hz pos=({},{}){}{}",
                o.name,
                o.hardware_id,
                o.width,
                o.height,
                o.refresh_hz,
                o.x,
                o.y,
                if o.primary { " PRIMARY" } else { "" },
                if o.is_virtual_display_driver() {
                    " [virtual-display-driver]"
                } else {
                    ""
                }
            )
        })
        .collect();
    lines.push(match (state_path.exists(), saved(state_path)) {
        (false, _) => "saved snapshot: none".to_string(),
        (true, Ok(snapshot)) => format!(
            "saved snapshot: primary {} ({} outputs)",
            snapshot.primary_name().unwrap_or("?"),
            snapshot.outputs.len()
        ),
        (true, Err(err)) => format!("saved snapshot: unreadable ({err})"),
    });
    lines.join("\n")
}

/// The snapshot at `state_path`, refused where another account may have written it.
fn saved(state_path: &Path) -> Result<Snapshot, String> {
    let text = files::open_checked(state_path, files::Others::MayRead)
        .and_then(std::io::read_to_string)
        .map_err(|err| format!("snapshot could not be read: {err}"))?;
    let snapshot = Snapshot::parse(&text)?;
    if snapshot.primary_name().is_none() {
        return Err("snapshot has no primary output".to_string());
    }
    Ok(snapshot)
}

/// Save `outputs` at `state_path`, whole or not at all: the file is written beside it and renamed.
fn save(outputs: Vec<OutputRec>, state_path: &Path) -> Result<(), String> {
    if let Some(parent) = state_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("state directory could not be created: {err}"))?;
    }
    let text = Snapshot { outputs }
        .serialize()
        .map_err(|err| format!("snapshot could not be serialized: {err}"))?;
    let beside = state_path.with_extension("new");
    files::create_private(&beside)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&beside, state_path))
        .map_err(|err| format!("snapshot could not be written: {err}"))
}

/// Snapshot the layout once, then promote the Virtual Display Driver output.
pub fn use_virtual(state_path: &Path) -> Result<String, String> {
    let outputs = enumerate();
    let Some(virtual_output) = outputs
        .iter()
        .find(|output| output.is_virtual_display_driver() && output.primary)
        .or_else(|| find_virtual_display(&outputs))
        .cloned()
    else {
        return Err("no Virtual Display Driver output (Root\\MttVDD) enumerates".to_string());
    };
    if virtual_output.primary {
        return Ok(format!("{} is already primary", virtual_output.name));
    }
    make_primary(&virtual_output.name, Some(state_path))?;
    Ok(format!("primary is now {}", virtual_output.name))
}

/// Make the display `name` the primary one for this session, after saving the layout at `state_path`
/// where one is given and none is saved; whether it was not the primary already. A layout without a
/// primary display is none to come back to.
pub fn make_primary(name: &str, state_path: Option<&Path>) -> Result<bool, String> {
    let outputs = enumerate();
    if outputs
        .iter()
        .any(|output| output.primary && same_device_name(&output.name, name))
    {
        return Ok(false);
    }
    // One that cannot be read would keep the layout of now from being saved, and is of no use.
    if let Some(state_path) = state_path
        && saved(state_path).is_err()
        && outputs.iter().any(|output| output.primary)
    {
        save(outputs, state_path)?;
    }
    promote(name, Keep::Session)?;
    Ok(true)
}

/// Put the saved layout back: saved primary first, then every dynamic output's
/// saved position and mode, in Windows' database too, so that the sign-in screen and
/// the next session have it. Physical outputs are never mode-set; the promotion
/// already renormalized their positions. A dynamic output the driver re-enumerated
/// under a new name is skipped, and the snapshot is removed after the restore.
pub fn restore(state_path: &Path) -> Result<String, String> {
    let snapshot = saved(state_path)?;
    let primary = snapshot
        .primary_name()
        .ok_or_else(|| "snapshot has no primary output".to_string())?
        .to_string();
    promote(&primary, Keep::Saved)?;
    let available = enumerate();
    for rec in &snapshot.outputs {
        if !rec.primary
            && rec.is_virtual_display_driver()
            && available
                .iter()
                .any(|output| same_device_name(&output.name, &rec.name))
        {
            set_positions(&[(rec.name.clone(), rec.x, rec.y)], Keep::Saved)?;
            set_mode_transient(&rec.name, rec.width, rec.height, rec.refresh_hz)?;
        }
    }
    let _ = std::fs::remove_file(state_path);
    Ok(format!("restored primary {primary}"))
}

fn result_line(result: Result<String, String>) -> String {
    match result {
        Ok(text) => text,
        Err(err) => format!("error: {err}"),
    }
}

/// One pipe request: dispatch it, and say whether the agent then quits (restoring first).
fn dispatch(request: &str, state_path: &Path) -> (String, bool) {
    match request.trim() {
        "status" => (status(state_path), false),
        "use-virtual" => (result_line(use_virtual(state_path)), false),
        "restore" => (result_line(restore(state_path)), false),
        "quit" => (format!("{}\nquit", result_line(restore(state_path))), true),
        "" => (
            "error: empty command (expected status, use-virtual, restore, or quit)".to_string(),
            false,
        ),
        other => (
            format!(
                "error: unknown command '{other}' (expected status, use-virtual, restore, or quit)"
            ),
            false,
        ),
    }
}

/// The pipe a serving agent listens on.
pub const PIPE_NAME: &str = r"\\.\pipe\selkies-display-agent";
/// The longest command, its line end included.
const COMMAND: usize = 256;
/// How long a client has to say its command.
const COMMAND_WAIT: Duration = Duration::from_secs(5);
/// How long a client waits for the reply, a change of the layout before it included.
const REPLY_WAIT: Duration = Duration::from_secs(30);

/// Serve pipe commands until `quit`: one short text command per connection, one reply. `user` is
/// the account that may send them beside SYSTEM, by name or SID, this process's own without one.
pub fn serve(state_path: &Path, user: Option<&str>) -> Result<(), String> {
    let user = match user {
        Some(user) => {
            acl::account_sid(user).map_err(|err| format!("no account '{user}': {err}"))?
        }
        None => acl::current_user().map_err(|err| format!("no account of this process: {err}"))?,
    };
    let listener = Listener::bind_as_administrator(PIPE_NAME, &user)
        .map_err(|err| format!("the agent pipe could not be created: {err}"))?;
    loop {
        let quit = listener
            .serve_one(|client| answer(client, state_path))
            .map_err(|err| format!("the agent pipe takes no more clients: {err}"))?;
        if quit == Some(true) {
            return Ok(());
        }
    }
}

/// Take one client's command and answer it; whether the agent then quits.
fn answer(client: &Connection, state_path: &Path) -> bool {
    let mut line = [0u8; COMMAND];
    let (reply, quit) = match client.read(&mut line, Instant::now() + COMMAND_WAIT) {
        Ok(0) => return false,
        Ok(read) => dispatch(&String::from_utf8_lossy(&line[..read]), state_path),
        Err(err) => (format!("error: no command: {err}"), false),
    };
    let reply = &reply.as_bytes()[..reply.len().min(MESSAGE)];
    let by = Instant::now() + COMMAND_WAIT;
    if client.write(reply, by).is_ok() {
        // The client closes once it has read the reply, which goes with the connection.
        let _ = client.read(&mut line, by);
    }
    quit
}

/// Send one command to a serving agent over its pipe, returning the trimmed reply. A reply that
/// starts with `error:` is returned as an error, as are the pipe's failures, one another account
/// serves among them.
pub fn send_command(command: &str) -> Result<String, String> {
    let by = Instant::now() + REPLY_WAIT;
    let agent = pipe::connect(PIPE_NAME, &[], by)
        .map_err(|err| format!("the agent pipe could not be opened: {err}"))?;
    agent
        .write(command.trim().as_bytes(), by)
        .map_err(|err| format!("the command could not be sent: {err}"))?;
    let mut buffer = vec![0u8; MESSAGE];
    match agent.read(&mut buffer, by) {
        Ok(0) => Err("the agent sent no reply".to_string()),
        Ok(read) => {
            let reply = String::from_utf8_lossy(&buffer[..read]).trim().to_string();
            if reply.starts_with("error:") {
                Err(reply)
            } else {
                Ok(reply)
            }
        }
        Err(err) => Err(format!("the reply could not be read: {err}")),
    }
}

/// The saved layout's file: `SELKIES_DISPLAY_AGENT_STATE`, else in the state directory of this
/// process's user.
pub fn default_state_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("SELKIES_DISPLAY_AGENT_STATE") {
        return Ok(PathBuf::from(path));
    }
    files::state_dir()
        .map(|dir| dir.join("display-layout.txt"))
        .map_err(|err| format!("no state directory: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(name: &str, primary: bool) -> OutputRec {
        OutputRec {
            name: name.to_string(),
            hardware_id: "PCI".to_string(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            primary,
        }
    }

    #[test]
    fn a_layout_is_saved_whole_and_one_without_a_primary_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s").join("layout.txt");
        saved(&path).unwrap_err();
        save(vec![rec("A", true), rec("B", false)], &path).unwrap();
        assert_eq!(saved(&path).unwrap().primary_name(), Some("A"));
        assert!(!path.with_extension("new").exists());
        save(vec![rec("C", true)], &path).unwrap();
        assert_eq!(saved(&path).unwrap().primary_name(), Some("C"));
        save(vec![rec("B", false)], &path).unwrap();
        saved(&path).unwrap_err();
    }

    #[test]
    fn a_command_goes_to_the_agent_and_its_answer_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.txt");
        let agent = std::thread::spawn(move || serve(&path, None));
        let by = Instant::now() + Duration::from_secs(5);
        let refused = loop {
            match send_command("format-disk") {
                Err(error) if error.contains("could not be opened") && Instant::now() < by => {}
                answer => break answer,
            }
        };
        assert!(
            refused
                .unwrap_err()
                .contains("unknown command 'format-disk'")
        );
        let long = send_command(&"x".repeat(COMMAND + 1)).unwrap_err();
        assert!(long.contains("no command"), "{long}");
        assert!(
            send_command("status")
                .unwrap()
                .contains("saved snapshot: none")
        );
        // Nothing was saved, so the restore before the end says so.
        send_command("quit").unwrap_err();
        agent.join().unwrap().unwrap();
    }
}
