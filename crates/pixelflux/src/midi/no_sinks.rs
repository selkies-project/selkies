/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The sinks of an input on a system that has none yet: neither opens, and there is no value of
//! either type.

use std::time::Duration;

use super::{Event, Message};

/// Why a sink does not open.
const MISSING: &str = "this system has none";

/// The PipeWire node.
pub(super) enum Node {}

impl Node {
    pub(super) fn open(_name: &str) -> Result<Node, &'static str> {
        Err(MISSING)
    }

    pub(super) fn failed(&self) -> bool {
        match *self {}
    }

    pub(super) fn send(&mut self, _event: Event) -> bool {
        match *self {}
    }

    pub(super) fn drain(&self, _timeout: Duration) {
        match *self {}
    }
}

/// The ALSA sequencer's port.
pub(super) enum Port {}

impl Port {
    pub(super) fn open(_name: &str, _alone: bool) -> Result<Port, &'static str> {
        Err(MISSING)
    }

    pub(super) fn alone(&self) -> bool {
        match *self {}
    }

    pub(super) fn play(&self, _message: &Message) {
        match *self {}
    }
}
