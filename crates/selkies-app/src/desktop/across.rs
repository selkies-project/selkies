/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A drag from one display's window into the next.
//!
//! The system keeps the pointer with the window a button was pressed in, and tells it of positions
//! beyond its edges. The whole drag stays on that window's connection too: the server adds the
//! display's place on the session's desktop to what it is told, so a pixel beyond the display's edge
//! is one of its neighbor's, and press, movement, and release keep their order.
//!
//! Where windows have places on the screen the pointer is on the window it is seen on, and while it is
//! over none of them it waits at the edge of the display it came from. A Wayland desktop tells no
//! places. There the displays join as the server has laid them out, and the way beyond the edge is
//! measured in the neighbor's own scale.

use selkies_client_core::monitors::{Place, ViewportRect};

/// A window and the display it shows, everything of windows in the one unit the system places them in.
#[derive(Clone, Copy, Debug)]
pub(super) struct Pane {
    /// The top left corner of its inside on the screen, where the system says.
    pub at: Option<(f64, f64)>,
    pub size: (f64, f64),
    /// The size of the display's stream, which is fitted into the window.
    pub stream: (u32, u32),
    /// Where the display is on the session's desktop.
    pub place: Place,
}

/// A point or a size.
type Two = (f64, f64);

impl Pane {
    /// Where in the window the picture is, and its size.
    fn picture(&self) -> (Two, Two) {
        let (width, height) = (self.size.0 as f32, self.size.1 as f32);
        let on = ViewportRect::fit_aspect(width, height, self.stream.0, self.stream.1);
        (
            (f64::from(on.origin_x), f64::from(on.origin_y)),
            (f64::from(on.width).max(1.0), f64::from(on.height).max(1.0)),
        )
    }

    /// The desktop's pixels in one unit of the window.
    fn scale(&self) -> Two {
        let (_, (width, height)) = self.picture();
        (
            f64::from(self.place.w) / width,
            f64::from(self.place.h) / height,
        )
    }

    /// The nearest of the display's pixels to a point of the desktop.
    fn nearest(&self, (x, y): Two) -> Two {
        let Place {
            x: left,
            y: top,
            w,
            h,
        } = self.place;
        let (left, top) = (f64::from(left), f64::from(top));
        (
            x.floor().clamp(left, left + f64::from(w - 1)),
            y.floor().clamp(top, top + f64::from(h - 1)),
        )
    }
}

fn within((x, y): Two, (left, top): Two, (width, height): Two) -> bool {
    x >= left && x < left + width && y >= top && y < top + height
}

fn far(a: Two, b: Two) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// Where a drag that began in `own` is, once it left its window for `others`: a pixel of `own`'s
/// stream, beyond its edges. `None` while it is on `own`, or over none of them.
pub(super) fn across(own: &Pane, others: &[Pane], at: Two) -> Option<(i32, i32)> {
    if !(at.0.is_finite() && at.1.is_finite()) || within(at, (0.0, 0.0), own.size) {
        return None;
    }
    let on = if let Some(place) = own.at {
        let at = (place.0 + at.0, place.1 + at.1);
        others.iter().find_map(|other| {
            let place = other.at?;
            let at = (at.0 - place.0, at.1 - place.1);
            within(at, (0.0, 0.0), other.size).then(|| {
                let (left, _) = other.picture();
                let scale = other.scale();
                other.nearest((
                    f64::from(other.place.x) + (at.0 - left.0) * scale.0,
                    f64::from(other.place.y) + (at.1 - left.1) * scale.1,
                ))
            })
        })?
    } else {
        beyond(own, others, at)?
    };
    // The server turns the stream's pixels into the desktop's before it adds the display's place.
    let part = |on: f64, place: i32, size: i32, stream: u32| {
        ((on - f64::from(place)) * f64::from(stream) / f64::from(size)).round() as i32
    };
    Some((
        part(on.0, own.place.x, own.place.w, own.stream.0),
        part(on.1, own.place.y, own.place.h, own.stream.1),
    ))
}

/// The desktop's point a way beyond `own`'s picture leads to, by the layout alone.
fn beyond(own: &Pane, others: &[Pane], at: Two) -> Option<Two> {
    let (corner, size) = own.picture();
    let scale = own.scale();
    let place = (f64::from(own.place.x), f64::from(own.place.y));
    let way = (at.0 - corner.0, at.1 - corner.1);
    let straight = (place.0 + way.0 * scale.0, place.1 + way.1 * scale.1);
    let away = |pane: &&Pane| far(straight, pane.nearest(straight));
    let next = others.iter().min_by(|a, b| away(a).total_cmp(&away(b)))?;
    let theirs = next.scale();
    let along = |way: f64, size: f64, place: f64, own: f64, theirs: f64| {
        let inside = way.clamp(0.0, size);
        place + inside * own + (way - inside) * theirs
    };
    let to = (
        along(way.0, size.0, place.0, scale.0, theirs.0),
        along(way.1, size.1, place.1, scale.1, theirs.1),
    );
    let on = others.iter().chain([own]).map(|pane| pane.nearest(to));
    on.min_by(|a, b| far(to, *a).total_cmp(&far(to, *b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(at: Option<Two>, size: Two, place: (i32, i32, i32, i32)) -> Pane {
        let (x, y, w, h) = place;
        Pane {
            at,
            size,
            stream: (w as u32, h as u32),
            place: Place { x, y, w, h },
        }
    }

    #[test]
    fn a_drag_goes_on_in_the_window_the_pointer_is_seen_on() {
        // The second is below the first on this screen, though the server has it on the right, and
        // shows its display at half the size.
        let first = pane(Some((100.0, 100.0)), (800.0, 600.0), (0, 0, 800, 600));
        let second = pane(Some((200.0, 750.0)), (320.0, 240.0), (800, 0, 640, 480));
        let others = [second];
        assert_eq!(across(&first, &others, (799.0, 599.0)), None);
        assert_eq!(across(&first, &others, (400.0, 610.0)), None, "in between");
        assert_eq!(across(&first, &others, (100.0, 650.0)), Some((800, 0)));
        assert_eq!(across(&first, &others, (110.0, 660.0)), Some((820, 20)));
        assert_eq!(across(&first, &others, (419.5, 889.5)), Some((1439, 479)));
        assert_eq!(across(&first, &others, (420.0, 700.0)), None, "beside it");
        // And back: the first is left of the second's display.
        assert_eq!(across(&second, &[first], (0.0, -100.0)), Some((-700, 550)));
        assert_eq!(across(&first, &others, (f64::NAN, 0.0)), None);
    }

    #[test]
    fn bars_beside_a_picture_are_its_edge() {
        let first = pane(Some((0.0, 0.0)), (800.0, 600.0), (0, 0, 800, 600));
        let second = pane(Some((800.0, 0.0)), (640.0, 680.0), (800, 0, 640, 480));
        assert_eq!(across(&first, &[second], (810.0, 5.0)), Some((810, 0)));
        assert_eq!(across(&first, &[second], (810.0, 100.0)), Some((810, 0)));
        assert_eq!(across(&first, &[second], (810.0, 110.0)), Some((810, 10)));
    }

    #[test]
    fn without_places_the_displays_join_as_the_server_has_them() {
        let first = pane(None, (800.0, 600.0), (0, 0, 800, 600));
        // At half the size, so a point is two pixels there.
        let second = pane(None, (320.0, 240.0), (800, 0, 640, 480));
        let others = [second];
        assert_eq!(across(&first, &others, (800.0, 100.0)), Some((800, 100)));
        assert_eq!(across(&first, &others, (850.0, 100.0)), Some((900, 100)));
        assert_eq!(across(&first, &others, (5000.0, 100.0)), Some((1439, 100)));
        // The second display ends above the first one's lower edge.
        assert_eq!(across(&first, &others, (810.0, 590.0)), Some((799, 590)));
        assert_eq!(across(&first, &others, (400.0, 700.0)), Some((400, 599)));
        assert_eq!(across(&second, &[first], (-10.0, 10.0)), Some((-10, 20)));
        assert_eq!(across(&first, &[], (900.0, 100.0)), None);
    }

    #[test]
    fn a_stream_of_another_size_than_its_display_is_told_in_its_own_pixels() {
        let mut first = pane(Some((0.0, 0.0)), (800.0, 600.0), (0, 0, 1600, 1200));
        first.stream = (800, 600);
        let second = pane(Some((800.0, 0.0)), (640.0, 480.0), (1600, 0, 640, 480));
        assert_eq!(across(&first, &[second], (820.0, 40.0)), Some((810, 20)));
    }
}
