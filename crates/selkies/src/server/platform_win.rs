/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the server asks of Windows: what is to be done before it serves, the events that end it, and
//! the shell its hooks run in. No compositor runs beneath it.

use std::sync::{Arc, OnceLock};

use super::job::Job;
use crate::clipboard::CompositorClipboard;
use crate::input::WaylandSeat;
use crate::session_screens::AppScreens;
use crate::settings::Settings;

/// The variable a supervisor sets for the server it starts ([`released`]).
pub const SUPERVISED: &str = "SELKIES_SUPERVISED";

/// The display server the session runs on, as the startup line names it.
pub fn backend(_s: &Settings) -> String {
    "Windows".into()
}

/// The capture compositor of a Wayland session, which Windows never is.
pub struct Compositor;

impl Compositor {
    /// No compositor.
    pub fn new(_is_wayland: bool) -> Compositor {
        Compositor
    }

    /// No session compositor's screens.
    pub fn screens(&self) -> Option<Arc<dyn AppScreens>> {
        None
    }

    /// No compositor's seat: input goes through `SendInput`.
    pub fn seat(&self) -> Option<Arc<dyn WaylandSeat>> {
        None
    }

    /// No compositor's selections: the clipboard is the Win32 one.
    pub fn clipboard(&self) -> Option<Arc<dyn CompositorClipboard>> {
        None
    }
}

/// `command` in the shell a hook setting is written for, its quoting left to `cmd`.
pub fn hook_command(command: &str) -> tokio::process::Command {
    crate::input::command::shell(command)
}

/// Send what a supervised server writes to standard output and error into `server.log` in the state
/// directory, the log of the run before kept as `server.old.log`: nobody reads those of a server a
/// service started.
pub fn keep_log() {
    use std::os::windows::io::IntoRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
    if std::env::var_os(SUPERVISED).is_none() {
        return;
    }
    let Some(state) = crate::core::state_dir() else {
        return;
    };
    let log = state.join("server.log");
    let _ = std::fs::rename(&log, state.join("server.old.log"));
    if let Ok(file) = selkies_winsec::files::create_private(&log) {
        // Open for as long as the process writes.
        let file = HANDLE(file.into_raw_handle());
        for stream in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: the handle stays open.
            let _ = unsafe { SetStdHandle(stream, file) };
        }
    }
}

/// Before the server serves: have what it starts end with it, however it ends, put back the display
/// layout and the virtual monitor a server before it left behind, and turn to the service's helper for the secure desktop.
pub fn prepare() {
    static JOB: OnceLock<Option<Job>> = OnceLock::new();
    JOB.get_or_init(|| {
        Job::around_this_process()
            .inspect_err(|error| {
                log::warn!(target: "main", "What the server starts may outlive it: {error}");
            })
            .ok()
    });
    crate::display::win32_display::restore_left_layout(true);
    crate::display::sudovda_device::serve();
    if crate::settings::settings().secure_desktop().on {
        crate::secure_desktop::client::start(std::env::var_os(SUPERVISED).is_some());
    }
}

/// Resolve once the supervisor that started this server closes the server's standard input, which is
/// how it asks for an orderly end across sessions; never where no supervisor did.
async fn released() {
    if std::env::var_os(SUPERVISED).is_none() {
        return std::future::pending().await;
    }
    let (closed, told) = tokio::sync::oneshot::channel();
    // A thread of its own: a blocking read on the runtime would hold up its end.
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        let _ = closed.send(());
    });
    let _ = told.await;
}

/// Resolve on the first event that ends the process: Ctrl-C, Ctrl-Break, the console closing, the
/// user logging off, the system shutting down, or the service that started the server stopping.
/// Windows ends the process a few seconds after the console closes and the session ends whatever it
/// does.
pub async fn shutdown_signal() -> &'static str {
    use tokio::signal::windows;
    /// Wait for one kind of event; forever where its handler could not be installed.
    macro_rules! on {
        ($event:ident) => {
            async {
                match windows::$event() {
                    Ok(mut events) => {
                        events.recv().await;
                    }
                    Err(_) => std::future::pending().await,
                }
            }
        };
    }
    tokio::select! {
        () = on!(ctrl_c) => "Ctrl-C",
        () = on!(ctrl_break) => "Ctrl-Break",
        () = on!(ctrl_close) => "console closed",
        () = on!(ctrl_logoff) => "logoff",
        () = on!(ctrl_shutdown) => "shutdown",
        () = super::session_end::ended() => "the end of the session",
        () = released() => "the service's stop",
    }
}

/// Nothing to bring up.
pub fn bring_up_wayland() -> Option<String> {
    None
}
