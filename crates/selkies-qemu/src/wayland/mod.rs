// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The asynchronous Wayland session frontend.
//!
//! Registry discovery and initial configure use blocking round trips before the loop starts. The
//! steady-state loop fairly selects socket readability, display batches, staged input, and
//! shutdown. No branch is biased, so pointer storms cannot starve frames and frame bursts cannot
//! starve keyboard or pointer delivery.

mod buffer;
mod seat;
mod surface;

use std::io::ErrorKind;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc, watch};
use tracing::info;
use wayland_client::Connection;
use wayland_client::backend::WaylandError;

use crate::config::Config;
use crate::event::{DisplayReceiver, InputEvent};
use surface::WaylandState;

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
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let path = config.wayland_socket_path()?;
    let stream = UnixStream::connect(&path)
        .map_err(|error| format!("connect {}: {error}", path.display()))?;
    let connection = Connection::from_socket(stream)
        .map_err(|error| format!("open Wayland connection {}: {error}", path.display()))?;
    let result = run_session(connection, config.consoles, display, &input, shutdown).await;
    let _ = input.try_send(InputEvent::ReleaseAll);
    result
}

async fn run_session(
    connection: Connection,
    consoles: u32,
    display: &mut DisplayReceiver,
    input: &mpsc::Sender<InputEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut event_queue = connection.new_event_queue::<WaylandState>();
    let queue = event_queue.handle();
    let mut state = WaylandState::new(consoles, input.clone());
    connection.display().get_registry(&queue, ());
    event_queue
        .roundtrip(&mut state)
        .map_err(|error| format!("Wayland registry round trip: {error}"))?;
    state.init_primary(&queue)?;
    event_queue
        .roundtrip(&mut state)
        .map_err(|error| format!("Wayland initial configure: {error}"))?;
    state.ensure_relative_pointer(&queue);
    connection
        .flush()
        .map_err(|error| format!("flush Wayland initialization: {error}"))?;
    info!(target: "wayland", consoles = state.active_console_count(), dmabuf = state.has_dmabuf(), relative_pointer = state.has_relative_pointer(), "Wayland session connected");

    let fd = connection
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| format!("duplicate Wayland socket descriptor: {error}"))?;
    // SAFETY: `fd` is exclusively owned and remains open for the entire lifetime of `async_fd`.
    let async_fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
        .map_err(|error| format!("register Wayland socket with Tokio: {error}"))?;

    loop {
        event_queue
            .dispatch_pending(&mut state)
            .map_err(|error| format!("dispatch Wayland events: {error}"))?;
        if state.closed {
            return Ok(());
        }
        connection
            .flush()
            .map_err(|error| format!("flush Wayland requests: {error}"))?;
        state.flush_input();
        let Some(read_guard) = connection.prepare_read() else {
            continue;
        };
        tokio::select! {
            readable = async_fd.readable() => {
                let mut ready = readable.map_err(|error| format!("wait for Wayland socket: {error}"))?;
                match read_guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                        ready.clear_ready();
                    }
                    Err(error) => return Err(format!("read Wayland socket: {error}")),
                }
            }
            event = display.recv() => {
                drop(read_guard);
                let Some(first) = event else { return Ok(()); };
                state.handle_display(first, &queue);
                for event in display.drain_now(32) {
                    state.handle_display(event, &queue);
                }
                state.flush_damage();
                connection.flush().map_err(|error| format!("flush scanout commit: {error}"))?;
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
