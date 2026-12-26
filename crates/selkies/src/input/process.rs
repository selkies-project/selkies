/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The processes of the session a command joins: the environment the desktop runs in, read from
//! `/proc`, whether its bus still answers, and the start of a program in it.

use std::collections::{HashMap, HashSet};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::process::Stdio;

use super::command::{SESSION_ENV_ADOPTED, launched_pids};

/// Whether the first transport of a D-Bus address is a Unix socket that accepts a connection,
/// or is not a Unix socket at all (unverifiable, kept).
pub fn dbus_address_live(address: &str) -> bool {
    let first = address.split(';').next().unwrap_or("");
    let Some(params) = first.strip_prefix("unix:") else {
        return true;
    };
    let param = |key: &str| {
        params.split(',').find_map(|kv| {
            kv.split_once('=')
                .filter(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        })
    };
    if let Some(path) = param("path") {
        return UnixStream::connect(path).is_ok();
    }
    if let Some(name) = param("abstract") {
        use std::os::linux::net::SocketAddrExt;
        return std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
            .and_then(|addr| UnixStream::connect_addr(&addr))
            .is_ok();
    }
    true
}

/// The given pids plus every live descendant of theirs, from `/proc/*/stat`.
fn descendants(roots: &HashSet<i32>) -> HashSet<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return HashSet::new();
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let ppid = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<i32>().ok());
        if let Some(ppid) = ppid {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut out = roots.clone();
    let mut todo: Vec<i32> = roots.iter().copied().collect();
    while let Some(pid) = todo.pop() {
        for child in children.get(&pid).into_iter().flatten() {
            if out.insert(*child) {
                todo.push(*child);
            }
        }
    }
    out
}

/// A process's environment from `/proc`, or None when unreadable.
fn process_environ(pid: i32) -> Option<HashMap<String, String>> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(
        raw.split(|b| *b == 0)
            .filter_map(|item| {
                let at = item.iter().position(|b| *b == b'=')?;
                Some((
                    String::from_utf8_lossy(&item[..at]).into_owned(),
                    String::from_utf8_lossy(&item[at + 1..]).into_owned(),
                ))
            })
            .collect(),
    )
}

/// The `SESSION_ENV_ADOPTED` subset of the environment of the desktop session running on the
/// given displays, read from the oldest process of this user that carries a session bus address
/// and exports one of those displays. Empty when no such process exists (the session has not
/// started, or runs no bus).
///
/// A Wayland socket name is relative to `XDG_RUNTIME_DIR`, so it identifies a session only
/// together with it; an X display name is host-wide and outlives the server that used it, so a
/// process of this runtime dir ranks before a leftover of an earlier session. Commands launched
/// from here and their descendants carry whatever was adopted for them and are never a source.
/// Blocking: it walks `/proc`.
pub fn session_environment(
    x11_display: Option<&str>,
    wayland_display: Option<&str>,
) -> HashMap<String, String> {
    if x11_display.is_none() && wayland_display.is_none() {
        return HashMap::new();
    }
    let uid = nix::unistd::getuid().as_raw();
    let me = std::process::id() as i32;
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
    let launched = launched_pids()
        .lock()
        .map(|p| p.clone())
        .unwrap_or_default();
    let own = if launched.is_empty() {
        HashSet::new()
    } else {
        descendants(&launched)
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return HashMap::new();
    };
    let mut candidates: Vec<(u8, i32, HashMap<String, String>)> = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == me || own.contains(&pid) {
            continue;
        }
        if entry.metadata().map(|m| m.uid() != uid).unwrap_or(true) {
            continue;
        }
        let Some(env) = process_environ(pid) else {
            continue;
        };
        if env
            .get("DBUS_SESSION_BUS_ADDRESS")
            .is_none_or(|a| a.is_empty())
        {
            continue;
        }
        let same_runtime = runtime_dir
            .as_ref()
            .is_none_or(|r| !r.is_empty() && env.get("XDG_RUNTIME_DIR") == Some(r));
        let same_x = x11_display.is_some() && env.get("DISPLAY").map(String::as_str) == x11_display;
        let same_wl = wayland_display.is_some()
            && env.get("WAYLAND_DISPLAY").map(String::as_str) == wayland_display
            && same_runtime;
        if same_x || same_wl {
            candidates.push((if same_runtime { 0 } else { 1 }, pid, env));
        }
    }
    candidates.sort_by_key(|c| (c.0, c.1));
    for (_, _, env) in candidates {
        if dbus_address_live(&env["DBUS_SESSION_BUS_ADDRESS"]) {
            return SESSION_ENV_ADOPTED
                .iter()
                .filter_map(|k| {
                    env.get(*k)
                        .filter(|v| !v.is_empty())
                        .map(|v| (k.to_string(), v.clone()))
                })
                .collect();
        }
    }
    HashMap::new()
}

/// How a program ended, as a shell tells it: its exit code, or the negative number of the signal
/// that ended it.
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or(1))
}

/// `command` in the shell a client's command line is written for.
#[expect(
    clippy::disallowed_methods,
    reason = "the controller's command line, run where command_enabled allows it"
)]
pub fn shell(command: &str) -> tokio::process::Command {
    let mut shell = tokio::process::Command::new("/bin/sh");
    shell.arg("-c").arg(command);
    shell
}

/// What a program printed, as text.
pub fn printed(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

/// Spawn `command` in `env` alone, from the home directory, with no input and its stdout and
/// stderr on one pipe, whose read end comes back: one stream keeps what a program printed in
/// the order it printed it. Both ends are close-on-exec, so the child holds the pipe only as its
/// stdout and stderr: a stray copy under another number would keep the stream open for whatever
/// the child leaves running with its output sent elsewhere.
pub fn spawn_merged(
    mut command: tokio::process::Command,
    env: &HashMap<String, String>,
) -> std::io::Result<(tokio::process::Child, tokio::net::unix::pipe::Receiver)> {
    let (read, write): (OwnedFd, OwnedFd) =
        nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).map_err(std::io::Error::from)?;
    let stderr = write.try_clone()?;
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
    let child = command
        .env_clear()
        .envs(env)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::from(write))
        .stderr(Stdio::from(stderr))
        .spawn()?;
    Ok((
        child,
        tokio::net::unix::pipe::Receiver::from_owned_fd(read)?,
    ))
}
