/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A session client that cuts the file of a virtual keyboard's keymap short while the compositor
//! reads it loses the keymap at most, and the process goes on.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_keymap_shrink -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use pixelflux::ensure_wayland_display;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

/// Keymaps handed over while the file behind them is cut and restored.
const KEYMAPS: usize = 2000;
const LEN: usize = 1 << 16;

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

delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Client: ZwpVirtualKeyboardV1);

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn a_keymap_cut_short_while_it_is_read_costs_the_keymap_alone() {
    let runtime = common::runtime_dir("wl-keymap-shrink");
    // SAFETY: the only test of this binary, before any compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(1280, 720, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let stream = UnixStream::connect(runtime.0.join(&socket)).expect("the socket accepts");
    let conn = Connection::from_socket(stream).expect("a Wayland connection");
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("the globals");
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).expect("wl_seat");
    let keyboards: ZwpVirtualKeyboardManagerV1 =
        globals.bind(&qh, 1..=1, ()).expect("the keyboard manager");
    let keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());

    let file = Arc::new(tempfile::tempfile().expect("a keymap file"));
    let done = Arc::new(AtomicBool::new(false));
    let cutter = thread::spawn({
        let (file, done) = (file.clone(), done.clone());
        move || {
            while !done.load(Ordering::Relaxed) {
                file.write_all_at(&[b' '; LEN], 0)
                    .expect("the file is restored");
                file.set_len(0).expect("the file is cut");
            }
            file.write_all_at(&[b' '; LEN], 0)
                .expect("the file is restored");
        }
    });
    let size = u32::try_from(LEN).expect("a small keymap");
    for n in 0..KEYMAPS {
        keyboard.keymap(1, file.as_fd(), size);
        queue
            .roundtrip(&mut Client)
            .unwrap_or_else(|e| panic!("the compositor answers keymap {n}: {e:?}"));
    }
    done.store(true, Ordering::Relaxed);
    cutter.join().expect("the cutting thread");
}
