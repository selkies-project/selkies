/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A session client that sends the compositor a malformed `wl_shm_pool.resize` is disconnected
//! with a protocol error, and the compositor goes on serving every other client.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_shm_pool -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pixelflux::ensure_wayland_display;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, QueueHandle};

/// How long one client's round trip may take before the compositor counts as gone.
const ANSWER: Duration = Duration::from_secs(5);

struct Client;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Client {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for Client {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for Client {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Connects to `socket`, creates a one-page pool, resizes it to `size`, and returns how the
/// round trip after it ended, or `None` where the compositor did not answer in time.
fn resize_pool(socket: &Path, size: i32) -> Option<String> {
    let stream = UnixStream::connect(socket).expect("the compositor's socket accepts");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let conn = Connection::from_socket(stream).expect("a Wayland connection");
        let outcome = registry_queue_init::<Client>(&conn)
            .map_err(|e| format!("{e:?}"))
            .and_then(|(globals, mut queue)| {
                let qh = queue.handle();
                let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm is offered");
                let page = tempfile::tempfile().expect("a pool file");
                page.set_len(4096).expect("the pool file grows");
                let pool = shm.create_pool(page.as_fd(), 4096, &qh, ());
                pool.resize(size);
                queue
                    .roundtrip(&mut Client)
                    .map(|_| "answered".to_owned())
                    .map_err(|e| format!("{e:?}"))
            });
        let _ = tx.send(outcome.unwrap_or_else(|e| e));
    });
    rx.recv_timeout(ANSWER).ok()
}

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn a_malformed_pool_resize_ends_that_client_and_no_other() {
    let runtime = common::runtime_dir("wl-shm-pool");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(640, 480, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    assert!(!socket.is_empty(), "the compositor published no socket");
    let path = runtime.0.join(&socket);

    let zero = resize_pool(&path, 0);
    println!("resize to 0: {zero:?}");
    assert!(
        zero.as_deref()
            .is_some_and(|o| o.contains("invalid wl_shm_pool size")),
        "the zero resize is refused with a protocol error, got {zero:?}"
    );

    let after = resize_pool(&path, 8192);
    println!("next client, resize to 8192: {after:?}");
    assert_eq!(
        after.as_deref(),
        Some("answered"),
        "the compositor serves the next client"
    );
}
