/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a Wayland compositor is asked for one of the program's windows beside what the window
//! library asks, over the connection the program has already.

use std::ptr::NonNull;

use raw_window_handle::{
    HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle, RawWindowHandle,
};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use winit::window::Window;

/// Hears nothing of what it asks for.
pub struct Deaf;

impl Dispatch<WlRegistry, GlobalListContents> for Deaf {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// A window as its compositor is asked about it. It is not to outlive the program's loop, whose
/// connection it uses.
pub struct Asked {
    connection: Connection,
    globals: GlobalList,
    pub queue: EventQueue<Deaf>,
    pub surface: WlSurface,
}

impl Asked {
    /// Meets the compositor of `window`, or says why there is none.
    pub fn of(window: &Window) -> Result<Self, String> {
        let display = window.display_handle().map_err(|err| err.to_string())?;
        let handle = window.window_handle().map_err(|err| err.to_string())?;
        let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(handle)) =
            (display.as_raw(), handle.as_raw())
        else {
            return Err("it is no window of Wayland".to_owned());
        };
        // SAFETY: the display is the one of the program's loop, which is there as long as this is.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let (globals, queue) =
            registry_queue_init::<Deaf>(&connection).map_err(|err| err.to_string())?;
        let surface: NonNull<std::ffi::c_void> = handle.surface;
        // SAFETY: the surface is the window's, which is there during the call.
        let surface =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) };
        let surface = surface.and_then(|id| WlSurface::from_id(&connection, id));
        Ok(Self {
            surface: surface.map_err(|err| err.to_string())?,
            connection,
            globals,
            queue,
        })
    }

    /// The first version of one of the compositor's interfaces.
    pub fn bind<I: Proxy + 'static>(&self) -> Result<I, String>
    where
        Deaf: Dispatch<I, ()>,
    {
        let bound = self.globals.bind(&self.queue.handle(), 1..=1, ());
        bound.map_err(|err| err.to_string())
    }

    /// Sends what was asked, and stays for more: what the compositor said meanwhile is let go.
    pub fn flush(&mut self) -> Result<(), String> {
        let heard = self.queue.dispatch_pending(&mut Deaf);
        heard.map_err(|err| err.to_string())?;
        self.connection.flush().map_err(|err| err.to_string())
    }

    /// Sends what was asked, and returns the connection to take it back over.
    pub fn sent(self) -> Result<Connection, String> {
        self.connection.flush().map_err(|err| err.to_string())?;
        Ok(self.connection)
    }
}
