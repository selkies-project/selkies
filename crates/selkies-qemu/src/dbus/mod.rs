// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! QEMU's peer-to-peer D-Bus protocol, implemented entirely with `zbus` 6.
//!
//! The control connection uses `EXTERNAL` authentication and Unix descriptor passing. Each
//! `RegisterListener` call transfers one end of a socket pair; the other end becomes a `zbus`
//! server connection exporting the client-side listener interfaces. No message bus, custom wire
//! codec, cookie keyring, or QEMU process is involved.

pub mod audio;
pub mod display;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use zbus::connection::{AuthMechanism, Builder};
use zbus::message::{Flags, Message};
use zbus::{Connection, DynamicType, Guid, OwnedVariant};

use crate::config::Config;
use crate::event::{DisplaySender, InputEvent};
use crate::keymap::{
    QEMU_BUTTON_WHEEL_DOWN, QEMU_BUTTON_WHEEL_LEFT, QEMU_BUTTON_WHEEL_RIGHT, QEMU_BUTTON_WHEEL_UP,
    evdev_to_qemu, linux_button_to_qemu,
};
use audio::{AudioInListener, AudioOut, AudioOutListener, Microphone};
use display::{ConsoleState, DisplayListener, Dmabuf2Listener, LISTENER_PATH, MapListener};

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
const AUDIO_INTERFACE: &str = "org.qemu.Display1.Audio";
const AUDIO_OUT_PATH: &str = "/org/qemu/Display1/AudioOutListener";
const AUDIO_IN_PATH: &str = "/org/qemu/Display1/AudioInListener";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const VM_INTERFACE: &str = "org.qemu.Display1.VM";

/// The object path of a QEMU console head.
pub fn console_path(console: u32) -> String {
    format!("/org/qemu/Display1/Console_{console}")
}

/// Identity and console topology read from `org.qemu.Display1.VM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmInfo {
    pub name: String,
    pub uuid: String,
    pub console_ids: Vec<u32>,
}

/// Live control and callback connections for one QEMU peer.
pub struct QemuClient {
    control: Connection,
    callbacks: Vec<Connection>,
    consoles: Vec<u32>,
    state: std::sync::Arc<ConsoleState>,
}

impl QemuClient {
    /// Connects to QEMU, discovers consoles, and registers requested display and audio listeners.
    ///
    /// # Errors
    ///
    /// The address, `EXTERNAL` handshake, VM properties, socket-pair registration, or listener
    /// handshake may fail. The primary console is required; a requested but absent secondary
    /// console is logged and skipped.
    pub async fn connect(
        config: &Config,
        sender: DisplaySender,
        audio_output: AudioOut,
        microphone: std::sync::Arc<Microphone>,
    ) -> Result<Self, String> {
        let control = Builder::address(config.dbus_addr.as_str())
            .p2p()
            .auth_mechanism(AuthMechanism::External)
            .method_timeout(Duration::from_secs(10))
            .build()
            .await
            .map_err(|error| format!("connect QEMU D-Bus with EXTERNAL authentication: {error}"))?;
        let vm = vm_info(&control).await?;
        info!(target: "qemu", name = %vm.name, consoles = ?vm.console_ids, "QEMU D-Bus peer connected");

        let mut consoles = Vec::new();
        for console in 0..config.consoles {
            if vm.console_ids.contains(&console) {
                consoles.push(console);
            } else if console == 0 {
                return Err("QEMU does not export Console_0".to_owned());
            } else {
                warn!(target: "qemu", console, "requested QEMU console is absent; continuing without it");
            }
        }

        let state = std::sync::Arc::new(ConsoleState::default());
        let mut callbacks = Vec::new();
        for &console in &consoles {
            let absolute = property::<bool>(
                &control,
                &console_path(console),
                MOUSE_INTERFACE,
                "IsAbsolute",
            )
            .await
            .unwrap_or(true);
            state.set_absolute(console, absolute);
            let keyboard = property::<Vec<String>>(
                &control,
                &console_path(console),
                CONSOLE_INTERFACE,
                "Interfaces",
            )
            .await
            .map_or(console == 0, |interfaces| {
                interfaces
                    .iter()
                    .any(|interface| interface == KEYBOARD_INTERFACE)
            });
            state.set_keyboard(console, keyboard);
            let callback = register_display_listener(
                &control,
                console,
                sender.clone(),
                std::sync::Arc::clone(&state),
                config,
            )
            .await?;
            callbacks.push(callback);
            info!(target: "qemu", console, absolute, shared_map = config.shared_map, dmabuf = config.dmabuf, "QEMU display listener registered");
        }

        if config.audio_mode.plays_output() {
            let callback = register_audio_output(&control, audio_output).await?;
            callbacks.push(callback);
            info!(target: "audio", "QEMU AudioOutListener registered");
        }
        if config.microphone && config.audio_mode.captures_input() {
            let callback = register_audio_input(&control, microphone).await?;
            callbacks.push(callback);
            info!(target: "audio", "QEMU AudioInListener registered");
        } else if config.microphone {
            debug!(target: "audio", mode = ?config.audio_mode, "microphone requested without PulseAudio; AudioInListener not registered");
        }

        Ok(Self {
            control,
            callbacks,
            consoles,
            state,
        })
    }

    /// Consoles that completed listener registration.
    pub fn consoles(&self) -> &[u32] {
        &self.consoles
    }

    /// Shared guest dimensions, primarily useful to diagnostics and tests.
    pub fn console_state(&self) -> std::sync::Arc<ConsoleState> {
        std::sync::Arc::clone(&self.state)
    }

    /// Number of live callback connections, including audio.
    pub fn callback_count(&self) -> usize {
        self.callbacks.len()
    }

    /// Runs the input task until shutdown, channel closure, or control-peer disconnect.
    ///
    /// Held keys and buttons are released on every exit path. Pointer bursts are coalesced without
    /// reordering discrete events, and no lock is held across a D-Bus call.
    pub async fn run_input(
        &self,
        mut input: mpsc::Receiver<InputEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let mut driver = InputDriver::new(self.control.clone(), std::sync::Arc::clone(&self.state));
        let outcome = 'input: loop {
            tokio::select! {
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
        outcome
    }

    /// Waits for the control peer to disconnect.
    pub async fn closed(&self) {
        self.control.closed().await;
    }
}

async fn register_display_listener(
    control: &Connection,
    console: u32,
    sender: DisplaySender,
    state: std::sync::Arc<ConsoleState>,
    config: &Config,
) -> Result<Connection, String> {
    let (local, peer) = std::os::unix::net::UnixStream::pair()
        .map_err(|error| format!("create display listener socket pair: {error}"))?;
    let mut builder = Builder::unix_stream(local)
        .server(Guid::generate())
        .p2p()
        .serve_at(
            LISTENER_PATH,
            DisplayListener::new(
                console,
                sender.clone(),
                std::sync::Arc::clone(&state),
                config.shared_map,
                config.dmabuf,
            ),
        );
    if config.shared_map {
        builder = builder.serve_at(
            LISTENER_PATH,
            MapListener::new(console, sender.clone(), std::sync::Arc::clone(&state)),
        );
    }
    if config.dmabuf {
        builder = builder.serve_at(LISTENER_PATH, Dmabuf2Listener::new(console, sender, state));
    }
    let path = console_path(console);
    let fd = zbus::Fd::from(&peer);
    let server = async { builder.build().await.map_err(|error| error.to_string()) };
    let register = async {
        control
            .call_method(
                None::<()>,
                path.as_str(),
                Some(CONSOLE_INTERFACE),
                "RegisterListener",
                &fd,
            )
            .await
            .map_err(|error| error.to_string())
    };
    let (connection, _) = tokio::try_join!(server, register)
        .map_err(|error| format!("register Console_{console} listener: {error}"))?;
    drop(fd);
    drop(peer);
    Ok(connection)
}

async fn register_audio_output(
    control: &Connection,
    output: AudioOut,
) -> Result<Connection, String> {
    let (local, peer) = std::os::unix::net::UnixStream::pair()
        .map_err(|error| format!("create audio output socket pair: {error}"))?;
    let builder = Builder::unix_stream(local)
        .server(Guid::generate())
        .p2p()
        .serve_at(AUDIO_OUT_PATH, AudioOutListener::new(output));
    let fd = zbus::Fd::from(&peer);
    let server = async { builder.build().await.map_err(|error| error.to_string()) };
    let register = async {
        control
            .call_method(
                None::<()>,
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
    microphone: std::sync::Arc<Microphone>,
) -> Result<Connection, String> {
    let (local, peer) = std::os::unix::net::UnixStream::pair()
        .map_err(|error| format!("create audio input socket pair: {error}"))?;
    let builder = Builder::unix_stream(local)
        .server(Guid::generate())
        .p2p()
        .serve_at(AUDIO_IN_PATH, AudioInListener::new(microphone));
    let fd = zbus::Fd::from(&peer);
    let server = async { builder.build().await.map_err(|error| error.to_string()) };
    let register = async {
        control
            .call_method(
                None::<()>,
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
pub async fn vm_info(connection: &Connection) -> Result<VmInfo, String> {
    let name = property::<String>(connection, VM_PATH, VM_INTERFACE, "Name").await?;
    let uuid = property::<String>(connection, VM_PATH, VM_INTERFACE, "UUID").await?;
    let console_ids = property::<Vec<u32>>(connection, VM_PATH, VM_INTERFACE, "ConsoleIDs").await?;
    Ok(VmInfo {
        name,
        uuid,
        console_ids,
    })
}

async fn property<T>(
    connection: &Connection,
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
            None::<()>,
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
    path: &str,
    interface: &str,
    method: &str,
    body: &B,
) -> Result<(), String>
where
    B: Serialize + DynamicType,
{
    let message = Message::method_call(path, method)
        .interface(interface)
        .with_flags(Flags::NO_REPLY_EXPECTED)
        .build(body)
        .map_err(|error| format!("encode {interface}.{method}: {error}"))?;
    connection
        .send(&message)
        .await
        .map_err(|error| format!("send {interface}.{method}: {error}"))
}

struct InputDriver {
    control: Connection,
    state: std::sync::Arc<ConsoleState>,
    /// QEMU key number and owning console by evdev code.
    keys: HashMap<u32, (u32, u32)>,
    buttons: HashSet<(u32, u32)>,
    last_absolute: [(u32, u32); 2],
    relative_remainder: [(f64, f64); 2],
}

impl InputDriver {
    fn new(control: Connection, state: std::sync::Arc<ConsoleState>) -> Self {
        Self {
            control,
            state,
            keys: HashMap::new(),
            buttons: HashSet::new(),
            last_absolute: [(0, 0); 2],
            relative_remainder: [(0.0, 0.0); 2],
        }
    }

    async fn handle(&mut self, event: InputEvent) -> Result<(), String> {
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
                let method = if pressed { "Press" } else { "Release" };
                call_noreply(
                    &self.control,
                    &console_path(console),
                    KEYBOARD_INTERFACE,
                    method,
                    &(key,),
                )
                .await?;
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
            } => {
                let (x, y) = self.scale_absolute(console, x, y, surface_width, surface_height);
                self.set_absolute(console, x, y).await?;
            }
            InputEvent::PointerRelative { console, dx, dy } => {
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
                if self.state.is_absolute(console) {
                    let (last_x, last_y) = self.last_absolute[slot];
                    let (width, height) = self.state.size(console);
                    let x = clamp_position(i64::from(last_x) + i64::from(dx), width);
                    let y = clamp_position(i64::from(last_y) + i64::from(dy), height);
                    self.set_absolute(console, x, y).await?;
                } else {
                    call_noreply(
                        &self.control,
                        &console_path(console),
                        MOUSE_INTERFACE,
                        "RelMotion",
                        &(dx, dy),
                    )
                    .await?;
                }
            }
            InputEvent::PointerButton {
                console,
                linux_button,
                pressed,
            } => {
                let Some(button) = linux_button_to_qemu(linux_button) else {
                    return Ok(());
                };
                if self.buttons.contains(&(console, button)) == pressed {
                    return Ok(());
                }
                let method = if pressed { "Press" } else { "Release" };
                call_noreply(
                    &self.control,
                    &console_path(console),
                    MOUSE_INTERFACE,
                    method,
                    &(button,),
                )
                .await?;
                if pressed {
                    self.buttons.insert((console, button));
                } else {
                    self.buttons.remove(&(console, button));
                }
            }
            InputEvent::PointerAxis {
                console,
                vertical,
                horizontal,
            } => {
                self.send_wheel(console, vertical, horizontal).await?;
            }
            InputEvent::Resize {
                console,
                width,
                height,
            } => {
                if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
                    return Ok(());
                }
                let (primary_width, _) = self.state.size(0);
                let x_offset = if console == 1 {
                    i32::try_from(primary_width).unwrap_or(0)
                } else {
                    0
                };
                call_noreply(
                    &self.control,
                    &console_path(console),
                    CONSOLE_INTERFACE,
                    "SetUIInfo",
                    &(0_u16, 0_u16, x_offset, 0_i32, width, height),
                )
                .await?;
            }
            InputEvent::DisableOutput { console } => {
                if console > 0 {
                    call_noreply(
                        &self.control,
                        &console_path(console),
                        CONSOLE_INTERFACE,
                        "SetUIInfo",
                        &(0_u16, 0_u16, 0_i32, 0_i32, 0_u32, 0_u32),
                    )
                    .await?;
                }
            }
            InputEvent::ReleaseAll => self.release_all().await,
        }
        Ok(())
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
        call_noreply(
            &self.control,
            &console_path(console),
            MOUSE_INTERFACE,
            "SetAbsPosition",
            &(x, y),
        )
        .await?;
        if let Some(slot) = console_slot(console) {
            self.last_absolute[slot] = (x, y);
        }
        Ok(())
    }

    async fn send_wheel(&self, console: u32, vertical: i32, horizontal: i32) -> Result<(), String> {
        let path = console_path(console);
        if vertical != 0 {
            let button = if vertical > 0 {
                QEMU_BUTTON_WHEEL_UP
            } else {
                QEMU_BUTTON_WHEEL_DOWN
            };
            for _ in 0..vertical.unsigned_abs().min(32) {
                call_noreply(&self.control, &path, MOUSE_INTERFACE, "Press", &(button,)).await?;
            }
        }
        if horizontal != 0 {
            let button = if horizontal > 0 {
                QEMU_BUTTON_WHEEL_RIGHT
            } else {
                QEMU_BUTTON_WHEEL_LEFT
            };
            for _ in 0..horizontal.unsigned_abs().min(32) {
                call_noreply(&self.control, &path, MOUSE_INTERFACE, "Press", &(button,)).await?;
            }
        }
        Ok(())
    }

    async fn release_all(&mut self) {
        let keys: Vec<(u32, u32)> = self.keys.drain().map(|(_, held)| held).collect();
        let buttons: Vec<(u32, u32)> = self.buttons.drain().collect();
        for (console, key) in keys {
            let _ = call_noreply(
                &self.control,
                &console_path(console),
                KEYBOARD_INTERFACE,
                "Release",
                &(key,),
            )
            .await;
        }
        for (console, button) in buttons {
            let _ = call_noreply(
                &self.control,
                &console_path(console),
                MOUSE_INTERFACE,
                "Release",
                &(button,),
            )
            .await;
        }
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
            }),
            InputEvent::PointerAbsolute {
                console,
                x,
                y,
                surface_width,
                surface_height,
            },
        ) if *previous_console == console => {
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
            }),
            InputEvent::PointerRelative { console, dx, dy },
        ) if *previous_console == console => {
            *previous_dx += dx;
            *previous_dy += dy;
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
        })
        .unwrap();
        tx.try_send(InputEvent::PointerRelative {
            console: 0,
            dx: 2.5,
            dy: 3.0,
        })
        .unwrap();
        let batch = coalesce_input_batch(
            InputEvent::PointerAbsolute {
                console: 0,
                x: 10.0,
                y: 15.0,
                surface_width: 100,
                surface_height: 100,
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
        assert!(matches!(batch[1], InputEvent::Key { .. }));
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
        assert_eq!(finite_u32(-2.0), 0);
        assert_eq!(finite_u32(10.6), 11);
        assert_eq!(finite_i32(f64::INFINITY), i32::MAX);
        assert_eq!(clamp_position(-4, 100), 0);
        assert_eq!(clamp_position(120, 100), 99);
        assert_eq!(clamp_position(12, 0), 12);
    }
}
