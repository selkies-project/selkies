/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An Xbox Series controller as a HID device.
//!
//! XInput takes no HID device for a controller of its own, but Windows brings a filter
//! (`xinputhid.sys`) that turns an Xbox pad's reports into XInput, and attaches it by hardware ID.
//! The first ID is the pad's own; the second is the one Windows gives the pads its driver for
//! wireless and USB Xbox controllers makes, which the filter's list has. Windows Server has no such
//! filter: the pad is a plain HID gamepad there.

use crate::{Device, Output, utf16};

/// XInput's flag of each button, and the pad's button number, counted from 0. The gaps are the
/// pad's own.
const BUTTONS: [(u16, u32); 11] = [
    (0x1000, 0),  // A
    (0x2000, 1),  // B
    (0x4000, 3),  // X
    (0x8000, 4),  // Y
    (0x0100, 6),  // left shoulder
    (0x0200, 7),  // right shoulder
    (0x0020, 10), // view
    (0x0010, 11), // menu
    (0x0400, 12), // guide
    (0x0040, 13), // left stick
    (0x0080, 14), // right stick
];
/// Each direction by XInput's D-pad bits (up 1, down 2, left 4, right 8): clockwise from up as 1,
/// and 0 for none. Opposite directions cancel out.
const DIRECTIONS: [u8; 16] = [0, 1, 5, 0, 7, 8, 6, 7, 3, 2, 4, 3, 0, 1, 5, 0];

const INPUT: u8 = 1;
/// The size of the input report, its number included.
pub const INPUT_SIZE: usize = 17;
/// The number and the size of the report that sets the motors.
pub const OUTPUT: u8 = 3;
pub const OUTPUT_SIZE: usize = 9;

/// The motors a report sets, of the bits in its second byte; the other two are in the triggers.
const RIGHT_MOTOR: u8 = 1 << 2;
const LEFT_MOTOR: u8 = 1 << 3;

pub static DEVICE: Device = Device {
    vendor: 0x045e,
    product: 0x0b12,
    version: 0x0509,
    descriptor: DESCRIPTOR,
    hardware_ids: &utf16(b"HID\\VID_045E&PID_0B12&IG_00|HID\\VID_045E&PID_02FF&IG_00||"),
    input: (INPUT, INPUT_SIZE),
};

#[rustfmt::skip]
static DESCRIPTOR: &[u8] = &[
    0x05, 0x01,                   // Usage Page (Generic Desktop)
    0x09, 0x05,                   // Usage (Game Pad)
    0xa1, 0x01,                   // Collection (Application)
    0x85, INPUT,                  //   Report ID
    0x09, 0x01,                   //   Usage (Pointer)
    0xa1, 0x00,                   //   Collection (Physical): the left stick
    0x09, 0x30, 0x09, 0x31,       //     Usage (X), Usage (Y)
    0x15, 0x00,                   //     Logical Minimum (0)
    0x27, 0xff, 0xff, 0, 0,       //     Logical Maximum (65535)
    0x95, 0x02, 0x75, 0x10,       //     Report Count (2), Report Size (16)
    0x81, 0x02,                   //     Input (Data, Variable, Absolute)
    0xc0,                         //   End Collection
    0x09, 0x01,                   //   Usage (Pointer)
    0xa1, 0x00,                   //   Collection (Physical): the right stick
    0x09, 0x32, 0x09, 0x35,       //     Usage (Z), Usage (Rz)
    0x15, 0x00,                   //     Logical Minimum (0)
    0x27, 0xff, 0xff, 0, 0,       //     Logical Maximum (65535)
    0x95, 0x02, 0x75, 0x10,       //     Report Count (2), Report Size (16)
    0x81, 0x02,                   //     Input (Data, Variable, Absolute)
    0xc0,                         //   End Collection
    0x05, 0x02,                   //   Usage Page (Simulation Controls)
    0x09, 0xc5,                   //   Usage (Brake): the left trigger
    0x15, 0x00,                   //   Logical Minimum (0)
    0x26, 0xff, 0x03,             //   Logical Maximum (1023)
    0x95, 0x01, 0x75, 0x0a,       //   Report Count (1), Report Size (10)
    0x81, 0x02,                   //   Input (Data, Variable, Absolute)
    0x75, 0x06, 0x81, 0x03,       //   Report Size (6), Input (Constant)
    0x09, 0xc4,                   //   Usage (Accelerator): the right trigger
    0x75, 0x0a, 0x81, 0x02,       //   Report Size (10), Input (Data, Variable, Absolute)
    0x75, 0x06, 0x81, 0x03,       //   Report Size (6), Input (Constant)
    0x05, 0x01,                   //   Usage Page (Generic Desktop)
    0x09, 0x39,                   //   Usage (Hat Switch)
    0x15, 0x01, 0x25, 0x08,       //   Logical Minimum (1), Logical Maximum (8)
    0x35, 0x00, 0x46, 0x3b, 0x01, //   Physical Minimum (0), Physical Maximum (315)
    0x66, 0x14, 0x00,             //   Unit (Degrees)
    0x75, 0x04, 0x81, 0x42,       //   Report Size (4), Input (Data, Variable, Absolute, Null State)
    0x15, 0x00, 0x25, 0x00,       //   Logical Minimum (0), Logical Maximum (0)
    0x35, 0x00, 0x45, 0x00,       //   Physical Minimum (0), Physical Maximum (0)
    0x65, 0x00,                   //   Unit (None)
    0x81, 0x03,                   //   Input (Constant)
    0x05, 0x09,                   //   Usage Page (Button)
    0x19, 0x01, 0x29, 0x0f,       //   Usage Minimum (1), Usage Maximum (15)
    0x25, 0x01,                   //   Logical Maximum (1)
    0x75, 0x01, 0x95, 0x0f,       //   Report Size (1), Report Count (15)
    0x81, 0x02,                   //   Input (Data, Variable, Absolute)
    0x95, 0x01, 0x81, 0x03,       //   Report Count (1), Input (Constant)
    0x05, 0x0c,                   //   Usage Page (Consumer)
    0x0a, 0xb2, 0x00,             //   Usage (Record): the share button
    0x81, 0x02,                   //   Input (Data, Variable, Absolute)
    0x75, 0x07, 0x81, 0x03,       //   Report Size (7), Input (Constant)
    0x05, 0x0f,                   //   Usage Page (Physical Input Device)
    0x09, 0x21,                   //   Usage (Set Effect Report)
    0x85, OUTPUT,                 //   Report ID
    0xa1, 0x02,                   //   Collection (Logical)
    0x09, 0x97,                   //     Usage (DC Enable Actuators)
    0x75, 0x04, 0x91, 0x02,       //     Report Size (4), Output (Data, Variable, Absolute)
    0x91, 0x03,                   //     Output (Constant)
    0x09, 0x70,                   //     Usage (Magnitude)
    0x25, 0x64,                   //     Logical Maximum (100)
    0x75, 0x08, 0x95, 0x04,       //     Report Size (8), Report Count (4)
    0x91, 0x02,                   //     Output (Data, Variable, Absolute)
    0x09, 0x50, 0x09, 0xa7,       //     Usage (Duration), Usage (Start Delay)
    0x09, 0x7c,                   //     Usage (Loop Count)
    0x26, 0xff, 0x00,             //     Logical Maximum (255)
    0x95, 0x03, 0x91, 0x02,       //     Report Count (3), Output (Data, Variable, Absolute)
    0xc0,                         //   End Collection
    0xc0,                         // End Collection
];

/// The controls of a pad as XInput has them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Controls {
    pub buttons: u16,
    pub triggers: [u8; 2],
    /// Across and up, from -32768 to 32767.
    pub left: [i16; 2],
    pub right: [i16; 2],
}

/// The input report of a pad with those controls.
pub fn input(controls: &Controls) -> [u8; INPUT_SIZE] {
    let across = |value: i16| (value as u16) ^ 0x8000;
    let down = |value: i16| !across(value);
    let travel = |value: u8| u16::from(value) << 2 | u16::from(value) >> 6;
    let held = BUTTONS
        .iter()
        .filter(|(flag, _)| controls.buttons & flag != 0);
    let words = [
        across(controls.left[0]),
        down(controls.left[1]),
        across(controls.right[0]),
        down(controls.right[1]),
        travel(controls.triggers[0]),
        travel(controls.triggers[1]),
    ];
    let mut out = [0; INPUT_SIZE];
    out[0] = INPUT;
    for (at, word) in out[1..13].as_chunks_mut().0.iter_mut().zip(words) {
        *at = word.to_le_bytes();
    }
    out[13] = DIRECTIONS[usize::from(controls.buttons & 0xf)];
    let buttons = held.fold(0u16, |bits, (_, number)| bits | 1 << number);
    out[14..16].copy_from_slice(&buttons.to_le_bytes());
    out
}

/// The motors a report sets. Those in the triggers are left out: a page has two levels to play.
pub(crate) fn output(slot: u8, report: &[u8]) -> Option<Output> {
    let [OUTPUT, enabled, _, _, left, right, _, _, _] = *report else {
        return None;
    };
    // A percentage; more is taken as all.
    let level = |motor: u8, on: u8| {
        let percent = if enabled & on != 0 { motor.min(100) } else { 0 };
        (u16::from(percent) * 255 / 100) as u8
    };
    (enabled & (LEFT_MOTOR | RIGHT_MOTOR) != 0).then(|| Output {
        slot,
        motors: Some((level(left, LEFT_MOTOR), level(right, RIGHT_MOTOR))),
        light: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pad_at_rest_is_centered() {
        let report = input(&Controls::default());
        assert_eq!(report[..9], [1, 0, 0x80, 0xff, 0x7f, 0, 0x80, 0xff, 0x7f]);
        assert_eq!(report[9..], [0; 8]);
    }

    #[test]
    fn sticks_and_triggers_reach_their_ends_and_up_is_zero() {
        let report = input(&Controls {
            left: [i16::MIN, i16::MAX],
            right: [i16::MAX, i16::MIN],
            triggers: [255, 0],
            ..Controls::default()
        });
        assert_eq!(report[1..9], [0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(report[9..13], [0xff, 0x03, 0, 0]);
    }

    #[test]
    fn every_button_has_its_number_and_the_dpad_is_a_direction() {
        let with = |buttons| {
            input(&Controls {
                buttons,
                ..Controls::default()
            })
        };
        let mut seen = 0u16;
        for (flag, number) in BUTTONS {
            let report = with(flag);
            let bits = u16::from_le_bytes([report[14], report[15]]);
            assert_eq!(bits, 1 << number);
            seen |= bits;
        }
        assert_eq!(seen.count_ones(), 11);
        assert_eq!(
            [1, 9, 8, 10, 2, 6, 4, 5].map(|dpad| with(dpad)[13]),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!([0, 3, 12, 15].map(|dpad| with(dpad)[13]), [0; 4]);
    }

    #[test]
    fn a_report_sets_the_two_motors_a_page_has() {
        let report =
            |enabled, left, right| output(2, &[OUTPUT, enabled, 50, 50, left, right, 255, 0, 235]);
        let motors = |large, small| {
            Some(Output {
                slot: 2,
                motors: Some((large, small)),
                light: None,
            })
        };
        assert_eq!(report(0x0f, 100, 50), motors(255, 127));
        assert_eq!(report(0x0f, 0, 0), motors(0, 0));
        assert_eq!(report(LEFT_MOTOR, 255, 100), motors(255, 0));
        assert_eq!(report(0x03, 100, 100), None, "the triggers' own");
        assert_eq!(output(2, &[OUTPUT; 8]), None);
        assert_eq!(output(2, &[1; OUTPUT_SIZE]), None);
    }
}
