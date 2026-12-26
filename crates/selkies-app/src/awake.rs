/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Keeps the screen on while a session is on it: whoever watches a desktop types nothing here for
//! long, and the system would take that for nobody being there.
//!
//! It is held for as long as a window of the session can be seen, and given back with the session,
//! with the window, and with the program, however that ends.

use tokio::runtime::Handle;
use winit::window::{Window, WindowId};

/// The screen kept on, for one window at a time.
#[derive(Default)]
pub struct Awake(Option<(WindowId, Option<system::Kept>)>);

impl Awake {
    /// Keeps the screen on for `window`, or lets it go dark again.
    pub fn follow(&mut self, window: Option<&Window>, runtime: &Handle) {
        let wanted = window.map(Window::id);
        if self.0.as_ref().map(|(id, _)| *id) == wanted {
            return;
        }
        self.0 = None;
        if let Some(window) = window {
            let kept = system::keep(window, runtime);
            if let Err(why) = &kept {
                log::warn!(target: "desktop", "the screen may go dark: {why}");
            }
            // One that was refused is not asked for again until another window is there.
            self.0 = Some((window.id(), kept.ok()));
        }
    }
}

#[cfg(windows)]
mod system {
    use tokio::runtime::Handle;
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    use winit::window::Window;

    /// It is this thread's, the one of the program's windows, and ends with it.
    pub struct Kept;

    pub fn keep(_window: &Window, _runtime: &Handle) -> Result<Kept, String> {
        let wanted = ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED;
        // SAFETY: it takes flags alone.
        if unsafe { SetThreadExecutionState(wanted) } == 0 {
            return Err("the system refused".to_owned());
        }
        Ok(Kept)
    }

    impl Drop for Kept {
        fn drop(&mut self) {
            // SAFETY: as above.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        }
    }
}

#[cfg(target_os = "linux")]
mod system {
    //! The desktop's own service, which locks the screen as well as darkening it, and beside it
    //! the display server's way, for a desktop without that service. Each forgets what it was
    //! asked as the connection it was asked over closes.

    use std::collections::HashMap;

    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use tokio::runtime::Handle;
    use tokio::sync::oneshot;
    use wayland_client::{Connection, delegate_noop};
    use wayland_protocols::wp::idle_inhibit::zv1::client::{
        zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1 as Manager,
        zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1 as Inhibitor,
    };
    use winit::window::Window;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::screensaver::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;
    use zbus::zvariant::Value;

    use crate::compositor::{Asked, Deaf};

    const WHY: &str = "A remote desktop is shown";

    pub struct Kept {
        /// Ends the desktop's service's hold as it is dropped.
        _desktop: oneshot::Sender<()>,
        _server: Option<Server>,
    }

    enum Server {
        X11 {
            _connection: Box<RustConnection>,
        },
        Wayland {
            inhibitor: Inhibitor,
            connection: Connection,
        },
    }

    pub fn keep(window: &Window, runtime: &Handle) -> Result<Kept, String> {
        let (desktop, dropped) = oneshot::channel();
        runtime.spawn(async move {
            if let Err(err) = ask_desktop(dropped).await {
                log::debug!(target: "desktop", "no service of the desktop keeps the screen on: {err}");
            }
        });
        let server = ask_server(window);
        if let Err(why) = &server {
            log::debug!(target: "desktop", "the display server does not keep the screen on: {why}");
        }
        Ok(Kept {
            _desktop: desktop,
            _server: server.ok(),
        })
    }

    /// Holds the screen until `dropped` is, with the service desktops share or the one of a
    /// program that is shut in.
    async fn ask_desktop(dropped: oneshot::Receiver<()>) -> zbus::Result<()> {
        let bus = zbus::Connection::session().await?;
        let name = "org.freedesktop.ScreenSaver";
        let path = "/org/freedesktop/ScreenSaver";
        let asked = bus
            .call_method(Some(name), path, Some(name), "Inhibit", &("Selkies", WHY))
            .await;
        match asked {
            Ok(cookie) => {
                let cookie: u32 = cookie.body().deserialize()?;
                let _ = dropped.await;
                bus.call_method(Some(name), path, Some(name), "UnInhibit", &(cookie,))
                    .await?;
            }
            Err(_) => {
                const IDLE: u32 = 8;
                let options = HashMap::from([("reason", Value::from(WHY))]);
                bus.call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.Inhibit"),
                    "Inhibit",
                    &("", IDLE, options),
                )
                .await?;
                let _ = dropped.await;
            }
        }
        bus.close().await
    }

    delegate_noop!(Deaf: Manager);
    delegate_noop!(Deaf: Inhibitor);

    fn ask_server(window: &Window) -> Result<Server, String> {
        let handle = window.window_handle().map_err(|err| err.to_string())?;
        if matches!(handle.as_raw(), RawWindowHandle::Wayland(_)) {
            let asked = Asked::of(window)?;
            let manager: Manager = asked.bind()?;
            let inhibitor = manager.create_inhibitor(&asked.surface, &asked.queue.handle(), ());
            manager.destroy();
            return Ok(Server::Wayland {
                inhibitor,
                connection: asked.sent()?,
            });
        }
        let (connection, _) = x11rb::connect(None).map_err(|err| err.to_string())?;
        let suspend = || {
            connection.screensaver_query_version(1, 1)?.reply()?;
            connection.screensaver_suspend(1)?.check()?;
            connection.flush()?;
            Ok::<(), x11rb::errors::ReplyError>(())
        };
        suspend().map_err(|err| err.to_string())?;
        Ok(Server::X11 {
            _connection: Box::new(connection),
        })
    }

    impl Drop for Server {
        fn drop(&mut self) {
            if let Self::Wayland {
                inhibitor,
                connection,
            } = self
            {
                inhibitor.destroy();
                let _ = connection.flush();
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    use objc2::rc::Retained;
    use objc2::runtime::{NSObjectProtocol, ProtocolObject};
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
    use tokio::runtime::Handle;
    use winit::window::Window;

    /// What the program is doing, as the system knows it.
    pub struct Kept(Retained<ProtocolObject<dyn NSObjectProtocol>>);

    pub fn keep(_window: &Window, _runtime: &Handle) -> Result<Kept, String> {
        let options =
            NSActivityOptions::UserInitiated | NSActivityOptions::IdleDisplaySleepDisabled;
        let why = NSString::from_str("A remote desktop is shown");
        let program = NSProcessInfo::processInfo();
        Ok(Kept(program.beginActivityWithOptions_reason(options, &why)))
    }

    impl Drop for Kept {
        fn drop(&mut self) {
            // SAFETY: it is what beginning the activity returned, and is ended once.
            unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
        }
    }
}

#[cfg(target_os = "ios")]
mod system {
    use objc2::runtime::AnyObject;
    use objc2::{MainThreadMarker, class, msg_send};
    use tokio::runtime::Handle;
    use winit::window::Window;

    pub struct Kept;

    pub fn keep(_window: &Window, _runtime: &Handle) -> Result<Kept, String> {
        set(true)?;
        Ok(Kept)
    }

    fn set(on: bool) -> Result<(), String> {
        MainThreadMarker::new().ok_or("this is not the main thread")?;
        // SAFETY: this is the main thread, the program's object lives as long as the program, and
        // the setter takes a boolean.
        unsafe {
            let program: *mut AnyObject = msg_send![class!(UIApplication), sharedApplication];
            let program = program.as_ref().ok_or("there is no application yet")?;
            let () = msg_send![program, setIdleTimerDisabled: on];
        }
        Ok(())
    }

    impl Drop for Kept {
        fn drop(&mut self) {
            let _ = set(false);
        }
    }
}

#[cfg(target_os = "android")]
mod system {
    use tokio::runtime::Handle;
    use winit::window::Window;

    use crate::surface::keep_on;

    /// The activity's window has the flag, and the system drops it with the window.
    pub struct Kept;

    pub fn keep(_window: &Window, _runtime: &Handle) -> Result<Kept, String> {
        keep_on(true)
            .then_some(Kept)
            .ok_or_else(|| "there is no activity".to_owned())
    }

    impl Drop for Kept {
        fn drop(&mut self) {
            keep_on(false);
        }
    }
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
mod system {
    use tokio::runtime::Handle;
    use winit::window::Window;

    pub struct Kept;

    pub fn keep(_window: &Window, _runtime: &Handle) -> Result<Kept, String> {
        Err("there is no way known on this system".to_owned())
    }
}
