/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An X11 window titled with a NUL byte, which X11's counted strings may hold and a Wayland string
//! may not, does not take the compositor down.
//!
//! Needs Xwayland on PATH. A binary of its own, the compositor being one per process, and ignored
//! where cargo runs every test at once: `cargo test -p pixelflux --test wayland_x11_strings --
//! --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pixelflux::{ensure_wayland_display, start_xwayland};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1, zwlr_foreign_toplevel_manager_v1,
};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, PropMode, WindowClass};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// How long the compositor may take over one step before it counts as gone.
const ANSWER: Duration = Duration::from_secs(10);

/// What a taskbar has been told.
#[derive(Default)]
struct Client {
    titles: Vec<String>,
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

impl Dispatch<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, ()> for Client {
    fn event(
        _: &mut Self,
        _: &zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        _: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    wayland_client::event_created_child!(Client, zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()> for Client {
    fn event(
        client: &mut Self,
        _: &zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_handle_v1::Event::Title { title } = event {
            client.titles.push(title);
        }
    }
}

/// Maps a window titled `title` and keeps it until the server goes.
fn x11_client(display: u32, title: &[u8]) {
    let (conn, screen) =
        RustConnection::connect(Some(&format!(":{display}"))).expect("Xwayland accepts");
    let root = conn.setup().roots[screen].root;
    let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
    let window = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        64,
        64,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new(),
    )
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        window,
        atom(b"_NET_WM_NAME"),
        atom(b"UTF8_STRING"),
        title,
    )
    .unwrap();
    conn.map_window(window).unwrap();
    conn.flush().unwrap();
    while conn.wait_for_event().is_ok() {}
}

/// The first title a taskbar on `socket` is told of the X11 client's window.
fn told_title(socket: &Path, display: u32) -> Result<String, String> {
    let stream = UnixStream::connect(socket).expect("the compositor's socket accepts");
    let conn = Connection::from_socket(stream).map_err(|e| format!("{e:?}"))?;
    let (globals, mut queue) =
        registry_queue_init::<Client>(&conn).map_err(|e| format!("{e:?}"))?;
    let qh = queue.handle();
    let _taskbar: zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1 = globals
        .bind(&qh, 1..=3, ())
        .expect("zwlr_foreign_toplevel_manager_v1");
    let mut client = Client::default();
    queue.roundtrip(&mut client).map_err(|e| format!("{e:?}"))?;
    thread::spawn(move || x11_client(display, b"front\0back"));
    while client.titles.is_empty() {
        queue
            .blocking_dispatch(&mut client)
            .map_err(|e| format!("{e:?}"))?;
    }
    Ok(client.titles.remove(0))
}

#[test]
#[ignore = "starts the in-process Wayland compositor and Xwayland"]
fn an_x11_title_with_a_nul_byte_reaches_wayland_clients_up_to_it() {
    let runtime = common::runtime_dir("wl-x11-strings");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(640, 480, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let (notify, started) = mpsc::channel();
    start_xwayland(Some(notify)).expect("Xwayland starts");
    let display = started.recv_timeout(3 * ANSWER).expect("Xwayland is ready");

    let path = runtime.0.join(&socket);
    let (tell, told) = mpsc::channel();
    thread::spawn(move || tell.send(told_title(&path, display)));
    let title = told
        .recv_timeout(3 * ANSWER)
        .expect("the compositor answers");
    assert_eq!(title.as_deref(), Ok("front"), "a title ends at its NUL");
}
