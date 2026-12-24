/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The keyboard and pointer a session publishes to the kernel or the Input Interposer.

use std::sync::{Arc, OnceLock};

use log::warn;

use crate::gamepad::virtual_device::VirtualInputDevice;
use crate::input::{Dispatcher, VirtualDeviceSink};
use crate::settings::settings;

/// The keyboard and pointer a session publishes (`publish_input_devices`), opened once the
/// dispatcher can say whether the display reads kernel input.
#[derive(Default)]
pub struct PublishedDevices {
    keyboard: OnceLock<Arc<VirtualInputDevice>>,
    pointer: OnceLock<Arc<VirtualInputDevice>>,
}

impl PublishedDevices {
    /// Open the devices where asked for, once per process, since applications hold them
    /// across a transport switch.
    pub async fn open(&self, dispatcher: &Arc<Dispatcher>) {
        use crate::gamepad::virtual_device::{publish_wanted, published_device_specs};
        let (wanted, dir) = {
            let s = settings();
            (
                // Another machine's keys are not for this host's applications.
                s.vnc_url().is_empty()
                    && publish_wanted(s.publish_input_devices().on, s.wayland_host_display()),
                crate::settings::socket_dir(s.js_socket_path()),
            )
        };
        if !wanted || self.keyboard.get().is_some() {
            return;
        }
        let kernel = !dispatcher.display_reads_kernel_input().await;
        for spec in published_device_specs() {
            let device = VirtualInputDevice::from_spec(&spec, std::path::Path::new(&dir));
            if !device.open(kernel).await {
                warn!(target: "input", "Published device {} could not be opened", spec.name);
                continue;
            }
            let slot = if spec.key == "keyboard" {
                &self.keyboard
            } else {
                &self.pointer
            };
            let _ = slot.set(device);
        }
    }
}

impl VirtualDeviceSink for PublishedDevices {
    fn key(&self, evdev_code: u32, down: bool) {
        if let Some(device) = self.keyboard.get() {
            device.emit(
                crate::gamepad::abi::EV_KEY,
                evdev_code as u16,
                i32::from(down),
            );
        }
    }

    fn pointer(&self, ev_type: u16, code: u16, value: i32) {
        if let Some(device) = self.pointer.get() {
            device.emit(ev_type, code, value);
        }
    }
}
