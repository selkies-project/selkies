/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What another program put on the clipboard of an X server.
//!
//! The server sends an event as the clipboard changes hands (XFixes); one that does not is taken to
//! have changed every second. The program that has the clipboard says which types it offers, and hands
//! over the one asked for, a large one in parts. It has seconds for each, as it may have to pack a
//! picture first or be at the far end of a network, and may be busy; what it hands over is read up to
//! the largest copy that crosses and no further.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use arboard::Clipboard;
use selkies_client_core::input::CLIPBOARD_MAX_BYTES;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::errors::{ConnectionError, ReplyOrIdError};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, GetPropertyReply, PropMode,
    Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::clipboard_io::{Copied, Unread};
use crate::picture::{self, Picture};

/// Owns the clipboard with the files of these addresses, on a thread of its own, until another does.
fn own_files(files: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let (connection, screen) = x11rb::connect(None)?;
    let atoms = Atoms::new(&connection)?.reply()?;
    let window = connection.generate_id()?;
    let root = connection.setup().roots[screen].root;
    let (only, none) = (WindowClass::INPUT_ONLY, CreateWindowAux::new());
    connection.create_window(0, window, root, 0, 0, 1, 1, 0, only, 0, &none)?;
    let answers = [
        (atoms.URI_LIST, files.join("\r\n") + "\r\n"),
        (atoms.GNOME_FILES, format!("copy\n{}", files.join("\n"))),
        (atoms.KDE_CUT, "0".to_owned()),
    ];
    connection.set_selection_owner(window, atoms.CLIPBOARD, x11rb::CURRENT_TIME)?;
    connection.sync()?;
    std::thread::Builder::new()
        .name("selkies-copied-files".to_owned())
        .spawn(move || {
            while let Ok(event) = connection.wait_for_event() {
                let done = match event {
                    Event::SelectionRequest(asked) => {
                        hand_over(&connection, &atoms, &answers, asked)
                    }
                    Event::SelectionClear(_) => return,
                    _ => Ok(()),
                };
                if done.is_err() {
                    return;
                }
            }
        })?;
    Ok(())
}

/// Answers a program that asked for one of `answers`, or for which there are.
fn hand_over(
    connection: &RustConnection,
    atoms: &Atoms,
    answers: &[(Atom, String)],
    asked: SelectionRequestEvent,
) -> Result<(), ConnectionError> {
    // One of the oldest programs names no property.
    let property = if asked.property == x11rb::NONE {
        asked.target
    } else {
        asked.property
    };
    let (to, kind) = (asked.requestor, asked.target);
    let answer = answers.iter().find(|(known, _)| *known == kind);
    if kind == atoms.TARGETS {
        let all: Vec<Atom> = std::iter::once(kind)
            .chain(answers.iter().map(|(known, _)| *known))
            .collect();
        connection.change_property32(PropMode::REPLACE, to, property, AtomEnum::ATOM, &all)?;
    } else if let Some((_, answer)) = answer {
        connection.change_property8(PropMode::REPLACE, to, property, kind, answer.as_bytes())?;
    }
    let known = kind == atoms.TARGETS || answer.is_some();
    let told = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: asked.time,
        requestor: to,
        selection: asked.selection,
        target: kind,
        property: if known { property } else { x11rb::NONE },
    };
    connection.send_event(false, to, EventMask::NO_EVENT, told)?;
    connection.flush()
}

x11rb::atom_manager! {
    /// The names the clipboard goes by, and its types.
    Atoms: AtomsCookie {
        CLIPBOARD,
        INCR,
        TARGETS,
        UTF8_STRING,
        STRING,
        PLAIN: b"text/plain;charset=utf-8",
        PLAIN_UPPER: b"text/plain;charset=UTF-8",
        PLAIN_BARE: b"text/plain",
        TEXT,
        HTML: b"text/html",
        PNG: b"image/png",
        JPEG: b"image/jpeg",
        URI_LIST: b"text/uri-list",
        GNOME_FILES: b"x-special/gnome-copied-files",
        KDE_CUT: b"application/x-kde-cutselection",
        KDE_HINT: b"x-kde-passwordManagerHint",
        SELKIES_COPY,
    }
}

/// How long the event of a change of our own is waited for.
const OWN: Duration = Duration::from_millis(200);
/// How often the clipboard counts as changed where the server tells of no changes.
const BLIND: Duration = Duration::from_secs(1);
/// How long a program has for its answer and for each part of it, and for all of them.
const PATIENCE: Duration = Duration::from_secs(4);
const ALL_PATIENCE: Duration = Duration::from_secs(30);
/// How long there is between two looks for an answer.
const PAUSE: Duration = Duration::from_millis(1);

/// A connection of its own to the X server.
pub struct System {
    connection: RustConnection,
    root: Window,
    atoms: Atoms,
    /// When the clipboard was last looked at, where the server tells of no changes.
    looked: Option<Instant>,
    /// It has changed hands since the last look.
    changed: bool,
    /// The types that were offered as it was last read.
    offered: Vec<Atom>,
}

impl System {
    pub fn open() -> Result<System, String> {
        let (connection, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
        let root = connection.setup().roots[screen].root;
        let atoms = Atoms::new(&connection).map_err(|e| e.to_string())?;
        let atoms = atoms.reply().map_err(|e| e.to_string())?;
        let mut system = System {
            connection,
            root,
            atoms,
            looked: None,
            changed: false,
            offered: Vec::new(),
        };
        if let Err(e) = system.listen() {
            log::info!(target: "clipboard", "the X server tells of no copies: {e}");
            system.looked = Some(Instant::now());
        }
        Ok(system)
    }

    fn listen(&self) -> Result<(), ReplyOrIdError> {
        self.connection.xfixes_query_version(5, 0)?.reply()?;
        let changes = SelectionEventMask::SET_SELECTION_OWNER;
        self.connection
            .xfixes_select_selection_input(self.root, self.atoms.CLIPBOARD, changes)?
            .check()?;
        Ok(())
    }

    /// The next event that has come, but for those of the clipboard's changes, which are noted.
    fn event(&mut self) -> Option<Event> {
        loop {
            let event = self.connection.poll_for_event().ok()??;
            if !matches!(event, Event::XfixesSelectionNotify(_)) {
                return Some(event);
            }
            self.changed = true;
        }
    }

    pub fn changed(&mut self) -> bool {
        while self.event().is_some() {}
        if let Some(looked) = &mut self.looked
            && looked.elapsed() >= BLIND
        {
            *looked = Instant::now();
            self.changed = true;
        }
        std::mem::take(&mut self.changed)
    }

    /// Passes over the change just made here, which may still be on its way.
    pub fn pass_own(&mut self) {
        let until = Instant::now() + OWN;
        while self.looked.is_none() && !self.changed() && Instant::now() < until {
            std::thread::sleep(PAUSE);
        }
    }

    /// Whether what is there is to be left alone: a copy of files, or one a password manager marked.
    /// This comes first, and so asks what there is.
    pub fn left_alone(&mut self) -> Result<bool, Unread> {
        let Atoms {
            TARGETS,
            UTF8_STRING,
            STRING,
            URI_LIST,
            GNOME_FILES,
            KDE_HINT,
            ..
        } = self.atoms;
        // A program that does not say what it offers may hand over text all the same.
        let offered = match self.convert(TARGETS) {
            Ok(reply) => reply.and_then(|reply| Some(reply.value32()?.collect())),
            Err(Unread::Occupied) => None,
            Err(unfit) => return Err(unfit),
        };
        let told = offered.is_some();
        self.offered = offered.unwrap_or_else(|| vec![KDE_HINT, UTF8_STRING, STRING]);
        if self.offered.contains(&GNOME_FILES) {
            return Err(Unread::Files);
        }
        let hint = match self.first(&[KDE_HINT]) {
            // One that does not say whether it is a secret either is taken for one.
            Err(Unread::Occupied) if !told => return Ok(true),
            hint => hint?,
        };
        if hint.is_some_and(|hint| hint.value.starts_with(b"secret")) {
            return Ok(true);
        }
        let named = self.first(&[URI_LIST])?;
        let is_files = named.is_some_and(|named| {
            let lines = named.value.split(|b| *b == b'\n');
            lines.into_iter().any(|line| line.starts_with(b"file:"))
        });
        if is_files {
            return Err(Unread::Files);
        }
        Ok(false)
    }

    /// Whether a copy can be handed to the programs of this server: `arboard` does so in one piece,
    /// and the asker of one that is too large would get no answer at all.
    pub fn takes(&self, copy: &Copied) -> Result<(), String> {
        let most = self.connection.maximum_request_bytes().saturating_sub(4096);
        let fits = match copy {
            Copied::Text(text) => text.len() <= most,
            Copied::Formatted { html, text } => html.len().max(text.len()) <= most,
            Copied::Picture(picture) => {
                picture.pixels().len() <= most || picture.png()?.len() <= most
            }
            // Each byte of a name may take three in an address, which begins with `file://`.
            Copied::Files(files) => {
                let named = files.iter().map(|file| file.as_os_str().len() * 3 + 9);
                named.sum::<usize>() <= most
            }
        };
        if !fits {
            return Err("it is too large for this X server".to_owned());
        }
        Ok(())
    }

    /// Puts files there: their addresses, and what file managers ask for beside them to know that they
    /// are to be copied and not moved. `arboard` hands over the addresses alone.
    pub fn put_files(&mut self, _: &mut Clipboard, files: &[PathBuf]) -> Result<(), String> {
        let files = files.iter().map(|file| {
            let address = url::Url::from_file_path(file);
            address.map_err(|()| format!("{} has no address", file.display()))
        });
        let files: Vec<String> = files
            .map(|file| file.map(String::from))
            .collect::<Result<_, _>>()?;
        own_files(&files).map_err(|e| e.to_string())
    }

    /// The markup.
    pub fn html(&mut self, _: &mut Clipboard) -> Result<String, Unread> {
        let html = self.first(&[self.atoms.HTML])?;
        Ok(html.map(|html| markup(&html.value)).unwrap_or_default())
    }

    pub fn text(&mut self, _: &mut Clipboard) -> Result<String, Unread> {
        let Atoms {
            UTF8_STRING,
            PLAIN,
            PLAIN_UPPER,
            PLAIN_BARE,
            TEXT,
            STRING,
            ..
        } = self.atoms;
        let types = [UTF8_STRING, PLAIN, PLAIN_UPPER, PLAIN_BARE, TEXT, STRING];
        Ok(match self.first(&types)? {
            // This one is Latin-1.
            Some(text) if text.type_ == STRING => text.value.into_iter().map(char::from).collect(),
            Some(text) => String::from_utf8_lossy(&text.value).into_owned(),
            None => String::new(),
        })
    }

    pub fn picture(&mut self, _: &mut Clipboard) -> Result<Option<Picture>, Unread> {
        let Some(file) = self.first(&[self.atoms.PNG, self.atoms.JPEG])? else {
            return Ok(None);
        };
        picture::read(&file.value).map(Some).map_err(Unread::Unfit)
    }

    /// What is there as the first of `types` that is offered.
    fn first(&mut self, types: &[Atom]) -> Result<Option<GetPropertyReply>, Unread> {
        let offered = types.iter().find(|kind| self.offered.contains(kind));
        offered.map_or(Ok(None), |kind| self.convert(*kind))
    }

    /// Asks for what is there as `kind`, in a window of its own, so that an answer that comes too
    /// late is not taken for one to the next question. `None` where nothing is there as that.
    fn convert(&mut self, kind: Atom) -> Result<Option<GetPropertyReply>, Unread> {
        let window = self.connection.generate_id();
        let window = window.map_err(|e| Unread::Unfit(e.to_string()))?;
        let events = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        let only = WindowClass::INPUT_ONLY;
        self.connection
            .create_window(0, window, self.root, 0, 0, 1, 1, 0, only, 0, &events)
            .map_err(|e| Unread::Unfit(e.to_string()))?;
        let answer = self.answer(window, kind);
        let _ = self.connection.destroy_window(window);
        let _ = self.connection.flush();
        if matches!(answer, Err(Unread::Occupied)) {
            log::debug!(target: "clipboard", "the program that has the clipboard did not hand it over");
        }
        answer
    }

    fn answer(&mut self, window: Window, kind: Atom) -> Result<Option<GetPropertyReply>, Unread> {
        let Atoms {
            CLIPBOARD,
            SELKIES_COPY,
            ..
        } = self.atoms;
        self.connection
            .convert_selection(window, CLIPBOARD, kind, SELKIES_COPY, x11rb::CURRENT_TIME)
            .map_err(|e| Unread::Unfit(e.to_string()))?;
        let end = Instant::now() + ALL_PATIENCE;
        let refused = self.wait(end, |event| match event {
            Event::SelectionNotify(told) if told.requestor == window => {
                Some(told.property == x11rb::NONE)
            }
            _ => None,
        });
        if refused.ok_or(Unread::Occupied)? {
            return Ok(None);
        }
        let mut whole = self.take(window, 0)?;
        if whole.type_ != self.atoms.INCR {
            return Ok(Some(whole));
        }
        whole.value.clear();
        loop {
            let came = self.wait(end, |event| match event {
                Event::PropertyNotify(told) => {
                    let part = told.window == window
                        && told.atom == SELKIES_COPY
                        && told.state == Property::NEW_VALUE;
                    part.then_some(())
                }
                _ => None,
            });
            came.ok_or(Unread::Occupied)?;
            let part = self.take(window, whole.value.len())?;
            if part.value.is_empty() {
                let units = whole.value.len() / usize::from(whole.format / 8).max(1);
                whole.value_len = u32::try_from(units).unwrap_or(u32::MAX);
                return Ok(Some(whole));
            }
            (whole.type_, whole.format) = (part.type_, part.format);
            whole.value.extend_from_slice(&part.value);
        }
    }

    /// Takes what was put into the window, where it fits beside the `held` bytes; that it is gone from
    /// there asks for the next part.
    fn take(&self, window: Window, held: usize) -> Result<GetPropertyReply, Unread> {
        let large = || Unread::Unfit(format!("it is over {CLIPBOARD_MAX_BYTES} bytes"));
        let left = CLIPBOARD_MAX_BYTES.checked_sub(held).ok_or_else(large)?;
        let left = u32::try_from(left).unwrap_or(u32::MAX) / 4 + 1;
        let property = self.atoms.SELKIES_COPY;
        let asked = self
            .connection
            .get_property(true, window, property, x11rb::NONE, 0, left);
        let taken = asked.map_err(|e| Unread::Unfit(e.to_string()))?.reply();
        let taken = taken.map_err(|e| Unread::Unfit(e.to_string()))?;
        if taken.bytes_after > 0 {
            return Err(large());
        }
        Ok(taken)
    }

    /// Waits for the event `is` makes something of.
    fn wait<T>(&mut self, end: Instant, is: impl Fn(&Event) -> Option<T>) -> Option<T> {
        self.connection.flush().ok()?;
        let end = end.min(Instant::now() + PATIENCE);
        loop {
            if let Some(event) = self.event() {
                if let Some(found) = is(&event) {
                    return Some(found);
                }
            } else if Instant::now() < end {
                std::thread::sleep(PAUSE);
            } else {
                return None;
            }
        }
    }
}

/// Markup, which some programs hand over in UTF-16 with the mark of its byte order, and some with a
/// zero at its end.
pub fn markup(bytes: &[u8]) -> String {
    let text = if let Some(wide) = bytes.strip_prefix(&[0xff, 0xfe]) {
        let units = wide.as_chunks::<2>().0.iter();
        let units: Vec<u16> = units.map(|pair| u16::from_le_bytes(*pair)).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    text.trim_end_matches('\0').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_read_in_either_encoding() {
        assert_eq!(markup("<b>é</b>\0".as_bytes()), "<b>é</b>");
        let wide: Vec<u8> = "\u{feff}<b>é</b>"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(markup(&wide), "<b>é</b>");
    }
}
