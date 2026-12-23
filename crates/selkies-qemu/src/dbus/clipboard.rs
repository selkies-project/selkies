// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Bidirectional QEMU D-Bus clipboard bridge (`org.qemu.Display1.Clipboard`).
//!
//! QEMU's clipboard interface is symmetric: the client registers on `/org/qemu/Display1/Clipboard`
//! and exports the same object path on its own connection so QEMU can forward guest `Grab`,
//! `Release`, and `Request` calls back. Serial numbers prevent echo loops between the Wayland
//! compositor and the guest agent (`qemu-vdagent`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use log::{debug, warn};
use tokio::sync::mpsc;
use zbus::Connection;

use crate::event::{
    CLIPBOARD_MIME_UTF8, CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, MAX_CLIPBOARD_BYTES,
};

/// QEMU's clipboard object path on both peer sides.
pub const CLIPBOARD_PATH: &str = "/org/qemu/Display1/Clipboard";
/// QEMU's clipboard D-Bus interface name.
pub const CLIPBOARD_INTERFACE: &str = "org.qemu.Display1.Clipboard";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    None,
    Client,
    Guest,
}

#[derive(Debug, Default)]
struct ClipboardState {
    serial: u32,
    owners: HashMap<u32, Owner>,
    local_text: HashMap<u32, String>,
}

impl ClipboardState {
    /// Applies an incoming guest `Grab`, returning `true` when ownership transfers to the guest.
    /// Per the QEMU D-Bus clipboard spec, same-serial ties belong to the client, and older
    /// out-of-order serials are rejected regardless of the current owner.
    fn accept_guest_grab(&mut self, selection: u32, serial: u32) -> bool {
        let stale = if self.owners.get(&selection) == Some(&Owner::Client) {
            serial <= self.serial
        } else {
            serial < self.serial
        };
        if stale {
            return false;
        }
        self.serial = serial;
        self.owners.insert(selection, Owner::Guest);
        true
    }

    /// Handles a guest `Register` (agent reconnect): QEMU resets its clipboard serial counter on
    /// `Register`, so reset the client serial and re-announce at serial `1` when the client still
    /// owns the clipboard (or `0` otherwise) so subsequent guest grabs are accepted.
    fn handle_guest_register(&mut self) -> Option<(u32, u32)> {
        if self.owners.get(&CLIPBOARD_SELECTION_CLIPBOARD) == Some(&Owner::Client)
            && self.local_text.contains_key(&CLIPBOARD_SELECTION_CLIPBOARD)
        {
            self.serial = 1;
            Some((CLIPBOARD_SELECTION_CLIPBOARD, self.serial))
        } else {
            self.serial = 0;
            None
        }
    }
}

/// Shared clipboard state bridging QEMU callbacks and outgoing Wayland updates.
#[derive(Clone)]
pub struct ClipboardBridge {
    control: Connection,
    destination: Option<String>,
    state: Arc<Mutex<ClipboardState>>,
    to_wayland: mpsc::Sender<ClipboardEvent>,
}

impl ClipboardBridge {
    /// Creates a bridge over `control`, forwarding guest selections to `to_wayland`.
    pub fn new(
        control: Connection,
        destination: Option<String>,
        to_wayland: mpsc::Sender<ClipboardEvent>,
    ) -> Self {
        Self {
            control,
            destination,
            state: Arc::new(Mutex::new(ClipboardState::default())),
            to_wayland,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ClipboardState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Exports the client-side clipboard object and registers with QEMU.
    ///
    /// # Errors
    ///
    /// Returns an error if QEMU does not expose `/org/qemu/Display1/Clipboard` or rejects
    /// registration.
    pub async fn register(&self) -> Result<(), String> {
        self.control
            .object_server()
            .at(
                CLIPBOARD_PATH,
                ClipboardPeer {
                    bridge: self.clone(),
                },
            )
            .await
            .map_err(|error| format!("export clipboard service: {error}"))?;
        let result = self
            .control
            .call_method(
                self.destination.as_deref(),
                CLIPBOARD_PATH,
                Some(CLIPBOARD_INTERFACE),
                "Register",
                &(),
            )
            .await
            .map_err(|error| format!("register QEMU clipboard: {error}"));
        if result.is_err() {
            let _ = self
                .control
                .object_server()
                .remove::<ClipboardPeer, _>(CLIPBOARD_PATH)
                .await;
        }
        result.map(|_| ())
    }

    /// Unregisters from QEMU during clean shutdown.
    pub async fn unregister(&self) {
        let _ = self
            .control
            .call_method(
                self.destination.as_deref(),
                CLIPBOARD_PATH,
                Some(CLIPBOARD_INTERFACE),
                "Unregister",
                &(),
            )
            .await;
    }

    /// Forwards a Wayland clipboard update to QEMU.
    pub async fn handle_wayland_event(&self, event: ClipboardEvent) -> Result<(), String> {
        match event {
            ClipboardEvent::SetText { selection, text } => {
                if text.len() > MAX_CLIPBOARD_BYTES {
                    debug!(
                        target: "clipboard",
                        "ignoring oversized Wayland clipboard ({} bytes)",
                        text.len()
                    );
                    return Ok(());
                }
                let serial = {
                    let mut state = self.lock();
                    if state.owners.get(&selection) == Some(&Owner::Guest)
                        && state.local_text.get(&selection).map(String::as_str)
                            == Some(text.as_str())
                    {
                        return Ok(());
                    }
                    state.serial = state.serial.wrapping_add(1);
                    state.owners.insert(selection, Owner::Client);
                    state.local_text.insert(selection, text);
                    state.serial
                };
                let mimes = [CLIPBOARD_MIME_UTF8];
                self.control
                    .call_method(
                        self.destination.as_deref(),
                        CLIPBOARD_PATH,
                        Some(CLIPBOARD_INTERFACE),
                        "Grab",
                        &(selection, serial, mimes.as_slice()),
                    )
                    .await
                    .map_err(|error| format!("QEMU clipboard Grab: {error}"))?;
            }
            ClipboardEvent::Clear { selection } => {
                let was_client = {
                    let mut state = self.lock();
                    let owned = state.owners.get(&selection) == Some(&Owner::Client);
                    if owned {
                        state.owners.insert(selection, Owner::None);
                        state.local_text.remove(&selection);
                    }
                    owned
                };
                if was_client {
                    let _ = self
                        .control
                        .call_method(
                            self.destination.as_deref(),
                            CLIPBOARD_PATH,
                            Some(CLIPBOARD_INTERFACE),
                            "Release",
                            &(selection,),
                        )
                        .await;
                }
            }
        }
        Ok(())
    }

    fn on_guest_grab(&self, selection: u32, serial: u32, mimes: &[String]) {
        if selection != CLIPBOARD_SELECTION_CLIPBOARD {
            return;
        }
        let offered = mimes.iter().find(|mime| is_utf8_text_mime(mime)).cloned();
        let Some(mime) = offered else {
            return;
        };
        {
            let mut state = self.lock();
            if !state.accept_guest_grab(selection, serial) {
                debug!(
                    target: "clipboard",
                    "discarding stale or tied guest clipboard grab serial {serial} <= {}",
                    state.serial
                );
                return;
            }
        }
        let bridge = self.clone();
        tokio::spawn(async move {
            bridge.fetch_guest_selection(selection, serial, mime).await;
        });
    }

    async fn fetch_guest_selection(&self, selection: u32, serial: u32, mime: String) {
        let mimes = [mime.as_str()];
        let reply = match self
            .control
            .call_method(
                self.destination.as_deref(),
                CLIPBOARD_PATH,
                Some(CLIPBOARD_INTERFACE),
                "Request",
                &(selection, mimes.as_slice()),
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                debug!(target: "clipboard", "QEMU clipboard Request failed: {error}");
                return;
            }
        };
        let (reply_mime, data): (String, Vec<u8>) = match reply.body().deserialize() {
            Ok(decoded) => decoded,
            Err(error) => {
                warn!(target: "clipboard", "decode QEMU clipboard reply: {error}");
                return;
            }
        };
        if !is_utf8_text_mime(&reply_mime) || data.len() > MAX_CLIPBOARD_BYTES {
            return;
        }
        let Ok(text) = String::from_utf8(data) else {
            return;
        };
        {
            let mut state = self.lock();
            if state.owners.get(&selection) != Some(&Owner::Guest) || state.serial != serial {
                return;
            }
            state.local_text.insert(selection, text.clone());
        }
        let _ = self
            .to_wayland
            .try_send(ClipboardEvent::SetText { selection, text });
    }

    fn on_guest_release(&self, selection: u32) {
        let was_guest = {
            let mut state = self.lock();
            let owned = state.owners.get(&selection) == Some(&Owner::Guest);
            if owned {
                state.owners.insert(selection, Owner::None);
                state.local_text.remove(&selection);
            }
            owned
        };
        if was_guest {
            let _ = self
                .to_wayland
                .try_send(ClipboardEvent::Clear { selection });
        }
    }

    fn on_guest_request(
        &self,
        selection: u32,
        mimes: &[String],
    ) -> zbus::fdo::Result<(String, Vec<u8>)> {
        let Some(mime) = mimes.iter().find(|mime| is_utf8_text_mime(mime)) else {
            return Err(zbus::fdo::Error::Failed(
                "unsupported clipboard MIME type".to_owned(),
            ));
        };
        let state = self.lock();
        if state.owners.get(&selection) != Some(&Owner::Client) {
            return Err(zbus::fdo::Error::Failed(
                "client does not own requested clipboard selection".to_owned(),
            ));
        }
        let Some(text) = state.local_text.get(&selection) else {
            return Err(zbus::fdo::Error::Failed(
                "clipboard selection is empty".to_owned(),
            ));
        };
        Ok((mime.clone(), text.as_bytes().to_vec()))
    }
    fn on_guest_register(&self) {
        let reannounce = self.lock().handle_guest_register();
        if let Some((selection, serial)) = reannounce {
            let bridge = self.clone();
            tokio::spawn(async move {
                let mimes = [CLIPBOARD_MIME_UTF8];
                if let Err(error) = bridge
                    .control
                    .call_method(
                        bridge.destination.as_deref(),
                        CLIPBOARD_PATH,
                        Some(CLIPBOARD_INTERFACE),
                        "Grab",
                        &(selection, serial, mimes.as_slice()),
                    )
                    .await
                {
                    debug!(
                        target: "clipboard",
                        "re-announce clipboard Grab after guest Register failed: {error}"
                    );
                }
            });
        }
    }
}

struct ClipboardPeer {
    bridge: ClipboardBridge,
}

#[zbus::interface(name = "org.qemu.Display1.Clipboard", spawn = false)]
impl ClipboardPeer {
    fn register(&self) {
        self.bridge.on_guest_register();
    }

    fn unregister(&self) {}

    fn grab(&self, selection: u32, serial: u32, mimes: Vec<String>) {
        self.bridge.on_guest_grab(selection, serial, &mimes);
    }

    fn release(&self, selection: u32) {
        self.bridge.on_guest_release(selection);
    }

    fn request(&self, selection: u32, mimes: Vec<String>) -> zbus::fdo::Result<(String, Vec<u8>)> {
        self.bridge.on_guest_request(selection, &mimes)
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Whether `mime` names UTF-8 plain text acceptable to both QEMU and Wayland.
pub fn is_utf8_text_mime(mime: &str) -> bool {
    let trimmed = mime.trim();
    trimmed.eq_ignore_ascii_case(CLIPBOARD_MIME_UTF8)
        || trimmed.eq_ignore_ascii_case("text/plain; charset=utf-8")
        || trimmed.eq_ignore_ascii_case("text/plain")
        || trimmed == "UTF8_STRING"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_text_mime_matching_accepts_standard_variants() {
        assert!(is_utf8_text_mime("text/plain;charset=utf-8"));
        assert!(is_utf8_text_mime("text/plain; charset=utf-8"));
        assert!(is_utf8_text_mime("text/plain"));
        assert!(is_utf8_text_mime("UTF8_STRING"));
        assert!(!is_utf8_text_mime("image/png"));
    }

    #[test]
    fn same_serial_tie_belongs_to_client_while_newer_serial_transfers_to_guest() {
        let mut state = ClipboardState {
            serial: 5,
            ..ClipboardState::default()
        };
        state
            .owners
            .insert(CLIPBOARD_SELECTION_CLIPBOARD, Owner::Client);
        state
            .local_text
            .insert(CLIPBOARD_SELECTION_CLIPBOARD, "hello".to_owned());

        // Older and same-serial ties stay with the client.
        assert!(!state.accept_guest_grab(CLIPBOARD_SELECTION_CLIPBOARD, 4));
        assert!(!state.accept_guest_grab(CLIPBOARD_SELECTION_CLIPBOARD, 5));
        assert_eq!(
            state.owners.get(&CLIPBOARD_SELECTION_CLIPBOARD),
            Some(&Owner::Client)
        );
        assert_eq!(state.serial, 5);

        // Guest Register resets QEMU's clipboard serial counter; client resets and re-announces at 1.
        assert_eq!(
            state.handle_guest_register(),
            Some((CLIPBOARD_SELECTION_CLIPBOARD, 1))
        );
        assert_eq!(state.serial, 1);

        // Same-serial tie after reconnect still belongs to the client.
        assert!(!state.accept_guest_grab(CLIPBOARD_SELECTION_CLIPBOARD, 1));
        assert_eq!(
            state.owners.get(&CLIPBOARD_SELECTION_CLIPBOARD),
            Some(&Owner::Client)
        );

        // Guest grab at serial 2 (lower than pre-reconnect serial 5) is now accepted.
        assert!(state.accept_guest_grab(CLIPBOARD_SELECTION_CLIPBOARD, 2));
        assert_eq!(
            state.owners.get(&CLIPBOARD_SELECTION_CLIPBOARD),
            Some(&Owner::Guest)
        );
        assert_eq!(state.serial, 2);

        // Strictly older guest grabs are rejected even when the guest already owns the clipboard.
        assert!(!state.accept_guest_grab(CLIPBOARD_SELECTION_CLIPBOARD, 1));
        assert_eq!(state.serial, 2);
    }
}
