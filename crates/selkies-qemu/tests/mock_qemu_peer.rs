// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A VM-free `org.qemu.Display1` peer served over real `zbus` P2P Unix connections.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use selkies_qemu::agent::protocol::{Capabilities, Reader, Writer, kind};
use selkies_qemu::agent::{PORT_NAME, files};
use selkies_qemu::config::{Action, AudioMode, Config, Transport};
use selkies_qemu::dbus::audio::{AudioOut, MICROPHONE_CAPACITY, Microphone};
use selkies_qemu::dbus::chardev::{self, CHARDEV_INTERFACE};
use selkies_qemu::dbus::clipboard::{CLIPBOARD_INTERFACE, CLIPBOARD_PATH};
use selkies_qemu::dbus::display::LISTENER_PATH;
use selkies_qemu::dbus::{
    AUDIO_PATH, KEYBOARD_INTERFACE, MOUSE_INTERFACE, MULTITOUCH_INTERFACE, QemuClient,
    UI_INFO_INTERFACE, console_path, probe,
};
use selkies_qemu::event::{
    CLIPBOARD_MIME_UTF8, CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, DisplayEvent,
    DisplayReceiver, InputEvent, PIXMAN_X8R8G8B8, Screen, TouchKind, display_channel,
};
use tokio::net::UnixListener;
use tokio::sync::{Mutex, OnceCell, mpsc, watch};
use tokio::task::JoinHandle;
use zbus::connection::Builder;
use zbus::{Connection, Guid};

const TEST_TIMEOUT: Duration = Duration::from_secs(20);
const AUDIO_OUT_PATH: &str = "/org/qemu/Display1/AudioOutListener";
const AUDIO_IN_PATH: &str = "/org/qemu/Display1/AudioInListener";
const AUDIO_OUT_INTERFACE: &str = "org.qemu.Display1.AudioOutListener";
const AUDIO_IN_INTERFACE: &str = "org.qemu.Display1.AudioInListener";

#[derive(Debug, Clone, PartialEq)]
enum Observed {
    Registered(String),
    Key {
        console: u32,
        key: u32,
        pressed: bool,
    },
    Absolute {
        console: u32,
        x: u32,
        y: u32,
    },
    Relative {
        console: u32,
        dx: i32,
        dy: i32,
    },
    Button {
        console: u32,
        button: u32,
        pressed: bool,
    },
    Touch {
        console: u32,
        kind: u32,
        slot: u64,
        x: f64,
        y: f64,
    },
    Resize {
        console: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        millimetres: (u16, u16),
    },
    /// What `UIInfo.Apply` was given, sorted.
    Screen(Vec<(String, String)>),
    ClipboardGrab {
        selection: u32,
        serial: u32,
        mimes: Vec<String>,
    },
}

struct MockState {
    control: OnceCell<Connection>,
    listeners: Mutex<HashMap<String, Connection>>,
    observed_tx: mpsc::UnboundedSender<Observed>,
    observed_rx: Mutex<mpsc::UnboundedReceiver<Observed>>,
    guest_clipboard: Mutex<String>,
    /// Whether the guest answers for its clipboard, and how many wait for that.
    guest_is_silent: AtomicBool,
    waiting: AtomicUsize,
}

impl MockState {
    fn new() -> Arc<Self> {
        let (observed_tx, observed_rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            control: OnceCell::new(),
            listeners: Mutex::new(HashMap::new()),
            observed_tx,
            observed_rx: Mutex::new(observed_rx),
            guest_clipboard: Mutex::new(String::new()),
            guest_is_silent: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
        })
    }

    async fn accept_listener(&self, key: String, fd: zbus::OwnedFd) -> zbus::fdo::Result<()> {
        let stream = UnixStream::from(OwnedFd::from(fd));
        // Real QEMU runs G_DBUS_CONNECTION_FLAGS_AUTHENTICATION_SERVER on listener socket pairs.
        let connection = Builder::unix_stream(stream)
            .server(Guid::generate())
            .p2p()
            .build()
            .await
            .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))?;
        self.listeners.lock().await.insert(key.clone(), connection);
        self.observed_tx
            .send(Observed::Registered(key))
            .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))?;
        Ok(())
    }

    async fn listener(&self, key: &str) -> Connection {
        self.listeners
            .lock()
            .await
            .get(key)
            .unwrap_or_else(|| panic!("listener {key} was not registered"))
            .clone()
    }
}

struct Vm {
    consoles: Vec<u32>,
}

#[zbus::interface(name = "org.qemu.Display1.VM")]
impl Vm {
    #[zbus(property, name = "Name")]
    fn name(&self) -> &str {
        "mock-vm"
    }

    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> &str {
        "00000000-0000-0000-0000-000000000000"
    }

    #[zbus(property, name = "ConsoleIDs")]
    fn console_ids(&self) -> Vec<u32> {
        self.consoles.clone()
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Console {
    state: Arc<MockState>,
    console: u32,
    kind: String,
    ui_info: bool,
}

#[zbus::interface(name = "org.qemu.Display1.Console")]
impl Console {
    #[zbus(name = "RegisterListener")]
    async fn register_listener(&self, listener: zbus::OwnedFd) -> zbus::fdo::Result<()> {
        self.state
            .accept_listener(format!("display:{}", self.console), listener)
            .await
    }

    #[zbus(name = "SetUIInfo")]
    fn set_ui_info(
        &self,
        width_mm: u16,
        height_mm: u16,
        xoff: i32,
        yoff: i32,
        width: u32,
        height: u32,
    ) {
        let _ = self.state.observed_tx.send(Observed::Resize {
            console: self.console,
            x: xoff,
            y: yoff,
            width,
            height,
            millimetres: (width_mm, height_mm),
        });
    }

    #[zbus(property, name = "Label")]
    fn label(&self) -> String {
        format!("Mock Console {}", self.console)
    }

    #[zbus(property, name = "Head")]
    fn head(&self) -> u32 {
        self.console
    }

    #[zbus(property, name = "Type")]
    fn console_type(&self) -> &str {
        &self.kind
    }

    #[zbus(property, name = "Width")]
    fn width(&self) -> u32 {
        16
    }

    #[zbus(property, name = "Height")]
    fn height(&self) -> u32 {
        16
    }

    #[zbus(property, name = "DeviceAddress")]
    fn device_address(&self) -> &str {
        "test"
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        let mut interfaces = vec![
            KEYBOARD_INTERFACE.to_owned(),
            MOUSE_INTERFACE.to_owned(),
            MULTITOUCH_INTERFACE.to_owned(),
        ];
        interfaces.extend(self.ui_info.then(|| UI_INFO_INTERFACE.to_owned()));
        interfaces
    }
}

/// QEMU's interface for a console's screen, from 11.2 on.
struct UiInfo {
    state: Arc<MockState>,
}

#[zbus::interface(name = "org.qemu.Display1.UIInfo")]
impl UiInfo {
    fn apply(&self, info: HashMap<String, zbus::OwnedVariant>) {
        let mut info: Vec<_> = info
            .into_iter()
            .map(|(key, value)| (key, format!("{value:?}")))
            .collect();
        info.sort();
        let _ = self.state.observed_tx.send(Observed::Screen(info));
    }
}

struct Keyboard {
    state: Arc<MockState>,
    console: u32,
    leds: u32,
}

// In order, as QEMU takes them.
#[zbus::interface(name = "org.qemu.Display1.Keyboard", spawn = false)]
impl Keyboard {
    fn press(&self, keycode: u32) {
        let _ = self.state.observed_tx.send(Observed::Key {
            console: self.console,
            key: keycode,
            pressed: true,
        });
    }

    fn release(&self, keycode: u32) {
        let _ = self.state.observed_tx.send(Observed::Key {
            console: self.console,
            key: keycode,
            pressed: false,
        });
    }

    #[zbus(property, name = "Modifiers")]
    fn modifiers(&self) -> u32 {
        self.leds
    }
}

struct Mouse {
    state: Arc<MockState>,
    console: u32,
    absolute: bool,
}

#[zbus::interface(name = "org.qemu.Display1.Mouse")]
impl Mouse {
    fn press(&self, button: u32) {
        let _ = self.state.observed_tx.send(Observed::Button {
            console: self.console,
            button,
            pressed: true,
        });
    }

    fn release(&self, button: u32) {
        let _ = self.state.observed_tx.send(Observed::Button {
            console: self.console,
            button,
            pressed: false,
        });
    }

    #[zbus(name = "SetAbsPosition")]
    fn set_abs_position(&self, x: u32, y: u32) {
        let _ = self.state.observed_tx.send(Observed::Absolute {
            console: self.console,
            x,
            y,
        });
    }

    #[zbus(name = "RelMotion")]
    fn rel_motion(&self, dx: i32, dy: i32) {
        let _ = self.state.observed_tx.send(Observed::Relative {
            console: self.console,
            dx,
            dy,
        });
    }

    #[zbus(property, name = "IsAbsolute")]
    fn is_absolute(&self) -> bool {
        self.absolute
    }
}

struct MultiTouch {
    state: Arc<MockState>,
    console: u32,
}

#[zbus::interface(name = "org.qemu.Display1.MultiTouch")]
impl MultiTouch {
    #[zbus(name = "SendEvent")]
    fn send_event(&self, kind: u32, num_slot: u64, x: f64, y: f64) {
        let _ = self.state.observed_tx.send(Observed::Touch {
            console: self.console,
            kind,
            slot: num_slot,
            x,
            y,
        });
    }

    #[zbus(property, name = "MaxSlots")]
    fn max_slots(&self) -> i32 {
        10
    }
}

struct Audio {
    state: Arc<MockState>,
}

#[zbus::interface(name = "org.qemu.Display1.Audio")]
impl Audio {
    #[zbus(name = "RegisterOutListener")]
    async fn register_out_listener(&self, listener: zbus::OwnedFd) -> zbus::fdo::Result<()> {
        self.state
            .accept_listener("audio-out".to_owned(), listener)
            .await
    }

    #[zbus(name = "RegisterInListener")]
    async fn register_in_listener(&self, listener: zbus::OwnedFd) -> zbus::fdo::Result<()> {
        self.state
            .accept_listener("audio-in".to_owned(), listener)
            .await
    }

    #[zbus(property, name = "NSamples")]
    fn n_samples(&self) -> u32 {
        480
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        Vec::new()
    }
}

struct MockClipboard {
    state: Arc<MockState>,
}

#[zbus::interface(name = "org.qemu.Display1.Clipboard")]
impl MockClipboard {
    fn register(&self) {}

    fn unregister(&self) {}

    fn grab(&self, selection: u32, serial: u32, mimes: Vec<String>) {
        let _ = self.state.observed_tx.send(Observed::ClipboardGrab {
            selection,
            serial,
            mimes,
        });
    }

    fn release(&self, _selection: u32) {}

    async fn request(
        &self,
        _selection: u32,
        _mimes: Vec<String>,
    ) -> zbus::fdo::Result<(String, Vec<u8>)> {
        if self.state.guest_is_silent.load(Ordering::Relaxed) {
            self.state.waiting.fetch_add(1, Ordering::Relaxed);
            std::future::pending::<()>().await;
        }
        let text = self.state.guest_clipboard.lock().await.clone();
        Ok((CLIPBOARD_MIME_UTF8.to_owned(), text.into_bytes()))
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        Vec::new()
    }
}

/// QEMU's object manager, as far as it tells of character devices.
struct MockObjectManager {
    agent: bool,
}

#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl MockObjectManager {
    fn get_managed_objects(&self) -> zbus::fdo::ManagedObjects {
        [
            ("serial", "org.qemu.console.serial.0"),
            ("cam", chardev::WEBCAM_NAME),
            ("stick", "org.qemu.usbredir"),
        ]
        .into_iter()
        .chain(self.agent.then_some(("agent", PORT_NAME)))
        .map(|(id, name)| {
            let path = format!("{}/Chardev_{id}", chardev::ROOT_PATH);
            let name = zbus::OwnedVariant::try_from(zbus::Variant::from(name)).unwrap();
            let interface = zbus::names::OwnedInterfaceName::try_from(CHARDEV_INTERFACE).unwrap();
            let properties = HashMap::from([("Name".to_owned(), name)]);
            (
                zbus::OwnedObjectPath::try_from(path).unwrap(),
                HashMap::from([(interface, properties)]),
            )
        })
        .collect()
    }
}

/// A character device that greets whoever opens it.
struct MockChardev;

#[zbus::interface(name = "org.qemu.Display1.Chardev")]
impl MockChardev {
    fn register(&self, stream: zbus::OwnedFd) {
        use std::io::Write;
        let mut stream = UnixStream::from(OwnedFd::from(stream));
        stream.write_all(b"hello").unwrap();
    }
}

/// The port of the guest's agent, which the guest has open or not.
struct MockAgentPort {
    open: bool,
    streams: mpsc::Sender<UnixStream>,
}

#[zbus::interface(name = "org.qemu.Display1.Chardev")]
impl MockAgentPort {
    async fn register(&self, stream: zbus::OwnedFd) {
        let stream = UnixStream::from(OwnedFd::from(stream));
        self.streams.send(stream).await.unwrap();
    }

    #[zbus(property, name = "FEOpened")]
    fn fe_opened(&self) -> bool {
        self.open
    }
}

struct PeerOptions {
    consoles: Vec<(u32, &'static str, bool)>,
    with_audio: bool,
    with_clipboard: bool,
    /// What `Keyboard.Modifiers` says.
    leds: u32,
    /// Whether there is a character device for the webcam, beside one for something else.
    with_webcam: bool,
    /// Takes each stream the port of the guest's agent is given, where the port is the bridge's.
    agent: Option<mpsc::Sender<UnixStream>>,
    /// Whether the consoles have the interface for their screen that QEMU 11.2 brought.
    with_ui_info: bool,
}

struct MockPeer {
    address: String,
    state: Arc<MockState>,
    backing: File,
    server: JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl MockPeer {
    fn start(consoles: &[u32]) -> Self {
        let specs = consoles
            .iter()
            .map(|&id| (id, "Graphic", id == 0))
            .collect();
        Self::start_with(PeerOptions {
            consoles: specs,
            with_audio: true,
            with_clipboard: true,
            leds: 0,
            with_webcam: false,
            agent: None,
            with_ui_info: false,
        })
    }

    fn start_with(options: PeerOptions) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("qemu-display.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let address = format!("unix:path={}", socket.display());
        let state = MockState::new();
        let server_state = Arc::clone(&state);
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let stream = stream.into_std().unwrap();
            let ids: Vec<u32> = options.consoles.iter().map(|(id, _, _)| *id).collect();
            let mut builder = Builder::unix_stream(stream)
                .server(Guid::generate())
                .p2p()
                .serve_at("/org/qemu/Display1/VM", Vm { consoles: ids });
            if options.with_audio {
                builder = builder.serve_at(
                    AUDIO_PATH,
                    Audio {
                        state: Arc::clone(&server_state),
                    },
                );
            }
            if options.with_clipboard {
                builder = builder.serve_at(
                    CLIPBOARD_PATH,
                    MockClipboard {
                        state: Arc::clone(&server_state),
                    },
                );
            }
            let agent = options.agent.is_some();
            if options.with_webcam || agent {
                builder = builder
                    .serve_at(chardev::ROOT_PATH, MockObjectManager { agent })
                    .serve_at(format!("{}/Chardev_cam", chardev::ROOT_PATH), MockChardev);
            }
            if let Some(streams) = options.agent {
                let open = false;
                builder = builder.serve_at(
                    format!("{}/Chardev_agent", chardev::ROOT_PATH),
                    MockAgentPort { open, streams },
                );
            }
            for (console, kind, absolute) in options.consoles {
                let path = console_path(console);
                if options.with_ui_info {
                    let state = Arc::clone(&server_state);
                    builder = builder.serve_at(path.clone(), UiInfo { state });
                }
                builder = builder
                    .serve_at(
                        path.clone(),
                        Console {
                            state: Arc::clone(&server_state),
                            console,
                            kind: kind.to_owned(),
                            ui_info: options.with_ui_info,
                        },
                    )
                    .serve_at(
                        path.clone(),
                        Keyboard {
                            state: Arc::clone(&server_state),
                            console,
                            leds: options.leds,
                        },
                    )
                    .serve_at(
                        path.clone(),
                        Mouse {
                            state: Arc::clone(&server_state),
                            console,
                            absolute,
                        },
                    )
                    .serve_at(
                        path,
                        MultiTouch {
                            state: Arc::clone(&server_state),
                            console,
                        },
                    );
            }
            let connection = builder.build().await.unwrap();
            server_state.control.set(connection.clone()).unwrap();
            connection.closed().await;
        });
        let mut backing = tempfile::tempfile().unwrap();
        backing.write_all(&vec![0x5a; 16_384]).unwrap();
        Self {
            address,
            state,
            backing,
            server,
            _directory: directory,
        }
    }

    async fn listener(&self, console: u32) -> Connection {
        self.state.listener(&format!("display:{console}")).await
    }

    async fn next_input(&self) -> Observed {
        loop {
            let observed = tokio::time::timeout(
                Duration::from_secs(5),
                self.state.observed_rx.lock().await.recv(),
            )
            .await
            .expect("input observation timed out")
            .expect("observation channel closed");
            if !matches!(observed, Observed::Registered(_)) {
                return observed;
            }
        }
    }
}

impl Drop for MockPeer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn config(peer: &MockPeer, consoles: u32, audio: AudioMode, microphone: bool) -> Config {
    let mut args = vec![
        "--dbus-addr".to_owned(),
        peer.address.clone(),
        "--p2p".to_owned(),
        "--consoles".to_owned(),
        consoles.to_string(),
        "--audio-mode".to_owned(),
        match audio {
            AudioMode::Pulse => "pulse",
            AudioMode::Stdout => "stdout",
            AudioMode::Null => "null",
            AudioMode::Off => "off",
        }
        .to_owned(),
    ];
    if microphone {
        args.push("--microphone".to_owned());
    }
    let Action::Run(config) = Config::parse(args, |_: &str| None::<String>).unwrap() else {
        panic!("expected configuration")
    };
    *config
}

async fn display_event(receiver: &mut DisplayReceiver) -> DisplayEvent {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("display event timed out")
        .expect("display channel closed")
}

async fn initialize_audio(connection: &Connection, path: &str, interface: &str) {
    connection
        .call_method(
            None::<()>,
            path,
            Some(interface),
            "Init",
            &(
                1_u64,
                16_u8,
                true,
                false,
                48_000_u32,
                2_u8,
                4_u32,
                192_000_u32,
                false,
            ),
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn display_scanouts_cursor_and_input_round_trip_without_qemu() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start(&[0, 1]);
        let (display_sender, mut display_receiver) = display_channel();
        let microphone = Microphone::new(MICROPHONE_CAPACITY);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let client = Arc::new(
            QemuClient::connect(
                &config(&peer, 2, AudioMode::Off, false),
                display_sender,
                AudioOut::new(),
                microphone,
                None,
                stop_rx,
            )
            .await
            .unwrap(),
        );
        assert_eq!(client.consoles(), &[0, 1]);
        assert_eq!(client.callback_count(), 2);

        let primary = peer.listener(0).await;
        primary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener.Unix.Map"),
                "ScanoutMap",
                &(
                    zbus::Fd::from(&peer.backing),
                    0_u32,
                    16_u32,
                    16_u32,
                    64_u32,
                    PIXMAN_X8R8G8B8,
                ),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::ScanoutMap {
                console: 0,
                offset: 0,
                width: 16,
                height: 16,
                ..
            }
        ));
        assert_eq!(client.console_state().size(0), (16, 16));
        primary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener.Unix.Map"),
                "UpdateMap",
                &(1_i32, 2_i32, 3_i32, 4_i32),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::UpdateMap {
                console: 0,
                damage: (1, 2, 3, 4),
            }
        ));

        primary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener"),
                "Scanout",
                &(16_u32, 16_u32, 64_u32, PIXMAN_X8R8G8B8, vec![0x33_u8; 1024]),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::ScanoutInline { console: 0, .. }
        ));
        primary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener"),
                "Update",
                &(
                    0_i32,
                    0_i32,
                    2_i32,
                    2_i32,
                    8_u32,
                    PIXMAN_X8R8G8B8,
                    vec![0x44_u8; 16],
                ),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::UpdateInline {
                console: 0,
                damage: (0, 0, 2, 2),
                ..
            }
        ));

        let secondary = peer.listener(1).await;
        let planes = vec![zbus::Fd::from(&peer.backing), zbus::Fd::from(&peer.backing)];
        secondary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener.Unix.ScanoutDMABUF2"),
                "ScanoutDMABUF2",
                &(
                    planes,
                    4_u32,
                    2_u32,
                    32_u32,
                    16_u32,
                    vec![0_u32, 128_u32],
                    vec![128_u32, 128_u32],
                    2_u32,
                    0x34325258_u32,
                    64_u32,
                    32_u32,
                    0_u64,
                    true,
                ),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::ScanoutDmabuf {
                console: 1,
                x: 4,
                y: 2,
                width: 32,
                height: 16,
                backing_width: 64,
                backing_height: 32,
                ..
            }
        ));
        primary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener"),
                "ScanoutDMABUF",
                &(
                    zbus::Fd::from(&peer.backing),
                    16_u32,
                    16_u32,
                    64_u32,
                    0x34325258_u32,
                    0_u64,
                    true,
                ),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::ScanoutDmabuf { console: 0, .. }
        ));

        primary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener"),
                "CursorDefine",
                &(2_i32, 2_i32, 1_i32, 1_i32, vec![0xff_u8; 16]),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::CursorDefine {
                console: 0,
                width: 2,
                height: 2,
                hot_x: 1,
                hot_y: 1,
                ..
            }
        ));
        primary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener"),
                "MouseSet",
                &(7_i32, 9_i32, 1_i32),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::CursorVisible {
                console: 0,
                visible: true,
            }
        ));
        primary
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener"),
                "Disable",
                &(),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::Disable { console: 0 }
        ));

        let (input_sender, input_receiver) = mpsc::channel(32);
        let (shutdown_sender, shutdown_receiver) = watch::channel(false);
        let input_task = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.run_input(input_receiver, shutdown_receiver).await }
        });
        input_sender
            .send(InputEvent::Key {
                console: 0,
                evdev_code: 103, // KEY_UP -> qnum 0xc8
                pressed: true,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 0,
                key: 0xc8,
                pressed: true,
            }
        );
        input_sender
            .send(InputEvent::Key {
                console: 0,
                evdev_code: 103,
                pressed: false,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 0,
                key: 0xc8,
                pressed: false,
            }
        );
        input_sender
            .send(InputEvent::PointerAbsolute {
                console: 0,
                x: 80.0,
                y: 40.0,
                surface_width: 160,
                surface_height: 160,
                enter: false,
                delta: None,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Absolute {
                console: 0,
                x: 8,
                y: 4,
            }
        );
        input_sender
            .send(InputEvent::PointerRelative {
                console: 0,
                dx: 2.0,
                dy: 3.0,
                surface_width: 0,
                surface_height: 0,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Absolute {
                console: 0,
                x: 10,
                y: 7,
            }
        );
        // Console 1 has IsAbsolute == false: both PointerRelative and PointerAbsolute synthesize
        // relative motion without issuing invalid SetAbsPosition calls, scaling from surface to
        // guest geometry when surface dimensions are provided.
        input_sender
            .send(InputEvent::PointerRelative {
                console: 1,
                dx: -3.0,
                dy: 4.0,
                surface_width: 32,
                surface_height: 16,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Relative {
                console: 1,
                dx: -3,
                dy: 4,
            }
        );
        // Letterboxed/scaled surface (16x8 for a 32x16 guest) scales relative deltas 2x.
        input_sender
            .send(InputEvent::PointerRelative {
                console: 1,
                dx: 2.0,
                dy: -1.0,
                surface_width: 16,
                surface_height: 8,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Relative {
                console: 1,
                dx: 4,
                dy: -2,
            }
        );
        input_sender
            .send(InputEvent::PointerAbsolute {
                console: 1,
                x: 10.0,
                y: 10.0,
                surface_width: 32,
                surface_height: 16,
                enter: true,
                delta: None,
            })
            .await
            .unwrap();
        input_sender
            .send(InputEvent::PointerAbsolute {
                console: 1,
                x: 15.0,
                y: 7.0,
                surface_width: 32,
                surface_height: 16,
                enter: false,
                delta: None,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Relative {
                console: 1,
                dx: 5,
                dy: -3,
            }
        );
        // Held against the edge the position repeats while the hand moves on: the guest turns.
        input_sender
            .send(InputEvent::PointerAbsolute {
                console: 1,
                x: 15.0,
                y: 7.0,
                surface_width: 32,
                surface_height: 16,
                enter: false,
                delta: Some((6.0, 0.0)),
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Relative {
                console: 1,
                dx: 6,
                dy: 0,
            }
        );
        for pressed in [true, false] {
            input_sender
                .send(InputEvent::PointerButton {
                    console: 0,
                    linux_button: 0x110,
                    pressed,
                })
                .await
                .unwrap();
            assert_eq!(
                peer.next_input().await,
                Observed::Button {
                    console: 0,
                    button: 0,
                    pressed,
                }
            );
        }
        input_sender
            .send(InputEvent::PointerAxis {
                console: 0,
                vertical: 1,
                horizontal: -1,
            })
            .await
            .unwrap();
        let wheel = [
            peer.next_input().await,
            peer.next_input().await,
            peer.next_input().await,
            peer.next_input().await,
        ];
        for expected in [
            Observed::Button {
                console: 0,
                button: 3,
                pressed: true,
            },
            Observed::Button {
                console: 0,
                button: 3,
                pressed: false,
            },
            Observed::Button {
                console: 0,
                button: 7,
                pressed: true,
            },
            Observed::Button {
                console: 0,
                button: 7,
                pressed: false,
            },
        ] {
            assert!(
                wheel.contains(&expected),
                "missing {expected:?} in {wheel:?}"
            );
        }
        input_sender
            .send(InputEvent::Touch {
                console: 0,
                kind: TouchKind::Begin,
                slot: 2,
                x: 80.0,
                y: 80.0,
                surface_width: 160,
                surface_height: 160,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Touch {
                console: 0,
                kind: 0,
                slot: 2,
                x: 8.0,
                y: 8.0,
            }
        );
        input_sender.send(resize(1, 32, 16)).await.unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Resize {
                console: 1,
                x: 16,
                y: 0,
                width: 32,
                height: 16,
                millimetres: (0, 0),
            }
        );

        input_sender
            .send(InputEvent::Key {
                console: 0,
                evdev_code: 42,
                pressed: true,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 0,
                key: 0x2a,
                pressed: true,
            }
        );
        input_sender
            .send(InputEvent::PointerButton {
                console: 0,
                linux_button: 0x110,
                pressed: true,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Button {
                console: 0,
                button: 0,
                pressed: true,
            }
        );
        shutdown_sender.send(true).unwrap();
        input_task.await.unwrap().unwrap();
        let releases = [peer.next_input().await, peer.next_input().await];
        assert!(releases.contains(&Observed::Key {
            console: 0,
            key: 0x2a,
            pressed: false,
        }));
        assert!(releases.contains(&Observed::Button {
            console: 0,
            button: 0,
            pressed: false,
        }));
    })
    .await
    .expect("display peer test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keyboard_focus_routes_to_secondary_and_shutdown_releases_owner() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start(&[0, 1]);
        let (display_sender, _display_receiver) = display_channel();
        let (_stop_tx, stop_rx) = watch::channel(false);
        let client = Arc::new(
            QemuClient::connect(
                &config(&peer, 2, AudioMode::Off, false),
                display_sender,
                AudioOut::new(),
                Microphone::new(MICROPHONE_CAPACITY),
                None,
                stop_rx,
            )
            .await
            .unwrap(),
        );
        let (input_sender, input_receiver) = mpsc::channel(8);
        let (shutdown_sender, shutdown_receiver) = watch::channel(false);
        let input_task = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.run_input(input_receiver, shutdown_receiver).await }
        });

        input_sender
            .send(InputEvent::Key {
                console: 1,
                evdev_code: 30,
                pressed: true,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 1,
                key: 0x1e,
                pressed: true,
            }
        );
        input_sender
            .send(InputEvent::Key {
                console: 0,
                evdev_code: 30,
                pressed: false,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 1,
                key: 0x1e,
                pressed: false,
            }
        );

        input_sender
            .send(InputEvent::Key {
                console: 1,
                evdev_code: 42,
                pressed: true,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 1,
                key: 0x2a,
                pressed: true,
            }
        );
        shutdown_sender.send(true).unwrap();
        input_task.await.unwrap().unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 1,
                key: 0x2a,
                pressed: false,
            }
        );
    })
    .await
    .expect("focused keyboard peer test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caps_lock_left_on_in_the_guest_is_taken_back() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start_with(PeerOptions {
            consoles: vec![(0, "Graphic", true)],
            with_audio: false,
            with_clipboard: false,
            leds: 1 << 2,
            with_webcam: false,
            agent: None,
            with_ui_info: false,
        });
        let (display_sender, _display_receiver) = display_channel();
        let (_stop, stopped) = watch::channel(false);
        let client = QemuClient::connect(
            &config(&peer, 1, AudioMode::Off, false),
            display_sender,
            AudioOut::new(),
            Microphone::new(MICROPHONE_CAPACITY),
            None,
            stopped.clone(),
        )
        .await
        .unwrap();
        let state = client.console_state();
        let (input, receiver) = mpsc::channel(32);
        tokio::spawn(async move { client.run_input(receiver, stopped).await });
        let tap = async |code| {
            for pressed in [true, false] {
                let key = InputEvent::Key {
                    console: 0,
                    evdev_code: code,
                    pressed,
                };
                input.send(key).await.unwrap();
            }
        };
        let light = async |leds: u32| {
            let control = peer.state.control.get().unwrap();
            let keyboard = control
                .object_server()
                .interface::<_, Keyboard>(console_path(0))
                .await
                .unwrap();
            keyboard.get_mut().await.leds = leds;
            let emitter = keyboard.signal_emitter();
            keyboard
                .get()
                .await
                .modifiers_changed(emitter)
                .await
                .unwrap();
            while state.caps_lock(0) != (leds & 4 != 0) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let expect = async |keys: &[u32]| {
            for &key in keys {
                for pressed in [true, false] {
                    let seen = peer.next_input().await;
                    let wanted = Observed::Key {
                        console: 0,
                        key,
                        pressed,
                    };
                    assert_eq!(seen, wanted);
                }
            }
        };
        // On since before the session: one Caps Lock ahead of the first letter, none after it,
        // whether or not the guest has reported yet.
        tap(30).await;
        tap(31).await;
        expect(&[58, 30, 31]).await;
        light(0).await;
        // A Caps Lock that was passed on stays.
        tap(58).await;
        expect(&[58]).await;
        light(1 << 2).await;
        tap(30).await;
        expect(&[30]).await;
    })
    .await
    .expect("caps lock test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn qemu_leaving_a_bus_that_stays_ends_the_session() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start(&[0]);
        let (display_sender, _display_receiver) = display_channel();
        let (_stop, stopped) = watch::channel(false);
        let client = QemuClient::connect(
            &config(&peer, 1, AudioMode::Off, false),
            display_sender,
            AudioOut::new(),
            Microphone::new(MICROPHONE_CAPACITY),
            None,
            stopped,
        )
        .await
        .unwrap();
        // The control connection, a bus daemon's in this case, is still up.
        peer.listener(0).await.close().await.unwrap();
        client.closed().await;
    })
    .await
    .expect("the end of QEMU went unnoticed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_consoles_and_missing_audio_are_skipped_gracefully() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start_with(PeerOptions {
            consoles: vec![
                (0, "Graphic", true),
                (1, "Text", false),
                (2, "Graphic", true),
            ],
            with_audio: false,
            with_clipboard: false,
            leds: 0,
            with_webcam: false,
            agent: None,
            with_ui_info: false,
        });
        let (display_sender, _display_receiver) = display_channel();
        let (_stop_tx, stop_rx) = watch::channel(false);
        let client = QemuClient::connect(
            &config(&peer, 2, AudioMode::Pulse, true),
            display_sender,
            AudioOut::new(),
            Microphone::new(MICROPHONE_CAPACITY),
            None,
            stop_rx,
        )
        .await
        .unwrap();
        assert_eq!(client.consoles(), &[0, 1]);
        assert_eq!(client.console_state().qemu_id(0), 0);
        assert_eq!(client.console_state().qemu_id(1), 2);
        assert_eq!(client.callback_count(), 2);
        assert!(peer.state.listeners.lock().await.contains_key("display:0"));
        assert!(!peer.state.listeners.lock().await.contains_key("display:1"));
        assert!(peer.state.listeners.lock().await.contains_key("display:2"));
    })
    .await
    .expect("graphic console filtering test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_webcams_character_device_is_found_by_name_and_opened() {
    use tokio::io::AsyncReadExt;
    for with_webcam in [false, true] {
        let peer = MockPeer::start_with(PeerOptions {
            consoles: vec![(0, "Graphic", true)],
            with_audio: false,
            with_clipboard: false,
            leds: 0,
            with_webcam,
            agent: None,
            with_ui_info: false,
        });
        let transport = Transport::P2p {
            addr: peer.address.clone(),
        };
        let (_stop, stopped) = watch::channel(false);
        let probed = probe(&transport, false, 1, stopped).await.unwrap();
        assert_eq!(probed.has_webcam, with_webcam);
    }
    let peer = MockPeer::start_with(PeerOptions {
        consoles: vec![(0, "Graphic", true)],
        with_audio: false,
        with_clipboard: false,
        leds: 0,
        with_webcam: true,
        agent: None,
        with_ui_info: false,
    });
    let client = Builder::address(peer.address.as_str())
        .p2p()
        .build()
        .await
        .unwrap();
    let path = chardev::find(&client, None, chardev::WEBCAM_NAME)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(path, "/org/qemu/Display1/Chardev_cam");
    let mut stream = chardev::open(&client, None, &path).await.unwrap();
    let mut greeting = [0; 5];
    stream.read_exact(&mut greeting).await.unwrap();
    assert_eq!(&greeting, b"hello");
}

/// The next message to the guest's agent of type `wanted`.
fn heard(stream: &mut UnixStream, reader: &mut Reader, wanted: u32) -> Vec<u8> {
    use std::io::Read;
    let mut byte = [0];
    loop {
        stream.read_exact(&mut byte).unwrap();
        if let Some((kind, body)) = reader.next(&mut &byte[..], true).unwrap()
            && kind == wanted
        {
            return body.to_vec();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_guests_agent_has_the_pointer_of_two_screens() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let (streams, mut opened) = mpsc::channel(1);
        let peer = MockPeer::start_with(PeerOptions {
            consoles: vec![(0, "Graphic", true), (1, "Graphic", true)],
            with_audio: false,
            with_clipboard: true,
            leds: 0,
            with_webcam: false,
            agent: Some(streams),
            with_ui_info: false,
        });
        let (display_sender, _display_receiver) = display_channel();
        let (to_wayland, _copied) = mpsc::channel(8);
        let (_stop, stopped) = watch::channel(false);
        let client = Arc::new(
            QemuClient::connect(
                &config(&peer, 2, AudioMode::Off, false),
                display_sender,
                AudioOut::new(),
                Microphone::new(MICROPHONE_CAPACITY),
                Some(to_wayland),
                stopped,
            )
            .await
            .unwrap(),
        );
        assert!(client.carries_pictures());
        let (input, events) = mpsc::channel(8);
        let (_shutdown, shut) = watch::channel(false);
        let (files, mut receiver) = files();
        tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.run_input(events, shut).await }
        });
        tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.run_agent(&mut receiver).await }
        });

        let at = |console, x| InputEvent::PointerAbsolute {
            console,
            x,
            y: 7.0,
            surface_width: 0,
            surface_height: 0,
            enter: false,
            delta: None,
        };
        let button = |console, pressed| InputEvent::PointerButton {
            console,
            linux_button: 0x110,
            pressed,
        };
        let absolute = |x| Observed::Absolute {
            console: 0,
            x,
            y: 7,
        };
        input.send(at(0, 5.0)).await.unwrap();
        assert_eq!(peer.next_input().await, absolute(5));

        // The bridge has the port before the guest opens it, and says nothing there until then.
        let mut stream = opened.recv().await.unwrap();
        stream.set_nonblocking(true).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let early = stream.read(&mut [0]).unwrap_err();
        assert_eq!(early.kind(), std::io::ErrorKind::WouldBlock);
        let control = peer.state.control.get().unwrap();
        let port = control
            .object_server()
            .interface::<_, MockAgentPort>("/org/qemu/Display1/Chardev_agent")
            .await
            .unwrap();
        port.get_mut().await.open = true;
        let emitter = port.signal_emitter();
        port.get().await.f_e_opened_changed(emitter).await.unwrap();
        stream.set_nonblocking(false).unwrap();
        let can = Capabilities::MOUSE_STATE.0.to_le_bytes();
        let mut hello = Writer::default();
        let fields = [[0; 4], can].concat();
        hello.push(kind::CAPABILITIES, &fields, Vec::new().into());
        let mut bytes = Vec::new();
        hello.write(&mut bytes, usize::MAX);
        stream.write_all(&bytes).unwrap();
        while !files.is_taken() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        for event in [
            at(1, 9.0),
            button(1, true),
            // Let go on the other screen, where the pointer is by then.
            at(0, 3.0),
            button(1, false),
        ] {
            input.send(event).await.unwrap();
        }
        let expected = [(9, 0, 1), (9, 2, 1), (3, 2, 0), (3, 0, 0)];
        let states = tokio::task::spawn_blocking(move || {
            let mut reader = Reader::default();
            let mut state = || {
                let body = heard(&mut stream, &mut reader, kind::MOUSE_STATE);
                let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
                (word(0), word(8), body[12])
            };
            [state(), state(), state(), state()]
        })
        .await
        .unwrap();
        assert_eq!(states, expected);
        // Nothing of it went to the tablet, which has the pointer again without the agent.
        port.get_mut().await.open = false;
        port.get().await.f_e_opened_changed(emitter).await.unwrap();
        while files.is_taken() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        input.send(at(0, 6.0)).await.unwrap();
        assert_eq!(peer.next_input().await, absolute(6));
    })
    .await
    .expect("agent peer test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clipboard_round_trips_bidirectionally_between_wayland_and_qemu() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start(&[0]);
        let (display_sender, _display_receiver) = display_channel();
        let (clip_to_wayland_tx, mut clip_to_wayland_rx) = mpsc::channel(8);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let client = Arc::new(
            QemuClient::connect(
                &config(&peer, 1, AudioMode::Off, false),
                display_sender,
                AudioOut::new(),
                Microphone::new(MICROPHONE_CAPACITY),
                Some(clip_to_wayland_tx),
                stop_rx,
            )
            .await
            .unwrap(),
        );
        assert!(client.has_clipboard());

        let (input_tx, input_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let input_task = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.run_input(input_rx, shutdown_rx).await }
        });

        // Wayland -> QEMU grab, ahead of the key pressed after it, + guest Request callback
        let copied = Instant::now();
        for event in [
            InputEvent::Clipboard(ClipboardEvent::SetText {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "from-browser".to_owned(),
            }),
            InputEvent::Key {
                console: 0,
                evdev_code: 47,
                pressed: true,
            },
        ] {
            input_tx.send(event).await.unwrap();
        }
        assert_eq!(
            peer.next_input().await,
            Observed::ClipboardGrab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                serial: 0,
                mimes: vec![CLIPBOARD_MIME_UTF8.to_owned()],
            }
        );
        assert!(matches!(
            peer.next_input().await,
            Observed::Key { pressed: true, .. }
        ));
        assert!(
            copied.elapsed() >= Duration::from_millis(20),
            "the guest's agent had no time to take the copy"
        );
        let control = peer.state.control.get().unwrap();
        let reply = control
            .call_method(
                None::<()>,
                CLIPBOARD_PATH,
                Some(CLIPBOARD_INTERFACE),
                "Request",
                &(CLIPBOARD_SELECTION_CLIPBOARD, vec![CLIPBOARD_MIME_UTF8]),
            )
            .await
            .unwrap();
        let (mime, data): (String, Vec<u8>) = reply.body().deserialize().unwrap();
        assert_eq!(mime, CLIPBOARD_MIME_UTF8);
        assert_eq!(data, b"from-browser");

        // QEMU -> Wayland grab triggers client Request and delivers SetText
        *peer.state.guest_clipboard.lock().await = "from-guest\0".to_owned();
        control
            .call_method(
                None::<()>,
                CLIPBOARD_PATH,
                Some(CLIPBOARD_INTERFACE),
                "Grab",
                &(
                    CLIPBOARD_SELECTION_CLIPBOARD,
                    1_u32,
                    vec![CLIPBOARD_MIME_UTF8],
                ),
            )
            .await
            .unwrap();
        let delivered = tokio::time::timeout(Duration::from_secs(5), clip_to_wayland_rx.recv())
            .await
            .expect("clipboard delivery timed out")
            .expect("clipboard channel closed");
        assert_eq!(
            delivered,
            ClipboardEvent::SetText {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "from-guest".to_owned(),
            }
        );

        shutdown_tx.send(true).unwrap();
        input_task.await.unwrap().unwrap();
    })
    .await
    .expect("clipboard peer test timed out");
}

/// A console asked to be that large, on a screen nothing is known of.
fn resize(console: u32, width: u32, height: u32) -> InputEvent {
    let screen = Screen {
        width,
        height,
        ..Screen::default()
    };
    InputEvent::Resize { console, screen }
}

/// What a guest is told of a 1920x1080 screen at 192 pixels per inch and 144 Hz.
async fn told_of_a_dense_screen(with_ui_info: bool) -> Observed {
    let peer = MockPeer::start_with(PeerOptions {
        consoles: vec![(0, "Graphic", true)],
        with_audio: false,
        with_clipboard: false,
        leds: 0,
        with_webcam: false,
        agent: None,
        with_ui_info,
    });
    let (display_sender, _display_receiver) = display_channel();
    let (_stop, stopped) = watch::channel(false);
    let client = QemuClient::connect(
        &config(&peer, 1, AudioMode::Off, false),
        display_sender,
        AudioOut::new(),
        Microphone::new(MICROPHONE_CAPACITY),
        None,
        stopped.clone(),
    )
    .await
    .unwrap();
    let (input, events) = mpsc::channel(4);
    let screen = Screen {
        width: 1920,
        height: 1080,
        dpi: 192,
        refresh: 144_000,
    };
    let event = InputEvent::Resize { console: 0, screen };
    input.send(event).await.unwrap();
    tokio::select! {
        told = peer.next_input() => told,
        ended = client.run_input(events, stopped) => panic!("{ended:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_guest_is_told_how_large_its_screen_is_and_how_fast() {
    let millimetres = (250, 140);
    assert_eq!(
        told_of_a_dense_screen(false).await,
        Observed::Resize {
            console: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            millimetres,
        }
    );
    let Observed::Screen(told) = told_of_a_dense_screen(true).await else {
        panic!("SetUIInfo has no room for the refresh rate");
    };
    let has = |key: &str, value: &str| {
        let found = told.iter().find(|(name, _)| name == key);
        assert!(found.is_some_and(|(_, v)| v.contains(value)), "{told:?}");
    };
    has("width", "1920");
    has("width_mm", "250");
    has("height_mm", "140");
    has("refresh_rate", "144000");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drag_begins_where_the_button_was_pressed() {
    let peer = MockPeer::start_with(PeerOptions {
        consoles: vec![(0, "Graphic", true)],
        with_audio: false,
        with_clipboard: true,
        leds: 0,
        with_webcam: false,
        agent: None,
        with_ui_info: false,
    });
    let (to_wayland, _copied) = mpsc::channel(8);
    let client = attach(&peer, to_wayland).await;
    let (input, events) = mpsc::channel(8);
    let (_stop, stopped) = watch::channel(false);
    tokio::spawn(async move { client.run_input(events, stopped).await });
    let at = |x| InputEvent::PointerAbsolute {
        console: 0,
        x: f64::from(x),
        y: 7.0,
        surface_width: 0,
        surface_height: 0,
        enter: false,
        delta: None,
    };
    let absolute = |x| Observed::Absolute {
        console: 0,
        x,
        y: 7,
    };
    let button = |pressed| Observed::Button {
        console: 0,
        button: 0,
        pressed,
    };
    let press = |pressed| InputEvent::PointerButton {
        console: 0,
        linux_button: 0x110,
        pressed,
    };
    // What the machine sees of `event`, and how long that took.
    let seen = async |event| {
        let sent = Instant::now();
        input.send(event).await.unwrap();
        (peer.next_input().await, sent.elapsed())
    };
    assert_eq!(seen(at(5)).await.0, absolute(5));
    assert_eq!(seen(press(true)).await.0, button(true));
    let (moved, waited) = seen(at(20)).await;
    assert_eq!(moved, absolute(20));
    let asleep = Duration::from_millis(80);
    assert!(waited >= asleep, "a tablet that rested: {waited:?}");

    assert_eq!(seen(press(false)).await.0, button(false));
    let (moved, waited) = seen(at(30)).await;
    assert_eq!(moved, absolute(30));
    assert!(waited < asleep, "a tablet that is awake: {waited:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_guest_is_told_of_the_size_its_screen_settles_at() {
    let peer = MockPeer::start(&[0]);
    let (to_wayland, _copied) = mpsc::channel(8);
    let client = attach(&peer, to_wayland).await;
    let (input, events) = mpsc::channel(8);
    let (_stop, stopped) = watch::channel(false);
    tokio::spawn(async move { client.run_input(events, stopped).await });
    let told = async |width, height| {
        let told = Observed::Resize {
            console: 0,
            x: 0,
            y: 0,
            width,
            height,
            millimetres: (0, 0),
        };
        assert_eq!(peer.next_input().await, told);
        Instant::now()
    };

    input.send(resize(0, 1280, 700)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    input.send(resize(0, 1000, 700)).await.unwrap();
    let first = told(1000, 700).await;

    input.send(resize(0, 1000, 600)).await.unwrap();
    let apart = told(1000, 600).await - first;
    assert!(apart >= Duration::from_millis(450), "{apart:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audio_out_and_in_listeners_deliver_pcm_without_qemu() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start(&[0]);
        let (display_sender, _display_receiver) = display_channel();
        let output = AudioOut::new();
        let microphone = Microphone::new(MICROPHONE_CAPACITY);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let client = QemuClient::connect(
            &config(&peer, 1, AudioMode::Pulse, true),
            display_sender,
            output.clone(),
            Arc::clone(&microphone),
            None,
            stop_rx,
        )
        .await
        .unwrap();
        assert_eq!(client.callback_count(), 3);

        let audio_out = peer.state.listener("audio-out").await;
        initialize_audio(&audio_out, AUDIO_OUT_PATH, AUDIO_OUT_INTERFACE).await;
        let pcm = vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        audio_out
            .call_method(
                None::<()>,
                AUDIO_OUT_PATH,
                Some(AUDIO_OUT_INTERFACE),
                "Write",
                &(1_u64, pcm.clone()),
            )
            .await
            .unwrap();
        let chunk = output.try_pop().expect("playback PCM was not delivered");
        assert_eq!(chunk.data, pcm);
        assert_eq!(chunk.format.rate, 48_000);
        assert_eq!(chunk.format.channels, 2);

        let audio_in = peer.state.listener("audio-in").await;
        initialize_audio(&audio_in, AUDIO_IN_PATH, AUDIO_IN_INTERFACE).await;
        let before = audio_in
            .call_method(
                None::<()>,
                AUDIO_IN_PATH,
                Some(AUDIO_IN_INTERFACE),
                "Read",
                &(1_u64, 64_u64),
            )
            .await
            .unwrap();
        let (silence,): (Vec<u8>,) = before.body().deserialize().unwrap();
        assert_eq!(silence, [0; 64], "nothing is captured yet");

        let capture = [0x11, 0x22, 0x33, 0x44];
        microphone.push(&capture);
        let reply = audio_in
            .call_method(
                None::<()>,
                AUDIO_IN_PATH,
                Some(AUDIO_IN_INTERFACE),
                "Read",
                &(1_u64, 64_u64),
            )
            .await
            .unwrap();
        let (delivered,): (Vec<u8>,) = reply.body().deserialize().unwrap();
        assert_eq!(delivered, capture);
    })
    .await
    .expect("audio peer test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audio_input_listener_is_skipped_without_pulseaudio() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for mode in [AudioMode::Null, AudioMode::Stdout] {
            let peer = MockPeer::start(&[0]);
            let (display_sender, _display_receiver) = display_channel();
            let (_stop_tx, stop_rx) = watch::channel(false);
            let client = QemuClient::connect(
                &config(&peer, 1, mode, true),
                display_sender,
                AudioOut::new(),
                Microphone::new(MICROPHONE_CAPACITY),
                None,
                stop_rx,
            )
            .await
            .unwrap();
            assert_eq!(client.callback_count(), 2);
            assert!(!peer.state.listeners.lock().await.contains_key("audio-in"));
            assert!(peer.state.listeners.lock().await.contains_key("audio-out"));
        }
    })
    .await
    .expect("audio input registration test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_shared_map_is_rejected_and_inline_fallback_works() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start(&[0]);
        let (display_sender, mut display_receiver) = display_channel();
        let (_stop_tx, stop_rx) = watch::channel(false);
        let client = QemuClient::connect(
            &config(&peer, 1, AudioMode::Off, false),
            display_sender,
            AudioOut::new(),
            Microphone::new(MICROPHONE_CAPACITY),
            None,
            stop_rx,
        )
        .await
        .unwrap();
        assert_eq!(client.callback_count(), 1);
        let listener = peer.listener(0).await;
        let mut short = tempfile::tempfile().unwrap();
        short.write_all(&[0_u8; 16]).unwrap();
        assert!(
            listener
                .call_method(
                    None::<()>,
                    LISTENER_PATH,
                    Some("org.qemu.Display1.Listener.Unix.Map"),
                    "ScanoutMap",
                    &(
                        zbus::Fd::from(&short),
                        0_u32,
                        16_u32,
                        16_u32,
                        64_u32,
                        PIXMAN_X8R8G8B8,
                    ),
                )
                .await
                .is_err()
        );
        listener
            .call_method(
                None::<()>,
                LISTENER_PATH,
                Some("org.qemu.Display1.Listener"),
                "Scanout",
                &(16_u32, 16_u32, 64_u32, PIXMAN_X8R8G8B8, vec![0x66_u8; 1024]),
            )
            .await
            .unwrap();
        assert!(matches!(
            display_event(&mut display_receiver).await,
            DisplayEvent::ScanoutInline { console: 0, .. }
        ));
    })
    .await
    .expect("invalid-map peer test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pointer_button_cap_loss_and_primary_resize_propagate_cleanly() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let peer = MockPeer::start(&[0, 1]);
        let (display_sender, _display_receiver) = display_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        let client = Arc::new(
            QemuClient::connect(
                &config(&peer, 2, AudioMode::Off, false),
                display_sender,
                AudioOut::new(),
                Microphone::new(MICROPHONE_CAPACITY),
                None,
                stop_rx.clone(),
            )
            .await
            .unwrap(),
        );
        let (input_sender, input_receiver) = mpsc::channel(32);
        let input_client = Arc::clone(&client);
        let input_shutdown = stop_rx.clone();
        let input_task =
            tokio::spawn(
                async move { input_client.run_input(input_receiver, input_shutdown).await },
            );

        // Hold both a key and a mouse button, then drop pointer capability: only the button
        // is released; the held key remains pressed until shutdown.
        input_sender
            .send(InputEvent::Key {
                console: 0,
                evdev_code: 30,
                pressed: true,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 0,
                key: 30,
                pressed: true,
            }
        );
        input_sender
            .send(InputEvent::PointerButton {
                console: 0,
                linux_button: 0x110,
                pressed: true,
            })
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Button {
                console: 0,
                button: 0,
                pressed: true,
            }
        );
        input_sender
            .send(InputEvent::ReleasePointerButtons)
            .await
            .unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Button {
                console: 0,
                button: 0,
                pressed: false,
            }
        );

        // Configure both heads, then resize primary console 0 -> console 1 x_offset updates too.
        input_sender.send(resize(0, 1920, 1080)).await.unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Resize {
                console: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                millimetres: (0, 0),
            }
        );
        input_sender.send(resize(1, 1280, 720)).await.unwrap();
        assert_eq!(
            peer.next_input().await,
            Observed::Resize {
                console: 1,
                x: 1920,
                y: 0,
                width: 1280,
                height: 720,
                millimetres: (0, 0),
            }
        );
        input_sender.send(resize(0, 2560, 1440)).await.unwrap();
        let resizes = [peer.next_input().await, peer.next_input().await];
        assert!(resizes.contains(&Observed::Resize {
            console: 0,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            millimetres: (0, 0),
        }));
        assert!(resizes.contains(&Observed::Resize {
            console: 1,
            x: 2560,
            y: 0,
            width: 1280,
            height: 720,
            millimetres: (0, 0),
        }));

        let _ = stop_tx.send(true);
        drop(input_sender);
        input_task.await.unwrap().unwrap();
        // Shutdown releases the key that stayed held across pointer capability loss.
        assert_eq!(
            peer.next_input().await,
            Observed::Key {
                console: 0,
                key: 30,
                pressed: false,
            }
        );
    })
    .await
    .expect("pointer button cap loss and resize test timed out");
}

/// A client attached to a machine with one console.
async fn attach(peer: &MockPeer, to_wayland: mpsc::Sender<ClipboardEvent>) -> Arc<QemuClient> {
    let (display_sender, _) = display_channel();
    let (_stop, stopped) = watch::channel(false);
    let config = config(peer, 1, AudioMode::Off, false);
    let client = QemuClient::connect(
        &config,
        display_sender,
        AudioOut::new(),
        Microphone::new(MICROPHONE_CAPACITY),
        Some(to_wayland),
        stopped,
    );
    Arc::new(client.await.unwrap())
}

/// Signals of the object at `path` without end, as a guest has QEMU send by switching its keyboard's
/// lights, or by opening and closing its agent's port.
fn restless(peer: &MockPeer, path: String) -> JoinHandle<()> {
    let control = peer.state.control.get().unwrap().clone();
    tokio::spawn(async move {
        for lights in 0_u32.. {
            let changed = HashMap::from([("Modifiers", zbus::Variant::from(lights & 7))]);
            let body = (KEYBOARD_INTERFACE, changed, Vec::<String>::new());
            let (path, properties) = (path.as_str(), "org.freedesktop.DBus.Properties");
            let sent =
                control.emit_signal(None::<()>, path, properties, "PropertiesChanged", &body);
            if sent.await.is_err() {
                return;
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_guest_that_floods_the_connection_does_not_hold_up_the_input() {
    let peer = MockPeer::start(&[0]);
    let (to_wayland, _copied) = mpsc::channel(8);
    let client = attach(&peer, to_wayland).await;
    let restless = restless(&peer, console_path(0));
    let (input, events) = mpsc::channel(8);
    let (_shutdown, shut) = watch::channel(false);
    let running = tokio::spawn(async move { client.run_input(events, shut).await });
    // Each copy waits for QEMU's answer, which is behind the signals.
    tokio::spawn(async move {
        for at in 0..20 {
            let copy = ClipboardEvent::SetText {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: format!("copy {at}"),
            };
            let key = InputEvent::Key {
                console: 0,
                evdev_code: 47,
                pressed: at % 2 == 0,
            };
            for event in [InputEvent::Clipboard(copy), key] {
                input.send(event).await.unwrap();
            }
        }
        std::future::pending::<()>().await;
    });
    // One answer that never comes takes ten seconds.
    tokio::time::timeout(Duration::from_secs(9), async {
        let mut keys = 0;
        while keys < 20 {
            keys += usize::from(matches!(peer.next_input().await, Observed::Key { .. }));
        }
    })
    .await
    .expect("every key arrives");
    assert!(!running.is_finished());
    restless.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_guest_that_floods_its_agents_port_has_its_agent_served() {
    const PORT: &str = "/org/qemu/Display1/Chardev_agent";
    let (streams, mut opened) = mpsc::channel(1);
    let peer = MockPeer::start_with(PeerOptions {
        consoles: vec![(0, "Graphic", true)],
        with_audio: false,
        with_clipboard: true,
        leds: 0,
        with_webcam: false,
        agent: Some(streams),
        with_ui_info: false,
    });
    let (to_wayland, _copied) = mpsc::channel(8);
    let client = attach(&peer, to_wayland).await;
    let restless = restless(&peer, PORT.to_owned());
    tokio::spawn(async move {
        let (_files, mut receiver) = files();
        client.run_agent(&mut receiver).await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let control = peer.state.control.get().unwrap();
    let port = control.object_server().interface::<_, MockAgentPort>(PORT);
    port.await.unwrap().get_mut().await.open = true;
    let stream = tokio::time::timeout(Duration::from_secs(9), opened.recv()).await;
    assert!(stream.expect("the port is served").is_some());
    restless.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_guest_that_copies_and_never_answers_is_asked_for_its_last_copy_alone() {
    let peer = MockPeer::start(&[0]);
    peer.state.guest_is_silent.store(true, Ordering::Relaxed);
    let (to_wayland, mut copied) = mpsc::channel(8);
    let client = attach(&peer, to_wayland).await;
    let control = peer.state.control.get().unwrap();
    let grab = async |serial: u32| {
        let body = (
            CLIPBOARD_SELECTION_CLIPBOARD,
            serial,
            vec![CLIPBOARD_MIME_UTF8],
        );
        let (path, interface) = (CLIPBOARD_PATH, Some(CLIPBOARD_INTERFACE));
        let grab = control.call_method(None::<()>, path, interface, "Grab", &body);
        grab.await.unwrap();
    };
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = tasks();
    for serial in 0..1000 {
        grab(serial).await;
    }
    // The mock's own calls wait too, one for each request that reached it.
    let waiting = peer.state.waiting.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let more = tasks().saturating_sub(before + waiting);
    assert!(more <= 10, "{more} tasks wait for the guest");

    // One that answers after all is heard.
    peer.state.guest_is_silent.store(false, Ordering::Relaxed);
    *peer.state.guest_clipboard.lock().await = "at last".to_owned();
    grab(1000).await;
    let heard = tokio::time::timeout(Duration::from_secs(5), copied.recv()).await;
    assert_eq!(
        heard.expect("the copy arrives"),
        Some(ClipboardEvent::SetText {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            text: "at last".to_owned(),
        })
    );
    drop(client);
}
