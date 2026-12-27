/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A session client that commits its cursor surface faster than the pointer image is encoded has
//! the newest image alone kept for the callback, and none of the shared memory around it.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_cursor_flood -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use pixelflux::sink::CursorImage;
use pixelflux::{ScreenCapture, ensure_wayland_display};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// How long the compositor may take over one step before it counts as gone.
const ANSWER: Duration = Duration::from_secs(60);
/// The pool the cursors lie in, and how many are committed in a row.
const POOL: i32 = 16 << 20;
const COMMITS: i32 = 300;
/// The side of a cursor, the largest the callback is given.
const SIDE: i32 = 1024;

/// What the client has been told.
#[derive(Default)]
struct Client {
    /// The serial of the last `xdg_surface.configure`, until it is acked.
    configure: Option<u32>,
    /// The serial of the pointer's last entry.
    entered: Option<u32>,
}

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

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(
        _: &mut Self,
        base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
    fn event(
        client: &mut Self,
        _: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            client.configure = Some(serial);
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Client {
    fn event(
        client: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Enter { serial, .. } = event {
            client.entered = Some(serial);
        }
    }
}

delegate_noop!(Client: wl_compositor::WlCompositor);
delegate_noop!(Client: wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);

/// This process's peak resident memory in MiB.
fn peak() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("the process's status");
    let line = status.lines().find(|l| l.starts_with("VmHWM:"));
    let kib = line.and_then(|l| l.split_whitespace().nth(1)?.parse::<usize>().ok());
    kib.expect("a peak") / 1024
}

/// Maps a window, says so on `mapped`, and once the pointer is in it commits `COMMITS` cursors,
/// no two alike. Returns the peak memory before them and after.
fn flood(stream: UnixStream, mapped: &mpsc::Sender<()>) -> (usize, usize) {
    let conn = Connection::from_socket(stream).expect("a Wayland connection");
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("the globals");
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=4, ()).expect("wl_compositor");
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ()).expect("xdg_wm_base");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=5, ()).expect("wl_seat");
    let mut client = Client::default();

    let pixels = tempfile::tempfile().expect("a pool file");
    let noise: Vec<u8> = (0..POOL as u32 / 4)
        .flat_map(|n| (n.wrapping_mul(2_654_435_761) ^ (n >> 7)).to_ne_bytes())
        .collect();
    pixels.write_all_at(&noise, 0).expect("the pool fills");
    let pool = shm.create_pool(pixels.as_fd(), POOL, &qh, ());
    let format = wl_shm::Format::Argb8888;

    let window = compositor.create_surface(&qh, ());
    let role = base.get_xdg_surface(&window, &qh, ());
    let _toplevel = role.get_toplevel(&qh, ());
    window.commit();
    while client.configure.is_none() {
        queue.blocking_dispatch(&mut client).expect("a configure");
    }
    role.ack_configure(client.configure.take().expect("a configure"));
    let pointer = seat.get_pointer(&qh, ());
    let back = pool.create_buffer(0, 640, 480, 640 * 4, format, &qh, ());
    window.attach(Some(&back), 0, 0);
    window.commit();
    queue.roundtrip(&mut client).expect("the window maps");
    mapped.send(()).expect("the test waits");
    while client.entered.is_none() {
        queue.blocking_dispatch(&mut client).expect("the pointer");
    }

    let cursor = compositor.create_surface(&qh, ());
    pointer.set_cursor(client.entered.expect("a serial"), Some(&cursor), 0, 0);
    let before = peak();
    for n in 0..COMMITS {
        let sprite = pool.create_buffer(n * 4, SIDE, SIDE, SIDE * 4, format, &qh, ());
        cursor.attach(Some(&sprite), 0, 0);
        cursor.commit();
        queue.roundtrip(&mut client).expect("the cursor is taken");
        sprite.destroy();
    }
    (before, peak())
}

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn a_client_flooding_its_cursor_costs_the_newest_image_alone() {
    let runtime = common::runtime_dir("wl-cursor-flood");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(640, 480, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let capture = ScreenCapture::new();
    let images = Arc::new(AtomicUsize::new(0));
    let seen = images.clone();
    let sink = move |image: CursorImage| {
        if image.kind == "png" {
            seen.fetch_add(1, Ordering::Relaxed);
        }
    };
    capture
        .set_cursor_sink(Some(Arc::new(sink)))
        .expect("the sink is taken");

    let stream = UnixStream::connect(runtime.0.join(&socket)).expect("the socket accepts");
    let (tell, mapped) = mpsc::channel();
    let client = thread::spawn(move || flood(stream, &tell));
    mapped.recv_timeout(ANSWER).expect("the window maps");
    capture
        .inject_mouse_move(320.0, 240.0)
        .expect("the pointer moves");
    let (before, after) = client.join().expect("the client commits to its end");
    println!("peak {before} MiB, then {after} MiB over {COMMITS} commits");
    assert!(
        after - before < 256,
        "{} MiB of cursors kept",
        after - before
    );
    let shown = images.load(Ordering::Relaxed);
    assert!(shown > 0, "the callback is given the cursor");
}
