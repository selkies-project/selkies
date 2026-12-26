/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A DualShock 4 on a cable as a HID device.
//!
//! What knows this controller reads its reports by their place, not by the descriptor: the
//! descriptor here gives each report its size, names the controls a plain HID reader looks for,
//! and leaves the rest to the maker's own page. The controller answers three feature reports that
//! are read before it is used: the calibration of its sensors, its address, and its firmware.

use crate::{Device, Feature, Output, utf16};

/// What the controller reports of its gyroscope: the counts at one speed forward and backward
/// about each axis (pitch, yaw, roll), the counts at rest, and that speed in degrees a second.
pub const GYRO_SPAN: [(i16, i16); 3] = [(8839, -8837), (8882, -8889), (8893, -8893)];
pub const GYRO_REST: [i16; 3] = [1, 0, 0];
pub const GYRO_SPEED: i16 = 540;
/// What it reports of its accelerometer: the counts at 1 g forward and backward along each axis.
pub const ACCEL_SPAN: [(i16, i16); 3] = [(7807, -8402), (8032, -8116), (7482, -8506)];

const INPUT: u8 = 1;
/// The size of the input report, its number included.
pub const INPUT_SIZE: usize = 64;
/// The number and the size of the report that sets the motors and the light bar.
pub const OUTPUT: u8 = 5;
pub const OUTPUT_SIZE: usize = 32;

const CALIBRATION: u8 = 0x02;
const ADDRESS: u8 = 0x12;
const FIRMWARE: u8 = 0xa3;

/// What a report sets, of the bits in its second byte.
const MOTORS: u8 = 1 << 0;
const LIGHT: u8 = 1 << 1;

pub static DEVICE: Device = Device {
    vendor: 0x054c,
    product: 0x09cc,
    version: 0x0100,
    descriptor: DESCRIPTOR,
    hardware_ids: &utf16(b"HID\\VID_054C&PID_09CC||"),
    input: (INPUT, INPUT_SIZE),
};

#[rustfmt::skip]
static DESCRIPTOR: &[u8] = &[
    0x05, 0x01,                   // Usage Page (Generic Desktop)
    0x09, 0x05,                   // Usage (Game Pad)
    0xa1, 0x01,                   // Collection (Application)
    0x85, INPUT,                  //   Report ID
    0x09, 0x30, 0x09, 0x31,       //   Usage (X), Usage (Y): the left stick
    0x09, 0x32, 0x09, 0x35,       //   Usage (Z), Usage (Rz): the right stick
    0x15, 0x00, 0x26, 0xff, 0x00, //   Logical Minimum (0), Logical Maximum (255)
    0x75, 0x08, 0x95, 0x04,       //   Report Size (8), Report Count (4)
    0x81, 0x02,                   //   Input (Data, Variable, Absolute)
    0x09, 0x39,                   //   Usage (Hat Switch)
    0x15, 0x00, 0x25, 0x07,       //   Logical Minimum (0), Logical Maximum (7)
    0x35, 0x00, 0x46, 0x3b, 0x01, //   Physical Minimum (0), Physical Maximum (315)
    0x65, 0x14,                   //   Unit (Degrees)
    0x75, 0x04, 0x95, 0x01,       //   Report Size (4), Report Count (1)
    0x81, 0x42,                   //   Input (Data, Variable, Absolute, Null State)
    0x65, 0x00, 0x45, 0x00,       //   Unit (None), Physical Maximum (0)
    0x05, 0x09,                   //   Usage Page (Button)
    0x19, 0x01, 0x29, 0x0e,       //   Usage Minimum (1), Usage Maximum (14)
    0x15, 0x00, 0x25, 0x01,       //   Logical Minimum (0), Logical Maximum (1)
    0x75, 0x01, 0x95, 0x0e,       //   Report Size (1), Report Count (14)
    0x81, 0x02,                   //   Input (Data, Variable, Absolute)
    0x06, 0x00, 0xff,             //   Usage Page (Vendor Defined)
    0x09, 0x20,                   //   Usage: a counter
    0x25, 0x3f,                   //   Logical Maximum (63)
    0x75, 0x06, 0x95, 0x01,       //   Report Size (6), Report Count (1)
    0x81, 0x02,                   //   Input (Data, Variable, Absolute)
    0x05, 0x01,                   //   Usage Page (Generic Desktop)
    0x09, 0x33, 0x09, 0x34,       //   Usage (Rx), Usage (Ry): the triggers
    0x26, 0xff, 0x00,             //   Logical Maximum (255)
    0x75, 0x08, 0x95, 0x02,       //   Report Size (8), Report Count (2)
    0x81, 0x02,                   //   Input (Data, Variable, Absolute)
    0x06, 0x00, 0xff,             //   Usage Page (Vendor Defined)
    0x09, 0x21, 0x95, 0x36,       //   Usage: motion and touches, Report Count (54)
    0x81, 0x02,                   //   Input (Data, Variable, Absolute)
    0x85, OUTPUT,                 //   Report ID
    0x09, 0x22, 0x95, 0x1f,       //   Usage: motors and light, Report Count (31)
    0x91, 0x02,                   //   Output (Data, Variable, Absolute)
    0x85, CALIBRATION,            //   Report ID
    0x09, 0x24, 0x95, 0x24,       //   Usage, Report Count (36)
    0xb1, 0x02,                   //   Feature (Data, Variable, Absolute)
    0x85, ADDRESS,                //   Report ID
    0x09, 0x25, 0x95, 0x0f,       //   Usage, Report Count (15)
    0xb1, 0x02,                   //   Feature (Data, Variable, Absolute)
    0x85, FIRMWARE,               //   Report ID
    0x09, 0x26, 0x95, 0x30,       //   Usage, Report Count (48)
    0xb1, 0x02,                   //   Feature (Data, Variable, Absolute)
    0xc0,                         // End Collection
];

const CALIBRATION_REPORT: [u8; 37] = calibration();
/// An address nobody was given, as its locally administered bit says, lowest byte first. Programs
/// know a controller by it, so each pad has its own in the lowest byte.
const ADDRESS_REPORT: [u8; 16] = [
    ADDRESS, 0, 0, 0, 0, 0, 0x02, 0x08, 0x25, 0, 0, 0, 0, 0, 0, 0,
];
const FIRMWARE_REPORT: [u8; 49] = firmware();

/// The sensors' calibration: the gyroscope at rest, forward and backward by axis, its speed twice,
/// then the accelerometer forward and backward by axis.
const fn calibration() -> [u8; 37] {
    let mut words = [0i16; 17];
    let mut axis = 0;
    while axis < 3 {
        words[axis] = GYRO_REST[axis];
        words[3 + 2 * axis] = GYRO_SPAN[axis].0;
        words[4 + 2 * axis] = GYRO_SPAN[axis].1;
        words[11 + 2 * axis] = ACCEL_SPAN[axis].0;
        words[12 + 2 * axis] = ACCEL_SPAN[axis].1;
        axis += 1;
    }
    words[9] = GYRO_SPEED;
    words[10] = GYRO_SPEED;
    let mut out = [0; 37];
    out[0] = CALIBRATION;
    let mut at = 0;
    while at < words.len() {
        let [low, high] = words[at].to_le_bytes();
        out[1 + 2 * at] = low;
        out[2 + 2 * at] = high;
        at += 1;
    }
    out
}

/// The versions of the hardware and the firmware, where they are read; the dates before them are
/// left empty.
const fn firmware() -> [u8; 49] {
    let mut out = [0; 49];
    out[0] = FIRMWARE;
    out[36] = 0xb4;
    out[41] = 0x01;
    out
}

pub(crate) fn feature(pad: u8, number: u8) -> Option<Feature> {
    match number {
        CALIBRATION => Some(Feature::new(CALIBRATION_REPORT)),
        ADDRESS => {
            let mut report = ADDRESS_REPORT;
            report[1] = pad;
            Some(Feature::new(report))
        }
        FIRMWARE => Some(Feature::new(FIRMWARE_REPORT)),
        _ => None,
    }
}

/// The motors and the color a report sets.
pub(crate) fn output(slot: u8, report: &[u8]) -> Option<Output> {
    if report.len() != OUTPUT_SIZE {
        return None;
    }
    let [OUTPUT, sets, _, _, small, large, red, green, blue, ..] = *report else {
        return None;
    };
    (sets & (MOTORS | LIGHT) != 0).then(|| Output {
        slot,
        motors: (sets & MOTORS != 0).then_some((large, small)),
        light: (sets & LIGHT != 0).then_some([red, green, blue]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_sets_what_its_bits_say() {
        let report = |sets| {
            let mut report = [0; OUTPUT_SIZE];
            report[..9].copy_from_slice(&[OUTPUT, sets, 4, 0, 10, 20, 1, 2, 3]);
            output(1, &report)
        };
        let motors = Some((20, 10));
        let light = Some([1, 2, 3]);
        assert_eq!(
            report(0x07),
            Some(Output {
                slot: 1,
                motors,
                light
            })
        );
        assert_eq!(
            report(MOTORS),
            Some(Output {
                slot: 1,
                motors,
                light: None
            })
        );
        assert_eq!(
            report(LIGHT),
            Some(Output {
                slot: 1,
                motors: None,
                light
            })
        );
        assert_eq!(report(0x04), None);
        assert_eq!(output(1, &[OUTPUT; OUTPUT_SIZE - 1]), None);
        assert_eq!(output(1, &[1; OUTPUT_SIZE]), None);
    }

    /// Read as a program does: the counts at one speed and at 1 g come out where they were put.
    #[test]
    fn the_calibration_is_where_it_is_read() {
        let report = feature(0, CALIBRATION).unwrap();
        let report = report.bytes();
        let word = |at: usize| i16::from_le_bytes([report[at], report[at + 1]]);
        assert_eq!([word(1), word(3), word(5)], GYRO_REST);
        assert_eq!((word(7), word(9)), GYRO_SPAN[0]);
        assert_eq!((word(15), word(17)), GYRO_SPAN[2]);
        assert_eq!([word(19), word(21)], [GYRO_SPEED; 2]);
        assert_eq!((word(23), word(25)), ACCEL_SPAN[0]);
        assert_eq!((word(31), word(33)), ACCEL_SPAN[2]);
        assert!(feature(0, 0x81).is_none());
    }

    #[test]
    fn each_pad_has_an_address_of_its_own() {
        let address = |pad| feature(pad, ADDRESS).unwrap().bytes()[1..7].to_vec();
        assert_ne!(address(0), address(1));
        assert_eq!(address(0)[5] & 0x03, 0x02, "one device's, and nobody's");
    }
}
