/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The desktop Windows keeps for itself, shown to a remote user and answered by them.
//!
//! The lock screen, the sign-in, and the prompt for administrator rights are drawn on a desktop of
//! their own, `Winlogon`, that only SYSTEM sees and reaches. The server runs with the user's rights
//! and stays that way, since it reads the network. So the service (`commands::service`) starts a
//! second process beside each server where its arguments say so (`secure_desktop`): a helper that
//! runs as SYSTEM in the server's session, reads no network, and does three things for that one
//! server while that desktop has the input. It shows it, it injects what the user does there, and it
//! has Ctrl+Alt+Del pressed.
//!
//! | Module | Side | Purpose |
//! |--------|------|---------|
//! | `wire` | both | The messages, all of a fixed size |
//! | `guard` | helper | What the helper does for the server, and when |
//! | `helper` | helper | The process: its pipe, its desktop, its pictures |
//! | `client` | server | The connection, and what turns to the helper while that desktop is up |
//!
//! The two make sure of each other. The pipe is the helper's, lets in SYSTEM and the server's user
//! alone, and the helper hangs up on any process but the one server the service started; the server
//! speaks only to a pipe that SYSTEM owns, and lets its owner see who it is and not act as it. The
//! pictures go through memory without a name that the server may read (`pixelflux`'s
//! `windows::secure`).
//!
//! `wire` and `guard` call nothing of Windows, so they are tested on every platform.

#[cfg(windows)]
pub mod client;
pub mod guard;
#[cfg(windows)]
pub mod helper;
pub mod wire;

/// The pipe of the helper in `session`.
#[cfg(windows)]
fn pipe(session: u32) -> String {
    format!(r"\\.\pipe\selkies-secure-desktop-{session}")
}
