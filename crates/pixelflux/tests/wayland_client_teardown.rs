/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A client that dies with the pointer over a subsurface of its window takes nothing down with
//! it: the compositor goes on serving the next client.
//!
//! libwayland destroys a dead client's objects in id order after it has unlinked the client, so
//! a destructor that moves the seat's focus runs while the client's later objects (here its
//! pointer and the subsurface the pointer is over, made after the toplevel, as a nested
//! compositor makes them) are still there to be named, and an event naming them must not be
//! sent: wayland-backend aborts the process on one.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_client_teardown -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pixelflux::{ScreenCapture, ensure_wayland_display};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// How long the compositor may take over one step before it counts as gone.
const ANSWER: Duration = Duration::from_secs(5);

/// What the dying client has been told.
#[derive(Default)]
struct Client {
    /// The serial of the last `xdg_surface.configure`, until it is acked.
    configure: Option<u32>,
    /// The size the last `xdg_toplevel.configure` asked for.
    size: (i32, i32),
    /// The surface the pointer last entered.
    entered: Option<wl_surface::WlSurface>,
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

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Client {
    fn event(
        client: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            client.size = (width, height);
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
        if let wl_pointer::Event::Enter { surface, .. } = event {
            client.entered = Some(surface);
        }
    }
}

delegate_noop!(Client: wl_compositor::WlCompositor);
delegate_noop!(Client: wl_subcompositor::WlSubcompositor);
delegate_noop!(Client: wl_subsurface::WlSubsurface);
delegate_noop!(Client: wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore wl_keyboard::WlKeyboard);

/// Maps a toplevel covered by a subsurface, its pointer and keyboard made after the toplevel,
/// says `mapped` on `steps`, waits for the pointer to enter the subsurface, says `entered`, and
/// hangs up without destroying anything.
fn die_under_the_pointer(stream: UnixStream, steps: &mpsc::Sender<&'static str>) -> String {
    let hangup = stream.try_clone().expect("the socket clones");
    let conn = Connection::from_socket(stream).expect("a Wayland connection");
    let (globals, mut queue) = match registry_queue_init::<Client>(&conn) {
        Ok(init) => init,
        Err(e) => return format!("{e:?}"),
    };
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=4, ()).expect("wl_compositor");
    let subcompositor: wl_subcompositor::WlSubcompositor =
        globals.bind(&qh, 1..=1, ()).expect("wl_subcompositor");
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ()).expect("xdg_wm_base");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=5, ()).expect("wl_seat");

    let mut client = Client::default();
    let window = compositor.create_surface(&qh, ());
    let role = base.get_xdg_surface(&window, &qh, ());
    let toplevel = role.get_toplevel(&qh, ());
    window.commit();
    while client.configure.is_none() {
        if let Err(e) = queue.blocking_dispatch(&mut client) {
            return format!("{e:?}");
        }
    }

    let _pointer = seat.get_pointer(&qh, ());
    let _keyboard = seat.get_keyboard(&qh, ());
    let content = compositor.create_surface(&qh, ());
    let _sub = subcompositor.get_subsurface(&content, &window, &qh, ());
    let (width, height) = match client.size {
        (w, h) if w > 0 && h > 0 => (w, h),
        _ => (640, 480),
    };
    let stride = width * 4;
    let pixels = tempfile::tempfile().expect("a pool file");
    pixels
        .set_len(u64::try_from(stride * height).expect("a positive pool size"))
        .expect("the pool file grows");
    let pool = shm.create_pool(pixels.as_fd(), stride * height, &qh, ());
    let back = pool.create_buffer(0, width, height, stride, wl_shm::Format::Xrgb8888, &qh, ());
    let front = pool.create_buffer(0, width, height, stride, wl_shm::Format::Xrgb8888, &qh, ());
    content.attach(Some(&front), 0, 0);
    content.commit();
    role.ack_configure(client.configure.take().expect("a configure"));
    window.attach(Some(&back), 0, 0);
    window.commit();
    if let Err(e) = queue.roundtrip(&mut client) {
        return format!("{e:?}");
    }
    let _ = steps.send("mapped");

    while client.entered.as_ref() != Some(&content) {
        if let Err(e) = queue.blocking_dispatch(&mut client) {
            return format!("{e:?}");
        }
    }
    let _ = steps.send("entered");
    let _ = hangup.shutdown(Shutdown::Both);
    drop((toplevel, role, window, content));
    "hung up".to_owned()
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
fn a_client_that_dies_under_the_pointer_takes_nothing_down_with_it() {
    let runtime = common::runtime_dir("wl-client-teardown");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(640, 480, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    assert!(!socket.is_empty(), "the compositor published no socket");
    let path = runtime.0.join(&socket);
    let capture = ScreenCapture::new();

    let stream = UnixStream::connect(&path).expect("the compositor's socket accepts");
    let (steps, step) = mpsc::channel();
    let (ended, end) = mpsc::channel();
    thread::spawn(move || {
        let _ = ended.send(die_under_the_pointer(stream, &steps));
    });
    assert_eq!(step.recv_timeout(ANSWER), Ok("mapped"), "the window maps");
    capture
        .inject_mouse_move(320.0, 240.0)
        .expect("the pointer moves");
    assert_eq!(
        step.recv_timeout(ANSWER),
        Ok("entered"),
        "the pointer enters the subsurface"
    );
    let outcome = end.recv_timeout(ANSWER);
    println!("dying client: {outcome:?}");
    assert_eq!(outcome.as_deref(), Ok("hung up"), "the client hangs up");
    assert!(answers(&path), "the compositor serves the next client");
}
