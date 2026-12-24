/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the server asks of Windows: the console events that end it and the shell its hooks run in.
//! No compositor runs beneath it.

use std::sync::Arc;

use crate::clipboard::CompositorClipboard;
use crate::input::WaylandSeat;
use crate::session_screens::AppScreens;
use crate::settings::Settings;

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
    let mut shell = tokio::process::Command::new("cmd");
    shell
        .args(["/D", "/S", "/C"])
        .raw_arg(format!("\"{command}\""));
    shell
}

/// Resolve on the first console event that ends the process: Ctrl-C, Ctrl-Break, the console
/// closing, the user logging off, or the system shutting down. Windows ends the process a few
/// seconds after the last three whatever it does.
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
    }
}

/// Nothing to bring up.
pub fn bring_up_wayland() -> Option<String> {
    None
}
