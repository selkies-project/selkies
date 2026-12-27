/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A session client that shrinks the file behind its `wl_shm` pool while a software capture
//! encodes its buffer where it lies loses that frame, and the process goes on.
//!
//! The encoders read a frame on threads of their own, where a read past the end of the file
//! raises SIGBUS outside smithay's guard, which covers the thread that took the buffer alone.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_shm_shrink -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pixelflux::encoders::Codec;
use pixelflux::sink::Frame;
use pixelflux::{CaptureSettings, ScreenCapture, ensure_wayland_display};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

const WIDTH: i32 = 1280;
const HEIGHT: i32 = 720;
/// How long the compositor may take over one step before it counts as gone.
const ANSWER: Duration = Duration::from_secs(5);
/// Buffers whose file is cut short while the capture has them.
const SHRUNK: usize = 60;

/// What the client has been told.
#[derive(Default)]
struct Client {
    /// The serial of the last `xdg_surface.configure`, until it is acked.
    configure: Option<u32>,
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

delegate_noop!(Client: wl_compositor::WlCompositor);
delegate_noop!(Client: wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);

/// Maps a window over the whole output, then hands the compositor `SHRUNK` buffers in turn, each
/// in a pool of its own whose file is cut to nothing right after the commit.
fn shrink_under_the_capture(stream: UnixStream) -> Result<(), String> {
    let conn = Connection::from_socket(stream).map_err(|e| format!("{e:?}"))?;
    let (globals, mut queue) =
        registry_queue_init::<Client>(&conn).map_err(|e| format!("{e:?}"))?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=4, ()).expect("wl_compositor");
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ()).expect("xdg_wm_base");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");

    let mut client = Client::default();
    let window = compositor.create_surface(&qh, ());
    let role = base.get_xdg_surface(&window, &qh, ());
    let _toplevel = role.get_toplevel(&qh, ());
    window.commit();
    for turn in 0..SHRUNK {
        while turn == 0 && client.configure.is_none() {
            queue
                .blocking_dispatch(&mut client)
                .map_err(|e| format!("{e:?}"))?;
        }
        if let Some(serial) = client.configure.take() {
            role.ack_configure(serial);
        }
        let size = WIDTH * 4 * HEIGHT;
        let pixels = tempfile::tempfile().expect("a pool file");
        pixels
            .set_len(u64::try_from(size).expect("a positive pool size"))
            .expect("the pool file grows");
        let pool = shm.create_pool(pixels.as_fd(), size, &qh, ());
        let buffer = pool.create_buffer(
            0,
            WIDTH,
            HEIGHT,
            WIDTH * 4,
            wl_shm::Format::Xrgb8888,
            &qh,
            (),
        );
        window.attach(Some(&buffer), 0, 0);
        window.damage(0, 0, WIDTH, HEIGHT);
        window.commit();
        queue.roundtrip(&mut client).map_err(|e| format!("{e:?}"))?;
        // The first frames map the window whole.
        if turn > 5 {
            pixels.set_len(0).expect("the pool file shrinks");
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Whether a fresh client's round trip is answered within [`ANSWER`].
fn answers(socket: &Path) -> bool {
    let stream = UnixStream::connect(socket).expect("the compositor's socket accepts");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let conn = Connection::from_socket(stream).expect("a Wayland connection");
        let ok = registry_queue_init::<Client>(&conn)
            .is_ok_and(|(_, mut queue)| queue.roundtrip(&mut Client::default()).is_ok());
        let _ = tx.send(ok);
    });
    rx.recv_timeout(ANSWER).unwrap_or(false)
}

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn a_pool_shrunk_under_a_software_capture_costs_its_frame_alone() {
    let runtime = common::runtime_dir("wl-shm-shrink");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(WIDTH, HEIGHT, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let path = runtime.0.join(&socket);
    let delivered = Arc::new(AtomicUsize::new(0));
    let sink = {
        let delivered = delivered.clone();
        move |frames: Vec<Frame>| {
            delivered.fetch_add(frames.len(), Ordering::Relaxed);
        }
    };
    let capture = ScreenCapture::new();
    capture
        .start_capture(
            Arc::new(sink),
            CaptureSettings {
                width: WIDTH,
                height: HEIGHT,
                codec: Codec::Jpeg,
                target_fps: 60.0,
                use_cpu: true,
                use_wayland: Some(true),
                ..CaptureSettings::default()
            },
        )
        .expect("the capture starts");

    let stream = UnixStream::connect(&path).expect("the compositor's socket accepts");
    let (ended, end) = mpsc::channel();
    thread::spawn(move || {
        let _ = ended.send(shrink_under_the_capture(stream));
    });
    let outcome = end.recv_timeout(4 * ANSWER);
    println!(
        "client: {outcome:?}, stripes {}",
        delivered.load(Ordering::Relaxed)
    );
    assert_eq!(outcome, Ok(Ok(())), "the client draws to its end");
    assert!(answers(&path), "the compositor serves the next client");
}
