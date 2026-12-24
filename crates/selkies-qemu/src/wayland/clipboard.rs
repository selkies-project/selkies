// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Wayland `ext-data-control-v1` clipboard bridge.
//!
//! Uses `ext_data_control_manager_v1` (advertised by Selkies' Smithay compositor alongside
//! `wl_data_device`) so clipboard sync works regardless of keyboard focus or popups. Pipe reads
//! and writes are Tokio tasks with bounded payload sizes, so a slow or silent peer stalls neither
//! the Wayland event loop nor the exit.

use std::os::fd::AsFd;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use log::debug;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
    self, ExtDataControlDeviceV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::{
    self, ExtDataControlOfferV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_source_v1::{
    self, ExtDataControlSourceV1,
};

use crate::dbus::clipboard::is_utf8_text_mime;
use crate::event::{
    CLIPBOARD_MIME_UTF8, CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, ClipboardReadGuard,
    ClipboardSyncGate, MAX_CLIPBOARD_BYTES,
};
use crate::wayland::surface::WaylandState;

/// Debounce window for `Selection(None)` before forwarding `Clear` to QEMU, avoiding a transient
/// clipboard wipe when a Wayland peer clears and immediately replaces its selection.
pub(crate) const CLIPBOARD_CLEAR_DEBOUNCE: Duration = Duration::from_millis(50);

/// Per-offer MIME list accumulated before `ext_data_control_device_v1::selection`.
#[derive(Default)]
pub(crate) struct OfferMimes {
    mimes: Mutex<Vec<String>>,
}

impl OfferMimes {
    fn push(&self, mime: String) {
        let mut mimes = self.mimes.lock().unwrap_or_else(PoisonError::into_inner);
        if mimes.len() < 64 {
            mimes.push(mime);
        }
    }

    fn preferred_utf8(&self) -> Option<String> {
        let mimes = self.mimes.lock().unwrap_or_else(PoisonError::into_inner);
        mimes
            .iter()
            .find(|mime| mime.eq_ignore_ascii_case(CLIPBOARD_MIME_UTF8))
            .or_else(|| mimes.iter().find(|mime| is_utf8_text_mime(mime)))
            .cloned()
    }
}

/// Active Wayland clipboard objects and echo-suppression state.
pub(crate) struct WaylandClipboard {
    pub(crate) manager: Option<ExtDataControlManagerV1>,
    pub(crate) device: Option<ExtDataControlDeviceV1>,
    active_offer: Option<ExtDataControlOfferV1>,
    /// Reads the text of `active_offer`.
    reading: Option<AbortHandle>,
    own_source: Option<(ExtDataControlSourceV1, Arc<str>)>,
    to_qemu: Option<mpsc::Sender<ClipboardEvent>>,
    sync_gate: Option<Arc<ClipboardSyncGate>>,
    pending_clear_deadline: Option<Instant>,
}

impl WaylandClipboard {
    pub(crate) fn new(
        to_qemu: Option<mpsc::Sender<ClipboardEvent>>,
        sync_gate: Option<Arc<ClipboardSyncGate>>,
    ) -> Self {
        Self {
            manager: None,
            device: None,
            active_offer: None,
            reading: None,
            own_source: None,
            to_qemu,
            sync_gate,
            pending_clear_deadline: None,
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.to_qemu.is_some()
    }

    pub(crate) fn pending_clear_deadline(&self) -> Option<Instant> {
        self.pending_clear_deadline
    }

    pub(crate) fn flush_pending_clear(&mut self, now: Instant) {
        let Some(deadline) = self.pending_clear_deadline else {
            return;
        };
        if now < deadline {
            return;
        }
        self.pending_clear_deadline = None;
        if self.own_source.is_none()
            && let Some(tx) = self.to_qemu.as_ref()
        {
            let _ = tx.try_send(ClipboardEvent::Clear {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
            });
        }
    }

    pub(crate) fn apply_from_qemu(
        &mut self,
        event: ClipboardEvent,
        queue: &QueueHandle<WaylandState>,
    ) {
        let (Some(manager), Some(device)) = (self.manager.as_ref(), self.device.as_ref()) else {
            return;
        };
        match event {
            ClipboardEvent::SetText { selection, text } => {
                if selection != CLIPBOARD_SELECTION_CLIPBOARD || text.len() > MAX_CLIPBOARD_BYTES {
                    return;
                }
                self.pending_clear_deadline = None;
                if let Some((old, _)) = self.own_source.take() {
                    old.destroy();
                }
                let payload: Arc<str> = Arc::from(text);
                let source = manager.create_data_source(queue, Arc::clone(&payload));
                source.offer(CLIPBOARD_MIME_UTF8.to_owned());
                source.offer("text/plain".to_owned());
                source.offer("UTF8_STRING".to_owned());
                device.set_selection(Some(&source));
                self.own_source = Some((source, payload));
            }
            ClipboardEvent::Clear { selection } => {
                if selection != CLIPBOARD_SELECTION_CLIPBOARD {
                    return;
                }
                self.pending_clear_deadline = None;
                if let Some((old, _)) = self.own_source.take() {
                    device.set_selection(None);
                    old.destroy();
                }
            }
        }
    }

    pub(crate) fn destroy(&mut self) {
        self.pending_clear_deadline = None;
        if let Some(reading) = self.reading.take() {
            reading.abort();
        }
        if let Some(offer) = self.active_offer.take() {
            offer.destroy();
        }
        if let Some((source, _)) = self.own_source.take() {
            source.destroy();
        }
        if let Some(device) = self.device.take() {
            device.destroy();
        }
        if let Some(manager) = self.manager.take() {
            manager.destroy();
        }
    }
}

impl WaylandState {
    pub(crate) fn ensure_data_control(&mut self, queue: &QueueHandle<Self>) {
        if !self.clipboard.is_enabled() || self.clipboard.device.is_some() {
            return;
        }
        if let (Some(manager), Some(seat)) = (self.clipboard.manager.as_ref(), self.seat.as_ref()) {
            self.clipboard.device = Some(manager.get_data_device(seat, queue, ()));
        }
    }
}

impl Dispatch<ExtDataControlOfferV1, OfferMimes> for WaylandState {
    fn event(
        _state: &mut Self,
        _offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        data: &OfferMimes,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            data.push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, Arc<str>> for WaylandState {
    fn event(
        state: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        payload: &Arc<str>,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                if !is_utf8_text_mime(&mime_type) {
                    drop(fd);
                    return;
                }
                let text = Arc::clone(payload);
                // The reader decides when a pipe takes the text, so waiting for it must not hold
                // a blocking thread, which the runtime would wait for at exit.
                match pipe::Sender::from_owned_fd(fd) {
                    Ok(mut sender) => {
                        tokio::spawn(async move {
                            let _ = sender.write_all(text.as_bytes()).await;
                        });
                    }
                    Err(error) => {
                        debug!(target: "clipboard", "a clipboard reader passed no pipe: {error}");
                    }
                }
            }
            ext_data_control_source_v1::Event::Cancelled => {
                if state
                    .clipboard
                    .own_source
                    .as_ref()
                    .is_some_and(|(active, _)| active == source)
                {
                    state.clipboard.own_source = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _device: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                // Offer object tracked once `selection` references it; if a prior unused offer
                // existed it is replaced on selection.
                let _ = id;
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                if let Some(old) = state.clipboard.active_offer.take() {
                    old.destroy();
                }
                // A program may answer late, after something else was copied.
                if let Some(reading) = state.clipboard.reading.take() {
                    reading.abort();
                }
                let Some(offer) = id else {
                    if state.clipboard.own_source.is_none() && state.clipboard.to_qemu.is_some() {
                        state.clipboard.pending_clear_deadline =
                            Some(Instant::now() + CLIPBOARD_CLEAR_DEBOUNCE);
                    }
                    return;
                };
                let had_pending_clear = state.clipboard.pending_clear_deadline.take().is_some();
                // Ignore the selection echo created by our own `set_selection` call.
                if state.clipboard.own_source.is_some() {
                    state.clipboard.active_offer = Some(offer);
                    return;
                }
                let Some(mime) = offer
                    .data::<OfferMimes>()
                    .and_then(OfferMimes::preferred_utf8)
                else {
                    offer.destroy();
                    if let Some(tx) = state.clipboard.to_qemu.as_ref() {
                        let _ = tx.try_send(ClipboardEvent::Clear {
                            selection: CLIPBOARD_SELECTION_CLIPBOARD,
                        });
                    }
                    return;
                };
                let Ok((read_end, write_end)) = cloexec_pipe() else {
                    offer.destroy();
                    if had_pending_clear && let Some(tx) = state.clipboard.to_qemu.as_ref() {
                        let _ = tx.try_send(ClipboardEvent::Clear {
                            selection: CLIPBOARD_SELECTION_CLIPBOARD,
                        });
                    }
                    return;
                };
                offer.receive(mime, write_end.as_fd());
                drop(write_end);
                state.clipboard.active_offer = Some(offer);

                let Some(tx) = state.clipboard.to_qemu.clone() else {
                    return;
                };
                let Ok(receiver) = pipe::Receiver::from_owned_fd(read_end) else {
                    if had_pending_clear {
                        let _ = tx.try_send(ClipboardEvent::Clear {
                            selection: CLIPBOARD_SELECTION_CLIPBOARD,
                        });
                    }
                    return;
                };
                let read_guard = state
                    .clipboard
                    .sync_gate
                    .as_ref()
                    .map(ClipboardSyncGate::begin_read);
                let reading = tokio::spawn(async move {
                    let read_guard = read_guard;
                    let mut bytes = Vec::new();
                    let limit = u64::try_from(MAX_CLIPBOARD_BYTES + 1).unwrap_or(u64::MAX);
                    let send_deferred_clear = || {
                        if had_pending_clear {
                            let _ = tx.try_send(ClipboardEvent::Clear {
                                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                            });
                        }
                    };
                    if let Err(error) = receiver.take(limit).read_to_end(&mut bytes).await {
                        debug!(target: "clipboard", "Wayland clipboard pipe read failed: {error}");
                        send_deferred_clear();
                        return;
                    }
                    if bytes.len() > MAX_CLIPBOARD_BYTES {
                        send_deferred_clear();
                        return;
                    }
                    let Ok(text) = String::from_utf8(bytes) else {
                        send_deferred_clear();
                        return;
                    };
                    debug!(
                        target: "clipboard",
                        "forwarding {} bytes from Wayland clipboard to QEMU",
                        text.len()
                    );
                    if let Some(gate) = read_guard.as_ref().map(ClipboardReadGuard::gate) {
                        gate.note_grab_queued();
                    }
                    if tx
                        .try_send(ClipboardEvent::SetText {
                            selection: CLIPBOARD_SELECTION_CLIPBOARD,
                            text,
                        })
                        .is_err()
                        && let Some(gate) = read_guard.as_ref().map(ClipboardReadGuard::gate)
                    {
                        gate.note_grab_flushed();
                    }
                });
                state.clipboard.reading = Some(reading.abort_handle());
            }
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => {
                state.clipboard.pending_clear_deadline = None;
                if let Some(device) = state.clipboard.device.take() {
                    device.destroy();
                }
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, OfferMimes::default()),
    ]);
}

#[cfg(not(target_vendor = "apple"))]
fn cloexec_pipe() -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(std::io::Error::from)
}

#[cfg(target_vendor = "apple")]
fn cloexec_pipe() -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    let (read_end, write_end) = rustix::pipe::pipe().map_err(std::io::Error::from)?;
    rustix::io::fcntl_setfd(&read_end, rustix::io::FdFlags::CLOEXEC)
        .map_err(std::io::Error::from)?;
    rustix::io::fcntl_setfd(&write_end, rustix::io::FdFlags::CLOEXEC)
        .map_err(std::io::Error::from)?;
    Ok((read_end, write_end))
}
