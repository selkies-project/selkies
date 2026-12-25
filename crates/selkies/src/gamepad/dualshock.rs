/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The state of a DualShock 4, built from an XInput controller's and a client's motion.
//!
//! The pad's controls are kept once, as [`xinput::Report`], and turned into the report a wired
//! DualShock 4 sends: sticks as bytes that grow downward, the D-pad as one direction, and a
//! trigger both as a button and as its travel. Its motion sensors have the axes a client's
//! sample has, in counts a reader turns into units by the calibration the controller reports,
//! which for the virtual one is a constant of its driver; the constants here undo that
//! calibration, so a reader that applies it and one that takes the nominal scale both see the
//! client's motion. Nothing here calls Windows, so the conversion is tested on every platform.

use super::motion::{MotionSample, STANDARD_GRAVITY};
use super::xinput::Report;

/// The size of the report without its number.
pub const REPORT_SIZE: usize = 63;

/// XInput's flag of a button, and the DualShock's bit where that button is.
const BUTTONS: [(u16, u16); 10] = [
    (0x1000, 1 << 5),  // A, cross
    (0x2000, 1 << 6),  // B, circle
    (0x4000, 1 << 4),  // X, square
    (0x8000, 1 << 7),  // Y, triangle
    (0x0100, 1 << 8),  // left shoulder
    (0x0200, 1 << 9),  // right shoulder
    (0x0020, 1 << 12), // back, share
    (0x0010, 1 << 13), // start, options
    (0x0040, 1 << 14), // left thumb
    (0x0080, 1 << 15), // right thumb
];
/// The triggers' own bits, left and right.
const TRIGGERS: [u16; 2] = [1 << 10, 1 << 11];
/// XInput's guide button, and the bits of it and of the touchpad in the report's seventh byte.
const GUIDE: u16 = 0x0400;
const PS_BIT: u8 = 1 << 0;
const TOUCHPAD_BIT: u8 = 1 << 1;

/// Each direction by XInput's D-pad bits (up 1, down 2, left 4, right 8): clockwise from up,
/// and 8 for none. Opposite directions cancel out.
const DIRECTIONS: [u16; 16] = [8, 0, 4, 8, 6, 7, 5, 6, 2, 1, 3, 2, 8, 0, 4, 8];

/// Where the report's fields lie.
const AT_TIME: usize = 9;
const AT_BATTERY: usize = 11;
const AT_GYRO: usize = 12;
const AT_ACCEL: usize = 18;
const AT_POWER: usize = 29;
const AT_TOUCHES: usize = 32;
/// The three touchpad packets, each a counter and two contacts of four bytes.
const AT_PACKET: usize = 33;
const PACKET: usize = 9;

/// On a cable and charged.
const POWER_WIRED: u8 = 0x1b;
/// A contact with no finger.
const NO_CONTACT: u8 = 0x80;
/// The middle of the touchpad, which is 1920 by 943.
const TOUCHPAD_CENTER: (u16, u16) = (960, 471);

/// What the virtual controller reports of its gyroscope: the counts at one speed forward and
/// backward about each axis, the counts at rest, and that speed in degrees a second.
const GYRO_SPAN: [(i32, i32); 3] = [(8839, -8837), (8882, -8889), (8893, -8893)];
const GYRO_REST: [i32; 3] = [1, 0, 0];
const GYRO_SPEED: i32 = 540;
/// What it reports of its accelerometer: the counts at 1 g forward and backward along each axis.
const ACCEL_SPAN: [(i32, i32); 3] = [(7807, -8402), (8032, -8116), (7482, -8506)];

/// A DualShock 4: what is not in the pad's [`Report`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DualShock {
    motion: MotionSample,
    touchpad: bool,
    /// The number of the last contact, which each one has of its own.
    contact: u8,
}

impl DualShock {
    /// Take one motion sample.
    pub fn set_motion(&mut self, sample: &MotionSample) {
        self.motion = *sample;
    }

    /// Press or release the touchpad; a finger is on it while it is pressed, as some games
    /// read which half was.
    pub fn set_touchpad(&mut self, pressed: bool) {
        if pressed && !self.touchpad {
            self.contact = (self.contact + 1) & !NO_CONTACT;
        }
        self.touchpad = pressed;
    }

    /// Let go of the touchpad and stop turning; the controller still feels gravity as it did.
    pub fn release(&mut self) {
        self.touchpad = false;
        self.motion.gyro = [0.0; 3];
    }

    /// Whether the touchpad is pressed.
    pub fn touchpad(&self) -> bool {
        self.touchpad
    }

    /// The report of the controller with the controls of `pad`.
    pub fn report(&self, pad: &Report) -> [u8; REPORT_SIZE] {
        let mut out = [0; REPORT_SIZE];
        out[..4].copy_from_slice(&[
            across(pad.left_x),
            down(pad.left_y),
            across(pad.right_x),
            down(pad.right_y),
        ]);
        let travels = [pad.left_trigger, pad.right_trigger];
        let held = BUTTONS.iter().filter(|(flag, _)| pad.buttons & flag != 0);
        let pulled = TRIGGERS.iter().zip(travels).filter(|(_, t)| *t != 0);
        let buttons = DIRECTIONS[usize::from(pad.buttons & 0xf)]
            | held.map(|(_, bit)| bit).sum::<u16>()
            | pulled.map(|(bit, _)| bit).sum::<u16>();
        out[4..6].copy_from_slice(&buttons.to_le_bytes());
        if pad.buttons & GUIDE != 0 {
            out[6] |= PS_BIT;
        }
        if self.touchpad {
            out[6] |= TOUCHPAD_BIT;
        }
        out[7..9].copy_from_slice(&travels);

        // The controller's clock counts sixteenths of three microseconds.
        let time = (u64::from(self.motion.time_us) * 3 / 16) as u16;
        out[AT_TIME..][..2].copy_from_slice(&time.to_le_bytes());
        for axis in 0..3 {
            let (gyro, accel) = (
                gyro(axis, self.motion.gyro[axis]),
                accel(axis, self.motion.accel[axis]),
            );
            out[AT_GYRO + 2 * axis..][..2].copy_from_slice(&gyro.to_le_bytes());
            out[AT_ACCEL + 2 * axis..][..2].copy_from_slice(&accel.to_le_bytes());
        }
        out[AT_BATTERY] = u8::MAX;
        out[AT_POWER] = POWER_WIRED;

        out[AT_TOUCHES] = u8::from(self.touchpad);
        for packet in out[AT_PACKET..].as_chunks_mut::<PACKET>().0 {
            packet[1] = NO_CONTACT;
            packet[5] = NO_CONTACT;
        }
        let (x, y) = TOUCHPAD_CENTER;
        let packet = &mut out[AT_PACKET..][..PACKET];
        packet[0] = self.contact;
        packet[1] = self.contact | if self.touchpad { 0 } else { NO_CONTACT };
        packet[2..5].copy_from_slice(&(u32::from(x) | u32::from(y) << 12).to_le_bytes()[..3]);
        out
    }
}

/// A stick's horizontal axis as a byte resting at its middle.
fn across(value: i16) -> u8 {
    ((i32::from(value) + 0x8000) >> 8) as u8
}

/// A stick's vertical axis, which the DualShock counts downward.
fn down(value: i16) -> u8 {
    across(value.saturating_neg())
}

/// Counts as a sensor holds them; a value that is no number is at rest.
fn counts(value: f64, rest: f64) -> i16 {
    let value = if value.is_finite() { value } else { 0.0 };
    (value + rest).round() as i16
}

/// Degrees a second about `axis` as the gyroscope counts them.
fn gyro(axis: usize, value: f64) -> i16 {
    let (forward, backward) = GYRO_SPAN[axis];
    let per_degree = f64::from(forward - backward) / f64::from(2 * GYRO_SPEED);
    counts(value * per_degree, f64::from(GYRO_REST[axis]))
}

/// Meters a second squared along `axis` as the accelerometer counts them.
fn accel(axis: usize, value: f64) -> i16 {
    let (forward, backward) = ACCEL_SPAN[axis];
    let per_g = f64::from(forward - backward) / 2.0;
    counts(
        value / STANDARD_GRAVITY * per_g,
        f64::from(forward + backward) / 2.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(report: &[u8; REPORT_SIZE], at: usize) -> i16 {
        i16::from_le_bytes([report[at], report[at + 1]])
    }

    /// Our own driver reports the calibration that is undone here.
    #[cfg(feature = "gamepad-driver")]
    #[test]
    fn both_drivers_have_one_calibration() {
        use selkies_pads::dualshock4 as own;
        let wide = |spans: [(i16, i16); 3]| spans.map(|(a, b)| (i32::from(a), i32::from(b)));
        assert_eq!(wide(own::GYRO_SPAN), GYRO_SPAN);
        assert_eq!(own::GYRO_REST.map(i32::from), GYRO_REST);
        assert_eq!(i32::from(own::GYRO_SPEED), GYRO_SPEED);
        assert_eq!(wide(own::ACCEL_SPAN), ACCEL_SPAN);
    }

    #[test]
    fn a_pad_at_rest_is_centered_and_untouched() {
        let report = DualShock::default().report(&Report::default());
        assert_eq!(report[..9], [128, 128, 128, 128, 8, 0, 0, 0, 0]);
        assert_eq!(report[AT_TOUCHES], 0);
        for at in [34, 38, 43, 47, 52, 56] {
            assert_eq!(report[at], NO_CONTACT, "contact at {at}");
        }
        assert_eq!(report[60..], [0; 3]);
    }

    #[test]
    fn sticks_reach_their_ends_and_up_is_zero() {
        let pad = Report {
            left_x: -32767,
            left_y: 32767,
            right_x: 32767,
            right_y: -32767,
            ..Report::default()
        };
        assert_eq!(DualShock::default().report(&pad)[..4], [0, 0, 255, 255]);
    }

    #[test]
    fn a_trigger_is_a_button_and_a_travel() {
        let pad = Report {
            left_trigger: 1,
            right_trigger: 255,
            ..Report::default()
        };
        let report = DualShock::default().report(&pad);
        assert_eq!(report[4..9], [8, 0x0c, 0, 1, 255]);
    }

    #[test]
    fn each_direction_of_the_pad_is_one_of_eight() {
        const UP: u16 = 1;
        const DOWN: u16 = 2;
        const LEFT: u16 = 4;
        const RIGHT: u16 = 8;
        for (buttons, direction) in [
            (0, 8),
            (UP, 0),
            (UP | RIGHT, 1),
            (RIGHT, 2),
            (DOWN | RIGHT, 3),
            (DOWN, 4),
            (DOWN | LEFT, 5),
            (LEFT, 6),
            (UP | LEFT, 7),
            (UP | DOWN, 8),
            (LEFT | RIGHT, 8),
            (UP | DOWN | LEFT, 6),
            (UP | LEFT | RIGHT, 0),
        ] {
            let pad = Report {
                buttons,
                ..Report::default()
            };
            assert_eq!(
                DualShock::default().report(&pad)[4],
                direction,
                "{buttons:#b}"
            );
        }
    }

    #[test]
    fn the_calibration_gives_back_the_motion() {
        let mut pad = DualShock::default();
        pad.set_motion(&MotionSample {
            accel: [-9.80665, 0.0, 9.80665],
            gyro: [540.0, -540.0, 0.0],
            time_us: 16_000_000,
        });
        let report = pad.report(&Report::default());
        let gyro = [12, 14, 16].map(|at| i32::from(number(&report, at)));
        // The spans are not quite about their rest.
        assert!((gyro[0] - 8839).abs() <= 1, "{gyro:?}");
        assert!((gyro[1] + 8889).abs() <= 4, "{gyro:?}");
        assert_eq!(gyro[2], 0);
        let accel = [18, 20, 22].map(|at| number(&report, at));
        assert_eq!(accel, [-8402, -42, 7482]);
        assert_eq!(
            number(&report, AT_TIME) as u16,
            (3_000_000_u32 % 65536) as u16
        );
    }

    #[test]
    fn motion_past_the_sensors_is_held_to_their_ends() {
        let mut pad = DualShock::default();
        pad.set_motion(&MotionSample {
            accel: [f64::NAN, 1e9, -1e9],
            gyro: [f64::INFINITY, 1e9, -1e9],
            time_us: u32::MAX,
        });
        let report = pad.report(&Report::default());
        let all = [12, 14, 16, 18, 20, 22].map(|at| number(&report, at));
        assert_eq!(all, [1, i16::MAX, i16::MIN, -298, i16::MAX, i16::MIN]);
    }

    #[test]
    fn a_released_pad_lies_still() {
        let mut pad = DualShock::default();
        let held = MotionSample {
            accel: [0.0, 9.80665, 0.0],
            gyro: [90.0; 3],
            time_us: 5,
        };
        pad.set_motion(&held);
        pad.set_touchpad(true);
        pad.release();
        assert!(!pad.touchpad());
        let still = MotionSample {
            gyro: [0.0; 3],
            ..held
        };
        assert_eq!(pad.motion, still);
    }

    #[test]
    fn each_press_of_the_touchpad_is_a_contact_of_its_own() {
        let mut pad = DualShock::default();
        pad.set_touchpad(true);
        pad.set_touchpad(true);
        let first = pad.report(&Report::default());
        assert_eq!((first[6], first[AT_TOUCHES]), (TOUCHPAD_BIT, 1));
        assert_eq!(first[33..42], [1, 1, 0xc0, 0x73, 0x1d, 0x80, 0, 0, 0]);
        pad.set_touchpad(false);
        let lifted = pad.report(&Report::default());
        assert_eq!((lifted[6], lifted[34]), (0, 1 | NO_CONTACT));
        for _ in 0..127 {
            pad.set_touchpad(true);
            assert_eq!(pad.report(&Report::default())[34] & NO_CONTACT, 0);
            pad.set_touchpad(false);
        }
    }
}
