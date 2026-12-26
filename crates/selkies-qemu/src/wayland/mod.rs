// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The asynchronous Wayland session frontend.
//!
//! Registry discovery and initial configure use blocking round trips before the loop starts. The
//! steady-state loop fairly selects socket readability, display batches, clipboard updates,
//! staged input, and shutdown. No branch is biased, so pointer storms cannot starve frames and
//! frame bursts cannot starve keyboard or pointer delivery.
//!
//! A compositor that does not read for a while is waited for: until it took what it was sent, no
//! more frames are taken from their queue, which keeps the newest of each console.

mod buffer;
mod clipboard;
mod seat;
mod surface;
#[cfg(test)]
mod tests;

use std::io::ErrorKind;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use log::info;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use wayland_client::Connection;
use wayland_client::backend::WaylandError;

use crate::agent::protocol::Copied;
use crate::config::Config;
use crate::event::{ClipboardEvent, DisplayReceiver, InputEvent};
use surface::WaylandState;

/// How long a new density is held for the size it comes with. A page that loads asks for the
/// default first, then for its own, and then for its size, and a guest told of each would scale
/// its desktop down and up again.
const DENSITY_SETTLES: Duration = Duration::from_secs(1);

/// The guest's side of the clipboard.
pub struct GuestClipboard {
    /// What was copied in the guest.
    pub events: mpsc::Receiver<ClipboardEvent>,
    /// Whether it carries pictures.
    pub pictures: bool,
}

/// Connects to the already-running session compositor and presents QEMU events until shutdown.
///
/// # Errors
///
/// The Wayland socket, required globals, initial configure, or later connection dispatch may fail.
/// This function never starts a compositor or another session process.
pub async fn run(
    config: &Config,
    display: &mut DisplayReceiver,
    input: mpsc::Sender<InputEvent>,
    guest_clipboard: Option<GuestClipboard>,
    densities: watch::Receiver<[u32; 2]>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let path = config.wayland_socket_path()?;
    let stream = UnixStream::connect(&path)
        .map_err(|error| format!("connect {}: {error}", path.display()))?;
    let connection = Connection::from_socket(stream)
        .map_err(|error| format!("open Wayland connection {}: {error}", path.display()))?;
    let result = run_session(
        connection,
        config.consoles,
        display,
        &input,
        guest_clipboard,
        densities,
        shutdown,
    )
    .await;
    let _ = input.try_send(InputEvent::ReleaseAll);
    result
}

async fn run_session(
    connection: Connection,
    consoles: u32,
    display: &mut DisplayReceiver,
    input: &mpsc::Sender<InputEvent>,
    guest_clipboard: Option<GuestClipboard>,
    mut densities: watch::Receiver<[u32; 2]>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut event_queue = connection.new_event_queue::<WaylandState>();
    let queue = event_queue.handle();
    let pictures = guest_clipboard.as_ref().is_some_and(|guest| guest.pictures);
    let mut clipboard_from_qemu = guest_clipboard.map(|guest| guest.events);
    let mut state = WaylandState::new(
        consoles,
        input.clone(),
        clipboard_from_qemu.is_some(),
        pictures,
    );
    state.densities = *densities.borrow_and_update();
    let mut densities = Some(densities);
    let mut settled: Option<Instant> = None;
    connection.display().get_registry(&queue, ());
    event_queue
        .roundtrip(&mut state)
        .map_err(|error| format!("Wayland registry round trip: {error}"))?;
    state.init_primary(&queue)?;
    event_queue
        .roundtrip(&mut state)
        .map_err(|error| format!("Wayland initial configure: {error}"))?;
    state.ensure_relative_pointer(&queue);
    state.ensure_data_control(&queue);
    connection
        .flush()
        .map_err(|error| format!("flush Wayland initialization: {error}"))?;
    info!(
        target: "wayland",
        "Wayland session connected: consoles={}, dmabuf={}, relative_pointer={}, clipboard={}",
        state.active_console_count(),
        state.has_dmabuf(),
        state.has_relative_pointer(),
        state.has_clipboard()
    );

    let fd = connection
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| format!("duplicate Wayland socket descriptor: {error}"))?;
    // SAFETY: `fd` is exclusively owned and remains open for the entire lifetime of `async_fd`.
    let both = Interest::READABLE | Interest::WRITABLE;
    let async_fd = unsafe { AsyncFd::register_with_interest(fd, both) }
        .map_err(|error| format!("register Wayland socket with Tokio: {error}"))?;

    loop {
        event_queue
            .dispatch_pending(&mut state)
            .map_err(|error| format!("dispatch Wayland events: {error}"))?;
        if state.closed || *shutdown.borrow() {
            return Ok(());
        }
        let sent = match connection.flush() {
            Ok(()) => true,
            Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => false,
            Err(error) => return Err(format!("flush Wayland requests: {error}")),
        };
        state.flush_input();
        let held_until = state.input_outbox.held_until().unwrap_or_else(Instant::now);
        let Some(read_guard) = connection.prepare_read() else {
            continue;
        };
        tokio::select! {
            readable = async_fd.readable() => {
                let mut ready = readable.map_err(|error| format!("wait for Wayland socket: {error}"))?;
                match read_guard.read() {
                    Ok(0) if !has_input(async_fd.get_ref()) => ready.clear_ready(),
                    Ok(_) => {}
                    Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                        ready.clear_ready();
                    }
                    Err(error) => return Err(format!("read Wayland socket: {error}")),
                }
            }
            writable = async_fd.writable(), if !sent => {
                drop(read_guard);
                // Forgotten ahead of the next try, which finds out anew.
                writable.map_err(|error| format!("wait for Wayland socket: {error}"))?.clear_ready();
            }
            event = display.recv(), if sent => {
                drop(read_guard);
                let Some(first) = event else { return Ok(()); };
                state.handle_display(first, &queue);
                for event in display.drain_now(32) {
                    state.handle_display(event, &queue);
                }
                state.flush_damage(&queue);
            }
            clip = recv_optional(&mut clipboard_from_qemu), if sent && clipboard_from_qemu.is_some() => {
                drop(read_guard);
                match clip {
                    Some(event) => state.clipboard.apply_from_qemu(event, &queue),
                    None => clipboard_from_qemu = None,
                }
            }
            changed = changed(&mut densities), if densities.is_some() => {
                drop(read_guard);
                match changed {
                    Some(now) => {
                        state.densities = now;
                        settled = Some(Instant::now() + DENSITY_SETTLES);
                    }
                    None => densities = None,
                }
            }
            () = sleep_until(settled.unwrap_or_else(Instant::now)), if settled.is_some() => {
                drop(read_guard);
                settled = None;
                state.announce_screens();
            }
            copied = finished(&mut state.clipboard.reading), if state.clipboard.reading.is_some() => {
                drop(read_guard);
                state.copied_on_host(copied);
            }
            () = sleep_until(held_until), if state.input_outbox.held_until().is_some() => {
                drop(read_guard);
            }
            permit = input.reserve(), if !state.input_outbox.is_empty() => {
                drop(read_guard);
                if let Ok(permit) = permit {
                    state.input_outbox.flush_with_permit(permit, input);
                }
            }
            changed = shutdown.changed() => {
                drop(read_guard);
                if changed.is_err() || *shutdown.borrow() {
                    return Ok(());
                }
            }
        }
    }
}

/// Whether there is anything to read from `socket`, or an end or a fault of it to find out about.
///
/// Read through libwayland, which another crate of the same build can choose for this one, an
/// empty socket is a read of no events rather than an error. The readiness Tokio remembers has to
/// go then as well, or the session's loop never waits again.
fn has_input(socket: &OwnedFd) -> bool {
    let mut polled = [PollFd::new(socket, PollFlags::IN)];
    !matches!(poll(&mut polled, Some(&Timespec::default())), Ok(0))
}

/// What a reader of the host's clipboard read, or nothing where it failed.
async fn finished(reading: &mut Option<JoinHandle<Option<Copied>>>) -> Option<Copied> {
    match reading {
        Some(reading) => reading.await.ok().flatten(),
        None => std::future::pending().await,
    }
}

/// The next value of the screens' densities, or nothing once there is none to come.
async fn changed(densities: &mut Option<watch::Receiver<[u32; 2]>>) -> Option<[u32; 2]> {
    let densities = densities.as_mut()?;
    densities.changed().await.ok()?;
    Some(*densities.borrow_and_update())
}

async fn recv_optional<T>(receiver: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match receiver.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}
