/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the server asks of a Linux system: the signals that end it, the compositor it brings up,
//! the allocator's thresholds, and the shell its hooks run in.

use std::sync::Arc;

use log::{info, warn};

use crate::clipboard::CompositorClipboard;
use crate::input::WaylandSeat;
use crate::session_screens::AppScreens;
use crate::settings::{Settings, settings};

/// The display server the session runs on, as the startup line names it.
pub fn backend(s: &Settings) -> String {
    if s.wayland().on {
        let host = s.wayland_host_display();
        if host.is_empty() {
            "Wayland".to_string()
        } else {
            format!("Wayland (host compositor '{host}')")
        }
    } else {
        format!(
            "X11 ({})",
            std::env::var("DISPLAY")
                .ok()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "no DISPLAY".into())
        )
    }
}

/// The capture compositor as the input, the clipboard, and the session screens reach it; nothing
/// on X11.
pub struct Compositor(Option<Arc<pixelflux::ScreenCapture>>);

impl Compositor {
    /// The compositor of a Wayland session.
    pub fn new(is_wayland: bool) -> Compositor {
        Compositor(is_wayland.then(|| Arc::new(pixelflux::ScreenCapture::new())))
    }

    /// Its screens for the session's own compositor.
    pub fn screens(&self) -> Option<Arc<dyn AppScreens>> {
        self.0.clone().map(|c| c as Arc<dyn AppScreens>)
    }

    /// Its seat.
    pub fn seat(&self) -> Option<Arc<dyn WaylandSeat>> {
        self.0.clone().map(|c| c as Arc<dyn WaylandSeat>)
    }

    /// Its selections.
    pub fn clipboard(&self) -> Option<Arc<dyn CompositorClipboard>> {
        self.0.clone().map(|c| c as Arc<dyn CompositorClipboard>)
    }
}

/// `command` in the shell a hook setting is written for.
pub fn hook_command(command: &str) -> tokio::process::Command {
    let mut shell = tokio::process::Command::new("sh");
    shell.arg("-c").arg(command);
    shell
}

/// Fix glibc's mmap threshold at 1 MiB and its trim threshold at 2 MiB for the streaming server.
///
/// Left dynamic, freeing a large video buffer raises both, and later buffers stay on the heap
/// after disconnect. Per-frame buffers under 1 MiB stay on the heap, and the 2 MiB trim threshold
/// keeps its top from being returned and faulted back in every frame.
/// Leave explicit threshold assignments, even empty or malformed ones, to glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn configure_video_allocations() {
    let tunables = std::env::var_os("GLIBC_TUNABLES").unwrap_or_default();
    for (name, param, bytes) in [
        ("mmap", libc::M_MMAP_THRESHOLD, 1 << 20),
        ("trim", libc::M_TRIM_THRESHOLD, 2 << 20),
    ] {
        let tunable = format!("glibc.malloc.{name}_threshold=");
        let explicit = std::env::var_os(format!("MALLOC_{}_THRESHOLD_", name.to_uppercase()))
            .is_some()
            || tunables
                .as_encoded_bytes()
                .split(|&byte| byte == b':')
                .any(|entry| entry.starts_with(tunable.as_bytes()));
        // SAFETY: called during single-threaded startup, before the runtime starts any workers.
        if !explicit && unsafe { libc::mallopt(param, bytes) } == 0 {
            warn!(target: "main", "glibc rejected the {bytes}-byte {name} threshold");
        }
    }
}

/// Resolve until the first of SIGTERM, SIGHUP, or Ctrl-C; later signals are absorbed while
/// the teardown runs.
pub async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).ok();
    let mut hup = signal(SignalKind::hangup()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        _ = async { match term.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending::<()>().await } } => "SIGTERM",
        _ = async { match hup.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending::<()>().await } } => "SIGHUP",
    }
}

/// Bring the pixelflux compositor socket up on Wayland before any session app starts, so an
/// early-launched app finds `WAYLAND_DISPLAY`. The socket is `wayland-<N>` where
/// `wayland_socket_index` names one, so an image can give its applications the `wayland-0`
/// they look for. Its own screen starts at the size an X11 session's does
/// ([`crate::commands::session::start_size`]), so an application started before a client
/// connects meets the same screen on either backend, and `selkies resize` reaches it through
/// the display control socket ([`crate::display::control`]). Under the built-in window manager or
/// desktop, whose applications are this compositor's own clients, it starts at the configured
/// DPI's scale too; a session compositor an image runs is scaled once the service starts
/// ([`crate::session_screens::SessionScreens::realize_startup_dpi`]).
pub fn bring_up_wayland() -> Option<String> {
    let ((width, height), render, auto_gpu, cursor, host, socket, scale) = {
        let s = settings();
        if !s.wayland().on {
            return None;
        }
        let host = s.wayland_host_display().to_string();
        let size = if host.is_empty() {
            let (w, h) = crate::commands::session::start_size(&s);
            (
                i32::try_from(w).unwrap_or(i32::MAX),
                i32::try_from(h).unwrap_or(i32::MAX),
            )
        } else {
            (
                i32::try_from(s.manual_width()).unwrap_or(i32::MAX),
                i32::try_from(s.manual_height()).unwrap_or(i32::MAX),
            )
        };
        (
            size,
            s.render_dri().to_string(),
            s.auto_gpu().to_string(),
            s.cursor_size() as i32,
            host,
            s.wayland_socket(),
            (s.wm().on || s.desktop().on)
                .then(|| s.scaling_dpi().trim().parse::<f64>().ok())
                .flatten()
                .filter(|dpi| dpi.is_finite() && *dpi != 96.0)
                .map(|dpi| (dpi / 96.0).max(0.1)),
        )
    };
    let own_screen = host.is_empty();
    match pixelflux::ensure_wayland_display(width, height, render, auto_gpu, cursor, socket) {
        Ok(name) if !name.is_empty() => {
            let shown = if host.is_empty() { name.clone() } else { host };
            // Before any task reads the environment: nothing else runs yet.
            unsafe { std::env::set_var("WAYLAND_DISPLAY", &shown) };
            info!(target: "server", "Wayland compositor socket: {name}");
            if own_screen {
                if let Some(scale) = scale
                    && let Some(compositor) = pixelflux::running_compositor()
                    && !matches!(
                        compositor.resize_output(
                            crate::display::WAYLAND_SCREEN_OUTPUT_ID,
                            width,
                            height,
                            scale
                        ),
                        Ok(true)
                    )
                {
                    warn!(target: "server", "Wayland screen not scaled to {scale} before the session starts.");
                }
                crate::display::control::serve(&name);
            }
            Some(name)
        }
        Ok(_) => {
            warn!(target: "server", "Wayland compositor socket did not come up within its startup window; WAYLAND_DISPLAY left unchanged.");
            None
        }
        Err(e) => {
            warn!(target: "server", "Wayland display not initialized: {e}");
            None
        }
    }
}
