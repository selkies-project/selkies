/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Whether a compositor runs on the X server, and that it has ended.
//!
//! Without one, nothing is seen through a window: what is transparent is black. A compositor holds
//! a selection named after its screen, and the server tells of its changes (XFixes). A thread waits
//! for these over a connection of its own, for as long as the program runs, and wakes the window's.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use winit::window::Window;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::errors::ReplyError;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{Atom, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

/// The compositor of the X server the program's windows are on.
pub struct Compositor {
    runs: Arc<AtomicBool>,
}

impl Compositor {
    /// The compositor of `window`'s server, `wake` being called as one starts or ends. None for a
    /// window of another system, and where a compositor of Wayland's stands behind the server. A
    /// server that does not answer is believed to have one.
    pub fn of(window: &Window, wake: impl Fn() + Send + 'static) -> Option<Self> {
        let handle = window.window_handle().ok()?.as_raw();
        let is_x11 = matches!(handle, RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_));
        // An older server of Wayland's has no extension to be known by.
        if !is_x11 || std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return None;
        }
        Self::on(None, wake)
            .inspect_err(|why| log::info!(target: "desktop", "the X server's compositor: {why}"))
            .ok()
            .flatten()
    }

    fn on(
        server: Option<&str>,
        wake: impl Fn() + Send + 'static,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let (to, screen) = x11rb::connect(server)?;
        if to.extension_information("XWAYLAND")?.is_some() {
            return Ok(None);
        }
        let name = format!("_NET_WM_CM_S{screen}");
        let name = to.intern_atom(false, name.as_bytes())?.reply()?.atom;
        to.xfixes_query_version(5, 0)?.reply()?;
        // One that crashes gives nothing up: its window goes, or its connection.
        let changes = SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_WINDOW_DESTROY
            | SelectionEventMask::SELECTION_CLIENT_CLOSE;
        let root = to.setup().roots[screen].root;
        to.xfixes_select_selection_input(root, name, changes)?
            .check()?;
        // Asked after the changes are, so that none is missed.
        let runs = Arc::new(AtomicBool::new(is_held(&to, name)?));
        let told = Arc::clone(&runs);
        std::thread::Builder::new()
            .name("selkies-compositor".to_owned())
            .spawn(move || {
                while to.wait_for_event().is_ok() {
                    let Ok(is_there) = is_held(&to, name) else {
                        return;
                    };
                    if told.swap(is_there, Ordering::Relaxed) != is_there {
                        let how = if is_there { "started" } else { "ended" };
                        log::info!(target: "desktop", "the X server's compositor has {how}");
                        wake();
                    }
                }
            })?;
        Ok(Some(Self { runs }))
    }

    pub fn runs(&self) -> bool {
        self.runs.load(Ordering::Relaxed)
    }
}

fn is_held(to: &RustConnection, name: Atom) -> Result<bool, ReplyError> {
    let holder = to.get_selection_owner(name)?.reply()?.owner;
    Ok(holder != x11rb::NONE)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};

    use super::*;
    use crate::x11_server::Server;

    /// A program that holds the selection, as a compositor does until its connection ends.
    fn compositor(server: &str) -> RustConnection {
        let (to, screen) = x11rb::connect(Some(server)).unwrap();
        let root = to.setup().roots[screen].root;
        let window = to.generate_id().unwrap();
        let only = WindowClass::INPUT_ONLY;
        let how = CreateWindowAux::new();
        to.create_window(0, window, root, 0, 0, 1, 1, 0, only, 0, &how)
            .unwrap();
        let name = to.intern_atom(false, b"_NET_WM_CM_S0").unwrap();
        let name = name.reply().unwrap().atom;
        to.set_selection_owner(window, name, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        to
    }

    #[test]
    fn a_compositor_that_starts_or_crashes_is_noticed() {
        let Some(server) = Server::start() else {
            return;
        };
        let (woken, wakes) = mpsc::channel();
        let wake = move || {
            let _ = woken.send(());
        };
        let seen = Compositor::on(Some(&server.name), wake).unwrap().unwrap();
        assert!(!seen.runs());
        for _ in 0..2 {
            let one = compositor(&server.name);
            wakes.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(seen.runs());
            drop(one);
            wakes.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(!seen.runs());
        }
    }
}
