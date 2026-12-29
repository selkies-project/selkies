/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The clipboard of a Wayland compositor that lets a program hold it whichever window has the focus.
//!
//! KWin, wlroots' compositors, and others offer that by `ext-data-control-v1`, or by the protocol of
//! wlroots it was made from. X programs reach the same clipboard through Xwayland, which these hand a
//! copy only while a window of an X program has the focus: the client's window is none, so what was
//! copied on such a desktop never reached the session. A compositor that offers neither, Mutter among
//! them, keeps the two in step at all times, and [`crate::clipboard_x11`] serves there.
//!
//! One connection of the process serves all who ask ([`link`]), on a thread of its own that ends with
//! the compositor. What is put there is handed out by that thread for as long as nobody else puts
//! something there. A copy of this process' own is known by a type nobody else has, another client among
//! them: what is copied in one of two crosses into the other like any other program's.

use std::io::Write as _;
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use selkies_client_core::input::CLIPBOARD_MAX_BYTES;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{
    Connection, Dispatch, Proxy as _, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1 as ext_device, ext_data_control_manager_v1 as ext_manager,
    ext_data_control_offer_v1 as ext_offer, ext_data_control_source_v1 as ext_source,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as wlr_device, zwlr_data_control_manager_v1 as wlr_manager,
    zwlr_data_control_offer_v1 as wlr_offer, zwlr_data_control_source_v1 as wlr_source,
};

use crate::clipboard_io::{Copied, Local, Unread};
use crate::clipboard_local::shows_text;
use crate::clipboard_x11::markup;
use crate::picture::{self, Picture};
use crate::vault::ClientVault;

/// The types text goes by, the best first. The last two are what an X program calls it.
const TEXT: [&str; 6] = [
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
    "STRING",
];
const HTML: &str = "text/html";
const PNG: &str = "image/png";
const JPEG: &str = "image/jpeg";
const URI_LIST: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const KDE_CUT: &str = "application/x-kde-cutselection";
/// What a password manager marks a copy with that is not to be kept.
const KDE_HINT: &str = "x-kde-passwordManagerHint";
/// How the type begins that a copy of a client has beside its own ([`mark`]).
const OWN: &str = "application/x-selkies-client-copy-";

/// How long the compositor has to tell of a change of our own.
const TOLD: Duration = Duration::from_millis(500);
/// How long a program has for its answer and for each part of it, and for all of them.
const PATIENCE: Duration = Duration::from_secs(4);
const ALL_PATIENCE: Duration = Duration::from_secs(30);
/// What a pipe takes at once from who was told that it takes something.
const PIPE: usize = 4096;

/// The types of a copy, in the order they were offered.
type Types = Arc<Mutex<Vec<String>>>;
/// What a copy of this program is, by type.
type Contents = Vec<(String, Arc<[u8]>)>;

/// What another program, or this one, offers.
#[derive(Clone)]
enum Offer {
    Ext(ext_offer::ExtDataControlOfferV1),
    Wlr(wlr_offer::ZwlrDataControlOfferV1),
}

impl Offer {
    fn receive(&self, kind: &str, to: &OwnedFd) {
        match self {
            Self::Ext(offer) => offer.receive(kind.to_owned(), to.as_fd()),
            Self::Wlr(offer) => offer.receive(kind.to_owned(), to.as_fd()),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(offer) => offer.destroy(),
            Self::Wlr(offer) => offer.destroy(),
        }
    }
}

/// The way to put something there.
enum Control {
    Ext(
        ext_manager::ExtDataControlManagerV1,
        ext_device::ExtDataControlDeviceV1,
    ),
    Wlr(
        wlr_manager::ZwlrDataControlManagerV1,
        wlr_device::ZwlrDataControlDeviceV1,
    ),
}

/// What is there now.
#[derive(Default)]
struct There {
    offer: Option<Offer>,
    types: Vec<String>,
    /// How often another's copy took the place of what was there, another client's among them.
    changes: u64,
    /// The connection is gone.
    ended: bool,
}

impl There {
    /// Whether it is the copy of this program of that number.
    fn is_own(&self, number: u64) -> bool {
        self.types.iter().any(|kind| *kind == own(number))
    }
}

/// How the type begins that a copy of this process has beside its own, with the copy's number after
/// it. Its number for the system would not do, as two in containers of their own may have the same.
fn mark() -> &'static str {
    static MARK: OnceLock<String> = OnceLock::new();
    MARK.get_or_init(|| {
        let id = ClientVault::free_id().unwrap_or_else(|_| std::process::id().to_string());
        format!("{OWN}{id}-")
    })
}

/// The type the copy of that number has beside its own.
fn own(number: u64) -> String {
    format!("{}{number}", mark())
}

/// What the connection's thread and those who ask share.
#[derive(Default)]
struct Shared {
    there: Mutex<There>,
    news: Condvar,
}

/// The connection to the compositor.
pub struct Link {
    connection: Connection,
    queue: QueueHandle<Serving>,
    control: Control,
    shared: Arc<Shared>,
    /// The number of the last copy put there.
    copies: AtomicU64,
}

/// The state of the connection's thread.
struct Serving(Arc<Shared>);

impl Serving {
    /// Another copy is there, or none.
    fn take(&self, offer: Option<Offer>, types: Vec<String>) {
        let mut there = self.0.there.lock();
        if let Some(before) = std::mem::replace(&mut there.offer, offer) {
            before.destroy();
        }
        let ours = |kind: &String| kind.starts_with(mark());
        if !types.iter().any(ours) {
            there.changes += 1;
        }
        there.types = types;
        drop(there);
        self.0.news.notify_all();
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Serving {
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

impl Dispatch<WlSeat, ()> for Serving {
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

/// What one of the two protocols tells, which are the same but for their names.
macro_rules! speaks {
    ($manager:ty, $device:ident::$Device:ident, $offer:ident::$Offer:ident,
     $source:ident::$Source:ident, $Which:ident) => {
        delegate_noop!(Serving: $manager);

        impl Dispatch<$device::$Device, ()> for Serving {
            fn event(
                state: &mut Self,
                _: &$device::$Device,
                event: $device::Event,
                (): &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $device::Event::Selection { id } => {
                        let types = id.as_ref().and_then(|offer| offer.data::<Types>());
                        let types = types.map(|types| types.lock().clone());
                        state.take(id.map(Offer::$Which), types.unwrap_or_default());
                    }
                    // What is marked and pasted with the middle button is no copy.
                    $device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
                    _ => {}
                }
            }

            event_created_child!(Serving, $device::$Device, [
                $device::EVT_DATA_OFFER_OPCODE => ($offer::$Offer, Types::default()),
            ]);
        }

        impl Dispatch<$offer::$Offer, Types> for Serving {
            fn event(
                _: &mut Self,
                _: &$offer::$Offer,
                event: $offer::Event,
                types: &Types,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $offer::Event::Offer { mime_type } = event {
                    types.lock().push(mime_type);
                }
            }
        }

        impl Dispatch<$source::$Source, Arc<Contents>> for Serving {
            fn event(
                _: &mut Self,
                source: &$source::$Source,
                event: $source::Event,
                contents: &Arc<Contents>,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $source::Event::Send { mime_type, fd } => {
                        let known = contents.iter().find(|(kind, _)| *kind == mime_type);
                        if let Some((_, content)) = known {
                            hand_over(fd, Arc::clone(content));
                        }
                    }
                    $source::Event::Cancelled => source.destroy(),
                    _ => {}
                }
            }
        }
    };
}

speaks!(
    ext_manager::ExtDataControlManagerV1,
    ext_device::ExtDataControlDeviceV1,
    ext_offer::ExtDataControlOfferV1,
    ext_source::ExtDataControlSourceV1,
    Ext
);
speaks!(
    wlr_manager::ZwlrDataControlManagerV1,
    wlr_device::ZwlrDataControlDeviceV1,
    wlr_offer::ZwlrDataControlOfferV1,
    wlr_source::ZwlrDataControlSourceV1,
    Wlr
);

/// Whether `fd` is ready for `what` before `end`, and within the time a program has for one part.
fn ready(fd: &impl AsFd, what: PollFlags, end: Instant) -> bool {
    let left = end.saturating_duration_since(Instant::now()).min(PATIENCE);
    let left = Timespec::try_from(left).ok();
    let mut asked = [PollFd::new(fd, what)];
    poll(&mut asked, left.as_ref()).is_ok_and(|ready| ready > 0)
}

/// Hands a copy to the program that asked for it, which reads it as fast as it can and may never.
fn hand_over(to: OwnedFd, content: Arc<[u8]>) {
    let hand = move || {
        let mut to = std::fs::File::from(to);
        let end = Instant::now() + ALL_PATIENCE;
        for part in content.chunks(PIPE) {
            if !ready(&to, PollFlags::OUT, end) || to.write_all(part).is_err() {
                return;
            }
        }
    };
    let name = "selkies-clipboard-out".to_owned();
    let _ = std::thread::Builder::new().name(name).spawn(hand);
}

/// The connection of this process, where it is on a Wayland desktop whose compositor has the clipboard
/// for it.
pub fn link() -> Option<&'static Link> {
    static LINK: OnceLock<Option<Link>> = OnceLock::new();
    LINK.get_or_init(|| {
        std::env::var_os("WAYLAND_DISPLAY").or_else(|| std::env::var_os("WAYLAND_SOCKET"))?;
        Link::open()
            .inspect_err(|why| log::info!(target: "clipboard", "not from the compositor: {why}"))
            .ok()
    })
    .as_ref()
}

impl Link {
    fn open() -> Result<Self, String> {
        let connection = Connection::connect_to_env().map_err(|e| e.to_string())?;
        let (globals, mut events) =
            registry_queue_init::<Serving>(&connection).map_err(|e| e.to_string())?;
        let queue = events.handle();
        let seat: WlSeat = globals.bind(&queue, 1..=1, ()).map_err(|e| e.to_string())?;
        let control = if let Ok(manager) =
            globals.bind::<ext_manager::ExtDataControlManagerV1, _, _>(&queue, 1..=1, ())
        {
            let device = manager.get_data_device(&seat, &queue, ());
            Control::Ext(manager, device)
        } else {
            let manager = globals
                .bind::<wlr_manager::ZwlrDataControlManagerV1, _, _>(&queue, 1..=2, ())
                .map_err(|e| e.to_string())?;
            let device = manager.get_data_device(&seat, &queue, ());
            Control::Wlr(manager, device)
        };
        let shared = Arc::new(Shared::default());
        let mut serving = Serving(Arc::clone(&shared));
        // What is there already is told at once.
        events.roundtrip(&mut serving).map_err(|e| e.to_string())?;
        std::thread::Builder::new()
            .name("selkies-clipboard-wayland".to_owned())
            .spawn(move || {
                while events.blocking_dispatch(&mut serving).is_ok() {}
                serving.0.there.lock().ended = true;
                serving.0.news.notify_all();
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            connection,
            queue,
            control,
            shared,
            copies: AtomicU64::new(0),
        })
    }

    /// Waits until the compositor told of a change of our own.
    fn told(&self, done: impl Fn(&There) -> bool) -> Result<(), String> {
        let end = Instant::now() + TOLD;
        let mut there = self.shared.there.lock();
        while !done(&there) {
            if there.ended {
                return Err("the compositor is gone".to_owned());
            }
            if self.shared.news.wait_until(&mut there, end).timed_out() {
                return Err("the compositor did not take it".to_owned());
            }
        }
        Ok(())
    }

    /// Puts something there, or nothing at all, and returns the number the copy has.
    fn put(&self, mut contents: Contents) -> Result<u64, String> {
        let number = self.copies.fetch_add(1, Ordering::Relaxed) + 1;
        contents.push((own(number), Arc::default()));
        let kinds: Vec<String> = contents.iter().map(|(kind, _)| kind.clone()).collect();
        let contents = Arc::new(contents);
        match &self.control {
            Control::Ext(manager, device) => {
                let source = manager.create_data_source(&self.queue, contents);
                kinds.into_iter().for_each(|kind| source.offer(kind));
                device.set_selection(Some(&source));
            }
            Control::Wlr(manager, device) => {
                let source = manager.create_data_source(&self.queue, contents);
                kinds.into_iter().for_each(|kind| source.offer(kind));
                device.set_selection(Some(&source));
            }
        }
        self.connection.flush().map_err(|e| e.to_string())?;
        self.told(|there| there.is_own(number))?;
        Ok(number)
    }

    /// Leaves nothing there.
    fn clear(&self) {
        match &self.control {
            Control::Ext(_, device) => device.set_selection(None),
            Control::Wlr(_, device) => device.set_selection(None),
        }
        if self.connection.flush().is_ok() {
            let _ = self.told(|there| there.offer.is_none());
        }
    }

    /// What is there as the first of `kinds` that is offered; `None` where none is.
    fn first(&self, kinds: &[&'static str]) -> Result<Option<(&'static str, Vec<u8>)>, Unread> {
        let unfit = |e: &dyn std::fmt::Display| Unread::Unfit(e.to_string());
        let (kind, from) = {
            let there = self.shared.there.lock();
            let offered = |kind: &&&str| there.types.iter().any(|known| known == **kind);
            let Some(kind) = kinds.iter().find(offered) else {
                return Ok(None);
            };
            let Some(offer) = &there.offer else {
                return Ok(None);
            };
            let (from, to) = std::io::pipe().map_err(|e| unfit(&e))?;
            offer.receive(kind, &OwnedFd::from(to));
            (*kind, from)
        };
        self.connection.flush().map_err(|e| unfit(&e))?;
        taken(from, CLIPBOARD_MAX_BYTES).map(|whole| Some((kind, whole)))
    }

    /// The text that is there, whoever put it there.
    pub fn text(&self) -> Result<String, Unread> {
        let text = self.first(&TEXT)?;
        Ok(text.map(|(_, text)| plain(text)).unwrap_or_default())
    }

    /// Puts text there.
    pub fn put_text(&self, text: &str) -> Result<(), String> {
        self.put(texts(text)).map(drop)
    }
}

/// All that a program hands over, of which there may be `most` bytes: no more of it is read then, and
/// its end of the pipe breaks.
fn taken(mut from: impl std::io::Read + AsFd, most: usize) -> Result<Vec<u8>, Unread> {
    let end = Instant::now() + ALL_PATIENCE;
    let (mut whole, mut part) = (Vec::new(), vec![0; 64 * 1024]);
    loop {
        if !ready(&from, PollFlags::IN, end) {
            log::debug!(target: "clipboard", "the program that has the clipboard did not hand it over");
            return Err(Unread::Occupied);
        }
        let read = from.read(&mut part);
        match read.map_err(|e| Unread::Unfit(e.to_string()))? {
            0 => return Ok(whole),
            read => whole.extend_from_slice(&part[..read]),
        }
        if whole.len() > most {
            return Err(Unread::Unfit(format!("it is over {most} bytes")));
        }
    }
}

/// Text in UTF-8, or else as an old X program writes it, in Latin-1.
fn plain(text: Vec<u8>) -> String {
    String::from_utf8(text)
        .unwrap_or_else(|odd| odd.into_bytes().into_iter().map(char::from).collect())
}

/// `text` as each of the types text goes by.
fn texts(text: &str) -> Contents {
    let content: Arc<[u8]> = Arc::from(text.as_bytes());
    let kinds = TEXT
        .iter()
        .filter(|kind| **kind != "text/plain;charset=UTF-8");
    kinds
        .map(|kind| ((*kind).to_owned(), Arc::clone(&content)))
        .collect()
}

/// What file managers take: the addresses, and beside them that the files are to be copied and not
/// moved.
fn named(files: &[PathBuf]) -> Result<Contents, String> {
    let files = files.iter().map(|file| {
        let address = url::Url::from_file_path(file);
        address.map_err(|()| format!("{} has no address", file.display()))
    });
    let files: Vec<String> = files
        .map(|file| file.map(String::from))
        .collect::<Result<_, _>>()?;
    let content = |text: String| Arc::from(text.into_bytes());
    Ok(vec![
        (URI_LIST.to_owned(), content(files.join("\r\n") + "\r\n")),
        (
            GNOME_FILES.to_owned(),
            content(format!("copy\n{}", files.join("\n"))),
        ),
        (KDE_CUT.to_owned(), content("0".to_owned())),
    ])
}

/// The clipboard as the program looks at it.
pub struct Device {
    link: &'static Link,
    /// How many changes there were at the last look.
    seen: u64,
    /// The text last put there, and the number of that copy.
    held: Option<(u64, String)>,
    /// What was last read is marked as nobody's to keep.
    concealed: bool,
}

impl Device {
    /// The clipboard, where the compositor has one for this program.
    pub fn open() -> Option<Self> {
        let link = link()?;
        let seen = link.shared.there.lock().changes;
        Some(Self {
            link,
            seen,
            held: None,
            concealed: false,
        })
    }

    /// Whether what is there is to be left alone, as a password manager marked it; an error where it is
    /// files.
    fn left_alone(&self) -> Result<bool, Unread> {
        let is_files = |kind: &String| kind == GNOME_FILES;
        if self.link.shared.there.lock().types.iter().any(is_files) {
            return Err(Unread::Files);
        }
        let hint = self.link.first(&[KDE_HINT])?;
        if hint.is_some_and(|(_, hint)| hint.starts_with(b"secret")) {
            return Ok(true);
        }
        let named = self.link.first(&[URI_LIST])?;
        let is_files = named.is_some_and(|(_, named)| {
            let mut lines = named.split(|b| *b == b'\n');
            lines.any(|line| line.starts_with(b"file:"))
        });
        if is_files {
            return Err(Unread::Files);
        }
        Ok(false)
    }

    /// What is there, as [`crate::clipboard_local`] reads it elsewhere.
    fn there(&self, pictures: bool) -> Result<Option<Copied>, Unread> {
        let html = self.link.first(&[HTML])?;
        let html = html.map(|(_, html)| markup(&html)).unwrap_or_default();
        if pictures
            && !shows_text(&html)
            && let Some((_, file)) = self.link.first(&[PNG, JPEG])?
        {
            let picture = picture::read(&file).map_err(Unread::Unfit)?;
            return Ok(Some(Copied::Picture(picture)));
        }
        let text = self.link.text()?;
        Ok(match (html.is_empty(), text.is_empty()) {
            (false, _) => Some(Copied::Formatted { html, text }),
            (true, false) => Some(Copied::Text(text)),
            (true, true) => None,
        })
    }
}

impl Local for Device {
    fn changed(&mut self) -> bool {
        let now = self.link.shared.there.lock().changes;
        std::mem::replace(&mut self.seen, now) != now
    }

    fn read(&mut self, pictures: bool) -> Result<Option<Copied>, Unread> {
        let before = self.link.shared.there.lock().changes;
        self.concealed = self.left_alone()?;
        let there = self.there(pictures)?;
        let there = there.filter(|copy| !(self.concealed && matches!(copy, Copied::Text(_))));
        // Another took its place while it was read: that one is what is there.
        if self.link.shared.there.lock().changes != before {
            return Err(Unread::Occupied);
        }
        Ok(there)
    }

    fn concealed(&self) -> bool {
        self.concealed
    }

    fn write(&mut self, copy: &Copied, secret: bool) -> Result<(), String> {
        let packed = |picture: &Picture| Ok::<_, String>(Arc::from(picture.png()?));
        let mut contents = match copy {
            Copied::Text(text) => texts(text),
            Copied::Formatted { html, text } => {
                let mut contents = vec![(HTML.to_owned(), Arc::from(html.as_bytes()))];
                if !text.is_empty() {
                    contents.extend(texts(text));
                }
                contents
            }
            Copied::Picture(picture) => vec![(PNG.to_owned(), packed(picture)?)],
            Copied::Files(files) => named(files)?,
        };
        if secret {
            contents.push((KDE_HINT.to_owned(), Arc::from(&b"secret"[..])));
        }
        self.held = None;
        let number = self.link.put(contents)?;
        if let Copied::Text(text) = copy {
            self.held = Some((number, text.clone()));
        }
        Ok(())
    }

    fn holds(&mut self, copy: &Copied) -> bool {
        let (Copied::Text(text), Some((number, held))) = (copy, &self.held) else {
            return false;
        };
        text == held && self.link.shared.there.lock().is_own(*number)
    }

    fn clear(&mut self) {
        self.held = None;
        self.link.clear();
        self.seen = self.link.shared.there.lock().changes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_of_either_encoding_is_read() {
        assert_eq!(plain("é".as_bytes().to_vec()), "é");
        assert_eq!(plain(vec![b'a', 0xe9]), "aé");
    }

    #[test]
    fn a_copy_of_another_client_counts_and_one_of_this_does_not() {
        let serving = Serving(Arc::default());
        let changes = |kinds: &[String]| {
            let before = serving.0.there.lock().changes;
            serving.take(None, kinds.to_vec());
            serving.0.there.lock().changes - before
        };
        let text = "text/plain".to_owned();
        assert_eq!(changes(&[text.clone(), own(3)]), 0);
        assert!(serving.0.there.lock().is_own(3));
        let others = format!("{OWN}0123456789abcdef-3");
        assert_eq!(changes(&[text.clone(), others]), 1);
        assert!(!serving.0.there.lock().is_own(3));
        assert_eq!(changes(&[text]), 1);
        assert_eq!(changes(&[]), 1, "it was emptied");
    }

    #[test]
    fn what_is_handed_over_is_read_up_to_the_most_that_crosses() {
        let hand = |bytes: usize| {
            let (from, mut to) = std::io::pipe().expect("a pipe");
            let hands = std::thread::spawn(move || to.write_all(&vec![7; bytes]).is_ok());
            let taken = taken(from, 300_000);
            (taken, hands.join().expect("it ends"))
        };
        assert_eq!(hand(300_000), (Ok(vec![7; 300_000]), true));
        let (taken, all_went) = hand(3_000_000);
        assert_eq!(taken, Err(Unread::Unfit("it is over 300000 bytes".into())));
        assert!(!all_went, "the rest is not taken in");
        assert_eq!(hand(0), (Ok(Vec::new()), true));
    }

    #[test]
    fn files_are_handed_over_to_be_copied() {
        let files = [PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/c")];
        let contents = named(&files).expect("addresses");
        let of = |kind: &str| {
            let found = contents.iter().find(|(known, _)| known == kind);
            String::from_utf8_lossy(&found.expect("offered").1).into_owned()
        };
        assert_eq!(of(URI_LIST), "file:///tmp/a%20b\r\nfile:///tmp/c\r\n");
        assert_eq!(of(GNOME_FILES), "copy\nfile:///tmp/a%20b\nfile:///tmp/c");
        assert_eq!(of(KDE_CUT), "0");
        assert!(named(&[PathBuf::from("no/address")]).is_err());
    }

    /// Needs a compositor of its own with a data control, and `wl-copy` and `wl-paste`.
    #[test]
    #[ignore = "needs a Wayland compositor and wl-clipboard"]
    fn copies_cross_whichever_window_has_the_focus() {
        use std::process::{Command, Stdio};

        fn copy(kind: &str, content: &[u8]) {
            let mut command = Command::new("wl-copy");
            command.args(["--type", kind]).stdin(Stdio::piped());
            let mut copy = command
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("wl-copy");
            let mut input = copy.stdin.take().expect("its input");
            input.write_all(content).expect("written");
            drop(input);
            assert!(copy.wait().expect("wl-copy").success());
        }

        fn pasted(kind: &str) -> Vec<u8> {
            let mut command = Command::new("wl-paste");
            command.args(["--no-newline", "--type", kind]);
            command.output().expect("wl-paste").stdout
        }

        fn changes(device: &mut Device) -> bool {
            (0..200).any(|_| {
                std::thread::sleep(Duration::from_millis(5));
                device.changed()
            })
        }

        let mut device = Device::open().expect("a clipboard");
        copy("text/plain;charset=utf-8", "één".as_bytes());
        assert!(changes(&mut device));
        assert!(!device.changed(), "it is told once");
        assert_eq!(device.read(true), Ok(Some(Copied::Text("één".into()))));

        let mut state = 1u32;
        let noise = (0..600 * 600 * 4).map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        });
        let picture = Picture::new(600, 600, noise.collect()).expect("a picture");
        copy(PNG, &picture.png().expect("packed"));
        assert!(changes(&mut device));
        let read = device.read(true).expect("answered");
        assert!(read == Some(Copied::Picture(picture.clone())), "{read:?}");
        copy(URI_LIST, b"file:///etc/hosts\r\n");
        assert!(changes(&mut device));
        assert_eq!(device.read(true), Err(Unread::Files));

        let ours = Copied::Text("ours".into());
        device.write(&ours, false).expect("written");
        assert!(!device.changed(), "its own");
        assert!(device.holds(&ours));
        assert_eq!(pasted("text/plain"), b"ours");
        assert_eq!(device.read(true), Ok(Some(ours.clone())));
        device.write(&ours, true).expect("written");
        assert_eq!((device.read(true), device.holds(&ours)), (Ok(None), true));
        assert_eq!(pasted(KDE_HINT), b"secret");
        device
            .write(&Copied::Picture(picture.clone()), false)
            .expect("written");
        assert_eq!(pasted(PNG), picture.png().expect("packed"));
        assert!(!device.holds(&ours));
        device.write(&ours, false).expect("written");
        device.clear();
        assert!(!device.holds(&ours) && !device.changed());
        assert_eq!(pasted("text/plain"), b"");
        copy("text/plain", b"another's");
        assert!(changes(&mut device) && !device.holds(&ours));
    }
}
