/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! How far the mouse went on an X server, read over a connection of its own.
//!
//! To the client that holds the pointer a server gives every raw motion twice, and the window's
//! connection holds it while the pointer is locked. Any other client gets each of them once.

use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use winit::window::Window;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{ConnectionExt, EventMask, Fp3232, XIEventMask};
use x11rb::rust_connection::RustConnection;

/// All master devices: each hands on what the mice that are its own do.
const MASTERS: u16 = 1;

/// The mouse's motion, from the time this is made.
#[derive(Debug)]
pub(crate) struct Motion(RustConnection);

/// Why the motion cannot be read.
#[derive(Debug, thiserror::Error)]
enum MotionError {
    #[error("no connection: {0}")]
    Connect(#[from] ConnectError),
    #[error("lost the connection: {0}")]
    Lost(#[from] ConnectionError),
    #[error("refused: {0}")]
    Refused(#[from] ReplyError),
}

impl Motion {
    /// For `window`, where that is one of an X server.
    pub(crate) fn of(window: &Window) -> Option<Self> {
        let handle = window.window_handle().ok()?;
        if !matches!(
            handle.as_raw(),
            RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
        ) {
            return None;
        }
        Self::new()
            .inspect_err(|error| log::warn!(target: "desktop", "the mouse's motion: {error}"))
            .ok()
    }

    fn new() -> Result<Self, MotionError> {
        let (to, screen) = x11rb::connect(None)?;
        // The server tells a client of the first version nothing while another holds the pointer.
        to.xinput_xi_query_version(2, 2)?.reply()?;
        let root = to.setup().roots[screen].root;
        let mask = EventMask {
            deviceid: MASTERS,
            mask: vec![XIEventMask::RAW_MOTION],
        };
        to.xinput_xi_select_events(root, &[mask])?.check()?;
        Ok(Self(to))
    }

    /// How far it went since the last time.
    pub(crate) fn take(&self) -> (f64, f64) {
        let mut way = (0.0, 0.0);
        while let Ok(Some(event)) = self.0.poll_for_event() {
            if let Event::XinputRawMotion(moved) = event {
                let (x, y) = first_two(&moved.valuator_mask, &moved.axisvalues_raw);
                way = (way.0 + x, way.1 + y);
            }
        }
        way
    }
}

/// The first two axes, of which only those in `mask` have a value.
fn first_two(mask: &[u32], values: &[Fp3232]) -> (f64, f64) {
    let mask = mask.first().copied().unwrap_or(0);
    let mut values = values
        .iter()
        .map(|value| f64::from(value.integral) + f64::from(value.frac) / 4_294_967_296.0);
    let mut axis = |bit: u32| {
        let there = mask & bit != 0;
        there.then(|| values.next()).flatten().unwrap_or(0.0)
    };
    (axis(1), axis(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_axis_that_did_not_move_has_no_value() {
        let half = Fp3232 {
            integral: -3,
            frac: 1 << 31,
        };
        let two = Fp3232 {
            integral: 2,
            frac: 0,
        };
        assert_eq!(first_two(&[0b11], &[half, two]), (-2.5, 2.0));
        assert_eq!(first_two(&[0b10], &[two]), (0.0, 2.0));
        assert_eq!(first_two(&[0b01], &[two]), (2.0, 0.0));
        // The wheel's axes are others.
        assert_eq!(first_two(&[0b1000], &[two]), (0.0, 0.0));
        assert_eq!(first_two(&[], &[]), (0.0, 0.0));
        assert_eq!(first_two(&[0b11], &[]), (0.0, 0.0));
    }
}
