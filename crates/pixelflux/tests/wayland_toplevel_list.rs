/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A window hidden and shown again is listed again: an application that destroys its toplevel
//! and makes another on the same surface is in `ext_foreign_toplevel_list_v1` under a new
//! handle, the first one closed.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_toplevel_list -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::os::unix::net::UnixStream;

use pixelflux::ensure_wayland_display;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_compositor, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// How many windows the list has announced and closed.
#[derive(Debug, Default, PartialEq)]
struct Client {
    listed: usize,
    closed: usize,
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

impl Dispatch<ExtForeignToplevelListV1, ()> for Client {
    fn event(
        client: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { .. } = event {
            client.listed += 1;
        }
    }

    event_created_child!(Client, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for Client {
    fn event(
        client: &mut Self,
        _: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_handle_v1::Event::Closed = event {
            client.closed += 1;
        }
    }
}

delegate_noop!(Client: wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Client: ignore xdg_surface::XdgSurface);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn a_window_shown_again_on_its_surface_is_listed_again() {
    let runtime = common::runtime_dir("wl-toplevel-list");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(640, 480, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let stream = UnixStream::connect(runtime.0.join(&socket)).expect("the socket accepts");
    let conn = Connection::from_socket(stream).expect("a Wayland connection");
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("the globals");
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=4, ()).expect("wl_compositor");
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ()).expect("xdg_wm_base");
    let _list: ExtForeignToplevelListV1 = globals.bind(&qh, 1..=1, ()).expect("the toplevel list");

    let mut client = Client::default();
    let window = compositor.create_surface(&qh, ());
    for shown in 1..=3 {
        let role = base.get_xdg_surface(&window, &qh, ());
        let toplevel = role.get_toplevel(&qh, ());
        window.commit();
        queue.roundtrip(&mut client).expect("the window shows");
        assert_eq!((client.listed, client.closed), (shown, shown - 1));
        toplevel.destroy();
        role.destroy();
        queue.roundtrip(&mut client).expect("the window hides");
        assert_eq!((client.listed, client.closed), (shown, shown));
    }
}
