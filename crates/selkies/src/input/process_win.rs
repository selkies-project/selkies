/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The processes of the session a command joins, on Windows: no program is started for a client
//! yet, so there is no environment to find for one either.

use std::collections::HashMap;

/// No D-Bus session to ask.
pub fn dbus_address_live(_address: &str) -> bool {
    false
}

/// No desktop's environment to adopt.
pub fn session_environment(
    _x11_display: Option<&str>,
    _wayland_display: Option<&str>,
) -> HashMap<String, String> {
    HashMap::new()
}

/// How a program ended.
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// Refuse to start `command`, which the page that asked is told.
pub fn spawn_merged(
    _command: tokio::process::Command,
    _env: &HashMap<String, String>,
) -> std::io::Result<(tokio::process::Child, tokio::io::Empty)> {
    Err(std::io::Error::other("commands are not started on Windows"))
}
