/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The state of an XInput controller, built from the pad's evdev events.
//!
//! [`mapper::map_event`] gives every control in evdev's terms, and XInput differs in three: a
//! stick's vertical axis is positive upward, a trigger is a byte resting at zero rather than an
//! axis resting at its minimum, and the D-pad is four buttons rather than two hats. Nothing here
//! calls Windows, so the conversion is tested on every platform.

use super::abi::EV_KEY;
use super::mapper::{ABS_MAX_VAL, ABS_MIN_VAL, AXES_MAP, BTN_MAP, MappedEvent};

/// XInput's flag of each button, in the order of [`BTN_MAP`].
const BUTTONS: [u16; 11] = [
    0x1000, // A
    0x2000, // B
    0x4000, // X
    0x8000, // Y
    0x0100, // left shoulder
    0x0200, // right shoulder
    0x0020, // back
    0x0010, // start
    0x0400, // guide
    0x0040, // left thumb
    0x0080, // right thumb
];

/// The D-pad's flags, as `[negative, positive]` of the horizontal and the vertical hat.
const HATS: [[u16; 2]; 2] = [[0x0004, 0x0008], [0x0001, 0x0002]];

/// What a controller reports: XInput's `XINPUT_GAMEPAD`, whose layout the virtual controller's
/// driver takes as it is.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

impl Report {
    /// Take one control change; false for a control XInput has no place for.
    pub fn apply(&mut self, event: &MappedEvent) -> bool {
        let value = event.ev_value;
        if event.ev_type == EV_KEY {
            let Some(at) = BTN_MAP.iter().position(|code| *code == event.ev_code) else {
                return false;
            };
            self.set(BUTTONS[at], value != 0);
            return true;
        }
        match AXES_MAP.iter().position(|code| *code == event.ev_code) {
            Some(0) => self.left_x = stick(value),
            Some(1) => self.left_y = -stick(value),
            Some(2) => self.left_trigger = trigger(value),
            Some(3) => self.right_x = stick(value),
            Some(4) => self.right_y = -stick(value),
            Some(5) => self.right_trigger = trigger(value),
            Some(hat @ (6 | 7)) => {
                let [negative, positive] = HATS[hat - 6];
                self.set(negative, value < 0);
                self.set(positive, value > 0);
            }
            _ => return false,
        }
        true
    }

    /// How many controls are away from rest: each button and D-pad direction, each trigger, and
    /// each axis of a stick.
    pub fn held_count(&self) -> usize {
        let axes = [self.left_x, self.left_y, self.right_x, self.right_y];
        self.buttons.count_ones() as usize
            + usize::from(self.left_trigger != 0)
            + usize::from(self.right_trigger != 0)
            + axes.iter().filter(|axis| **axis != 0).count()
    }

    fn set(&mut self, flag: u16, on: bool) {
        if on {
            self.buttons |= flag;
        } else {
            self.buttons &= !flag;
        }
    }
}

/// A stick axis, held to a range that negates without overflow.
fn stick(value: i32) -> i16 {
    value.clamp(ABS_MIN_VAL, ABS_MAX_VAL) as i16
}

/// A trigger's travel over evdev's whole axis as XInput's byte.
fn trigger(value: i32) -> u8 {
    let travel = value.clamp(ABS_MIN_VAL, ABS_MAX_VAL) - ABS_MIN_VAL;
    let span = ABS_MAX_VAL - ABS_MIN_VAL;
    ((travel * 255 + span / 2) / span) as u8
}

#[cfg(test)]
mod tests {
    use super::super::mapper::map_event;
    use super::*;

    /// A report after the client's `(control, value, is_button)` changes.
    fn after(changes: &[(u32, f64, bool)]) -> Report {
        let mut report = Report::default();
        for &(control, value, is_button) in changes {
            let event = map_event(control, value, is_button).expect("a control of the pad");
            assert!(report.apply(&event));
        }
        report
    }

    #[test]
    fn a_stick_pushed_up_reads_as_up() {
        let up = after(&[(1, -1.0, false), (3, -1.0, false)]);
        assert_eq!((up.left_y, up.right_y), (32767, 32767));
        let down = after(&[(1, 1.0, false), (3, 1.0, false)]);
        assert_eq!((down.left_y, down.right_y), (-32767, -32767));
        let sideways = after(&[(0, -1.0, false), (2, 1.0, false)]);
        assert_eq!((sideways.left_x, sideways.right_x), (-32767, 32767));
        assert_eq!(
            (sideways.left_y, sideways.right_y),
            (0, 0),
            "the other axis rests"
        );
    }

    #[test]
    fn a_trigger_spans_its_whole_byte() {
        for (pull, expected) in [(0.0, 0), (0.25, 64), (0.5, 128), (0.75, 191), (1.0, 255)] {
            let report = after(&[(6, pull, true), (7, pull, true)]);
            assert_eq!(report.left_trigger, expected, "pulled {pull}");
            assert_eq!(report.right_trigger, expected, "pulled {pull}");
        }
        let mut last = 0;
        for step in 0..=1000 {
            let now = after(&[(6, f64::from(step) / 1000.0, true)]).left_trigger;
            assert!(
                now >= last && now - last <= 1,
                "step {step}: {last} to {now}"
            );
            last = now;
        }
    }

    #[test]
    fn the_dpad_is_four_buttons() {
        for (control, flag) in [(12, 0x0001), (13, 0x0002), (14, 0x0004), (15, 0x0008)] {
            assert_eq!(after(&[(control, 1.0, true)]).buttons, flag);
            assert_eq!(
                after(&[(control, 1.0, true), (control, 0.0, true)]),
                Report::default()
            );
        }
        assert_eq!(after(&[(12, 1.0, true), (15, 1.0, true)]).buttons, 0x0009);
    }

    #[test]
    fn every_button_has_a_flag_of_its_own() {
        let mut seen = 0u16;
        for control in [0, 1, 2, 3, 4, 5, 8, 9, 10, 11, 16] {
            let flag = after(&[(control, 1.0, true)]).buttons;
            assert_eq!((flag.count_ones(), seen & flag), (1, 0), "button {control}");
            seen |= flag;
        }
    }

    #[test]
    fn every_control_away_from_rest_is_held() {
        let buttons = (0..=16).map(|control| (control, true));
        let axes = (0..4).map(|control| (control, false));
        for (control, is_button) in buttons.chain(axes) {
            let held = after(&[(control, 1.0, is_button)]);
            assert_eq!(held.held_count(), 1, "control {control}, {is_button}");
            let released = after(&[(control, 1.0, is_button), (control, 0.0, is_button)]);
            assert_eq!(released.held_count(), 0, "control {control}, {is_button}");
        }
    }

    #[test]
    fn a_value_past_the_range_stays_at_its_end() {
        for value in [-1e9, 1e9] {
            let report = after(&[(0, value, false), (1, value, false), (6, value, true)]);
            assert_eq!(i32::from(report.left_x), 32767 * value.signum() as i32);
            assert_eq!(i32::from(report.left_y), -32767 * value.signum() as i32);
            assert_eq!(report.left_trigger, if value > 0.0 { 255 } else { 0 });
        }
    }
}
