/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! WebTransport: the WebSockets data plane (`ws`) over QUIC, for a page whose browser and
//! network carry it.
//!
//! The messages, roles, displays, and rate control are `ws`'s own. This module gives a page
//! another connection to run them on, where a lost packet holds up one frame instead of
//! everything sent after it. It is a mode of its own, `webtransport`, which nobody is in until
//! the server is started in it or a page chooses it, and the UDP port is open in that mode alone.

pub mod cert;
pub mod congestion;
pub mod frame;
pub mod repair;
pub mod session;
pub mod ticket;
