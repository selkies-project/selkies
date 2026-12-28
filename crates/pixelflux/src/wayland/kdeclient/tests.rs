/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Screens grown and arranged on a stand-in for a nested KWin, which announces its output devices
//! as KWin 6.7 and later do (a registry) or as earlier ones do (a global each).

use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use wayland_server::backend::{ClientData, ClientId, GlobalId};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
};

use super::{add_screen, list_screens, remove_screen, set_screen_layout};
use proto::cast::zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1};
use proto::cast::zkde_screencast_unstable_v1::{self, ZkdeScreencastUnstableV1};
use proto::device::kde_output_device_mode_v2::KdeOutputDeviceModeV2;
use proto::device::kde_output_device_registry_v2::KdeOutputDeviceRegistryV2;
use proto::device::kde_output_device_v2::KdeOutputDeviceV2;
use proto::management::kde_output_configuration_v2::{self, KdeOutputConfigurationV2};
use proto::management::kde_output_management_v2::{self, KdeOutputManagementV2};

/// The server side of the protocols `kdeproto` has the client side of.
#[allow(
    missing_docs,
    non_upper_case_globals,
    unused_imports,
    dead_code,
    clippy::all
)]
mod proto {
    pub mod device {
        use wayland_server;
        use wayland_server::protocol::*;

        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("./protocols/kde-output-device-v2.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("./protocols/kde-output-device-v2.xml");
    }

    pub mod management {
        use wayland_server;
        use wayland_server::protocol::*;

        use super::device::*;

        pub mod __interfaces {
            use super::super::device::__interfaces::*;
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("./protocols/kde-output-management-v2.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("./protocols/kde-output-management-v2.xml");
    }

    pub mod cast {
        use wayland_server;
        use wayland_server::protocol::*;

        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("./protocols/screencast.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("./protocols/screencast.xml");
    }
}

/// How the stand-in announces its output devices.
#[derive(Clone, Copy, PartialEq)]
enum Announce {
    Registry,
    Globals,
}

/// One output, with the global that announces it where each has its own.
struct Output {
    name: String,
    pos: (i32, i32),
    size: (i32, i32),
    global: Option<GlobalId>,
}

/// The stand-in's state. Devices and streams carry the index of their output, so an output that
/// is gone leaves its place empty.
struct Kwin {
    dh: DisplayHandle,
    announce: Announce,
    outputs: Vec<Option<Output>>,
}

impl Kwin {
    /// Add an output, as a global of its own where devices are announced so, and return its index.
    fn plug(&mut self, name: &str, size: (i32, i32)) -> usize {
        let index = self.outputs.len();
        let global = (self.announce == Announce::Globals).then(|| {
            self.dh
                .create_global::<Self, KdeOutputDeviceV2, usize>(20, index)
        });
        self.outputs.push(Some(Output {
            name: name.to_string(),
            pos: (0, 0),
            size,
            global,
        }));
        index
    }

    /// Remove an output. Its global is disabled and not removed, since a client may be binding it.
    fn unplug(&mut self, index: usize) {
        if let Some(global) = self.outputs[index].take().and_then(|o| o.global) {
            self.dh.disable_global::<Self>(global);
        }
    }
}

impl Output {
    /// Send this output's state to a device just announced.
    fn describe(&self, dh: &DisplayHandle, client: &Client, dev: &KdeOutputDeviceV2) {
        let ((x, y), (w, h)) = (self.pos, self.size);
        dev.geometry(x, y, 0, 0, 0, "KDE".into(), self.name.clone(), 0);
        dev.scale(1.0);
        dev.name(self.name.clone());
        let mode = client
            .create_resource::<KdeOutputDeviceModeV2, (), Kwin>(dh, dev.version(), ())
            .unwrap();
        dev.mode(&mode);
        mode.size(w, h);
        dev.current_mode(&mode);
        dev.enabled(1);
        dev.done();
    }
}

impl GlobalDispatch<KdeOutputDeviceV2, usize> for Kwin {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<KdeOutputDeviceV2>,
        index: &usize,
        init: &mut DataInit<'_, Self>,
    ) {
        let dev = init.init(resource, *index);
        if let Some(output) = &state.outputs[*index] {
            output.describe(dh, client, &dev);
        }
    }
}

/// Each binding is also told of an output that is unplugged while the client reads the devices.
impl GlobalDispatch<KdeOutputDeviceRegistryV2, ()> for Kwin {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<KdeOutputDeviceRegistryV2>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let registry = init.init(resource, ());
        let announce = |index, output: &Output| {
            let dev = client
                .create_resource::<KdeOutputDeviceV2, usize, Self>(dh, registry.version(), index)
                .unwrap();
            registry.output(&dev);
            output.describe(dh, client, &dev);
            dev
        };
        for (index, output) in state.outputs.iter().enumerate() {
            if let Some(output) = output {
                announce(index, output);
            }
        }
        let unplugged = Output {
            name: "HDMI-A-1".to_string(),
            pos: (0, 0),
            size: (800, 600),
            global: None,
        };
        announce(usize::MAX, &unplugged).removed();
    }
}

/// A global whose binding sends nothing.
macro_rules! quiet_global {
    ($t:ty) => {
        impl GlobalDispatch<$t, ()> for Kwin {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<$t>,
                _: &(),
                init: &mut DataInit<'_, Self>,
            ) {
                init.init(resource, ());
            }
        }
    };
}
quiet_global!(KdeOutputManagementV2);
quiet_global!(ZkdeScreencastUnstableV1);

/// An object whose requests change nothing here.
macro_rules! quiet_requests {
    ($t:ty, $data:ty) => {
        impl Dispatch<$t, $data> for Kwin {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &$t,
                _: <$t as Resource>::Request,
                _: &$data,
                _: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
            }
        }
    };
}
quiet_requests!(KdeOutputDeviceRegistryV2, ());
quiet_requests!(KdeOutputDeviceV2, usize);
quiet_requests!(KdeOutputDeviceModeV2, ());

/// A stream's output lives as long as the stream, which ends by a request or with its client.
impl Dispatch<ZkdeScreencastStreamUnstableV1, usize> for Kwin {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZkdeScreencastStreamUnstableV1,
        _: zkde_screencast_stream_unstable_v1::Request,
        _: &usize,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &ZkdeScreencastStreamUnstableV1, index: &usize) {
        state.unplug(*index);
    }
}

impl Dispatch<ZkdeScreencastUnstableV1, ()> for Kwin {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZkdeScreencastUnstableV1,
        request: zkde_screencast_unstable_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let zkde_screencast_unstable_v1::Request::StreamVirtualOutput {
            stream,
            name,
            width,
            height,
            ..
        } = request
        {
            let index = state.plug(&name, (width, height));
            init.init(stream, index).created(1);
        }
    }
}

impl Dispatch<KdeOutputManagementV2, ()> for Kwin {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &KdeOutputManagementV2,
        request: kde_output_management_v2::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let kde_output_management_v2::Request::CreateConfiguration { id } = request {
            init.init(id, ());
        }
    }
}

impl Dispatch<KdeOutputConfigurationV2, ()> for Kwin {
    fn request(
        state: &mut Self,
        _: &Client,
        config: &KdeOutputConfigurationV2,
        request: kde_output_configuration_v2::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            kde_output_configuration_v2::Request::Position { outputdevice, x, y } => {
                let index = *outputdevice.data::<usize>().unwrap();
                state.outputs[index].as_mut().unwrap().pos = (x, y);
            }
            kde_output_configuration_v2::Request::Apply => config.applied(),
            _ => {}
        }
    }
}

/// What the display keeps of a connected client: nothing.
struct Peer;
impl ClientData for Peer {}

/// The stand-in on a socket of its own, served by a thread until dropped.
struct Session {
    path: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

impl Session {
    /// Bind a socket in a directory of its own and serve a KWin with one output on it from a
    /// thread, which dropping the session stops and joins.
    fn start(announce: Announce) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wayland-kwin");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut display = Display::<Kwin>::new().unwrap();
            let mut dh = display.handle();
            let mut kwin = Kwin {
                dh: dh.clone(),
                announce,
                outputs: Vec::new(),
            };
            if announce == Announce::Registry {
                dh.create_global::<Kwin, KdeOutputDeviceRegistryV2, ()>(25, ());
            }
            dh.create_global::<Kwin, KdeOutputManagementV2, ()>(20, ());
            dh.create_global::<Kwin, ZkdeScreencastUnstableV1, ()>(4, ());
            kwin.plug("WL-0", (1920, 1080));
            while !stopped.load(Ordering::Relaxed) {
                if let Ok((stream, _)) = listener.accept() {
                    dh.insert_client(stream, Arc::new(Peer)).unwrap();
                }
                display.dispatch_clients(&mut kwin).unwrap();
                display.flush_clients().unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            path: path.to_str().unwrap().to_string(),
            stop,
            thread: Some(thread),
            _dir: dir,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let served = self.thread.take().unwrap().join();
        if !std::thread::panicking() {
            served.unwrap();
        }
    }
}

/// Grow a screen named `name`, find it beside the first one, lay the two out, and remove it.
fn grows_arranges_and_removes(announce: Announce, name: &str) {
    let session = Session::start(announce);
    add_screen(&session.path, name, (1280, 720), 1.0).unwrap();
    assert_eq!(
        list_screens(&session.path).unwrap(),
        vec![
            ("WL-0".to_string(), 0, 0, 1920, 1080),
            (name.to_string(), 0, 0, 1280, 720),
        ]
    );
    let rects = [(0, 0, 1920, 1080), (1920, 0, 1280, 720)];
    assert_eq!(set_screen_layout(&session.path, &rects), Ok(2));
    assert_eq!(
        list_screens(&session.path).unwrap()[1],
        (name.to_string(), 1920, 0, 1280, 720)
    );
    assert!(remove_screen(name));
    assert_eq!(
        list_screens(&session.path).unwrap(),
        vec![("WL-0".to_string(), 0, 0, 1920, 1080)]
    );
}

#[test]
fn a_screen_grows_where_a_registry_announces_the_devices() {
    grows_arranges_and_removes(Announce::Registry, "SELKIES-2");
}

#[test]
fn a_screen_grows_where_each_device_is_a_global() {
    grows_arranges_and_removes(Announce::Globals, "SELKIES-3");
}
