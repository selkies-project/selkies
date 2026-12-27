/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Files dropped on a window of a Wayland desktop, of which `winit` tells nothing there.
//!
//! The compositor tells the client whose window a drag is over, whichever of its queues asks, so one
//! of our own on the connection of `winit` hears of it, on a thread that wakes the loop
//! ([`compositor::Ear`]). A drag of files is taken as a copy; any other is refused, which the
//! pointer shows.

use std::io::Read as _;
use std::os::fd::{AsFd as _, OwnedFd};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, WEnum, delegate_noop,
    event_created_child,
};
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use crate::compositor::{self, Ear};

/// The addresses of files, a line each.
const FILES: &str = "text/uri-list";
/// How long the program they come from has to name them.
const PATIENCE: Duration = Duration::from_secs(4);
/// The longest list of them that is read.
const MOST: usize = 4 << 20;

/// What drops files on this program's windows.
#[derive(Debug, Default)]
pub enum Drops {
    #[default]
    Unasked,
    /// `winit` tells of them, or nobody does.
    Missing,
    Open {
        files: Receiver<Vec<PathBuf>>,
        _ear: Ear,
    },
}

impl Drops {
    /// Hears of what is dropped on the windows of this program, of which `window` is one, and `wake`s
    /// the loop for it.
    pub fn watch(&mut self, window: &Window, wake: &EventLoopProxy<()>) {
        if matches!(self, Self::Unasked) {
            *self = begin(window, wake).unwrap_or_else(|why| {
                log::info!(target: "desktop", "no files can be dropped here: {why}");
                Self::Missing
            });
        }
    }

    /// The files dropped since the last look, those of each drop together.
    pub fn taken(&self) -> Vec<Vec<PathBuf>> {
        match self {
            Self::Open { files, .. } => files.try_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// Hears no more, before the loop ends, whose connection it is.
    pub fn close(&mut self) {
        *self = Self::Missing;
    }
}

fn begin(window: &Window, wake: &EventLoopProxy<()>) -> Result<Drops, Box<dyn std::error::Error>> {
    let Some(connection) = compositor::connection_of(window) else {
        return Ok(Drops::Missing);
    };
    let (globals, queue): (GlobalList, EventQueue<Drags>) = registry_queue_init(&connection)?;
    let own = queue.handle();
    let manager: WlDataDeviceManager = globals.bind(&own, 3..=3, ())?;
    for global in globals.contents().clone_list() {
        if global.interface == WlSeat::interface().name {
            let registry = globals.registry();
            let seat = registry.bind::<WlSeat, _, _>(global.name, 1, &own, ());
            manager.get_data_device(&seat, &own, ());
        }
    }
    connection.flush()?;
    let (told, files) = channel();
    let wake = wake.clone();
    let tell = move |drags: &mut Drags| {
        for dropped in drags.dropped.drain(..) {
            told.send(dropped)?;
            wake.send_event(())?;
        }
        Ok(())
    };
    let ear = Ear::begin("drops", queue, Drags::default(), tell)?;
    Ok(Drops::Open { files, _ear: ear })
}

/// What a drag has to give, and whether the compositor made it a copy.
#[derive(Debug, Default)]
struct Offered {
    types: Vec<String>,
    copies: bool,
}

/// The drag over a window of ours, and what was dropped.
#[derive(Debug, Default)]
struct Drags {
    over: Option<WlDataOffer>,
    dropped: Vec<Vec<PathBuf>>,
}

impl Drags {
    /// Takes the files of the drag that ended over a window of ours.
    fn drop_here(&mut self, connection: &Connection) {
        let Some(offer) = self.over.take() else {
            return;
        };
        // To finish a drag that was not taken is an error, which would end the connection.
        let copies = offer.data::<Mutex<Offered>>();
        if copies.is_some_and(|offered| offered.lock().copies) {
            match named(&offer, connection) {
                Ok(list) => {
                    let files = files_of(&list);
                    if !files.is_empty() {
                        self.dropped.push(files);
                    }
                }
                Err(why) => {
                    log::warn!(target: "desktop", "what was dropped is not to be had: {why}");
                }
            }
            offer.finish();
        }
        offer.destroy();
    }
}

/// The list of files the program they come from hands over.
fn named(offer: &WlDataOffer, connection: &Connection) -> Result<String, String> {
    let (mut from, to) = std::io::pipe().map_err(|e| e.to_string())?;
    let to = OwnedFd::from(to);
    offer.receive(FILES.to_owned(), to.as_fd());
    connection.flush().map_err(|e| e.to_string())?;
    drop(to);
    let end = Instant::now() + PATIENCE;
    let (mut list, mut part) = (Vec::new(), [0; PIPE]);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let left = Timespec::try_from(left).ok();
        let mut asked = [PollFd::new(&from, PollFlags::IN)];
        if !poll(&mut asked, left.as_ref()).is_ok_and(|ready| ready > 0) {
            return Err("its program does not answer".to_owned());
        }
        match from.read(&mut part).map_err(|e| e.to_string())? {
            0 => return Ok(String::from_utf8_lossy(&list).into_owned()),
            read => list.extend_from_slice(&part[..read]),
        }
        if list.len() > MOST {
            return Err("the list is too long".to_owned());
        }
    }
}

/// How much of a list is read at once.
const PIPE: usize = 4096;

/// The files of this device in a list of addresses, in which a line may be a remark.
fn files_of(list: &str) -> Vec<PathBuf> {
    let lines = list.lines().map(str::trim);
    let addresses = lines.filter(|line| !line.starts_with('#'));
    let addresses = addresses.filter_map(|line| url::Url::parse(line).ok());
    addresses
        .filter(|address| address.scheme() == "file")
        .filter_map(|address| address.to_file_path().ok())
        .collect()
}

impl Dispatch<WlRegistry, GlobalListContents> for Drags {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for Drags {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wl_seat::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Drags: WlDataDeviceManager);

impl Dispatch<WlDataDevice, ()> for Drags {
    fn event(
        drags: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        connection: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                serial,
                id: Some(offer),
                ..
            } => {
                let offered = offer.data::<Mutex<Offered>>();
                let has_files =
                    |held: &Mutex<Offered>| held.lock().types.iter().any(|t| t == FILES);
                if offered.is_some_and(has_files) {
                    offer.accept(serial, Some(FILES.to_owned()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                } else {
                    offer.accept(serial, None);
                    offer.set_actions(DndAction::empty(), DndAction::empty());
                }
                if let Some(before) = drags.over.replace(offer) {
                    before.destroy();
                }
            }
            wl_data_device::Event::Leave => {
                if let Some(offer) = drags.over.take() {
                    offer.destroy();
                }
            }
            wl_data_device::Event::Drop => drags.drop_here(connection),
            // The clipboard is `clipboard_io`'s.
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }

    event_created_child!(Drags, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Mutex::default()),
    ]);
}

impl Dispatch<WlDataOffer, Mutex<Offered>> for Drags {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        offered: &Mutex<Offered>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => offered.lock().types.push(mime_type),
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(action),
            } => offered.lock().copies = action.contains(DndAction::Copy),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_names_the_files_of_this_device() {
        let list = "# from a file manager\r\nfile:///tmp/a%20b.txt\r\nhttps://host.example/c\r\n\
                    file://localhost/tmp/%C3%A9\r\nnonsense\r\n\r\n";
        let files = files_of(list);
        assert_eq!(files, [PathBuf::from("/tmp/a b.txt"), "/tmp/é".into()]);
    }
}
