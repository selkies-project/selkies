/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A session client that nests subsurfaces or popups past what the compositor walks is ended with a
//! protocol error, whichever end it builds a chain of subsurfaces from, and the compositor goes on.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_subsurface_depth -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::os::unix::net::UnixStream;
use std::path::Path;

use pixelflux::ensure_wayland_display;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_compositor, wl_registry, wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};

#[derive(Default)]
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

delegate_noop!(Client: wl_compositor::WlCompositor);
delegate_noop!(Client: wl_subcompositor::WlSubcompositor);
delegate_noop!(Client: wl_subsurface::WlSubsurface);
delegate_noop!(Client: ignore wl_surface::WlSurface);

delegate_noop!(Client: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Client: xdg_positioner::XdgPositioner);
delegate_noop!(Client: ignore xdg_surface::XdgSurface);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore xdg_popup::XdgPopup);

/// Whether the compositor still answers a client that opens a window and `depth` popups, each the
/// child of the one before.
fn popups(socket: &Path, depth: usize) -> bool {
    let stream = UnixStream::connect(socket).expect("the compositor's socket accepts");
    let conn = Connection::from_socket(stream).expect("a Wayland connection");
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("the globals");
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=4, ()).expect("wl_compositor");
    let shell: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ()).expect("xdg_wm_base");
    let window = compositor.create_surface(&qh, ());
    let mut parent = shell.get_xdg_surface(&window, &qh, ());
    parent.get_toplevel(&qh, ());
    window.commit();
    let place = shell.create_positioner(&qh, ());
    place.set_size(10, 10);
    place.set_anchor_rect(0, 0, 1, 1);
    for _ in 0..depth {
        let popup = shell.get_xdg_surface(&compositor.create_surface(&qh, ()), &qh, ());
        popup.get_popup(Some(&parent), &place, &qh, ());
        parent = popup;
    }
    window.commit();
    queue.roundtrip(&mut Client).is_ok()
}

/// Whether the compositor still answers a client that commits a chain of `depth` surfaces, each
/// the subsurface of the one before, joined from the root down or from the far end up.
fn nested(socket: &Path, depth: usize, down: bool) -> bool {
    let stream = UnixStream::connect(socket).expect("the compositor's socket accepts");
    let conn = Connection::from_socket(stream).expect("a Wayland connection");
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("the globals");
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=4, ()).expect("wl_compositor");
    let subs: wl_subcompositor::WlSubcompositor =
        globals.bind(&qh, 1..=1, ()).expect("wl_subcompositor");
    let surfaces: Vec<_> = (0..depth)
        .map(|_| compositor.create_surface(&qh, ()))
        .collect();
    let mut joints: Vec<_> = surfaces.windows(2).collect();
    if !down {
        joints.reverse();
    }
    for (n, joint) in joints.into_iter().enumerate() {
        subs.get_subsurface(&joint[1], &joint[0], &qh, ());
        if n % 500 == 499 && queue.roundtrip(&mut Client).is_err() {
            return false;
        }
    }
    for surface in surfaces.iter().rev() {
        surface.commit();
    }
    queue.roundtrip(&mut Client).is_ok()
}

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn a_client_nesting_subsurfaces_without_end_is_ended_alone() {
    let runtime = common::runtime_dir("wl-subsurface-depth");
    // SAFETY: the only test of this binary, before any compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(1280, 720, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let path = runtime.0.join(&socket);
    for down in [true, false] {
        assert!(!nested(&path, 5_000, down), "5000 deep, downwards {down}");
        assert!(nested(&path, 100, down), "100 deep, downwards {down}");
        assert!(!nested(&path, 101, down), "101 deep, downwards {down}");
    }
    assert!(!popups(&path, 1_000), "1000 popups deep");
    assert!(popups(&path, 100), "100 popups deep");
    assert!(!popups(&path, 101), "101 popups deep");
    assert!(
        nested(&path, 2, true),
        "the compositor serves the next client"
    );
}
