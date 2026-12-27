/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The wheel, as what the server is told of it.
//!
//! A server says whether it takes a touchpad's travel as such (`finger_scroll` of
//! `DISPLAY_CONFIG_UPDATE`), which one on Wayland or Windows does; to one that does not, an X11
//! session's, the verb means nothing. A mouse's wheel is notches everywhere, and a touchpad's travel
//! is where the server takes nothing finer, what is short of a notch being kept for the next move.

use super::encoder::{
    MOUSE_BUTTON_SCROLL_DOWN, MOUSE_BUTTON_SCROLL_LEFT, MOUSE_BUTTON_SCROLL_RIGHT,
    MOUSE_BUTTON_SCROLL_UP, finger_scroll, finger_scroll_end, mouse_relative,
};

/// The travel that is a notch, in the pixels of the window.
const NOTCH: f32 = 48.0;
/// The most notches in one message.
const NOTCHES: u32 = 10;

/// How the wheel or the touchpad moved, positive to the right and down.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Turn {
    /// A mouse's wheel, in notches or parts of one.
    Notches(f32, f32),
    /// Fingers on a touchpad, in pixels.
    Travel(f32, f32),
    /// The fingers left the touchpad.
    Lift,
}

/// What a wheel has turned short of a notch, across and down.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wheel {
    left: (f32, f32),
}

/// The whole notches of `travel`, which keeps the rest.
pub(super) fn notches(travel: &mut f32, notch: f32) -> i32 {
    let whole = (*travel / notch).trunc();
    *travel -= whole * notch;
    whole as i32
}

/// Turn the wheel `down` and `right` by whole notches where the pointer is, `buttons` being held.
pub(super) fn turn(buttons: u32, down: i32, right: i32, said: &mut Vec<String>) {
    let ways = [
        (down, MOUSE_BUTTON_SCROLL_DOWN, MOUSE_BUTTON_SCROLL_UP),
        (right, MOUSE_BUTTON_SCROLL_RIGHT, MOUSE_BUTTON_SCROLL_LEFT),
    ];
    for (turned, on, back) in ways {
        let button = if turned > 0 { on } else { back };
        let mut left = turned.unsigned_abs();
        while left > 0 {
            let some = left.min(NOTCHES);
            // A side button that is held has the same bit, and only a bit that rises turns.
            if buttons & button != 0 {
                said.push(mouse_relative(0, 0, buttons & !button, some));
            }
            said.push(mouse_relative(0, 0, buttons | button, some));
            said.push(mouse_relative(0, 0, buttons, some));
            left -= some;
        }
    }
}

impl Wheel {
    /// What the server is told of `turned`, `fine` being whether it takes a touchpad's travel.
    pub fn turn(&mut self, turned: Turn, buttons: u32, fine: bool) -> Vec<String> {
        let (right, down) = match turned {
            Turn::Lift if fine => return vec![finger_scroll_end()],
            Turn::Lift => {
                self.left = (0.0, 0.0);
                return Vec::new();
            }
            Turn::Travel(right, down) if fine => return vec![finger_scroll(right, down)],
            Turn::Travel(right, down) => (right / NOTCH, down / NOTCH),
            Turn::Notches(right, down) => (right, down),
        };
        let mut said = Vec::new();
        if !(right.is_finite() && down.is_finite()) {
            return said;
        }
        // A wheel turned the other way begins anew.
        for (left, more) in [(&mut self.left.0, right), (&mut self.left.1, down)] {
            if *left * more < 0.0 {
                *left = 0.0;
            }
            *left += more.clamp(-100.0, 100.0);
        }
        let down = notches(&mut self.left.1, 1.0);
        let right = notches(&mut self.left.0, 1.0);
        turn(buttons, down, right, &mut said);
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTHING: [&str; 0] = [];

    #[test]
    fn the_wheel_turns_while_a_side_button_is_held() {
        let mut wheel = Wheel::default();
        assert_eq!(
            wheel.turn(Turn::Notches(0.0, 1.0), MOUSE_BUTTON_SCROLL_DOWN, true),
            ["m2,0,0,0,1", "m2,0,0,8,1", "m2,0,0,8,1"]
        );
        assert_eq!(
            wheel.turn(Turn::Notches(0.0, -1.0), MOUSE_BUTTON_SCROLL_DOWN, true),
            ["m2,0,0,24,1", "m2,0,0,8,1"]
        );
    }

    #[test]
    fn a_mouses_wheel_is_notches_whatever_the_server_takes() {
        for fine in [true, false] {
            let mut wheel = Wheel::default();
            assert_eq!(
                wheel.turn(Turn::Notches(0.0, 1.0), 0, fine),
                ["m2,0,0,8,1", "m2,0,0,0,1"]
            );
            assert_eq!(
                wheel.turn(Turn::Notches(-2.0, -1.0), 1, fine),
                ["m2,0,0,17,1", "m2,0,0,1,1", "m2,0,0,65,2", "m2,0,0,1,2"],
                "up and to the left, in the middle of a drag"
            );
            let turned = wheel.turn(Turn::Notches(0.0, 1e9), 0, fine);
            assert_eq!(turned.len(), 20, "bounded: {turned:?}");
            assert_eq!(wheel.turn(Turn::Notches(f32::NAN, 1.0), 0, fine), NOTHING);
        }
    }

    #[test]
    fn a_touchpads_travel_is_notches_where_the_server_takes_nothing_finer() {
        let mut wheel = Wheel::default();
        assert_eq!(
            wheel.turn(Turn::Travel(0.0, 12.5), 0, true),
            ["sf,0.00,12.50"]
        );
        assert_eq!(wheel.turn(Turn::Lift, 0, true), ["sfe"]);

        assert_eq!(wheel.turn(Turn::Travel(0.0, 30.0), 0, false), NOTHING);
        assert_eq!(
            wheel.turn(Turn::Travel(0.0, 30.0), 0, false),
            ["m2,0,0,8,1", "m2,0,0,0,1"]
        );
        assert_eq!(wheel.turn(Turn::Travel(0.0, -40.0), 0, false), NOTHING);
        assert_eq!(
            wheel.turn(Turn::Travel(0.0, -10.0), 0, false),
            ["m2,0,0,16,1", "m2,0,0,0,1"]
        );
        wheel.turn(Turn::Travel(0.0, 40.0), 0, false);
        assert_eq!(wheel.turn(Turn::Lift, 0, false), NOTHING);
        assert_eq!(wheel.turn(Turn::Travel(0.0, 40.0), 0, false), NOTHING);
    }
}
