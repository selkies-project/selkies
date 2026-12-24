// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A QEMU D-Bus display, input, clipboard, audio, and `usbredir` client for `selkies qemu`.
//!
//! [`dbus`] owns the D-Bus connection to QEMU (over a message bus, a QMP `add_client` socket pair,
//! an inherited descriptor, or a direct P2P address), the listener connections QEMU calls back
//! over, and any `org.qemu.usbredir` D-Bus chardevs handed over to [`usbredir`]. [`wayland`]
//! presents those events as ordinary xdg-toplevel surfaces and returns seat input, clipboard, and
//! configure sizes. [`session::run`] joins those halves against either the embedded Wayland
//! compositor started by `selkies qemu` or an external compositor under `selkies qemu --attach`.

pub mod config;
pub mod dbus;
pub mod event;
pub mod keymap;
pub mod profile;
pub mod qmp;
pub mod session;
pub mod usbredir;
pub mod wayland;

pub use session::run;
