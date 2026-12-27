/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A pen on a display's picture, as what the server is told of it (`pn`), where the session has a
//! tablet (`pen` of `DISPLAY_CONFIG_UPDATE`).
//!
//! What a pen presses, with its tip, its eraser, or a button of its barrel, belongs to what it
//! pressed it on until it has let go of everything: a stroke begun on the picture stays the
//! session's wherever it goes, and one begun on the client's interface never reaches the session.
//! A pen that only hovers is the session's where it is over the picture, and out of the tablet's
//! range elsewhere.
//!
//! While the tip is down, positions go out as they come, but no two within [`SPACING`] of the pen's
//! own clock, so a stroke keeps its shape where a busy program reads many at once and the queue to
//! the server stays short. Of a pen that hovers the newest position alone counts.
//!
//! A stroke that ends otherwise than by the pen ([`Pen::cancel`]: the window lost the focus, or the
//! server its tablet) lifts in the session, and the rest of it is nobody's: a pen that is still down
//! would otherwise begin another where nobody meant one.

use super::encoder::{PenSampleInput, pen_sample};
use super::fingers::Pixel;

/// The least time between two positions of a stroke, in milliseconds, as the page spaces motion.
const SPACING: u32 = 2;

/// What a pen reports beside where it is.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Nib {
    /// How hard it is pressed, from 0 to 1.
    pub pressure: f32,
    /// How far it leans to the right and toward its user, in degrees.
    pub tilt: (f32, f32),
    /// How far it is turned about itself, in degrees.
    pub twist: f32,
    /// Whether its tip, or its eraser, is down.
    pub contact: bool,
    /// Whether it is the eraser's end.
    pub eraser: bool,
    /// The buttons of its barrel: 1 the one that is the right button, 2 the other.
    pub barrel: u8,
}

impl Nib {
    /// Whether it holds anything.
    const fn presses(&self) -> bool {
        self.contact || self.barrel != 0
    }

    /// Whether another begins or ends something this one does not.
    const fn turns_to(&self, other: &Self) -> bool {
        self.contact != other.contact || self.barrel != other.barrel || self.eraser != other.eraser
    }
}

/// Whose the pen is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Whose {
    /// It is out of range.
    #[default]
    Nobody,
    Session,
    Interface,
    /// Its stroke ended before it lifted.
    Spent,
}

/// The pen on the pictures. There is one, as every system has one pointer that a pen moves.
#[derive(Debug, Default)]
pub struct Pen {
    whose: Whose,
    /// Whether it pressed anything as last heard.
    pressed: bool,
    /// What the session was last told while the pen is in its range.
    said: Option<(Pixel, Nib)>,
    /// What it is told next, unless something newer comes first.
    held: Option<(Pixel, Nib)>,
    /// When the last position of a stroke was told, by the pen's clock.
    at: u32,
}

impl Pen {
    /// Whether the pen is in the range of the session's tablet.
    #[must_use]
    pub const fn near(&self) -> bool {
        self.said.is_some()
    }

    /// Whether a stroke, or a button of the barrel, is held in the session.
    #[must_use]
    pub const fn drags(&self) -> bool {
        matches!(self.whose, Whose::Session) && self.pressed
    }

    /// Hear of the pen: at `ms` of its clock it is over `pixel` with `nib`, or out of range without
    /// one. `covered` says that the interface is in between. Adds what the server is told to `out`,
    /// but for what [`Self::flush`] does, and answers whether the pen was the session's, and not the
    /// interface's.
    pub fn take(
        &mut self,
        ms: u32,
        nib: Option<Nib>,
        pixel: Option<Pixel>,
        covered: bool,
        out: &mut Vec<String>,
    ) -> bool {
        let before = self.whose;
        let Some(nib) = nib else {
            self.leave(out);
            (self.whose, self.pressed) = (Whose::Nobody, false);
            return matches!(before, Whose::Session | Whose::Spent);
        };
        self.whose = match before {
            Whose::Spent if nib.presses() => before,
            Whose::Session | Whose::Interface if self.pressed => before,
            _ if covered || pixel.is_none() => Whose::Interface,
            _ => Whose::Session,
        };
        self.pressed = nib.presses();
        if self.whose != Whose::Session {
            self.leave(out);
            return matches!(before, Whose::Spent) || self.whose == Whose::Spent;
        }
        let Some(pixel) = pixel.or_else(|| self.said.map(|(pixel, _)| pixel)) else {
            return true;
        };
        let turns = self.said.is_none_or(|(_, said)| said.turns_to(&nib));
        if turns {
            self.flush(out);
        }
        self.held = Some((pixel, nib));
        if turns || (nib.contact && ms.wrapping_sub(self.at) >= SPACING) {
            self.at = ms;
            self.flush(out);
        }
        true
    }

    /// Say what is held back. Called once all that was heard has been taken.
    pub fn flush(&mut self, out: &mut Vec<String>) {
        if let Some(held) = self.held.take()
            && self.said != Some(held)
        {
            self.said = Some(held);
            out.push(verb(held, false));
        }
    }

    /// End what the pen does in the session, for another reason than the pen.
    pub fn cancel(&mut self, out: &mut Vec<String>) {
        self.leave(out);
        self.whose = match self.whose {
            _ if !self.pressed => Whose::Nobody,
            // It has to hear that the pen lets go of what it holds there.
            Whose::Interface => Whose::Interface,
            _ => Whose::Spent,
        };
    }

    /// Take the pen out of the tablet's range, everything it holds let go of first.
    fn leave(&mut self, out: &mut Vec<String>) {
        self.flush(out);
        let Some((pixel, nib)) = self.said.take() else {
            return;
        };
        let lifted = Nib {
            pressure: 0.0,
            contact: false,
            barrel: 0,
            ..nib
        };
        if nib.presses() {
            out.push(verb((pixel, lifted), false));
        }
        out.push(verb((pixel, lifted), true));
    }
}

fn verb(((x, y), nib): (Pixel, Nib), out_of_range: bool) -> String {
    pen_sample(PenSampleInput {
        x,
        y,
        pressure: nib.pressure,
        tilt_x: nib.tilt.0,
        tilt_y: nib.tilt.1,
        twist: nib.twist,
        contact: nib.contact,
        eraser: nib.eraser,
        out_of_range,
        barrel_buttons: nib.barrel,
        seq: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOVER: Nib = Nib {
        pressure: 0.0,
        tilt: (30.0, -20.0),
        twist: 45.0,
        contact: false,
        eraser: false,
        barrel: 0,
    };

    const fn down(pressure: f32) -> Nib {
        Nib {
            pressure,
            contact: true,
            ..HOVER
        }
    }

    /// A pen, whether the interface is under it, and its clock.
    #[derive(Default)]
    struct Hand {
        pen: Pen,
        covered: bool,
        ms: u32,
    }

    impl Hand {
        /// Hear of the pen at `x`, ten milliseconds on: whose it was, and what was said.
        fn at(&mut self, x: i32, nib: Nib) -> (bool, Vec<String>) {
            self.ms += 10;
            let mut out = Vec::new();
            let covered = self.covered;
            let ours = self
                .pen
                .take(self.ms, Some(nib), Some((x, 5)), covered, &mut out);
            self.pen.flush(&mut out);
            (ours, out)
        }

        fn goes(&mut self) -> (bool, Vec<String>) {
            let mut out = Vec::new();
            let ours = self.pen.take(self.ms, None, None, false, &mut out);
            (ours, out)
        }

        fn canceled(&mut self) -> Vec<String> {
            let mut out = Vec::new();
            self.pen.cancel(&mut out);
            out
        }
    }

    fn said(ours: bool, verbs: &[&str]) -> (bool, Vec<String>) {
        (ours, verbs.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn a_stroke_has_its_pressure_tilt_and_twist() {
        let mut hand = Hand::default();
        let hover = "pn,1,5,0.0000,30.00,-20.00,45.00,0,0";
        assert_eq!(hand.at(1, HOVER), said(true, &[hover]));
        assert_eq!(hand.at(1, HOVER), said(true, &[]), "nothing new");
        assert!(hand.pen.near() && !hand.pen.drags());
        let press = "pn,2,5,0.2500,30.00,-20.00,45.00,1,0";
        assert_eq!(hand.at(2, down(0.25)), said(true, &[press]));
        let harder = "pn,2,5,0.7500,30.00,-20.00,45.00,1,0";
        assert_eq!(hand.at(2, down(0.75)), said(true, &[harder]));
        assert!(hand.pen.drags());
        let lift = "pn,3,5,0.0000,30.00,-20.00,45.00,0,0";
        assert_eq!(hand.at(3, HOVER), said(true, &[lift]));
        let gone = "pn,3,5,0.0000,30.00,-20.00,45.00,4,0";
        assert_eq!(hand.goes(), said(true, &[gone]));
        assert_eq!(hand.goes(), said(false, &[]));
        assert!(!hand.pen.near());
    }

    #[test]
    fn the_eraser_and_the_barrel_are_told_as_they_turn() {
        let mut hand = Hand::default();
        let eraser = Nib {
            eraser: true,
            ..down(1.0)
        };
        let rubs = "pn,1,5,1.0000,30.00,-20.00,45.00,3,0";
        assert_eq!(hand.at(1, eraser), said(true, &[rubs]));
        hand.goes();
        let barrel = Nib { barrel: 1, ..HOVER };
        let pressed = "pn,1,5,0.0000,30.00,-20.00,45.00,0,1";
        assert_eq!(hand.at(1, barrel), said(true, &[pressed]));
        assert!(hand.pen.drags(), "the right button is held");
    }

    #[test]
    fn what_is_pressed_belongs_to_what_it_was_pressed_on() {
        let mut hand = Hand::default();
        hand.at(1, down(0.5));
        hand.covered = true;
        let (ours, over) = hand.at(9, down(0.5));
        assert!(ours && over.len() == 1, "over the interface: {over:?}");
        let (ours, lift) = hand.at(9, HOVER);
        assert!(ours && lift.len() == 1, "it lifts in the session: {lift:?}");
        let gone = "pn,9,5,0.0000,30.00,-20.00,45.00,4,0";
        assert_eq!(hand.at(9, HOVER), said(false, &[gone]));

        assert_eq!(hand.at(9, down(0.5)), said(false, &[]), "the interface's");
        hand.covered = false;
        assert_eq!(hand.at(1, down(0.5)), said(false, &[]), "wherever it goes");
        assert_eq!(hand.at(1, HOVER), said(false, &[]), "until it has lifted");
        assert!(hand.at(1, HOVER).0);
    }

    #[test]
    fn a_canceled_stroke_lifts_and_its_rest_is_nobodys() {
        let mut hand = Hand::default();
        let both = Nib {
            barrel: 1,
            ..down(0.5)
        };
        hand.at(1, both);
        let lifted = "pn,1,5,0.0000,30.00,-20.00,45.00,0,0";
        let gone = "pn,1,5,0.0000,30.00,-20.00,45.00,4,0";
        assert_eq!(hand.canceled(), [lifted, gone]);
        assert!(hand.canceled().is_empty() && !hand.pen.drags());
        assert_eq!(
            hand.at(2, both),
            said(true, &[]),
            "the mouse has it neither"
        );
        assert_eq!(hand.at(3, down(0.5)), said(true, &[]));
        let (ours, over) = hand.at(3, HOVER);
        assert!(ours && over.len() == 1, "it hovers again: {over:?}");

        hand.at(1, down(0.5));
        hand.canceled();
        assert_eq!(hand.goes(), said(true, &[]));
        assert_eq!(hand.at(1, down(0.5)).1.len(), 1, "it came back");

        hand.goes();
        hand.at(1, HOVER);
        assert_eq!(hand.canceled(), [gone], "one that hovers leaves");
        assert_eq!(hand.at(1, down(0.5)).1.len(), 1, "and may press");
    }

    #[test]
    fn what_is_held_in_the_interface_is_let_go_of_there_whatever_is_canceled() {
        let mut hand = Hand {
            covered: true,
            ..Hand::default()
        };
        hand.at(1, down(0.5));
        assert!(hand.canceled().is_empty(), "the session never had it");
        hand.covered = false;
        assert_eq!(hand.at(1, down(0.5)), said(false, &[]));
        assert_eq!(hand.at(1, HOVER), said(false, &[]), "it hears the pen lift");
        assert!(hand.at(1, HOVER).0);
    }

    #[test]
    fn many_at_once_keep_the_strokes_shape_and_the_newest_hover() {
        let mut pen = Pen::default();
        let mut out = Vec::new();
        for ms in 0..10 {
            pen.take(ms, Some(HOVER), Some((ms as i32, 5)), false, &mut out);
        }
        assert_eq!(out.len(), 1, "the first: {out:?}");
        for ms in 10..20 {
            pen.take(ms, Some(down(0.5)), Some((ms as i32, 5)), false, &mut out);
        }
        pen.take(20, Some(HOVER), Some((19, 5)), false, &mut out);
        let at = out.iter().map(|verb| verb.split(',').nth(1));
        let at: Vec<_> = at.map(|x| x.unwrap_or_default()).collect();
        assert_eq!(at, ["0", "9", "10", "12", "14", "16", "18", "19", "19"]);
        let last = out.last().expect("said").clone();
        assert!(last.ends_with(",0,0"), "it ends lifted: {last}");
        pen.flush(&mut out);
        assert_eq!(out.len(), 9);
    }

    #[test]
    fn a_stroke_off_the_picture_stays_where_it_was_last() {
        let mut pen = Pen::default();
        let mut out = Vec::new();
        assert!(!pen.take(0, Some(down(0.5)), None, false, &mut out));
        assert!(pen.take(5, Some(HOVER), Some((7, 5)), false, &mut out) || out.is_empty());
        assert!(pen.take(10, Some(down(0.5)), Some((7, 5)), false, &mut out));
        assert!(pen.take(20, Some(down(0.9)), None, false, &mut out));
        let last = out.last().expect("said");
        assert!(last.starts_with("pn,7,5,0.9"), "{last}");
    }
}
