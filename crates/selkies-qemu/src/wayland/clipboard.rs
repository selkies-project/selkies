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
use std::sync::{Mutex, PoisonError};

use log::debug;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::task::JoinHandle;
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

use bytes::Bytes;

use crate::agent::protocol::{Copied, Kind, MAX_COPY};
use crate::dbus::clipboard::is_utf8_text_mime;
use crate::event::{
    CLIPBOARD_MIME_UTF8, CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, InputEvent,
    MAX_CLIPBOARD_BYTES,
};
use crate::wayland::surface::WaylandState;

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

    /// What is read of the offer and under which name: its text, else, with `pictures`, the best
    /// of its pictures.
    fn preferred(&self, pictures: bool) -> Option<(Kind, String)> {
        if let Some(mime) = self.preferred_utf8() {
            return Some((Kind::Text, mime));
        }
        let mimes = self.mimes.lock().unwrap_or_else(PoisonError::into_inner);
        let offered = |kind: &Kind| mimes.iter().any(|mime| mime == kind.mime());
        let picture = Kind::PREFERRED.into_iter().find(offered);
        picture
            .filter(|_| pictures)
            .map(|kind| (kind, kind.mime().to_owned()))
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
    /// Reads what `active_offer` has. Input is held back meanwhile.
    pub(crate) reading: Option<JoinHandle<Option<Copied>>>,
    own_source: Option<ExtDataControlSourceV1>,
    enabled: bool,
    /// Whether the guest takes pictures too, and then text of any size a page may send.
    pictures: bool,
}

impl WaylandClipboard {
    pub(crate) fn new(enabled: bool, pictures: bool) -> Self {
        Self {
            manager: None,
            device: None,
            active_offer: None,
            reading: None,
            own_source: None,
            enabled,
            pictures,
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn apply_from_qemu(
        &mut self,
        event: ClipboardEvent,
        queue: &QueueHandle<WaylandState>,
    ) {
        let (Some(manager), Some(device)) = (self.manager.as_ref(), self.device.as_ref()) else {
            return;
        };
        let (selection, copied) = event.into_copied();
        if selection != CLIPBOARD_SELECTION_CLIPBOARD {
            return;
        }
        let Some(copied) = copied else {
            if let Some(old) = self.own_source.take() {
                device.set_selection(None);
                old.destroy();
            }
            return;
        };
        if copied.data.len() > most(self.pictures) {
            return;
        }
        if let Some(old) = self.own_source.take() {
            old.destroy();
        }
        let source = manager.create_data_source(queue, copied.clone());
        source.offer(copied.kind.mime().to_owned());
        if copied.kind == Kind::Text {
            source.offer("text/plain".to_owned());
            source.offer("UTF8_STRING".to_owned());
        }
        device.set_selection(Some(&source));
        self.own_source = Some(source);
    }

    pub(crate) fn destroy(&mut self) {
        if let Some(reading) = self.reading.take() {
            reading.abort();
        }
        if let Some(offer) = self.active_offer.take() {
            offer.destroy();
        }
        if let Some(source) = self.own_source.take() {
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

    /// Passes on what was copied on the host, ahead of the input since. A copy with nothing the
    /// guest takes clears its clipboard, which would paste the one before it.
    pub(crate) fn copied_on_host(&mut self, copied: Option<Copied>) {
        self.clipboard.reading = None;
        let selection = CLIPBOARD_SELECTION_CLIPBOARD;
        self.input_outbox
            .release(Some(InputEvent::Clipboard(ClipboardEvent::of(
                selection, copied,
            ))));
    }
}

/// The most of a copy that is carried, by whether the guest's agent is spoken to directly.
fn most(pictures: bool) -> usize {
    if pictures {
        MAX_COPY
    } else {
        MAX_CLIPBOARD_BYTES
    }
}

/// Starts reading what of `offer` the guest takes, where there is any.
fn read(offer: &ExtDataControlOfferV1, pictures: bool) -> Option<JoinHandle<Option<Copied>>> {
    let (kind, mime) = offer.data::<OfferMimes>()?.preferred(pictures)?;
    let (read_end, write_end) = cloexec_pipe().ok()?;
    offer.receive(mime, write_end.as_fd());
    let receiver = pipe::Receiver::from_owned_fd(read_end).ok()?;
    let most = most(pictures);
    Some(tokio::spawn(async move {
        let mut bytes = Vec::new();
        let limit = u64::try_from(most + 1).unwrap_or(u64::MAX);
        if let Err(error) = receiver.take(limit).read_to_end(&mut bytes).await {
            debug!(target: "clipboard", "Wayland clipboard pipe read failed: {error}");
            return None;
        }
        debug!(target: "clipboard", "read {} bytes from the Wayland clipboard", bytes.len());
        let data = Bytes::from(bytes);
        (data.len() <= most && kind.fits(&data)).then_some(Copied { kind, data })
    }))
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

impl Dispatch<ExtDataControlSourceV1, Copied> for WaylandState {
    fn event(
        state: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        copied: &Copied,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                let known = match copied.kind {
                    Kind::Text => is_utf8_text_mime(&mime_type),
                    kind => mime_type == kind.mime(),
                };
                if !known {
                    drop(fd);
                    return;
                }
                let data = copied.data.clone();
                // The reader decides when a pipe takes the copy, so waiting for it must not hold
                // a blocking thread, which the runtime would wait for at exit.
                match pipe::Sender::from_owned_fd(fd) {
                    Ok(mut sender) => {
                        tokio::spawn(async move {
                            let _ = sender.write_all(&data).await;
                        });
                    }
                    Err(error) => {
                        debug!(target: "clipboard", "a clipboard reader passed no pipe: {error}");
                    }
                }
            }
            ext_data_control_source_v1::Event::Cancelled => {
                if state.clipboard.own_source.as_ref() == Some(source) {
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
                state.clipboard.reading = id.as_ref().and_then(|offer| {
                    // The bridge's own selection comes back as an offer too.
                    let own = state.clipboard.own_source.is_some();
                    (!own)
                        .then(|| read(offer, state.clipboard.pictures))
                        .flatten()
                });
                state.clipboard.active_offer = id;
                if state.clipboard.reading.is_some() {
                    state.input_outbox.hold();
                } else if state.clipboard.own_source.is_some() {
                    state.input_outbox.release(None);
                } else {
                    state.copied_on_host(None);
                }
            }
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => {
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
