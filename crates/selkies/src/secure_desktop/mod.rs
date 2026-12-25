/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The desktop Windows keeps for itself, shown to a remote user and answered by them.
//!
//! The lock screen, the sign-in, and the prompt for administrator rights are drawn on a desktop of
//! their own, `Winlogon`, that only SYSTEM sees and reaches, and a window that runs as administrator
//! takes no input from a program that does not. The server runs with the user's rights and stays
//! that way, since it reads the network. So the service (`commands::service`) starts a second
//! process beside each server: a helper that runs as SYSTEM in the server's session, reads no
//! network, and does three things for that one server, over a pipe only the two can hold.
//!
//! | Module | Purpose |
//! |--------|---------|
//! | `wire` | The messages, all of a fixed size |
//! | `guard` | What the helper does for the server, and when |
//!
//! `wire` and `guard` call nothing of Windows, so they are tested on every platform.

pub mod guard;
pub mod wire;
