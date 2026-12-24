/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What an upload's pacing reads of its socket on Windows, which neither tells a window nor takes
//! one: an upload is paced by its reads alone.

pub use std::os::windows::io::RawSocket as RawFd;

use super::pacing::Segments;

/// No segments: Windows tells no count of those that came out of order.
pub fn segments(_fd: RawFd) -> Option<Segments> {
    None
}

/// The window of a socket whose system neither tells nor takes one: an upload is paced by its reads
/// alone.
pub(super) struct Window {
    pub(super) mss: u32,
    pub(super) held: bool,
    pub(super) set: u32,
}

impl Window {
    pub(super) fn of(_fd: RawFd) -> Option<Self> {
        None
    }

    pub(super) fn short(&self) -> bool {
        false
    }

    pub(super) fn least_round_trip(&self) -> Option<f64> {
        None
    }

    pub(super) fn offered(&self) -> Option<u32> {
        None
    }

    pub(super) fn hold(&mut self, _window: u32) {}

    pub(super) fn release(&mut self) {}
}
