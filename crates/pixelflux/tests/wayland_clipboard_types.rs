/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A copy handed to the compositor under a type no Wayland string can hold, one with a NUL byte
//! in it, is refused and leaves the compositor and its clipboard as they were.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_clipboard_types -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pixelflux::{ScreenCapture, ensure_wayland_display};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
};

/// How long the compositor may take to answer a client before it counts as gone.
const ANSWER: Duration = Duration::from_secs(5);

/// The types a clipboard manager has been offered.
#[derive(Default)]
struct Client {
    mimes: Vec<String>,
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

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for Client {
    fn event(
        _: &mut Self,
        _: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        _: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    wayland_client::event_created_child!(Client, ext_data_control_device_v1::ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for Client {
    fn event(
        client: &mut Self,
        _: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            client.mimes.push(mime_type);
        }
    }
}

delegate_noop!(Client: ext_data_control_manager_v1::ExtDataControlManagerV1);
delegate_noop!(Client: ignore wl_seat::WlSeat);

/// The types a clipboard manager that connects to `socket` now is offered, or `None` where the
/// compositor does not answer it.
fn offered(socket: &Path) -> Option<Vec<String>> {
    let stream = UnixStream::connect(socket).ok()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let conn = Connection::from_socket(stream).expect("a Wayland connection");
        let mimes = registry_queue_init::<Client>(&conn)
            .ok()
            .and_then(|(globals, mut queue)| {
                let qh = queue.handle();
                let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).expect("wl_seat");
                let manager: ext_data_control_manager_v1::ExtDataControlManagerV1 = globals
                    .bind(&qh, 1..=1, ())
                    .expect("ext_data_control_manager_v1");
                let _device = manager.get_data_device(&seat, &qh, ());
                let mut client = Client::default();
                queue.roundtrip(&mut client).ok()?;
                Some(client.mimes)
            });
        let _ = tx.send(mimes);
    });
    rx.recv_timeout(ANSWER).ok().flatten()
}

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn a_copy_under_a_type_with_a_nul_byte_is_refused() {
    let runtime = common::runtime_dir("wl-clipboard-types");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(640, 480, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let path = runtime.0.join(&socket);
    let capture = ScreenCapture::new();
    let copy = |mime: &str| capture.set_clipboard(vec![(mime.to_string(), b"copy".to_vec())]);

    copy("image/png").expect("a copy");
    assert_eq!(offered(&path), Some(vec!["image/png".to_string()]));
    let refused = copy("image/png\0");
    assert_eq!(
        offered(&path),
        Some(vec!["image/png".to_string()]),
        "the compositor answers, its clipboard as it was"
    );
    println!("{refused:?}");
    assert!(refused.is_err(), "the caller is told");
}
