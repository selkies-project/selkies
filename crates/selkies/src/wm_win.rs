/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The window manager on Windows, which has its own: none is started, no session mode is kept,
//! and a request for either says so.

use std::collections::HashMap;

/// Whether the window manager bridges an X server's selections into the session.
pub fn owns_x11_session() -> bool {
    false
}

/// The environment the window manager starts programs in.
pub fn launch_env() -> Option<HashMap<String, String>> {
    None
}

/// No window is known; Windows' own manager has them.
pub fn desktop_view() -> Option<pixelflux::wm::DesktopView> {
    None
}

/// No window is known, so nothing is asked of one.
pub fn window_request(_id: pixelflux::wm::WindowId, _request: pixelflux::wm::Request) -> bool {
    false
}

/// No window manager of Selkies' own is there to be told.
pub fn shown_apart(_on: bool) -> bool {
    false
}

/// Nothing to start.
pub fn start(_is_wayland: bool) {}

/// The desktop's appearance stays the user's own.
pub fn browser_color_scheme(_scheme: &str) {}

/// The session's mode, as `GET /api/session/mode` tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionMode {
    pub desktop: bool,
    pub switchable: bool,
    pub server_switch: bool,
    pub application: bool,
}

/// Why a switch of the session's mode was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ModeRefusal {
    #[error("No window manager runs")]
    NoWindowManager,
    #[error("The session's mode is locked or no desktop shell is installed")]
    Locked,
    #[error("The window manager did not answer")]
    NoAnswer,
}

/// The session's mode; `None` without a window manager of Selkies' own.
pub fn session_mode() -> Option<SessionMode> {
    None
}

/// Switch the session's mode, which Windows does not have.
pub fn set_desktop_mode(_on: bool) -> Result<SessionMode, ModeRefusal> {
    Err(ModeRefusal::NoWindowManager)
}
