// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A QEMU D-Bus display, input, clipboard, and audio client of the session's Wayland compositor.
//!
//! [`dbus`] owns the D-Bus connection to QEMU (over a message bus, a QMP `add_client` socket pair,
//! an inherited descriptor, or a direct P2P address) and the listener connections QEMU calls back
//! over. [`wayland`] presents those events as ordinary xdg-toplevel surfaces and returns seat
//! input, clipboard, and configure sizes. The binary joins those halves without supervising QEMU
//! or the Selkies server.

pub mod config;
pub mod dbus;
pub mod event;
pub mod keymap;
pub mod log;
pub mod profile;
pub mod qmp;
pub mod wayland;
