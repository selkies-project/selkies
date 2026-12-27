/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The connection to the X server, which holds back what it is given until it is told to send it.
//! The window's thread does so as it goes to sleep, and the one that draws after each frame.

use raw_window_handle::{HasDisplayHandle as _, RawDisplayHandle};
use winit::window::Window;
use x11_dl::xlib_xcb::Xlib_xcb;
use x11rb::connection::Connection as _;
use x11rb::xcb_ffi::XCBConnection;

/// The program's connection. It is not to outlive a window, which holds it open.
pub struct Wire(XCBConnection);

impl Wire {
    /// The connection `window` is drawn over, or nothing where that is no X server's.
    pub fn of(window: &Window) -> Option<Self> {
        let RawDisplayHandle::Xlib(handle) = window.display_handle().ok()?.as_raw() else {
            return None;
        };
        let library = Xlib_xcb::open().ok()?;
        // SAFETY: the display is the window's, which is there.
        let raw = unsafe { (library.XGetXCBConnection)(handle.display?.as_ptr().cast()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: the connection is that display's, and is left open as this goes.
        let connection = unsafe { XCBConnection::from_raw_xcb_connection(raw.cast(), false) };
        connection.ok().map(Self)
    }

    /// Sends what waits.
    pub fn send(&self) -> Result<(), String> {
        self.0.flush().map_err(|err| err.to_string())
    }
}
