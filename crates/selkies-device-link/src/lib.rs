/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The native protocol and physical-ownership core of a Device Link session.
//!
//! `stream` reassembles the USB/IP byte stream carried by arbitrary tunnel
//! `DATA` chunks, and `device` joins those messages to one explicitly selected
//! physical-device lease. The core emits real USB/IP replies and tunnel close
//! outcomes from the state the backend reports; it never substitutes an empty
//! success for a device operation that did not happen.
//!
//! This crate has no socket, WebSocket, or WebRTC transport, no driver or
//! automatic installation, and no physical operating-system backend yet. A
//! transport owns tunnel identifiers and framing, while an implementation of
//! [`device::DeviceBackend`] supplies actual devices. Only the tests simulate
//! that backend.

pub mod device;
pub mod stream;
