/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The frames a pen's samples become on Windows.
//!
//! Windows takes a pen as a stream of whole states, each saying what changed since the last: a pen
//! comes into range hovering, goes down, moves, comes up, and leaves. A browser's sample says only
//! how the pen is, so [`Stroke`] keeps how it was and gives the frames between. Turning a pen over
//! to its eraser takes it out of range and back, as the other end of a real one coming near does.
//! Nothing here calls Windows, so it is tested on every platform.

use pixelflux::PenSample;

/// Windows' pointer flags.
pub mod pointer {
    pub const NEW: u32 = 0x0000_0001;
    pub const INRANGE: u32 = 0x0000_0002;
    pub const INCONTACT: u32 = 0x0000_0004;
    pub const FIRSTBUTTON: u32 = 0x0000_0010;
    pub const SECONDBUTTON: u32 = 0x0000_0020;
    pub const DOWN: u32 = 0x0001_0000;
    pub const UPDATE: u32 = 0x0002_0000;
    pub const UP: u32 = 0x0004_0000;
}

/// Windows' pen flags.
pub mod pen {
    pub const BARREL: u32 = 0x1;
    pub const INVERTED: u32 = 0x2;
    pub const ERASER: u32 = 0x4;
}

/// The largest pressure Windows knows.
const PRESSURE_MAX: f64 = 1024.0;

/// One state of the pen as Windows takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub pointer_flags: u32,
    pub pen_flags: u32,
    /// The desktop's pixel the tip is over.
    pub at: (i32, i32),
    /// 0 to 1024.
    pub pressure: u32,
    /// Degrees clockwise about the pen's axis, 0 to 359.
    pub rotation: u32,
    /// Degrees from the vertical to the right and toward the user, -90 to 90.
    pub tilt: (i32, i32),
}

/// The pen as Windows last had it.
#[derive(Default)]
pub struct Stroke {
    near: Option<Near>,
}

/// A pen in range.
struct Near {
    eraser: bool,
    contact: bool,
    /// The barrel button was down as the pen touched, which makes the whole contact its.
    second: bool,
    /// The last frame, which says how the pen is until the next.
    last: Frame,
}

impl Stroke {
    /// Whether a pen is in range, whose state Windows forgets unless it hears of it.
    pub fn in_range(&self) -> bool {
        self.near.is_some()
    }

    /// The frame that says the pen is still as it was; `None` out of range.
    pub fn still(&self) -> Option<Frame> {
        self.near.as_ref().map(|near| Frame {
            pointer_flags: near.flags(pointer::UPDATE),
            ..near.last
        })
    }

    /// Forget the pen, whose state Windows lost.
    pub fn forget(&mut self) {
        self.near = None;
    }

    /// The frames that take the pen from how it was to how `sample` says it is. `barrel` is the
    /// barrel button Windows knows, the first.
    pub fn frames(&mut self, sample: &PenSample, barrel: bool) -> Vec<Frame> {
        let mut frames = Vec::new();
        if self
            .near
            .as_ref()
            .is_some_and(|near| sample.out || near.eraser != sample.eraser)
        {
            frames.extend(self.leave());
        }
        if sample.out {
            return frames;
        }
        let mut state = state(sample, barrel);
        let hovering = Frame {
            pointer_flags: pointer::INRANGE | pointer::UPDATE,
            pen_flags: state.pen_flags & !pen::ERASER,
            pressure: 0,
            ..state
        };
        let near = self.near.get_or_insert_with(|| {
            let arrival = Frame {
                pointer_flags: hovering.pointer_flags | pointer::NEW,
                ..hovering
            };
            frames.push(arrival);
            Near {
                eraser: sample.eraser,
                contact: false,
                second: false,
                last: hovering,
            }
        });
        let change = match (near.contact, sample.contact) {
            (false, true) => {
                near.second = barrel;
                pointer::DOWN
            }
            (true, false) => pointer::UP,
            _ if frames.is_empty() => pointer::UPDATE,
            // The arrival said it all.
            _ => return frames,
        };
        near.contact = sample.contact;
        state.pointer_flags = near.flags(change);
        near.last = state;
        frames.push(state);
        frames
    }

    /// The frame that takes the pen out of range, lifting it where it touches.
    fn leave(&mut self) -> Option<Frame> {
        let near = self.near.take()?;
        Some(Frame {
            pointer_flags: if near.contact {
                pointer::UP
            } else {
                pointer::UPDATE
            },
            pen_flags: near.last.pen_flags & !pen::ERASER,
            pressure: 0,
            ..near.last
        })
    }
}

impl Near {
    /// The flags of a frame that `change`s the pen, in range and in contact as it now is.
    fn flags(&self, change: u32) -> u32 {
        let contact = match (self.contact, self.second) {
            (false, _) => 0,
            (true, false) => pointer::INCONTACT | pointer::FIRSTBUTTON,
            (true, true) => pointer::INCONTACT | pointer::SECONDBUTTON,
        };
        pointer::INRANGE | contact | change
    }
}

/// How a sample says the pen is. A pen that touches presses by at least the least Windows knows,
/// since one with no pressure at all draws nothing.
fn state(sample: &PenSample, barrel: bool) -> Frame {
    let mut pen_flags = if barrel { pen::BARREL } else { 0 };
    if sample.eraser {
        pen_flags |= pen::INVERTED;
        if sample.contact {
            pen_flags |= pen::ERASER;
        }
    }
    let pressure = (sample.pressure.clamp(0.0, 1.0) * PRESSURE_MAX).round() as u32;
    let degrees = |v: f64| v.clamp(-90.0, 90.0).round() as i32;
    Frame {
        pointer_flags: 0,
        pen_flags,
        at: (sample.x as i32, sample.y as i32),
        pressure: if sample.contact { pressure.max(1) } else { 0 },
        rotation: sample.twist.round().rem_euclid(360.0) as u32,
        tilt: (degrees(sample.tilt.0), degrees(sample.tilt.1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOVER: PenSample = PenSample {
        x: 10.0,
        y: 20.0,
        pressure: 0.0,
        tilt: (30.4, -45.6),
        twist: 90.0,
        contact: false,
        eraser: false,
        barrel: 0,
        out: false,
        pen: 0,
        gone: false,
    };
    const TOUCH: PenSample = PenSample {
        contact: true,
        pressure: 0.5,
        ..HOVER
    };
    const OUT: PenSample = PenSample { out: true, ..HOVER };

    /// The pointer flags of the frames `samples` become, in groups of one sample's.
    fn flags(samples: &[PenSample]) -> Vec<Vec<u32>> {
        let mut stroke = Stroke::default();
        samples
            .iter()
            .map(|sample| {
                let frames = stroke.frames(sample, sample.barrel & 1 != 0);
                frames.iter().map(|frame| frame.pointer_flags).collect()
            })
            .collect()
    }

    const NEAR: u32 = pointer::INRANGE | pointer::UPDATE;
    const ON: u32 = pointer::INRANGE | pointer::INCONTACT | pointer::FIRSTBUTTON;

    #[test]
    fn a_stroke_comes_near_goes_down_moves_lifts_and_leaves() {
        assert_eq!(
            flags(&[HOVER, HOVER, TOUCH, TOUCH, HOVER, OUT, OUT]),
            [
                vec![NEAR | pointer::NEW],
                vec![NEAR],
                vec![ON | pointer::DOWN],
                vec![ON | pointer::UPDATE],
                vec![pointer::INRANGE | pointer::UP],
                vec![pointer::UPDATE],
                vec![],
            ]
        );
    }

    #[test]
    fn a_pen_that_arrives_touching_is_near_first() {
        assert_eq!(
            flags(&[TOUCH, OUT]),
            [
                vec![NEAR | pointer::NEW, ON | pointer::DOWN],
                vec![pointer::UP],
            ]
        );
    }

    #[test]
    fn the_eraser_is_another_end_that_comes_near() {
        let erase = PenSample {
            eraser: true,
            ..TOUCH
        };
        let mut stroke = Stroke::default();
        stroke.frames(&TOUCH, false);
        let frames = stroke.frames(&erase, false);
        let seen: Vec<_> = frames
            .iter()
            .map(|f| (f.pointer_flags, f.pen_flags, f.pressure))
            .collect();
        assert_eq!(
            seen,
            [
                (pointer::UP, 0, 0),
                (NEAR | pointer::NEW, pen::INVERTED, 0),
                (ON | pointer::DOWN, pen::INVERTED | pen::ERASER, 512),
            ]
        );
    }

    #[test]
    fn a_contact_is_the_barrel_buttons_where_it_was_down_first() {
        let barrel = |sample| PenSample {
            barrel: 1,
            ..sample
        };
        let second = pointer::INRANGE | pointer::INCONTACT | pointer::SECONDBUTTON;
        assert_eq!(
            flags(&[barrel(HOVER), barrel(TOUCH), TOUCH])[1..],
            [vec![second | pointer::DOWN], vec![second | pointer::UPDATE]]
        );
        assert_eq!(
            flags(&[HOVER, TOUCH, barrel(TOUCH)])[2],
            [ON | pointer::UPDATE],
            "pressed in mid-stroke it does not change the contact"
        );
        let mut stroke = Stroke::default();
        assert_eq!(stroke.frames(&HOVER, true)[0].pen_flags, pen::BARREL);
    }

    #[test]
    fn the_axes_are_in_windows_units() {
        let frame = |sample: &PenSample| *Stroke::default().frames(sample, false).last().unwrap();
        let touch = frame(&TOUCH);
        assert_eq!((touch.at, touch.pressure), ((10, 20), 512));
        assert_eq!((touch.tilt, touch.rotation), ((30, -46), 90));
        for (pressure, expected) in [(0.0, 1), (0.0001, 1), (1.0, 1024), (7.0, 1024)] {
            assert_eq!(frame(&PenSample { pressure, ..TOUCH }).pressure, expected);
        }
        let hovering = PenSample {
            pressure: 0.3,
            ..HOVER
        };
        assert_eq!(frame(&hovering).pressure, 0);
        for (twist, expected) in [(359.0, 359), (359.7, 0), (-90.0, 270), (720.0, 0)] {
            assert_eq!(frame(&PenSample { twist, ..HOVER }).rotation, expected);
        }
        let steep = PenSample {
            tilt: (400.0, -400.0),
            ..HOVER
        };
        assert_eq!(frame(&steep).tilt, (90, -90));
    }

    #[test]
    fn a_pen_held_still_is_said_again_as_it_was() {
        let mut stroke = Stroke::default();
        assert_eq!(stroke.still(), None);
        stroke.frames(&HOVER, false);
        assert_eq!(stroke.still().unwrap().pointer_flags, NEAR);
        let down = stroke.frames(&TOUCH, false)[0];
        let still = stroke.still().unwrap();
        assert_eq!(still.pointer_flags, ON | pointer::UPDATE);
        assert_eq!(
            Frame {
                pointer_flags: down.pointer_flags,
                ..still
            },
            down
        );
        stroke.frames(&OUT, false);
        assert!(!stroke.in_range() && stroke.still().is_none());
    }
}
