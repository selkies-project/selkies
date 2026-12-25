/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A pad's motion sensors: the accelerometer and gyroscope node Linux's hid-playstation gives a
//! controller beside its pad, in its units, which SDL and other readers pair with the pad by
//! their shared uniq.
//!
//! The node is published on the Input Interposer's dynamic pool ([`VirtualInputDevice`]) with
//! the uniq the interposer and fake-udev give the slot's pad. The kernel path has no such node:
//! uinput cannot give a device a uniq, so nothing would pair it with its pad.

#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::Arc;

use crate::gamepad::abi::*;
#[cfg(target_os = "linux")]
use crate::gamepad::mapper::{PAD_NAME, PAD_PRODUCT, PAD_VENDOR};
#[cfg(target_os = "linux")]
use crate::gamepad::virtual_device::{Capabilities, VirtualInputDevice};

/// hid-playstation's scales: accelerometer units per g, gyroscope units per degree a second.
pub const ACCEL_RES_PER_G: i32 = 8192;
pub const GYRO_RES_PER_DEG_S: i32 = 1024;
/// The ranges it declares, 4 g and 2048 degrees a second either way.
const ACCEL_RANGE: i32 = 4 * ACCEL_RES_PER_G;
const GYRO_RANGE: i32 = 2048 * GYRO_RES_PER_DEG_S;
pub const STANDARD_GRAVITY: f64 = 9.80665;

/// One reading of a client's motion: acceleration including gravity in m/s², rotation in
/// degrees a second about each axis, and the client's sample time in microseconds, which wraps.
/// The axes are a controller's held in front of the player: x right, y up, z toward the player.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MotionSample {
    pub accel: [f64; 3],
    pub gyro: [f64; 3],
    pub time_us: u32,
}

/// The uniq the interposer and fake-udev give slot `slot`'s pad.
pub fn pad_uniq(slot: usize) -> String {
    format!("SGVP{slot:04}")
}

/// Slot `slot`'s sensor node, not yet published: the pad's identity, the six axes at
/// hid-playstation's ranges and resolutions, its sample time, and the accelerometer property.
#[cfg(target_os = "linux")]
pub fn motion_device(slot: usize, sock_dir: &Path) -> Arc<VirtualInputDevice> {
    let axis = |range: i32, resolution: i32| AbsInfo {
        minimum: -range,
        maximum: range,
        fuzz: 0,
        flat: 0,
        resolution,
    };
    let accel = axis(ACCEL_RANGE, ACCEL_RES_PER_G);
    let gyro = axis(GYRO_RANGE, GYRO_RES_PER_DEG_S);
    let axes = [ABS_X, ABS_Y, ABS_Z, ABS_RX, ABS_RY, ABS_RZ];
    VirtualInputDevice::new(
        &format!("{PAD_NAME} Motion Sensors"),
        PAD_VENDOR,
        PAD_PRODUCT,
        Capabilities {
            evbits: vec![EV_ABS, EV_MSC],
            absbits: axes.to_vec(),
            mscbits: vec![MSC_TIMESTAMP],
            props: vec![INPUT_PROP_ACCELEROMETER],
            absinfo: axes
                .iter()
                .map(|code| (*code, if *code < ABS_RX { accel } else { gyro }))
                .collect(),
            ..Capabilities::default()
        },
        sock_dir,
        "",
        &pad_uniq(slot),
    )
}

/// One sample as the node reports it: the six axes in hid-playstation's units, held to its
/// ranges (a value that is no number at rest), and the sample time.
pub fn sample_events(sample: &MotionSample) -> [(u16, u16, i32); 7] {
    let scaled = |v: f64, per: f64, range: i32| {
        if v.is_finite() {
            (v * per).round().clamp(f64::from(-range), f64::from(range)) as i32
        } else {
            0
        }
    };
    let accel = |i: usize| {
        scaled(
            sample.accel[i],
            f64::from(ACCEL_RES_PER_G) / STANDARD_GRAVITY,
            ACCEL_RANGE,
        )
    };
    let gyro = |i: usize| scaled(sample.gyro[i], f64::from(GYRO_RES_PER_DEG_S), GYRO_RANGE);
    [
        (EV_ABS, ABS_X, accel(0)),
        (EV_ABS, ABS_Y, accel(1)),
        (EV_ABS, ABS_Z, accel(2)),
        (EV_ABS, ABS_RX, gyro(0)),
        (EV_ABS, ABS_RY, gyro(1)),
        (EV_ABS, ABS_RZ, gyro(2)),
        (EV_MSC, MSC_TIMESTAMP, sample.time_us as i32),
    ]
}
