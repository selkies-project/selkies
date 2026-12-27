/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a Wayland compositor is asked for one of the program's windows beside what the window
//! library asks, over the connection the program has already.

use std::error::Error;
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;
use std::thread::JoinHandle;

use raw_window_handle::{
    HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle, RawWindowHandle,
};
use rustix::event::{PollFd, PollFlags, poll};
use wayland_client::backend::{Backend, ObjectId, WaylandError};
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

/// The connection the program's loop has to the compositor of `window`; `None` where that is no window
/// of Wayland. It is not to outlive the loop.
pub fn connection_of(window: &Window) -> Option<Connection> {
    let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: the display is the one of the program's loop, which is there as long as this is.
    let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
    Some(Connection::from_backend(backend))
}

impl Asked {
    /// Meets the compositor of `window`, or says why there is none.
    pub fn of(window: &Window) -> Result<Self, String> {
        let handle = window.window_handle().map_err(|err| err.to_string())?;
        let (Some(connection), RawWindowHandle::Wayland(handle)) =
            (connection_of(window), handle.as_raw())
        else {
            return Err("it is no window of Wayland".to_owned());
        };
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

    /// Has what was asked for the window count without a frame. Only the thread that draws the window
    /// may do so, and only as it draws nothing.
    pub fn commit(self) -> Result<(), String> {
        self.surface.commit();
        self.sent().map(drop)
    }

    /// Sends what was asked, and returns the connection to take it back over.
    pub fn sent(self) -> Result<Connection, String> {
        self.connection.flush().map_err(|err| err.to_string())?;
        Ok(self.connection)
    }
}

/// A thread that hears a queue of its own on the connection of the program's loop, beside `winit`, as
/// the library has it for several readers. It ends as this is dropped, which is to be before the loop
/// does.
#[derive(Debug)]
pub struct Ear {
    /// Ends the thread as it is closed.
    stop: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl Ear {
    /// Begins the thread of that `name`, which has `tell` look at `state` after everything it heard.
    pub fn begin<S: Send + 'static>(
        name: &'static str,
        queue: EventQueue<S>,
        state: S,
        tell: impl FnMut(&mut S) -> Result<(), Box<dyn Error>> + Send + 'static,
    ) -> std::io::Result<Self> {
        let (stop, stopped) = UnixStream::pair()?;
        let ear = move || {
            if let Err(error) = hear(queue, state, &stopped, tell) {
                log::warn!(target: "desktop", "the desktop tells of no {name} anymore: {error}");
            }
        };
        let thread = std::thread::Builder::new().name(name.to_owned());
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread.spawn(ear)?),
        })
    }

    /// Whether the thread ended by itself.
    pub fn is_done(&self) -> bool {
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }
}

impl Drop for Ear {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Hears `queue` until `stop` closes, or the connection does.
fn hear<S>(
    mut queue: EventQueue<S>,
    mut state: S,
    stop: &UnixStream,
    mut tell: impl FnMut(&mut S) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    loop {
        queue.dispatch_pending(&mut state)?;
        tell(&mut state)?;
        // What the desktop has no room for goes once it has.
        let full = match queue.flush() {
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => true,
            flushed => {
                flushed?;
                false
            }
        };
        // There is something to dispatch already where nobody may read.
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let connection = guard.connection_fd();
        let mut there = [
            PollFd::new(
                &connection,
                if full {
                    PollFlags::IN | PollFlags::OUT
                } else {
                    PollFlags::IN
                },
            ),
            PollFd::new(stop, PollFlags::IN),
        ];
        match poll(&mut there, None) {
            Err(rustix::io::Errno::INTR) => continue,
            polled => polled?,
        };
        if !there[1].revents().is_empty() {
            return Ok(());
        }
        match guard.read() {
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            read => {
                read?;
            }
        }
    }
}
