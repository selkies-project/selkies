// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A QEMU D-Bus display and audio client of the session's Wayland compositor.
//!
//! [`dbus`] owns the peer-to-peer connection to QEMU and the listener connections QEMU calls
//! back over. [`wayland`] presents those events as ordinary xdg-toplevel surfaces and returns
//! seat input and configure sizes through [`event::InputEvent`]. The binary connects those two
//! halves; it does not start or supervise either QEMU or the Selkies server.

pub mod config;
pub mod dbus;
pub mod event;
pub mod keymap;
pub mod wayland;
