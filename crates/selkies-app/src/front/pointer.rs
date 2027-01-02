/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's pointer while the glass is a trackpad, drawn here as the page draws it.
//!
//! The finger is not where the pointer is, and a phone shows none of its own. The server echoes
//! where the pointer is and the number of the last message that includes
//! (`pointer,<display>,<x>,<y>,<scale>,<number>`); what was sent after that is added here, and held
//! inside the display after each step as the session holds it. So the pointer goes with the finger,
//! however long the way to the server is. A server that echoes nothing draws it into the picture.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use selkies_client_core::monitors::ViewportRect;

use super::{FrontController, PRIMARY_DISPLAY_ID, RemoteCursorUpdate};

/// How long the first echo has to come.
const WAITS: Duration = Duration::from_secs(2);
/// The most steps kept past an echo; older ones count as part of it.
const MOST: usize = 256;

/// The session's cursor, in straight RGBA.
#[derive(Debug, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    /// The pixel of it that points.
    pub hot: (u32, u32),
    pub pixels: Vec<u8>,
}

/// Who draws the pointer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Drawn {
    /// The system, where the mouse is.
    #[default]
    There,
    /// The server was asked for its echo.
    Asked(Instant),
    /// This program.
    Here {
        at: (f64, f64),
        /// The pixels that a step of one moves it.
        scale: f64,
        number: u64,
    },
    /// Nobody, as it is on another display.
    Away,
    /// The server, into the picture.
    ByServer,
}

/// A step sent past the last echo.
#[derive(Clone, Copy, Debug)]
struct Step {
    number: u64,
    by: (f64, f64),
}

/// The pointer.
#[derive(Debug, Default)]
pub struct Pointer {
    drawn: Drawn,
    /// The number of the last message, which only grows.
    number: u64,
    steps: VecDeque<Step>,
    image: Option<Arc<CursorImage>>,
}

impl Pointer {
    /// Numbers `verb`, and keeps the step it is.
    fn number(&mut self, verb: &str, last: (f64, f64)) -> String {
        self.number += 1;
        let mut fields = verb
            .split(',')
            .skip(1)
            .map(|field| field.parse::<f64>().ok());
        let by = (fields.next().flatten(), fields.next().flatten());
        if let (Some(x), Some(y)) = by
            && (x, y) != (0.0, 0.0)
            && self.drawn != Drawn::ByServer
        {
            self.steps.push_back(Step {
                number: self.number,
                by: (x, y),
            });
            if self.steps.len() > MOST
                && let Some(first) = self.steps.pop_front()
                && let Drawn::Here { at, scale, .. } = &mut self.drawn
            {
                *at = step(*at, first.by, *scale, last);
            }
        }
        format!("{verb},{}", self.number)
    }

    /// Where it is, in pixels of a display whose last pixel is `last`.
    fn at(&self, last: (f64, f64)) -> Option<(f64, f64)> {
        let Drawn::Here { at, scale, .. } = self.drawn else {
            return None;
        };
        let steps = self.steps.iter();
        Some(steps.fold(at, |at, one| step(at, one.by, scale, last)))
    }
}

fn step(at: (f64, f64), by: (f64, f64), scale: f64, last: (f64, f64)) -> (f64, f64) {
    (
        (at.0 + by.0 * scale).clamp(0.0, last.0.max(0.0)),
        (at.1 + by.1 * scale).clamp(0.0, last.1.max(0.0)),
    )
}

impl FrontController {
    /// The glass is a trackpad from now on, or no longer; asked anew on each connection.
    pub(super) fn point_here(&mut self, on: bool) {
        let before = std::mem::take(&mut self.pointer.drawn);
        self.pointer.steps.clear();
        self.send_control(format!("_pointer_echo,{}", u8::from(on)));
        if on {
            self.pointer.drawn = Drawn::Asked(Instant::now());
        } else if before == Drawn::ByServer {
            self.send_control("SET_NATIVE_CURSOR_RENDERING,0".to_owned());
        }
    }

    /// Has the server draw the pointer where no echo came by `now`.
    pub(super) fn tend_pointer(&mut self, now: Instant) {
        if let Drawn::Asked(since) = self.pointer.drawn
            && now.duration_since(since) >= WAITS
        {
            self.point_there();
        }
    }

    fn point_there(&mut self) {
        self.pointer.drawn = Drawn::ByServer;
        self.pointer.steps.clear();
        self.send_control("SET_NATIVE_CURSOR_RENDERING,1".to_owned());
    }

    /// Has the server draw the pointer for somebody else who sees this stream, or no more. It goes on
    /// where it is drawn for this window.
    pub(super) fn draw_pointer_for_others(&self, on: bool) {
        if self.pointer.drawn != Drawn::ByServer {
            self.send_control(format!("SET_NATIVE_CURSOR_RENDERING,{}", u8::from(on)));
        }
    }

    /// Takes the server's echo; whether the pointer is to be drawn anew.
    pub(super) fn hear_pointer(&mut self, echo: &str) -> bool {
        if self.pointer.drawn == Drawn::There {
            return false;
        }
        if echo == "none" {
            if self.pointer.drawn != Drawn::ByServer {
                self.point_there();
            }
            return true;
        }
        let mut fields = echo.split(',');
        let display = fields.next().unwrap_or_default();
        let mut number = || fields.next()?.parse::<f64>().ok().filter(|n| n.is_finite());
        let (Some(x), Some(y), Some(scale), Some(last)) = (number(), number(), number(), number())
        else {
            return false;
        };
        if self.pointer.drawn == Drawn::ByServer {
            self.send_control("SET_NATIVE_CURSOR_RENDERING,0".to_owned());
        }
        if display != PRIMARY_DISPLAY_ID {
            self.pointer.drawn = Drawn::Away;
            return true;
        }
        let number = last.max(0.0) as u64;
        self.pointer.steps.retain(|step| step.number > number);
        self.pointer.drawn = Drawn::Here {
            at: (x, y),
            scale: if scale > 0.0 { scale } else { 1.0 },
            number,
        };
        true
    }

    /// Numbers what the trackpad says of the pointer, for the echo to say how much it includes.
    pub(crate) fn number_pointer(&mut self, verb: String) -> String {
        if verb.starts_with("m2,") {
            let last = self.last_pixel();
            self.pointer.number(&verb, last)
        } else {
            verb
        }
    }

    pub(super) fn keep_cursor(&mut self, cursor: &RemoteCursorUpdate) {
        self.pointer.image = match cursor {
            RemoteCursorUpdate::Custom {
                width,
                height,
                hot_x,
                hot_y,
                rgba,
                ..
            } => Some(Arc::new(CursorImage {
                width: u32::from(*width),
                height: u32::from(*height),
                hot: (u32::from(*hot_x), u32::from(*hot_y)),
                pixels: rgba.clone(),
            })),
            RemoteCursorUpdate::Hidden | RemoteCursorUpdate::Default => None,
        };
    }

    /// The size of the picture, which is the display's.
    fn picture_size(&self) -> (u32, u32) {
        let shown = self.newest_picture();
        shown.map_or((0, 0), |frame| (frame.width, frame.height))
    }

    fn last_pixel(&self) -> (f64, f64) {
        let (width, height) = self.picture_size();
        (f64::from(width) - 1.0, f64::from(height) - 1.0)
    }

    /// The pointer's picture and where it is on the window, in points; `None` where this program
    /// draws none, and while the interface is open over it.
    #[must_use]
    pub fn pointer_drawn(&self) -> Option<(Arc<CursorImage>, [f32; 4])> {
        let image = self.pointer.image.as_ref()?;
        let at = self.pointer.at(self.last_pixel())?;
        if self.ui.state.dashboard_open {
            return None;
        }
        let (width, height) = self.picture_size();
        let metrics = &self.ui.metrics;
        let shown =
            ViewportRect::fit_aspect(metrics.width as f32, metrics.height as f32, width, height);
        let scale = shown.width / (width as f32).max(1.0);
        let left = at.0 as f32 - image.hot.0 as f32;
        let top = at.1 as f32 - image.hot.1 as f32;
        let place = [
            left.mul_add(scale, shown.origin_x),
            top.mul_add(scale, shown.origin_y),
            image.width as f32 * scale,
            image.height as f32 * scale,
        ];
        Some((Arc::clone(image), place))
    }
}

/// Draws `image` over `pixels` of a window `width` wide, at `place` in its pixels, where no graphics
/// card does.
pub fn draw_over(pixels: &mut [u32], width: usize, image: &CursorImage, place: [f32; 4]) {
    let [left, top, across, down] = place.map(f32::round);
    if width == 0 || across < 1.0 || down < 1.0 {
        return;
    }
    for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
        let from = (y as f32 - top) / down;
        if !(0.0..1.0).contains(&from) {
            continue;
        }
        let from_row = (from * image.height as f32) as usize * image.width as usize;
        for (x, pixel) in row.iter_mut().enumerate() {
            let from = (x as f32 - left) / across;
            if !(0.0..1.0).contains(&from) {
                continue;
            }
            let from = 4 * (from_row + (from * image.width as f32) as usize);
            let Some(&[red, green, blue, alpha]) = image
                .pixels
                .get(from..from + 4)
                .and_then(|rgba| rgba.first_chunk::<4>())
            else {
                continue;
            };
            let [_, under_red, under_green, under_blue] = pixel.to_be_bytes();
            let mix = |over: u8, under: u8| {
                let (over, under, alpha) = (u32::from(over), u32::from(under), u32::from(alpha));
                ((over * alpha + under * (255 - alpha) + 127) / 255) as u8
            };
            *pixel = u32::from_be_bytes([
                0,
                mix(red, under_red),
                mix(green, under_green),
                mix(blue, under_blue),
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAST: (f64, f64) = (99.0, 49.0);

    fn echoed(pointer: &mut Pointer, at: (f64, f64), scale: f64, number: u64) {
        pointer.steps.retain(|step| step.number > number);
        pointer.drawn = Drawn::Here { at, scale, number };
    }

    #[test]
    fn the_pointer_goes_ahead_of_its_echo_and_agrees_with_it() {
        let mut pointer = Pointer::default();
        assert_eq!(pointer.number("m2,5,0,0,0", LAST), "m2,5,0,0,0,1");
        assert_eq!(pointer.at(LAST), None, "nobody said where it is");
        // The echo has the first step and not the second.
        assert_eq!(pointer.number("m2,3,1,0,0", LAST), "m2,3,1,0,0,2");
        echoed(&mut pointer, (15.0, 10.0), 2.0, 1);
        assert_eq!(pointer.at(LAST), Some((21.0, 12.0)));
        // A click is numbered and moves nothing.
        assert_eq!(pointer.number("m2,0,0,1,0", LAST), "m2,0,0,1,0,3");
        assert_eq!(pointer.at(LAST), Some((21.0, 12.0)));
        echoed(&mut pointer, (21.0, 12.0), 2.0, 3);
        assert_eq!(pointer.at(LAST), Some((21.0, 12.0)));
    }

    #[test]
    fn the_pointer_is_held_at_the_edge_after_each_step() {
        let mut pointer = Pointer::default();
        echoed(&mut pointer, (90.0, 10.0), 1.0, 0);
        pointer.number("m2,50,0,0,0", LAST);
        pointer.number("m2,-9,0,0,0", LAST);
        assert_eq!(pointer.at(LAST), Some((90.0, 10.0)));
        // Steps without an end are folded into where it was.
        for _ in 0..2 * MOST {
            pointer.number("m2,-1,0,0,0", LAST);
            pointer.number("m2,1,0,0,0", LAST);
        }
        assert_eq!(pointer.steps.len(), MOST);
        assert_eq!(pointer.at(LAST), Some((90.0, 10.0)));
    }

    #[test]
    fn a_cursor_is_mixed_with_what_is_under_it() {
        let image = CursorImage {
            width: 2,
            height: 1,
            hot: (0, 0),
            pixels: vec![255, 0, 0, 255, 0, 255, 0, 0],
        };
        let mut pixels = vec![0x0000_00ff; 8];
        draw_over(&mut pixels, 4, &image, [1.0, 1.0, 2.0, 1.0]);
        assert_eq!(pixels[5], 0x00ff_0000);
        let touched = pixels.iter().filter(|pixel| **pixel != 0xff).count();
        assert_eq!(touched, 1, "one is clear and the rest beside it");
        draw_over(&mut pixels, 4, &image, [-1.0, 1.5, 2.0, 9.0]);
    }
}
