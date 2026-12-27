// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! QEMU's D-Bus display, input, clipboard, and audio protocol, implemented with `zbus` 6.
//!
//! Supports every way QEMU and libvirt expose `-display dbus`:
//! - Message bus (`Transport::Bus`, for `-display dbus,addr=...` and libvirt `<graphics type='dbus'/>`),
//! - QMP handover (`Transport::Qmp`, `getfd` + `add_client("@dbus-display")` for `-display dbus,p2p=yes`),
//! - Direct P2P address (`Transport::P2p`, for mock peers and direct P2P forwarders), and
//! - Inherited connected P2P descriptor (`Transport::Fd`, for `virDomainOpenGraphicsFD`).
//!
//! Each `RegisterListener` call transfers one end of a Unix socket pair; the other end becomes a
//! `zbus` P2P server connection exporting the client-side listener interfaces.

pub mod audio;
pub mod auth;
pub mod chardev;
pub mod clipboard;
pub mod display;
mod tablet;

use std::collections::HashMap;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use log::{debug, info, warn};
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};
use zbus::connection::{AuthMechanism, Builder};
use zbus::message::{Flags, Message, Type as MessageType};
use zbus::{Connection, DynamicType, MessageStream, OwnedVariant, Variant};

use crate::agent::protocol::Mouse;
use crate::agent::{self, Agent, FileReceiver};
use crate::config::{Config, Transport};
use crate::event::{ClipboardEvent, DisplaySender, InputEvent, Screen, TouchKind};
use crate::keymap::{
    QEMU_BUTTON_WHEEL_DOWN, QEMU_BUTTON_WHEEL_LEFT, QEMU_BUTTON_WHEEL_RIGHT, QEMU_BUTTON_WHEEL_UP,
    evdev_to_qemu, linux_button_to_qemu,
};
use crate::seldom::Seldom;
use crate::{qmp, usbredir};
use audio::{AudioInListener, AudioOut, AudioOutListener, Microphone};
use clipboard::{ClipboardBridge, GUEST_SETTLE};
use display::{ConsoleState, DisplayListener, Dmabuf2Listener, LISTENER_PATH, MapListener};
use tablet::Tablet;

/// QEMU's VM object path.
pub const VM_PATH: &str = "/org/qemu/Display1/VM";
/// QEMU's audio object path.
pub const AUDIO_PATH: &str = "/org/qemu/Display1/Audio";
/// QEMU's console interface name.
pub const CONSOLE_INTERFACE: &str = "org.qemu.Display1.Console";
/// QEMU's keyboard interface name.
pub const KEYBOARD_INTERFACE: &str = "org.qemu.Display1.Keyboard";
/// QEMU's mouse interface name.
pub const MOUSE_INTERFACE: &str = "org.qemu.Display1.Mouse";
/// QEMU's multi-touch interface name.
pub const MULTITOUCH_INTERFACE: &str = "org.qemu.Display1.MultiTouch";
/// QEMU's interface for a console's screen, from 11.2 on.
pub const UI_INFO_INTERFACE: &str = "org.qemu.Display1.UIInfo";
const AUDIO_INTERFACE: &str = "org.qemu.Display1.Audio";
const AUDIO_OUT_PATH: &str = "/org/qemu/Display1/AudioOutListener";
const AUDIO_IN_PATH: &str = "/org/qemu/Display1/AudioInListener";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const VM_INTERFACE: &str = "org.qemu.Display1.VM";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
/// The Caps Lock light in `Keyboard.Modifiers`.
const CAPS_LOCK_LED: u32 = 1 << 2;
/// Caps Lock's evdev code, which is its QEMU key number too.
const KEY_CAPSLOCK: u32 = 58;
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The object path of a QEMU console head.
pub fn console_path(qemu_console_id: u32) -> String {
    format!("/org/qemu/Display1/Console_{qemu_console_id}")
}

/// Identity and console topology read from `org.qemu.Display1.VM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmInfo {
    pub name: String,
    pub uuid: String,
    pub console_ids: Vec<u32>,
}

/// Capabilities probed from a running QEMU instance without registering active listeners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuProbe {
    pub vm: VmInfo,
    pub graphic_consoles: u32,
    pub has_audio: bool,
    pub has_clipboard_interface: bool,
    pub has_webcam: bool,
    /// Whether the bridge can be the peer of the guest's agent ([`agent`]).
    pub has_agent: bool,
    pub vdagent: Option<qmp::VdagentStatus>,
    /// The render node of the GPU that QEMU draws on ([`qmp::render_node`]).
    pub render_node: Option<PathBuf>,
}

/// Probes a running QEMU instance for graphic consoles, D-Bus audio, and clipboard support
/// without attaching display or audio listeners.
///
/// # Errors
///
/// Returns an error if the QEMU transport cannot be reached or does not expose
/// `org.qemu.Display1.VM`.
pub async fn probe(
    transport: &Transport,
    wait_for_qemu: bool,
    max_consoles: u32,
    shutdown: watch::Receiver<bool>,
) -> Result<QemuProbe, String> {
    let (control, destination) =
        connect_control_with_wait(transport, wait_for_qemu, shutdown).await?;
    let vm = vm_info(&control, destination.as_deref()).await?;
    let graphic_ids = select_graphic_consoles(
        &control,
        destination.as_deref(),
        &vm.console_ids,
        max_consoles,
    )
    .await?;
    let graphic_consoles = u32::try_from(graphic_ids.len()).unwrap_or(0);
    let has_audio = introspect_has_interface(
        &control,
        destination.as_deref(),
        AUDIO_PATH,
        AUDIO_INTERFACE,
    )
    .await;
    let has_clipboard_interface = introspect_has_interface(
        &control,
        destination.as_deref(),
        clipboard::CLIPBOARD_PATH,
        clipboard::CLIPBOARD_INTERFACE,
    )
    .await;
    let webcam = chardev::find(&control, destination.as_deref(), chardev::WEBCAM_NAME).await;
    let agent = chardev::find(&control, destination.as_deref(), agent::PORT_NAME).await;
    let (vdagent, render_node) = match transport {
        Transport::Qmp { socket } => (
            qmp::query_vdagent(socket).await.ok(),
            qmp::render_node(socket).await,
        ),
        _ => (None, None),
    };
    Ok(QemuProbe {
        vm,
        graphic_consoles,
        has_audio,
        has_clipboard_interface,
        has_webcam: matches!(webcam, Ok(Some(_))),
        has_agent: matches!(agent, Ok(Some(_))),
        vdagent,
        render_node,
    })
}

async fn introspect_has_interface(
    connection: &Connection,
    destination: Option<&str>,
    path: &str,
    interface: &str,
) -> bool {
    let Ok(reply) = connection
        .call_method(
            destination,
            path,
            Some("org.freedesktop.DBus.Introspectable"),
            "Introspect",
            &(),
        )
        .await
    else {
        return false;
    };
    let Ok(xml) = reply.body().deserialize::<String>() else {
        return false;
    };
    let needle = format!("name=\"{interface}\"");
    let single_quoted = format!("name='{interface}'");
    xml.contains(&needle) || xml.contains(&single_quoted)
}

async fn connect_control_with_wait(
    transport: &Transport,
    wait_for_qemu: bool,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(Connection, Option<String>), String> {
    let can_retry = wait_for_qemu && !matches!(transport, Transport::Fd { .. });
    // Waiting can be in vain, as for a path mistyped or a QEMU that refuses the bridge, so each
    // new reason is said.
    let mut told = String::new();
    loop {
        let error = match open_control(transport).await {
            Ok(pair) => match vm_info(&pair.0, pair.1.as_deref()).await {
                Ok(_) => return Ok(pair),
                Err(error) => error,
            },
            Err(error) => error,
        };
        if !can_retry {
            return Err(error);
        }
        if error != told {
            info!(target: "qemu", "waiting for QEMU: {error}");
            told = error;
        }
        tokio::select! {
            () = tokio::time::sleep(WAIT_POLL_INTERVAL) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Err("canceled while waiting for QEMU".to_owned());
                }
            }
        }
    }
}

/// Live control, clipboard, and callback connections for one QEMU peer.
pub struct QemuClient {
    control: Connection,
    destination: Option<String>,
    callbacks: Vec<Connection>,
    consoles: Vec<u32>,
    state: Arc<ConsoleState>,
    clipboard: Option<ClipboardBridge>,
    agent: Option<AgentPort>,
}

/// The guest's agent where the bridge is its peer.
struct AgentPort {
    agent: Arc<Agent>,
    /// The character device of its port.
    path: String,
    to_wayland: Option<mpsc::Sender<ClipboardEvent>>,
}

impl QemuClient {
    /// Connects to QEMU, discovers graphic consoles, and registers requested display, audio, and
    /// clipboard listeners.
    ///
    /// When `config.wait_for_qemu` is set, transient connection failures are retried until
    /// `shutdown` fires.
    ///
    /// # Errors
    ///
    /// The transport, `EXTERNAL` handshake, VM properties, graphic console discovery, or display
    /// listener registration may fail. Absent audio or clipboard interfaces are logged as warnings
    /// so display and input sessions still connect to minimal VMs.
    pub async fn connect(
        config: &Config,
        sender: DisplaySender,
        audio_output: AudioOut,
        microphone: Arc<Microphone>,
        clipboard_to_wayland: Option<mpsc::Sender<ClipboardEvent>>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Self, String> {
        let (control, destination) =
            connect_control_with_wait(&config.transport, config.wait_for_qemu, shutdown).await?;

        let vm = vm_info(&control, destination.as_deref()).await?;
        info!(
            target: "qemu",
            "QEMU D-Bus peer connected: name={:?}, consoles={:?}",
            vm.name,
            vm.console_ids
        );

        let graphic_ids = select_graphic_consoles(
            &control,
            destination.as_deref(),
            &vm.console_ids,
            config.consoles,
        )
        .await?;
        if graphic_ids.is_empty() {
            return Err("QEMU exports no graphic console".to_owned());
        }

        let state = Arc::new(ConsoleState::default());
        let mut callbacks = Vec::new();
        let mut attached_slots = Vec::new();
        for (slot_index, &qemu_id) in graphic_ids.iter().enumerate() {
            let slot = u32::try_from(slot_index).expect("at most 2 graphic consoles");
            state.set_qemu_id(slot, qemu_id);
            let path = console_path(qemu_id);
            let absolute = property::<bool>(
                &control,
                destination.as_deref(),
                &path,
                MOUSE_INTERFACE,
                "IsAbsolute",
            )
            .await
            .unwrap_or(true);
            state.set_absolute(slot, absolute);
            let interfaces = property::<Vec<String>>(
                &control,
                destination.as_deref(),
                &path,
                CONSOLE_INTERFACE,
                "Interfaces",
            )
            .await
            .ok();
            let keyboard = interfaces.as_ref().map_or(slot == 0, |list| {
                list.iter().any(|iface| iface == KEYBOARD_INTERFACE)
            });
            let exports = |name: &str| {
                interfaces
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|iface| iface == name))
            };
            let multitouch = exports(MULTITOUCH_INTERFACE);
            state.set_ui_info(slot, exports(UI_INFO_INTERFACE));
            state.set_keyboard(slot, keyboard);
            if keyboard {
                let leds = property::<u32>(
                    &control,
                    destination.as_deref(),
                    &path,
                    KEYBOARD_INTERFACE,
                    "Modifiers",
                )
                .await
                .unwrap_or(0);
                state.set_caps_lock(slot, leds & CAPS_LOCK_LED != 0);
            }
            state.set_multitouch(slot, multitouch);

            let callback = register_display_listener(
                &control,
                destination.as_deref(),
                slot,
                qemu_id,
                sender.clone(),
                Arc::clone(&state),
                config,
            )
            .await?;
            callbacks.push(callback);
            attached_slots.push(slot);
            info!(
                target: "qemu",
                "Console_{qemu_id} (slot {slot}) registered: absolute={absolute}, shared_map={}, dmabuf={}, multitouch={multitouch}",
                config.shared_map,
                config.dmabuf
            );
        }

        if config.audio_mode.plays_output() {
            match register_audio_output(&control, destination.as_deref(), audio_output).await {
                Ok(callback) => {
                    callbacks.push(callback);
                    info!(target: "audio", "QEMU AudioOutListener registered");
                }
                Err(error) => {
                    warn!(
                        target: "audio",
                        "QEMU audio output unavailable ({error}); continuing without playback (ensure -display dbus,audiodev=<id>)"
                    );
                }
            }
        }
        if config.microphone && config.audio_mode.captures_input() {
            match register_audio_input(&control, destination.as_deref(), microphone).await {
                Ok(callback) => {
                    callbacks.push(callback);
                    info!(target: "audio", "QEMU AudioInListener registered");
                }
                Err(error) => {
                    warn!(
                        target: "audio",
                        "QEMU audio input unavailable ({error}); continuing without microphone"
                    );
                }
            }
        } else if config.microphone {
            debug!(
                target: "audio",
                "microphone requested with {:?}; AudioInListener not registered",
                config.audio_mode
            );
        }

        let port = chardev::find(&control, destination.as_deref(), agent::PORT_NAME)
            .await
            .unwrap_or_else(|error| {
                debug!(target: "qemu", "{error}");
                None
            });
        let clipboard = if config.clipboard
            && port.is_none()
            && let Some(to_wayland) = clipboard_to_wayland.clone()
        {
            let bridge = ClipboardBridge::new(control.clone(), destination.clone(), to_wayland);
            match bridge.register().await {
                Ok(()) => {
                    info!(target: "clipboard", "QEMU clipboard bridge registered");
                    Some(bridge)
                }
                Err(error) => {
                    debug!(
                        target: "clipboard",
                        "QEMU clipboard unavailable ({error}); continuing without clipboard"
                    );
                    None
                }
            }
        } else {
            None
        };
        let agent = port.map(|path| AgentPort {
            agent: Arc::new(Agent::new(config.clipboard)),
            path,
            to_wayland: clipboard_to_wayland.filter(|_| config.clipboard),
        });

        if destination.is_some() {
            for interface in [MOUSE_INTERFACE, KEYBOARD_INTERFACE] {
                let rule = format!(
                    "type='signal',interface='{PROPERTIES_INTERFACE}',member='PropertiesChanged',arg0='{interface}'"
                );
                if let Err(error) = control
                    .call_method(
                        Some(DBUS_INTERFACE),
                        DBUS_PATH,
                        Some(DBUS_INTERFACE),
                        "AddMatch",
                        &(rule,),
                    )
                    .await
                {
                    debug!(target: "qemu", "AddMatch for {interface} properties failed: {error}");
                }
            }
        }

        Ok(Self {
            control,
            destination,
            callbacks,
            consoles: attached_slots,
            state,
            clipboard,
            agent,
        })
    }

    /// Logical console slots (`0`, `1`) that completed listener registration.
    pub fn consoles(&self) -> &[u32] {
        &self.consoles
    }

    /// Shared guest dimensions and input capabilities.
    pub fn console_state(&self) -> Arc<ConsoleState> {
        Arc::clone(&self.state)
    }

    /// Number of live callback connections, including audio.
    pub fn callback_count(&self) -> usize {
        self.callbacks.len()
    }

    /// Whether the guest's clipboard is carried, by QEMU or its agent's peer here.
    pub fn has_clipboard(&self) -> bool {
        self.clipboard.is_some() || self.carries_pictures()
    }

    /// Whether the guest's clipboard is carried with pictures, by its agent's peer here.
    pub fn carries_pictures(&self) -> bool {
        self.agent
            .as_ref()
            .is_some_and(|port| port.to_wayland.is_some())
    }

    /// Serves the guest's agent for as long as the future runs, where its port is the bridge's.
    pub async fn run_agent(&self, files: &mut FileReceiver) {
        let Some(port) = self.agent.as_ref() else {
            return;
        };
        let destination = self.destination.as_deref();
        let (told, open) = watch::channel(false);
        let plug = async || {
            let stream = chardev::open(&self.control, destination, &port.path).await?;
            rustix::net::sockopt::set_socket_send_buffer_size(&stream, agent::STREAM_HOLDS)
                .map_err(|error| format!("size the stream to {}: {error}", port.path))?;
            Ok(stream)
        };
        let shows = || [self.state.size(0), self.state.size(1)];
        tokio::select! {
            ended = chardev::follow(&self.control, destination, &port.path, &told) => {
                if let Err(error) = ended {
                    debug!(target: "qemu", "the guest's agent is no longer followed: {error}");
                }
            }
            () = port.agent.run(open, plug, shows, port.to_wayland.clone(), files) => {}
        }
    }

    /// Offers the guest the webcam at `socket` for as long as the future runs, where QEMU has a
    /// character device for it.
    pub async fn run_webcam(&self, socket: PathBuf) {
        let destination = self.destination.as_deref();
        match chardev::find(&self.control, destination, chardev::WEBCAM_NAME).await {
            Ok(Some(path)) => {
                usbredir::run(socket, || chardev::open(&self.control, destination, &path)).await;
            }
            Ok(None) => {}
            Err(error) => debug!(target: "usbredir", "{error}"),
        }
    }

    /// Runs the task that passes on input and the host's clipboard and watches properties, until
    /// shutdown, channel closure, or control-peer disconnect.
    ///
    /// Held keys and buttons are released on every exit path. Pointer bursts are coalesced without
    /// reordering discrete events, and no lock is held across a D-Bus call. The properties are
    /// watched while a call waits for its answer: the connection waits for who takes its signals,
    /// and a guest that switches its keyboard's lights fast enough would hold the answer back.
    pub async fn run_input(
        &self,
        mut input: mpsc::Receiver<InputEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let mut driver = InputDriver::new(
            self.control.clone(),
            self.destination.clone(),
            Arc::clone(&self.state),
            self.clipboard.clone(),
            self.agent.as_ref().map(|port| Arc::clone(&port.agent)),
            self.consoles.len() > 1,
        );
        let mut signals = MessageStream::from(&self.control);
        let watched = async {
            while let Some(signal) = signals.next().await {
                if let Ok(message) = signal {
                    handle_properties_signal(&message, &self.state);
                }
            }
            std::future::pending::<()>().await;
        };
        let handled = async {
            let outcome = 'input: loop {
                let tells = driver.tells;
                tokio::select! {
                    () = sleep_until(tells.unwrap_or_else(Instant::now)), if tells.is_some() => {
                        if let Err(error) = driver.tell_of_screens().await {
                            break Err(error);
                        }
                    }
                    event = input.recv() => {
                        let Some(first) = event else { break Ok(()); };
                        let batch = coalesce_input_batch(first, &mut input, 64);
                        for event in batch {
                            if let Err(error) = driver.handle(event).await {
                                break 'input Err(error);
                            }
                        }
                    }
                    _ = self.control.closed() => break Err("QEMU D-Bus control connection closed".to_owned()),
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break Ok(());
                        }
                    }
                }
            };
            driver.release_all().await;
            if let Some(bridge) = self.clipboard.as_ref() {
                bridge.unregister().await;
            }
            outcome
        };
        tokio::select! {
            outcome = handled => outcome,
            () = watched => unreachable!("the properties are watched without end"),
        }
    }

    /// Waits for QEMU to go: for the control connection, or for the first console's listener,
    /// which ends with QEMU also where the control connection is to a bus that stays.
    pub async fn closed(&self) {
        let listener = async {
            match self.callbacks.first() {
                Some(listener) => listener.closed().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.control.closed() => {}
            _ = listener => {}
        }
    }
}

async fn open_control(transport: &Transport) -> Result<(Connection, Option<String>), String> {
    match transport {
        Transport::Bus { addr, destination } => {
            let connection = Builder::address(addr.as_str())
                .auth_mechanism(AuthMechanism::External)
                .method_timeout(Duration::from_secs(10))
                .build()
                .await
                .map_err(|error| format!("connect D-Bus message bus {addr}: {error}"))?;
            Ok((connection, Some(destination.clone())))
        }
        Transport::Qmp { socket } => {
            let stream = qmp::open_dbus_p2p(socket).await?;
            let (stream, guid) = auth::authenticate_p2p_stream(stream)
                .await
                .map_err(|error| format!("D-Bus P2P handshake after QMP handover: {error}"))?;
            let connection = Builder::authenticated_socket(stream, guid)
                .p2p()
                .method_timeout(Duration::from_secs(10))
                .build()
                .await
                .map_err(|error| {
                    format!("build D-Bus P2P connection after QMP handover: {error}")
                })?;
            Ok((connection, None))
        }
        Transport::P2p { addr } => {
            if let Some(path) = unix_path_from_dbus_addr(addr) {
                let stream = tokio::net::UnixStream::connect(&path)
                    .await
                    .map_err(|error| format!("connect QEMU P2P D-Bus {addr}: {error}"))?;
                let (stream, guid) = auth::authenticate_tokio_stream(stream)
                    .await
                    .map_err(|error| format!("D-Bus P2P handshake {addr}: {error}"))?;
                let connection = Builder::authenticated_socket(stream, guid)
                    .p2p()
                    .method_timeout(Duration::from_secs(10))
                    .build()
                    .await
                    .map_err(|error| format!("build QEMU P2P D-Bus {addr}: {error}"))?;
                return Ok((connection, None));
            }
            let connection = Builder::address(addr.as_str())
                .p2p()
                .auth_mechanism(AuthMechanism::External)
                .method_timeout(Duration::from_secs(10))
                .build()
                .await
                .map_err(|error| format!("connect QEMU P2P D-Bus {addr}: {error}"))?;
            Ok((connection, None))
        }
        Transport::Fd { fd } => {
            let stream = adopt_unix_stream_fd(*fd)?;
            let (stream, guid) = auth::authenticate_p2p_stream(stream)
                .await
                .map_err(|error| format!("D-Bus P2P handshake on inherited fd {fd}: {error}"))?;
            let connection = Builder::authenticated_socket(stream, guid)
                .p2p()
                .method_timeout(Duration::from_secs(10))
                .build()
                .await
                .map_err(|error| {
                    format!("build D-Bus P2P connection on inherited fd {fd}: {error}")
                })?;
            Ok((connection, None))
        }
    }
}

fn unix_path_from_dbus_addr(addr: &str) -> Option<String> {
    let rest = addr.strip_prefix("unix:")?;
    for part in rest.split(',') {
        if let Some(path) = part.strip_prefix("path=")
            && !path.is_empty()
        {
            return Some(path.to_owned());
        }
    }
    None
}

fn adopt_unix_stream_fd(raw_fd: i32) -> Result<StdUnixStream, String> {
    // SAFETY: `raw_fd` was explicitly supplied by the parent launcher via `--dbus-fd` (>= 3)
    // and is validated immediately with `fstat` before use; duplicating avoids double-close if
    // adoption is retried.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(raw_fd) };
    let stat = rustix::fs::fstat(borrowed)
        .map_err(|error| format!("fstat inherited descriptor {raw_fd}: {error}"))?;
    let file_type = rustix::fs::FileType::from_raw_mode(stat.st_mode);
    if file_type != rustix::fs::FileType::Socket {
        return Err(format!("inherited descriptor {raw_fd} is not a socket"));
    }
    let dup = rustix::io::fcntl_dupfd_cloexec(borrowed, 3)
        .map_err(|error| format!("dup inherited descriptor {raw_fd}: {error}"))?;
    Ok(StdUnixStream::from(dup))
}

async fn select_graphic_consoles(
    control: &Connection,
    destination: Option<&str>,
    console_ids: &[u32],
    requested: u32,
) -> Result<Vec<u32>, String> {
    let limit = usize::try_from(requested).unwrap_or(1).clamp(1, 2);
    let mut selected = Vec::with_capacity(limit);
    for &id in console_ids {
        let path = console_path(id);
        let kind = property::<String>(control, destination, &path, CONSOLE_INTERFACE, "Type").await;
        match kind {
            Ok(ref text) if !text.eq_ignore_ascii_case("Graphic") => {
                debug!(target: "qemu", "skipping non-graphic Console_{id} (Type={text:?})");
                continue;
            }
            Ok(_) | Err(_) => {
                selected.push(id);
                if selected.len() == limit {
                    break;
                }
            }
        }
    }
    if selected.len() < limit && limit > 1 {
        warn!(
            target: "qemu",
            "requested {limit} graphic consoles, found {}; continuing with attached consoles",
            selected.len()
        );
    }
    Ok(selected)
}

fn handle_properties_signal(message: &Message, state: &ConsoleState) {
    let header = message.header();
    if header.message_type() != MessageType::Signal {
        return;
    }
    if header.interface().map(|i| i.as_str()) != Some(PROPERTIES_INTERFACE)
        || header.member().map(|m| m.as_str()) != Some("PropertiesChanged")
    {
        return;
    }
    let Some(path) = header.path().map(|p| p.as_str()) else {
        return;
    };
    let Some(qemu_id) = path
        .strip_prefix("/org/qemu/Display1/Console_")
        .and_then(|suffix| suffix.parse::<u32>().ok())
    else {
        return;
    };
    let Some(slot) = state.slot_for_qemu_id(qemu_id) else {
        return;
    };
    let Ok((interface, mut changed, _invalidated)): Result<
        (String, HashMap<String, OwnedVariant>, Vec<String>),
        _,
    > = message.body().deserialize() else {
        return;
    };
    if interface == KEYBOARD_INTERFACE {
        if let Some(value) = changed.remove("Modifiers")
            && let Ok(leds) = u32::try_from(value)
        {
            state.set_caps_lock(slot, leds & CAPS_LOCK_LED != 0);
        }
        return;
    }
    if interface != MOUSE_INTERFACE {
        return;
    }
    if let Some(value) = changed.remove("IsAbsolute")
        && let Ok(absolute) = bool::try_from(value)
    {
        let previous = state.is_absolute(slot);
        state.set_absolute(slot, absolute);
        static SAID: Seldom = Seldom::new();
        if previous != absolute && SAID.may() {
            info!(
                target: "input",
                "Console_{qemu_id} mouse mode changed: absolute={absolute}"
            );
        }
    }
}

async fn register_display_listener(
    control: &Connection,
    destination: Option<&str>,
    slot: u32,
    qemu_id: u32,
    sender: DisplaySender,
    state: Arc<ConsoleState>,
    config: &Config,
) -> Result<Connection, String> {
    let (local, peer) = StdUnixStream::pair()
        .map_err(|error| format!("create display listener socket pair: {error}"))?;
    let path = console_path(qemu_id);
    let fd = zbus::Fd::from(&peer);
    let server = async {
        let (stream, guid) = auth::authenticate_p2p_stream(local).await?;
        let mut builder = Builder::authenticated_socket(stream, guid).p2p().serve_at(
            LISTENER_PATH,
            DisplayListener::new(
                slot,
                sender.clone(),
                Arc::clone(&state),
                config.shared_map,
                config.dmabuf,
            ),
        );
        if config.shared_map {
            builder = builder.serve_at(
                LISTENER_PATH,
                MapListener::new(slot, sender.clone(), Arc::clone(&state)),
            );
        }
        if config.dmabuf {
            builder = builder.serve_at(LISTENER_PATH, Dmabuf2Listener::new(slot, sender, state));
        }
        builder.build().await.map_err(|error| error.to_string())
    };
    let register = async {
        control
            .call_method(
                destination,
                path.as_str(),
                Some(CONSOLE_INTERFACE),
                "RegisterListener",
                &fd,
            )
            .await
            .map_err(|error| error.to_string())
    };
    let (connection, _) = tokio::try_join!(server, register)
        .map_err(|error| format!("register Console_{qemu_id} listener: {error}"))?;
    drop(fd);
    drop(peer);
    Ok(connection)
}

async fn register_audio_output(
    control: &Connection,
    destination: Option<&str>,
    output: AudioOut,
) -> Result<Connection, String> {
    let (local, peer) = StdUnixStream::pair()
        .map_err(|error| format!("create audio output socket pair: {error}"))?;
    let fd = zbus::Fd::from(&peer);
    let server = async {
        let (stream, guid) = auth::authenticate_p2p_stream(local).await?;
        Builder::authenticated_socket(stream, guid)
            .p2p()
            .serve_at(AUDIO_OUT_PATH, AudioOutListener::new(output))
            .build()
            .await
            .map_err(|error| error.to_string())
    };
    let register = async {
        control
            .call_method(
                destination,
                AUDIO_PATH,
                Some(AUDIO_INTERFACE),
                "RegisterOutListener",
                &fd,
            )
            .await
            .map_err(|error| error.to_string())
    };
    let (connection, _) = tokio::try_join!(server, register)
        .map_err(|error| format!("register AudioOutListener: {error}"))?;
    drop(fd);
    drop(peer);
    Ok(connection)
}

async fn register_audio_input(
    control: &Connection,
    destination: Option<&str>,
    microphone: Arc<Microphone>,
) -> Result<Connection, String> {
    let (local, peer) = StdUnixStream::pair()
        .map_err(|error| format!("create audio input socket pair: {error}"))?;
    let fd = zbus::Fd::from(&peer);
    let server = async {
        let (stream, guid) = auth::authenticate_p2p_stream(local).await?;
        Builder::authenticated_socket(stream, guid)
            .p2p()
            .serve_at(AUDIO_IN_PATH, AudioInListener::new(microphone))
            .build()
            .await
            .map_err(|error| error.to_string())
    };
    let register = async {
        control
            .call_method(
                destination,
                AUDIO_PATH,
                Some(AUDIO_INTERFACE),
                "RegisterInListener",
                &fd,
            )
            .await
            .map_err(|error| error.to_string())
    };
    let (connection, _) = tokio::try_join!(server, register)
        .map_err(|error| format!("register AudioInListener: {error}"))?;
    drop(fd);
    drop(peer);
    Ok(connection)
}

/// Reads the VM's identity and console list.
pub async fn vm_info(connection: &Connection, destination: Option<&str>) -> Result<VmInfo, String> {
    let name = property::<String>(connection, destination, VM_PATH, VM_INTERFACE, "Name").await?;
    let uuid = property::<String>(connection, destination, VM_PATH, VM_INTERFACE, "UUID").await?;
    let console_ids =
        property::<Vec<u32>>(connection, destination, VM_PATH, VM_INTERFACE, "ConsoleIDs").await?;
    Ok(VmInfo {
        name,
        uuid,
        console_ids,
    })
}

async fn property<T>(
    connection: &Connection,
    destination: Option<&str>,
    path: &str,
    interface: &str,
    name: &str,
) -> Result<T, String>
where
    T: TryFrom<OwnedVariant>,
    T::Error: Into<zbus::Error>,
{
    let reply = connection
        .call_method(
            destination,
            path,
            Some(PROPERTIES_INTERFACE),
            "Get",
            &(interface, name),
        )
        .await
        .map_err(|error| format!("get {interface}.{name}: {error}"))?;
    let (variant,): (OwnedVariant,) = reply
        .body()
        .deserialize()
        .map_err(|error| format!("decode {interface}.{name}: {error}"))?;
    T::try_from(variant).map_err(|error| format!("decode {interface}.{name}: {}", error.into()))
}

async fn call_noreply<B>(
    connection: &Connection,
    destination: Option<&str>,
    path: &str,
    interface: &str,
    method: &str,
    body: &B,
) -> Result<(), String>
where
    B: Serialize + DynamicType,
{
    let mut builder = Message::method_call(path, method)
        .interface(interface)
        .with_flags(Flags::NO_REPLY_EXPECTED);
    if let Some(dest) = destination {
        builder = builder.destination(dest);
    }
    let message = builder
        .build(body)
        .map_err(|error| format!("encode {interface}.{method}: {error}"))?;
    connection
        .send(&message)
        .await
        .map_err(|error| format!("send {interface}.{method}: {error}"))
}

/// How long a screen has to stay as it is before the guest is told of it. The compositor gives a
/// new size one side at a time, some milliseconds apart.
const SCREENS_SETTLE: Duration = Duration::from_millis(100);

/// The least time between two of these. Linux forgets a change that comes while it still reads the
/// one before, and its desktop keeps the size it had then.
const SCREENS_APART: Duration = Duration::from_millis(500);

struct InputDriver {
    control: Connection,
    destination: Option<String>,
    state: Arc<ConsoleState>,
    /// QEMU key number and owning console slot by evdev code.
    keys: HashMap<u32, (u32, u32)>,
    /// Whether the Caps Lock presses passed on so far leave it on.
    caps_wanted: bool,
    /// Owning console slot by pressed QEMU mouse button index.
    buttons: HashMap<u32, u32>,
    last_absolute: [(u32, u32); 2],
    tablet: Tablet,
    /// The console the last position was on.
    pointed: usize,
    last_surface_pointer: [Option<(f64, f64)>; 2],
    relative_remainder: [(f64, f64); 2],
    requested: [Screen; 2],
    /// The consoles whose screen the guest is yet to be told of, and when.
    untold: [bool; 2],
    tells: Option<Instant>,
    told: Option<Instant>,
    clipboard: Option<ClipboardBridge>,
    agent: Option<Arc<Agent>>,
    two_screens: bool,
    /// Whether the pointer went to the agent last.
    by_agent: bool,
}

impl InputDriver {
    fn new(
        control: Connection,
        destination: Option<String>,
        state: Arc<ConsoleState>,
        clipboard: Option<ClipboardBridge>,
        agent: Option<Arc<Agent>>,
        two_screens: bool,
    ) -> Self {
        Self {
            control,
            destination,
            state,
            keys: HashMap::new(),
            caps_wanted: false,
            buttons: HashMap::new(),
            last_absolute: [(0, 0); 2],
            tablet: Tablet::default(),
            pointed: 0,
            last_surface_pointer: [None, None],
            relative_remainder: [(0.0, 0.0); 2],
            requested: [Screen::default(); 2],
            untold: [false; 2],
            tells: None,
            told: None,
            clipboard,
            agent,
            two_screens,
            by_agent: false,
        }
    }

    /// The guest's agent, where the pointer on `console` goes to it: with two screens, of which
    /// QEMU's tablet cannot name one, also while the page shows but one, as the guest may still use
    /// both; and with no tablet. A lone screen needs no more than the tablet. What is held is let
    /// go the way it was pressed.
    fn pointing_agent(&mut self, console: u32) -> Option<&Agent> {
        let agent = self.agent.as_ref().filter(|agent| agent.takes_mouse());
        if agent.is_none() || self.buttons.is_empty() {
            let needed = self.two_screens || !self.state.is_absolute(console);
            self.by_agent = agent.is_some() && needed;
        }
        self.agent.as_deref().filter(|_| self.by_agent)
    }

    /// Tells the agent where the pointer is and what is held, `more` besides; whether the pointer
    /// goes to it at all.
    fn point(&mut self, more: u32) -> bool {
        let slot = self.pointed;
        let display = u8::from(slot == 1);
        let buttons = self
            .buttons
            .keys()
            .fold(more, |held, button| held | agent_button(*button));
        let (x, y) = self.last_absolute[slot];
        let Some(agent) = self.pointing_agent(u32::from(display)) else {
            return false;
        };
        agent.point(Mouse {
            x,
            y,
            buttons,
            display,
        });
        true
    }

    fn path_for(&self, console_slot: u32) -> String {
        console_path(self.state.qemu_id(console_slot))
    }

    async fn handle(&mut self, event: InputEvent) -> Result<(), String> {
        if let InputEvent::Key { pressed: true, .. }
        | InputEvent::PointerButton { pressed: true, .. } = event
            && let Some(agent) = self.agent.as_ref()
        {
            agent.used();
        }
        match event {
            InputEvent::Key {
                console,
                evdev_code,
                pressed,
            } => {
                let Some(key) = evdev_to_qemu(evdev_code) else {
                    return Ok(());
                };
                let console = self.keys.get(&evdev_code).map_or_else(
                    || keyboard_console(&self.state, console),
                    |(console, _)| *console,
                );
                if pressed && !self.keys.contains_key(&evdev_code) {
                    self.settle_caps_lock(console, evdev_code).await?;
                }
                self.send_key(console, key, pressed).await?;
                if pressed {
                    self.keys.insert(evdev_code, (console, key));
                } else {
                    self.keys.remove(&evdev_code);
                }
            }
            InputEvent::PointerAbsolute {
                console,
                x,
                y,
                surface_width,
                surface_height,
                enter,
                delta,
            } => {
                if self.pointing_agent(console).is_some() || self.state.is_absolute(console) {
                    if let Some(slot) = console_slot(console) {
                        self.last_surface_pointer[slot] = Some((x, y));
                    }
                    let (gx, gy) =
                        self.scale_absolute(console, x, y, surface_width, surface_height);
                    self.set_absolute(console, gx, gy).await?;
                } else if let Some(slot) = console_slot(console) {
                    // Guest is in relative mouse mode (e.g., BIOS/GRUB or no usb-tablet).
                    // The compositor's own delta goes on where the position stops at an edge;
                    // without one, re-anchor on pointer enter to avoid a jump.
                    let previous = self.last_surface_pointer[slot].replace((x, y));
                    let moved = delta.or(previous.map(|(px, py)| (x - px, y - py)));
                    if !enter && let Some((dx, dy)) = moved {
                        let (dx, dy) =
                            self.scale_relative(console, dx, dy, surface_width, surface_height);
                        self.send_relative(console, dx, dy).await?;
                    }
                }
            }
            InputEvent::PointerRelative {
                console,
                dx,
                dy,
                surface_width,
                surface_height,
            } => {
                let (dx, dy) = self.scale_relative(console, dx, dy, surface_width, surface_height);
                self.send_relative(console, dx, dy).await?;
            }
            InputEvent::PointerButton {
                console,
                linux_button,
                pressed,
            } => {
                let Some(button) = linux_button_to_qemu(linux_button) else {
                    return Ok(());
                };
                let target_console = if pressed {
                    if self.buttons.contains_key(&button) {
                        return Ok(());
                    }
                    console
                } else {
                    let Some(&owner) = self.buttons.get(&button) else {
                        return Ok(());
                    };
                    owner
                };
                if self.pointing_agent(target_console).is_some() {
                    if pressed {
                        self.buttons.insert(button, target_console);
                    } else {
                        self.buttons.remove(&button);
                    }
                    self.point(0);
                    return Ok(());
                }
                self.tablet.button(Instant::now());
                let method = if pressed { "Press" } else { "Release" };
                call_noreply(
                    &self.control,
                    self.destination.as_deref(),
                    &self.path_for(target_console),
                    MOUSE_INTERFACE,
                    method,
                    &(button,),
                )
                .await?;
                if pressed {
                    self.buttons.insert(button, target_console);
                } else {
                    self.buttons.remove(&button);
                }
            }
            InputEvent::PointerAxis {
                console,
                vertical,
                horizontal,
            } => {
                self.send_wheel(console, vertical, horizontal).await?;
            }
            InputEvent::Touch {
                console,
                kind,
                slot,
                x,
                y,
                surface_width,
                surface_height,
            } => {
                if !self.state.has_multitouch(console) {
                    return Ok(());
                }
                let (gx, gy) = self.scale_absolute(console, x, y, surface_width, surface_height);
                call_noreply(
                    &self.control,
                    self.destination.as_deref(),
                    &self.path_for(console),
                    MULTITOUCH_INTERFACE,
                    "SendEvent",
                    &(kind as u32, slot, f64::from(gx), f64::from(gy)),
                )
                .await?;
            }
            InputEvent::Resize { console, screen } => {
                let sides = 1..=16_384;
                if !sides.contains(&screen.width) || !sides.contains(&screen.height) {
                    return Ok(());
                }
                if let Some(slot) = console_slot(console) {
                    self.requested[slot] = screen;
                    self.untold[slot] = true;
                }
                // The second screen stands to the right of the first.
                self.untold[1] |= console == 0 && self.requested[1].width > 0;
                self.tell_soon();
            }
            InputEvent::Clipboard(event) => {
                if let Some(agent) = self.agent.as_ref() {
                    agent.copied(event);
                    agent.heard_of_copy().await;
                    tokio::time::sleep(GUEST_SETTLE).await;
                } else if let Some(bridge) = self.clipboard.as_ref()
                    && let Err(error) = bridge.handle_wayland_event(event).await
                {
                    debug!(target: "clipboard", "clipboard send failed: {error}");
                }
            }
            InputEvent::DisableOutput { console } => {
                if let Some(slot) = console_slot(console) {
                    self.requested[slot] = Screen::default();
                    self.untold[slot] = slot > 0;
                }
                self.tell_soon();
            }
            InputEvent::ReleasePointerButtons => self.release_pointer_buttons().await,
            InputEvent::ReleaseAll => self.release_all().await,
        }
        Ok(())
    }

    /// Sets when the guest is told of its screens: once they have settled, and not close after
    /// the last time.
    fn tell_soon(&mut self) {
        let settled = Instant::now() + SCREENS_SETTLE;
        self.tells = Some(match self.told {
            Some(told) => settled.max(told + SCREENS_APART),
            None => settled,
        });
    }

    /// Tells the guest of the screens that have changed since it was last told.
    async fn tell_of_screens(&mut self) -> Result<(), String> {
        self.tells = None;
        self.told = Some(Instant::now());
        for (console, screen) in (0..).zip(self.requested) {
            if std::mem::take(&mut self.untold[console as usize]) {
                self.send_screen(console, screen).await?;
            }
        }
        self.tell_agent_of_screens();
        Ok(())
    }

    /// Has the agent look whether the guest takes the screens it was offered.
    fn tell_agent_of_screens(&self) {
        if let Some(agent) = self.agent.as_ref() {
            agent.offered(self.requested.map(|screen| (screen.width, screen.height)));
        }
    }

    /// Describes a console's screen to the guest, a second one beside the first; one without a
    /// size is switched off.
    async fn send_screen(&self, console: u32, screen: Screen) -> Result<(), String> {
        let Screen { width, height, .. } = screen;
        let (width_mm, height_mm) = screen.millimetres();
        let left = match self.requested[0].width {
            _ if console == 0 || width == 0 => 0,
            0 => self.state.size(0).0,
            beside => beside,
        };
        let left = i32::try_from(left).unwrap_or(0);
        let path = self.path_for(console);
        let destination = self.destination.as_deref();
        if self.state.has_ui_info(console) && screen.refresh > 0 {
            let info = HashMap::from([
                ("width_mm", Variant::from(width_mm)),
                ("height_mm", Variant::from(height_mm)),
                ("xoff", Variant::from(left)),
                ("yoff", Variant::from(0_i32)),
                ("width", Variant::from(width)),
                ("height", Variant::from(height)),
                ("refresh_rate", Variant::from(screen.refresh)),
            ]);
            return call_noreply(
                &self.control,
                destination,
                &path,
                UI_INFO_INTERFACE,
                "Apply",
                &(info,),
            )
            .await;
        }
        call_noreply(
            &self.control,
            destination,
            &path,
            CONSOLE_INTERFACE,
            "SetUIInfo",
            &(width_mm, height_mm, left, 0_i32, width, height),
        )
        .await
    }

    async fn send_key(&self, console: u32, key: u32, pressed: bool) -> Result<(), String> {
        call_noreply(
            &self.control,
            self.destination.as_deref(),
            &self.path_for(console),
            KEYBOARD_INTERFACE,
            if pressed { "Press" } else { "Release" },
            &(key,),
        )
        .await
    }

    /// Takes back a Caps Lock the guest was left with, before the first key it would change.
    /// The browser resolves the case of a letter itself and keeps its own Caps Lock key, so
    /// every letter would come out inverted and nobody could switch it off. The light is
    /// taken for off from any Caps Lock key until the guest reports it again.
    async fn settle_caps_lock(&mut self, console: u32, evdev_code: u32) -> Result<(), String> {
        let stuck = self.state.caps_lock(console) && !self.caps_wanted;
        if evdev_code == KEY_CAPSLOCK {
            self.caps_wanted = !self.caps_wanted;
        } else if stuck {
            self.send_key(console, KEY_CAPSLOCK, true).await?;
            self.send_key(console, KEY_CAPSLOCK, false).await?;
        } else {
            return Ok(());
        }
        for console in 0..2 {
            self.state.set_caps_lock(console, false);
        }
        Ok(())
    }

    async fn send_relative(&mut self, console: u32, dx: f64, dy: f64) -> Result<(), String> {
        let Some(slot) = console_slot(console) else {
            return Ok(());
        };
        self.relative_remainder[slot].0 += dx;
        self.relative_remainder[slot].1 += dy;
        let dx = finite_i32(self.relative_remainder[slot].0);
        let dy = finite_i32(self.relative_remainder[slot].1);
        self.relative_remainder[slot].0 -= f64::from(dx);
        self.relative_remainder[slot].1 -= f64::from(dy);
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        if self.pointing_agent(console).is_some() || self.state.is_absolute(console) {
            let (last_x, last_y) = self.last_absolute[slot];
            let (width, height) = self.state.size(console);
            let x = clamp_position(i64::from(last_x) + i64::from(dx), width);
            let y = clamp_position(i64::from(last_y) + i64::from(dy), height);
            self.set_absolute(console, x, y).await?;
        } else {
            call_noreply(
                &self.control,
                self.destination.as_deref(),
                &self.path_for(console),
                MOUSE_INTERFACE,
                "RelMotion",
                &(dx, dy),
            )
            .await?;
        }
        Ok(())
    }

    fn scale_relative(
        &self,
        console: u32,
        dx: f64,
        dy: f64,
        surface_width: u32,
        surface_height: u32,
    ) -> (f64, f64) {
        let (guest_width, guest_height) = self.state.size(console);
        if guest_width == 0 || guest_height == 0 || surface_width == 0 || surface_height == 0 {
            return (dx, dy);
        }
        (
            dx * f64::from(guest_width) / f64::from(surface_width),
            dy * f64::from(guest_height) / f64::from(surface_height),
        )
    }

    fn scale_absolute(
        &self,
        console: u32,
        x: f64,
        y: f64,
        surface_width: u32,
        surface_height: u32,
    ) -> (u32, u32) {
        let (guest_width, guest_height) = self.state.size(console);
        if guest_width == 0 || guest_height == 0 || surface_width == 0 || surface_height == 0 {
            return (finite_u32(x), finite_u32(y));
        }
        let x = x * f64::from(guest_width) / f64::from(surface_width);
        let y = y * f64::from(guest_height) / f64::from(surface_height);
        (
            finite_u32(x).min(guest_width.saturating_sub(1)),
            finite_u32(y).min(guest_height.saturating_sub(1)),
        )
    }

    async fn set_absolute(&mut self, console: u32, x: u32, y: u32) -> Result<(), String> {
        let before = self.last_absolute[self.pointed];
        if let Some(slot) = console_slot(console) {
            self.last_absolute[slot] = (x, y);
            self.pointed = slot;
        }
        if self.point(0) {
            return Ok(());
        }
        if before != (x, y)
            && let Some(told) = self.tablet.moves(Instant::now())
        {
            sleep_until(told).await;
        }
        call_noreply(
            &self.control,
            self.destination.as_deref(),
            &self.path_for(console),
            MOUSE_INTERFACE,
            "SetAbsPosition",
            &(x, y),
        )
        .await
    }

    async fn send_wheel(
        &mut self,
        console: u32,
        vertical: i32,
        horizontal: i32,
    ) -> Result<(), String> {
        let path = self.path_for(console);
        if vertical != 0 {
            let button = if vertical > 0 {
                QEMU_BUTTON_WHEEL_UP
            } else {
                QEMU_BUTTON_WHEEL_DOWN
            };
            for _ in 0..vertical.unsigned_abs().min(32) {
                if self.point(agent_button(button)) {
                    self.point(0);
                    continue;
                }
                call_noreply(
                    &self.control,
                    self.destination.as_deref(),
                    &path,
                    MOUSE_INTERFACE,
                    "Press",
                    &(button,),
                )
                .await?;
                call_noreply(
                    &self.control,
                    self.destination.as_deref(),
                    &path,
                    MOUSE_INTERFACE,
                    "Release",
                    &(button,),
                )
                .await?;
            }
        }
        if horizontal != 0 {
            let button = if horizontal > 0 {
                QEMU_BUTTON_WHEEL_RIGHT
            } else {
                QEMU_BUTTON_WHEEL_LEFT
            };
            for _ in 0..horizontal.unsigned_abs().min(32) {
                call_noreply(
                    &self.control,
                    self.destination.as_deref(),
                    &path,
                    MOUSE_INTERFACE,
                    "Press",
                    &(button,),
                )
                .await?;
                call_noreply(
                    &self.control,
                    self.destination.as_deref(),
                    &path,
                    MOUSE_INTERFACE,
                    "Release",
                    &(button,),
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn release_pointer_buttons(&mut self) {
        self.last_surface_pointer = [None, None];
        if let Some(&console) = self.buttons.values().next()
            && self.pointing_agent(console).is_some()
        {
            self.buttons.clear();
            self.point(0);
            return;
        }
        let buttons: Vec<(u32, u32)> = self
            .buttons
            .drain()
            .map(|(button, console)| (console, button))
            .collect();
        for (console, button) in buttons {
            let _ = call_noreply(
                &self.control,
                self.destination.as_deref(),
                &self.path_for(console),
                MOUSE_INTERFACE,
                "Release",
                &(button,),
            )
            .await;
        }
    }

    async fn release_all(&mut self) {
        let keys: Vec<(u32, u32)> = self.keys.drain().map(|(_, held)| held).collect();
        for (console, key) in keys {
            let _ = self.send_key(console, key, false).await;
        }
        self.release_pointer_buttons().await;
    }
}

/// The bit of QEMU's mouse button `button` in what the agent is told: the buttons and the wheel up
/// and down come in one order in both. The sideways wheel has none, and QEMU passes it on.
fn agent_button(button: u32) -> u32 {
    match button {
        0..=6 => 1 << (button + 1),
        _ => 0,
    }
}

fn keyboard_console(state: &ConsoleState, focused: u32) -> u32 {
    if focused == 1 && state.has_keyboard(1) {
        1
    } else {
        0
    }
}

fn console_slot(console: u32) -> Option<usize> {
    usize::try_from(console).ok().filter(|slot| *slot < 2)
}

fn finite_u32(value: f64) -> u32 {
    if value.is_nan() || value <= 0.0 {
        0
    } else if value >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        value.round() as u32
    }
}

fn finite_i32(value: f64) -> i32 {
    if value.is_nan() {
        0
    } else {
        value
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
            .trunc() as i32
    }
}

fn clamp_position(value: i64, extent: u32) -> u32 {
    if extent == 0 {
        return u32::try_from(value.max(0)).unwrap_or(u32::MAX);
    }
    u32::try_from(value.clamp(0, i64::from(extent.saturating_sub(1)))).unwrap_or(0)
}

/// Drains a ready input burst, coalescing only adjacent motion of the same kind and console.
pub fn coalesce_input_batch(
    first: InputEvent,
    input: &mut mpsc::Receiver<InputEvent>,
    maximum_extra: usize,
) -> Vec<InputEvent> {
    let mut batch = Vec::with_capacity(maximum_extra.saturating_add(1).min(65));
    push_coalesced(&mut batch, first);
    for _ in 0..maximum_extra {
        match input.try_recv() {
            Ok(event) => push_coalesced(&mut batch, event),
            Err(_) => break,
        }
    }
    batch
}

fn push_coalesced(batch: &mut Vec<InputEvent>, event: InputEvent) {
    match (batch.last_mut(), event) {
        (
            Some(InputEvent::PointerAbsolute {
                console: previous_console,
                x: previous_x,
                y: previous_y,
                surface_width: previous_width,
                surface_height: previous_height,
                enter: false,
                delta: previous_delta,
            }),
            InputEvent::PointerAbsolute {
                console,
                x,
                y,
                surface_width,
                surface_height,
                enter: false,
                delta,
            },
        ) if *previous_console == console && previous_delta.is_some() == delta.is_some() => {
            if let (Some(previous), Some(next)) = (previous_delta, delta) {
                *previous = (previous.0 + next.0, previous.1 + next.1);
            }
            *previous_x = x;
            *previous_y = y;
            *previous_width = surface_width;
            *previous_height = surface_height;
        }
        (
            Some(InputEvent::PointerRelative {
                console: previous_console,
                dx: previous_dx,
                dy: previous_dy,
                surface_width: previous_width,
                surface_height: previous_height,
            }),
            InputEvent::PointerRelative {
                console,
                dx,
                dy,
                surface_width,
                surface_height,
            },
        ) if *previous_console == console
            && *previous_width == surface_width
            && *previous_height == surface_height =>
        {
            *previous_dx += dx;
            *previous_dy += dy;
        }
        (
            Some(InputEvent::Touch {
                console: previous_console,
                kind: TouchKind::Update,
                slot: previous_slot,
                x: previous_x,
                y: previous_y,
                surface_width: previous_width,
                surface_height: previous_height,
            }),
            InputEvent::Touch {
                console,
                kind: TouchKind::Update,
                slot,
                x,
                y,
                surface_width,
                surface_height,
            },
        ) if *previous_console == console && *previous_slot == slot => {
            *previous_x = x;
            *previous_y = y;
            *previous_width = surface_width;
            *previous_height = surface_height;
        }
        (_, event) => batch.push(event),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_paths_match_qemu_layout() {
        assert_eq!(console_path(0), "/org/qemu/Display1/Console_0");
        assert_eq!(console_path(1), "/org/qemu/Display1/Console_1");
    }

    #[test]
    fn secondary_keyboard_focus_falls_back_when_unavailable() {
        let state = ConsoleState::default();
        assert_eq!(keyboard_console(&state, 1), 0);
        assert_eq!(keyboard_console(&state, u32::MAX), 0);
        state.set_keyboard(1, true);
        assert_eq!(keyboard_console(&state, 1), 1);
        assert_eq!(keyboard_console(&state, 0), 0);
        state.set_keyboard(1, false);
        assert_eq!(keyboard_console(&state, 1), 0);
    }

    #[test]
    fn input_coalescing_preserves_discrete_event_order() {
        let (tx, mut rx) = mpsc::channel(16);
        tx.try_send(InputEvent::PointerAbsolute {
            console: 0,
            x: 20.0,
            y: 30.0,
            surface_width: 100,
            surface_height: 100,
            enter: false,
            delta: None,
        })
        .unwrap();
        tx.try_send(InputEvent::Key {
            console: 0,
            evdev_code: 30,
            pressed: true,
        })
        .unwrap();
        tx.try_send(InputEvent::PointerRelative {
            console: 0,
            dx: 1.5,
            dy: -2.0,
            surface_width: 100,
            surface_height: 100,
        })
        .unwrap();
        tx.try_send(InputEvent::PointerRelative {
            console: 0,
            dx: 2.5,
            dy: 3.0,
            surface_width: 100,
            surface_height: 100,
        })
        .unwrap();
        let batch = coalesce_input_batch(
            InputEvent::PointerAbsolute {
                console: 0,
                x: 10.0,
                y: 15.0,
                surface_width: 100,
                surface_height: 100,
                enter: false,
                delta: None,
            },
            &mut rx,
            8,
        );
        assert_eq!(batch.len(), 3);
        assert!(matches!(
            batch[0],
            InputEvent::PointerAbsolute {
                x: 20.0,
                y: 30.0,
                ..
            }
        ));
        assert!(matches!(batch[1], InputEvent::Key { evdev_code: 30, .. }));
        assert!(matches!(
            batch[2],
            InputEvent::PointerRelative {
                dx: 4.0,
                dy: 1.0,
                ..
            }
        ));
    }

    #[test]
    fn numeric_position_conversion_is_finite_and_clamped() {
        assert_eq!(finite_u32(f64::NAN), 0);
        assert_eq!(finite_u32(-5.0), 0);
        assert_eq!(finite_u32(12.6), 13);
        assert_eq!(finite_i32(f64::NAN), 0);
        assert_eq!(finite_i32(-3.9), -3);
        assert_eq!(clamp_position(-10, 100), 0);
        assert_eq!(clamp_position(200, 100), 99);
    }
}
