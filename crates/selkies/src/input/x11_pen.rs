/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A browser's pen on the X server's pen and eraser devices.
//!
//! The images' Xvfb has the two (`xvfb-tablet.patch`), named as `X11Link` looks them up, with the
//! axes a Wacom tablet's driver and Xwayland give theirs. A server without them has no tablet to
//! give a pen. X has one pointer, which every device moves, so there is one pen at a time: where
//! several browsers bring one, the pen that touches keeps the tablet until it lifts, the others'
//! samples dropped meanwhile.

use pixelflux::PenSample;

use super::x11_link::XLink;

/// The tablet's axes: x, y, pressure, tilt x, tilt y, and the wheel, which carries the twist.
pub type PenAxes = [i32; 6];

/// The largest value of the x and y axes, which span the screen.
const POSITION_MAX: i64 = 262_143;
/// The largest value of the pressure axis.
const PRESSURE_MAX: f64 = 65_535.0;
/// The tip, or the eraser's end, is the left button to an application that knows no tablet.
const TIP: u8 = 1;
/// The X buttons of the barrel's: the first is the right button, as a pen's is in a browser.
const BARREL: [(u8, u8); 2] = [(1, 3), (2, 2)];

/// What a pen device reports beside its axes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PenEvent {
    ProximityIn,
    ProximityOut,
    Motion,
    Button(u8, bool),
}

/// The pen in range.
struct Near {
    pen: u64,
    eraser: bool,
    contact: bool,
    barrel: u8,
    axes: PenAxes,
}

/// The tablet's state: which pen is in range, and what it holds down.
#[derive(Default)]
pub struct XPen {
    near: Option<Near>,
}

impl XPen {
    /// Report one sample, its position in root coordinates, and flush it.
    pub fn sample(&mut self, link: &dyn XLink, s: &PenSample) {
        if let Some(near) = &self.near {
            if near.pen != s.pen && (s.out || near.contact || near.barrel != 0) {
                return;
            }
            if s.out || near.pen != s.pen || near.eraser != s.eraser {
                self.leave(link);
            }
        }
        if s.out {
            return;
        }
        let Some(size) = link.root_size() else {
            return;
        };
        let axes = axes(s, size);
        let mut near = self.near.take().unwrap_or_else(|| {
            link.fake_pen(s.eraser, PenEvent::ProximityIn, axes);
            Near {
                pen: s.pen,
                eraser: s.eraser,
                contact: false,
                barrel: 0,
                axes,
            }
        });
        near.axes = axes;
        link.fake_pen(near.eraser, PenEvent::Motion, axes);
        near.buttons(link, s.contact, s.barrel);
        self.near = Some(near);
        link.flush();
    }

    /// Take the pen in range out of it, releasing what it holds.
    fn leave(&mut self, link: &dyn XLink) {
        if let Some(mut near) = self.near.take() {
            near.axes[2] = 0;
            near.buttons(link, false, 0);
            link.fake_pen(near.eraser, PenEvent::ProximityOut, near.axes);
            link.flush();
        }
    }
}

impl Near {
    /// Press and release what `contact` and `barrel` changed.
    fn buttons(&mut self, link: &dyn XLink, contact: bool, barrel: u8) {
        if contact != self.contact {
            link.fake_pen(self.eraser, PenEvent::Button(TIP, contact), self.axes);
        }
        for (bit, button) in BARREL {
            if (barrel ^ self.barrel) & bit != 0 {
                let event = PenEvent::Button(button, barrel & bit != 0);
                link.fake_pen(self.eraser, event, self.axes);
            }
        }
        (self.contact, self.barrel) = (contact, barrel);
    }
}

/// A sample's axes on a screen of `size`: a pixel is the first position the server maps back to
/// it, the tilt is in degrees, and the wheel counts fifths of a degree from the twist a quarter
/// turn on, as Xwayland and the Wacom driver report an art pen's.
fn axes(s: &PenSample, (width, height): (u16, u16)) -> PenAxes {
    let position = |v: f64, size: u16| {
        let size = i64::from(size.max(1));
        let v = (v as i64).clamp(0, size - 1);
        ((v * (POSITION_MAX + 1) + size - 1) / size) as i32
    };
    let twist = (s.twist + 90.0 + 180.0).rem_euclid(360.0) - 180.0;
    [
        position(s.x, width),
        position(s.y, height),
        (s.pressure * PRESSURE_MAX).round() as i32,
        s.tilt.0.round() as i32,
        s.tilt.1.round() as i32,
        (twist * 5.0).round() as i32,
    ]
}
