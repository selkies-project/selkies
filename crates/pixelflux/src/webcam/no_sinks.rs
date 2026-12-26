/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The camera's consumers on a system that has none yet: the decoder thread runs as it does
//! elsewhere, and every accessor says nobody reads the camera.

use std::sync::{Arc, Mutex};

use super::camera::Stats;
use super::ring::Ring;

/// The clients the camera reports: none.
pub(super) struct Shared;

impl Shared {
    pub(super) fn clients(&self) -> usize {
        0
    }

    pub(super) fn socket_path(&self) -> &str {
        ""
    }
}

/// The sinks the decoder thread publishes through: none.
pub(super) struct Sinks;

impl Sinks {
    pub(super) fn start(
        _socket_path: &str,
        _ring: &Ring,
        _device_setting: &str,
        _want_pipewire: bool,
        _pipewire_node_name: &str,
    ) -> Result<(Shared, Self), String> {
        Ok((Shared, Self))
    }

    pub(super) fn write_initial_frame(&mut self, _frame: &[u8]) {}

    pub(super) fn fan_out(&mut self, _ring: &Ring, _ts: u64, _stats: &Stats) {}

    pub(super) fn has_reader(&self) -> bool {
        false
    }

    pub(super) fn device_path(&self) -> Arc<Mutex<String>> {
        Arc::default()
    }

    pub(super) fn pipewire_active(&self) -> bool {
        false
    }
}
