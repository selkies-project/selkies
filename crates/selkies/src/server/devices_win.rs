/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The published keyboard and pointer (`publish_input_devices`), which Windows has no use for: an
//! application there reads the desktop's own devices, which `SendInput` already drives, and a
//! second copy of each event would act twice.

use std::sync::Arc;

use log::warn;

use crate::input::{Dispatcher, VirtualDeviceSink};
use crate::settings::settings;

/// No devices.
#[derive(Default)]
pub struct PublishedDevices {}

impl PublishedDevices {
    /// Say that the setting does nothing here.
    pub async fn open(&self, _dispatcher: &Arc<Dispatcher>) {
        if settings().publish_input_devices().on {
            warn!(target: "input", "publish_input_devices has no effect on Windows.");
        }
    }
}

impl VirtualDeviceSink for PublishedDevices {
    fn key(&self, _evdev_code: u32, _down: bool) {}

    fn pointer(&self, _ev_type: u16, _code: u16, _value: i32) {}
}
