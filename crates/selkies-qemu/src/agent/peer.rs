// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The guest agent's peer without its stream: what each side's messages lead to.
//!
//! Each side says what it can do, and the bridge asks the agent to say it whenever one starts;
//! only its answer opens the clipboard, and it starts the count of grabs over on both sides.
//! A copy goes by demand: the side with a new one grabs, and the other asks for it. The guest's is
//! asked for at once, as the session's clipboard wants it whole; the host's is kept for the guest
//! to ask, and nothing else can be asked for. One file goes at a time: its name and size, the
//! agent's word that it takes it, the bytes, and its word that it has them.
//!
//! Linux's agent is two programs, the first of which takes all there is and keeps in the guest's
//! memory what the second has not written yet: a large file for a slow disk would fill that. So
//! after so many bytes it is asked for a selection nobody uses, which the second program answers,
//! in its turn, with nothing, and no more is sent than two answers are out for. It takes such a
//! question only from a peer that has a clipboard, so the bridge says that it has one even where
//! none is carried; what the guest copies is then neither asked for nor taken.

use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::time::Duration;

use bytes::Bytes;

use super::protocol::{
    Capabilities, Copied, FileStatus, FromGuest, Kind, MAX_COPY, Mouse, Reader, Writer, kind,
};
use super::size::Screens;

/// The selection both sides mean by the clipboard, the others being X11's.
const CLIPBOARD: u8 = 0;
/// The selection nobody uses, asked for to hear how far the agent is with a file.
const SECONDARY: u8 = 2;
/// How often the agent is asked how far it is with a file, and how many answers may be out. What
/// is copied on the host waits behind as much of the file, so that is counted in time: what the
/// guest writes between two answers ([`Peer::answered_after`]), within these bounds. A guest takes
/// a file faster than its disk until its memory is full of it, so the most is what a slow disk
/// writes in a second or so.
const ANSWER_EVERY: Duration = Duration::from_millis(200);
const ASK_AFTER: RangeInclusive<u64> = 64 * 1024..=2 * 1024 * 1024;
const MOST_ASKED: u8 = 2;
/// Unwritten messages past which nothing more is read, as the guest is not reading either.
const CONGESTED: usize = 8;
/// The longest name of a file, in bytes, below what the file systems and the agents take.
const MAX_NAME: usize = 240;
/// The longest name for Windows, in its characters (UTF-16). Its agent has 259 for the whole path:
/// this leaves room for the folder of a user with the longest name an account can have, and for the
/// number the agent puts behind a name that is there already.
const MAX_WINDOWS_NAME: usize = 214;
/// The longest once the agent could not make a file of that name, its folder being deeper still.
const SHORT_WINDOWS_NAME: usize = 100;
/// The longest name with the folders it is in.
const MAX_PATH: usize = 2000;

/// The number a grab carries: how many came before it from either side.
///
/// A side discards a grab with another number than the next, except that the bridge's, where both
/// sides grabbed at once, wins with the number the guest's has.
#[derive(Debug, Default)]
pub struct GrabSerial {
    next: u32,
}

impl GrabSerial {
    /// Starts over, as each side does when the agent starts.
    pub fn restart(&mut self) {
        self.next = 0;
    }

    /// The number of the grab after the last.
    pub fn next(&self) -> u32 {
        self.next
    }

    /// The number for a grab of the bridge's.
    pub fn grab(&mut self) -> u32 {
        let serial = self.next;
        self.next = serial.wrapping_add(1);
        serial
    }

    /// Takes the guest's grab `serial`; `false` where the bridge's own overtook it.
    pub fn accept(&mut self, serial: u32) -> bool {
        if serial < self.next {
            return false;
        }
        self.next = serial.wrapping_add(1);
        true
    }
}

/// What came of the guest's messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The guest's clipboard has this, or nothing that is carried.
    Copied(Option<Copied>),
    /// The agent is further with the file under way.
    Further,
    /// The agent took the host's copy, which was behind the file.
    Offered,
    /// A program in the guest asked for the host's copy, and the answer is on its way.
    Given,
    /// The file under way ended: the guest has it, or does not for the reason given.
    File(Result<(), &'static str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    None,
    Host,
    Guest,
}

/// What the agent was asked for the unused selection behind, and answers in turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behind {
    /// Bytes of the file with this id.
    File(u32),
    /// The host's copy.
    Copy,
}

/// The file under way.
#[derive(Debug)]
struct File {
    id: u32,
    /// What the page called it, and its bytes in all.
    path: String,
    size: u64,
    /// The most characters its name has in the guest.
    longest: usize,
    /// Whether the agent takes its bytes.
    taken: bool,
    /// Bytes not passed on yet.
    left: u64,
    /// Whether a message with bytes went, which one without any needs too.
    begun: bool,
    /// Whether the agent says how far it is.
    says: bool,
    /// Bytes after which it is asked, those since it was, and the answers that are out.
    ask_after: u64,
    since: u64,
    out: u8,
}

/// One agent's peer, from the opening of its port to the closing.
#[derive(Debug)]
pub struct Peer {
    /// Whether the clipboard is carried at all.
    clipboard: bool,
    reader: Reader,
    writer: Writer,
    guest: Capabilities,
    /// How often the agent was asked what it can do and did not answer yet.
    unanswered: u32,
    serial: GrabSerial,
    owner: Owner,
    /// The host's copy, whether or not the guest could be told of it.
    host: Option<Copied>,
    /// The same as the guest was offered it. It is made once, as the guest may ask any number of
    /// times.
    offered: Option<Copied>,
    /// What the guest was asked for.
    asked: Option<Kind>,
    /// The answers that are out for the selection nobody uses.
    behind: VecDeque<Behind>,
    file: Option<File>,
    files: u32,
}

impl Peer {
    /// The peer of an agent whose port just opened.
    pub fn new(clipboard: bool) -> Self {
        let mut peer = Self {
            clipboard,
            reader: Reader::default(),
            writer: Writer::default(),
            guest: Capabilities::default(),
            unanswered: 0,
            serial: GrabSerial::default(),
            owner: Owner::None,
            host: None,
            offered: None,
            asked: None,
            behind: VecDeque::new(),
            file: None,
            files: 0,
        };
        peer.ask();
        peer
    }

    /// Whether the agent answered and nothing it said since undid that.
    fn ready(&self) -> bool {
        self.unanswered == 0
    }

    /// Whether the agent moves the pointer.
    pub fn takes_mouse(&self) -> bool {
        self.ready() && self.guest.has(Capabilities::MOUSE_STATE)
    }

    /// Whether the agent sets the guest's screens. Windows' is left out: its display driver has a
    /// program of its own that follows the page.
    pub fn sets_sizes(&self) -> bool {
        self.ready()
            && self.guest.has(Capabilities::SCREENS)
            && !self.guest.has(Capabilities::LINES_END_WITH_CRLF)
    }

    /// Has the agent set the guest's screens, a second one to the right of the first. One that is
    /// off is left out, and the agent switches it off.
    pub fn set_sizes(&mut self, screens: Screens) {
        const DEPTH: u32 = 32;
        let mut left = 0;
        let mut on = Vec::new();
        for (width, height) in screens.into_iter().filter(|screen| *screen != (0, 0)) {
            on.push([height, width, DEPTH, left, 0]);
            left += width;
        }
        let count = u32::try_from(on.len()).unwrap_or(0);
        let fields = [count, 0].into_iter().chain(on.into_iter().flatten());
        let fields: Vec<u8> = fields.flat_map(u32::to_le_bytes).collect();
        self.writer.push(kind::SCREENS, &fields, Bytes::new());
    }

    /// Whether a file can be started, or could once the one under way ended.
    pub fn takes_files(&self) -> bool {
        self.ready() && !self.guest.has(Capabilities::NO_FILES)
    }

    /// Whether the guest does not take what it is sent, so that nothing is to be read from it.
    pub fn congested(&self) -> bool {
        self.writer.len() >= CONGESTED
    }

    /// Appends up to about `size` bytes of the stream to the guest to `out`.
    pub fn write(&mut self, out: &mut Vec<u8>, size: usize) {
        self.writer.write(out, size);
    }

    /// Takes in what the guest wrote.
    ///
    /// # Errors
    ///
    /// Says why the stream makes no sense. The peer is of no use after.
    pub fn receive(&mut self, mut input: &[u8]) -> Result<Vec<Event>, &'static str> {
        let mut events = Vec::new();
        while let Some((kind, body)) = self.reader.next(&mut input, self.asked.is_some())? {
            if let Some(message) = FromGuest::parse(kind, body, self.guest) {
                self.take(message, &mut events);
            }
        }
        Ok(events)
    }

    fn take(&mut self, message: FromGuest, events: &mut Vec<Event>) {
        match message {
            FromGuest::Capabilities { asks, has } => {
                self.guest = has;
                if asks {
                    // An agent started, and knows nothing of what was before.
                    if self.file.take().is_some() {
                        events.push(Event::File(Err("the virtual machine's agent restarted")));
                    }
                    self.ask();
                } else if self.unanswered > 0 {
                    self.unanswered -= 1;
                    if self.ready() {
                        self.begin();
                    }
                }
            }
            _ if !self.ready() => {}
            FromGuest::File { id, status } => self.file_status(id, status, events),
            FromGuest::Copy {
                selection: SECONDARY,
                ..
            } => {
                let file = self.file.as_mut().filter(|file| file.out > 0);
                match (self.behind.pop_front(), file) {
                    (Some(Behind::Copy), _) if self.behind.contains(&Behind::Copy) => {}
                    (Some(Behind::Copy), _) => events.push(Event::Offered),
                    (Some(Behind::File(id)), Some(file)) if id == file.id => {
                        file.out -= 1;
                        events.push(Event::Further);
                    }
                    _ => {}
                }
            }
            _ if !self.clipboard => {}
            FromGuest::Grab {
                selection: CLIPBOARD,
                serial,
                kind,
            } => {
                if serial.is_some_and(|serial| !self.serial.accept(serial)) {
                    return;
                }
                self.owner = Owner::Guest;
                self.asked = kind;
                match kind {
                    Some(kind) => {
                        self.about(CLIPBOARD, kind::REQUEST, Some(kind as u32), Bytes::new());
                    }
                    None => events.push(Event::Copied(None)),
                }
            }
            FromGuest::Release {
                selection: CLIPBOARD,
            } if self.owner == Owner::Guest => {
                self.owner = Owner::None;
                self.asked = None;
                events.push(Event::Copied(None));
            }
            FromGuest::Copy {
                selection: CLIPBOARD,
                kind,
                mut data,
            } => {
                let Some(asked) = self.asked else {
                    return;
                };
                if kind != asked as u32 {
                    // The answer to a question before the last one, or nothing, which may be that
                    // as well: the one asked for last can still come.
                    if kind == 0 {
                        events.push(Event::Copied(None));
                    }
                    return;
                }
                self.asked = None;
                // Some agents count the terminator in.
                if asked == Kind::Text && data.ends_with(&[0]) {
                    data.truncate(data.len() - 1);
                }
                let copied =
                    (!data.is_empty() && asked.fits(&data)).then_some(Copied { kind: asked, data });
                events.push(Event::Copied(copied));
            }
            // A program in the guest waits for the answer, so there is always one.
            FromGuest::Request { selection, kind } => {
                let copied = self.offered.as_ref().filter(|copied| {
                    selection == CLIPBOARD
                        && self.owner == Owner::Host
                        && copied.kind as u32 == kind
                });
                if copied.is_some() {
                    events.push(Event::Given);
                }
                let (kind, data) =
                    copied.map_or((0, Bytes::new()), |copied| (kind, copied.data.clone()));
                self.about(selection, kind::CLIPBOARD, Some(kind), data);
            }
            FromGuest::Grab { .. } | FromGuest::Release { .. } | FromGuest::Copy { .. } => {}
        }
    }

    /// Says what the bridge can do and asks the agent the same.
    fn ask(&mut self) {
        let mut can = Capabilities::MOUSE_STATE
            .and(Capabilities::REPLY)
            .and(Capabilities::FILE_ERRORS)
            .and(Capabilities::CLIPBOARD_BY_DEMAND)
            .and(Capabilities::SELECTION);
        if self.clipboard {
            can = can
                .and(Capabilities::GRAB_SERIAL)
                .and(Capabilities::NO_RELEASE_ON_REGRAB);
        }
        self.unanswered = self.unanswered.saturating_add(1);
        self.owner = Owner::None;
        self.asked = None;
        self.behind.clear();
        let fields = [1_u32.to_le_bytes(), can.0.to_le_bytes()].concat();
        self.writer.push(kind::CAPABILITIES, &fields, Bytes::new());
    }

    /// Starts over with an agent that answered.
    fn begin(&mut self) {
        self.serial.restart();
        if self.clipboard && self.guest.has(Capabilities::MAX_CLIPBOARD) {
            let most = u32::try_from(MAX_COPY).unwrap_or(0).to_le_bytes();
            self.writer.push(kind::MAX_CLIPBOARD, &most, Bytes::new());
        }
        self.grab();
    }

    /// Sends a clipboard message about `selection`, with a number where it has one.
    fn about(&mut self, selection: u8, kind: u32, number: Option<u32>, data: Bytes) {
        let mut fields = Vec::with_capacity(8);
        if self.guest.has(Capabilities::SELECTION) {
            fields.extend_from_slice(&[selection, 0, 0, 0]);
        }
        fields.extend(number.into_iter().flat_map(u32::to_le_bytes));
        self.writer.push(kind, &fields, data);
    }

    /// Offers the guest the host's copy, where there is one.
    fn grab(&mut self) {
        let Some(host) = self.host.as_ref() else {
            return;
        };
        let kind = host.kind as u32;
        self.offered = Some(Copied {
            kind: host.kind,
            data: line_ends(host, self.guest),
        });
        self.owner = Owner::Host;
        self.asked = None;
        let serial = self
            .guest
            .has(Capabilities::GRAB_SERIAL)
            .then(|| self.serial.grab());
        let kind = Bytes::copy_from_slice(&kind.to_le_bytes());
        self.about(CLIPBOARD, kind::GRAB, serial, kind);
    }

    /// The host's clipboard has `copied` from the guest now: what an agent that starts anew, as
    /// after a reset, is offered.
    pub fn copied_here(&mut self, copied: Option<Copied>) {
        self.host = copied;
    }

    /// The host's clipboard now has `copied`, or nothing that is carried. Whether the agent says
    /// when it has heard of that ([`Event::Offered`]), as it does behind a file.
    pub fn copied(&mut self, copied: Option<Copied>) -> bool {
        self.host = copied.filter(|copied| copied.data.len() <= MAX_COPY);
        self.offered = None;
        if !(self.ready() && self.clipboard) {
            return false;
        }
        if self.host.is_some() {
            self.grab();
        } else if self.owner == Owner::Host {
            self.owner = Owner::None;
            self.about(CLIPBOARD, kind::RELEASE, None, Bytes::new());
        } else {
            return false;
        }
        let behind = self
            .file
            .as_ref()
            .is_some_and(|file| file.says && file.begun);
        if behind {
            self.ask_behind(Behind::Copy);
        }
        behind
    }

    /// Asks for the selection nobody uses, to hear when the agent has come to here.
    fn ask_behind(&mut self, what: Behind) {
        self.behind.push_back(what);
        self.about(
            SECONDARY,
            kind::REQUEST,
            Some(Kind::Text as u32),
            Bytes::new(),
        );
    }

    /// Moves the guest's pointer.
    pub fn point(&mut self, mouse: Mouse) {
        if !self.takes_mouse() {
            return;
        }
        let mut fields = [mouse.x, mouse.y, mouse.buttons]
            .map(u32::to_le_bytes)
            .concat();
        fields.push(mouse.display);
        self.writer.push(kind::MOUSE_STATE, &fields, Bytes::new());
    }

    /// Offers the guest a file of `size` bytes, which the page called `path`.
    ///
    /// # Errors
    ///
    /// Says why none can be started now.
    pub fn start_file(&mut self, path: &str, size: u64) -> Result<(), &'static str> {
        if self.file.is_some() || !self.takes_files() {
            return Err("the virtual machine's agent takes no files");
        }
        let longest = if self.guest.has(Capabilities::LINES_END_WITH_CRLF) {
            MAX_WINDOWS_NAME
        } else {
            MAX_NAME
        };
        self.offer_file(path.to_owned(), size, longest);
        Ok(())
    }

    /// Offers the file under a name of `longest` characters at most.
    fn offer_file(&mut self, path: String, size: u64, longest: usize) {
        // Only an agent of a system with such names makes folders of a name.
        let folders = self.guest.has(Capabilities::LINES_END_WITH_LF);
        let name = file_name(&path, folders, longest);
        self.files = self.files.wrapping_add(1);
        self.file = Some(File {
            id: self.files,
            path,
            size,
            longest,
            taken: false,
            left: size,
            begun: false,
            says: self.guest.has(Capabilities::SELECTION),
            ask_after: *ASK_AFTER.start(),
            since: 0,
            out: 0,
        });
        let about = format!("[vdagent-file-xfer]\nname={name}\nsize={size}\n\0");
        self.writer
            .push(kind::FILE_START, &self.files.to_le_bytes(), about.into());
    }

    /// How many bytes of the file are to be passed on, where the agent takes them now and what was
    /// for it before went. A file without any wants one empty piece.
    pub fn wants(&self) -> Option<u64> {
        let file = self.file.as_ref().filter(|file| file.taken)?;
        // Nothing more goes before a copy's content, which the guest asks for once it has heard.
        if file.out >= MOST_ASKED || self.behind.contains(&Behind::Copy) {
            return None;
        }
        (self.writer.is_empty() && (file.left > 0 || !file.begun)).then_some(file.left)
    }

    /// Passes on the next bytes of the file, no more than [`Self::wants`] says.
    pub fn file_data(&mut self, data: Bytes) {
        let Some(file) = self.file.as_mut().filter(|file| file.taken) else {
            return;
        };
        let size = data.len() as u64;
        debug_assert!(size <= file.left);
        file.left = file.left.saturating_sub(size);
        file.begun = true;
        let fields = [&file.id.to_le_bytes()[..], &size.to_le_bytes()].concat();
        file.since += size;
        let ask = file.says && file.since >= file.ask_after;
        if ask {
            file.since = 0;
            file.out += 1;
        }
        let id = file.id;
        self.writer.push(kind::FILE_DATA, &fields, data);
        if ask {
            self.ask_behind(Behind::File(id));
        }
    }

    /// Fits how much of the file goes before the next question to the time the last answer `took`.
    pub fn answered_after(&mut self, took: Duration) {
        let Some(file) = self.file.as_mut().filter(|file| file.begun) else {
            return;
        };
        let due = ANSWER_EVERY.as_secs_f64() / took.as_secs_f64().max(0.001);
        let fits = (file.ask_after as f64 * due.clamp(0.1, 2.0)) as u64;
        file.ask_after = fits.clamp(*ASK_AFTER.start(), *ASK_AFTER.end());
    }

    /// Goes on with the file without the agent's word on how far it is; whether that was what it
    /// waited for.
    pub fn go_on(&mut self) -> bool {
        let Some(file) = self.file.as_mut().filter(|file| file.out >= MOST_ASKED) else {
            return false;
        };
        (file.says, file.out) = (false, 0);
        self.behind.clear();
        true
    }

    /// Gives up the file under way.
    pub fn cancel_file(&mut self) {
        const CANCELLED: u32 = 1;
        if let Some(file) = self.file.take() {
            let fields = [file.id.to_le_bytes(), CANCELLED.to_le_bytes()].concat();
            self.writer.push(kind::FILE_STATUS, &fields, Bytes::new());
        }
    }

    fn file_status(&mut self, id: u32, status: FileStatus, events: &mut Vec<Event>) {
        let Some(file) = self.file.as_mut().filter(|file| file.id == id) else {
            return;
        };
        let ended = match status {
            FileStatus::Send => {
                // Said again it is no step, or a guest could keep a file waiting for ever.
                if !std::mem::replace(&mut file.taken, true) {
                    events.push(Event::Further);
                }
                return;
            }
            // Windows' agent says no more than this of a path too long for it.
            FileStatus::Failed
                if !file.taken
                    && file.longest == MAX_WINDOWS_NAME
                    && file_name(&file.path, false, MAX_WINDOWS_NAME)
                        != file_name(&file.path, false, SHORT_WINDOWS_NAME) =>
            {
                let (path, size) = (std::mem::take(&mut file.path), file.size);
                self.offer_file(path, size, SHORT_WINDOWS_NAME);
                return;
            }
            FileStatus::Failed => Err("the virtual machine could not write the file"),
            FileStatus::Done if file.begun && file.left == 0 => Ok(()),
            FileStatus::Done => Err("the virtual machine ended the transfer early"),
            FileStatus::Refused(reason) => Err(reason),
        };
        self.file = None;
        events.push(Event::File(ended));
    }
}

/// The copy's bytes, a text's lines ending as the guest's programs end them.
fn line_ends(copied: &Copied, guest: Capabilities) -> Bytes {
    let text = match copied.kind {
        Kind::Text => std::str::from_utf8(&copied.data).ok(),
        _ => None,
    };
    match text {
        Some(text) if guest.has(Capabilities::LINES_END_WITH_LF) && text.contains("\r\n") => {
            text.replace("\r\n", "\n").into()
        }
        Some(text) if guest.has(Capabilities::LINES_END_WITH_CRLF) && text.contains('\n') => {
            text.replace("\r\n", "\n").replace('\n', "\r\n").into()
        }
        _ => copied.data.clone(),
    }
}

/// The name a guest gets for a file the page called `path`: with the folders it is in where
/// `folders`, each part a name on any system that the agent's own format can hold, of `longest`
/// characters at most as Windows counts them.
pub fn file_name(path: &str, folders: bool, longest: usize) -> String {
    let parts: Vec<String> = path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| clean(part, longest))
        .collect();
    let whole = parts.join("/");
    match parts.last() {
        Some(_) if folders && whole.len() <= MAX_PATH => whole,
        Some(leaf) => leaf.clone(),
        None => clean("", longest),
    }
}

/// `part` as the name of a file: no separator, control or direction character, or one Windows
/// refuses, no dot or space at an end that hides it, no device of Windows, and not too long, its extension kept where it is cut.
fn clean(part: &str, longest: usize) -> String {
    let harmless = |c: char| match c {
        '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
        '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '_',
        c if c.is_control() => '_',
        c => c,
    };
    let name: String = part.chars().map(harmless).collect();
    let name = name.trim_start().trim_end_matches([' ', '.']);
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= 32 => name.split_at(dot),
        _ => (name, ""),
    };
    // One is left for the guard below.
    let mut bytes = MAX_NAME - 1 - extension.len();
    let mut units = longest.saturating_sub(1 + extension.encode_utf16().count());
    let kept = stem.chars().take_while(|c| {
        let left = (
            bytes.checked_sub(c.len_utf8()),
            units.checked_sub(c.len_utf16()),
        );
        let (Some(bytes_left), Some(units_left)) = left else {
            return false;
        };
        (bytes, units) = (bytes_left, units_left);
        true
    });
    let end: usize = kept.map(char::len_utf8).sum();
    // What is cut ends in no space, as Windows would drop it.
    let stem = match extension {
        "" => stem[..end].trim_end_matches([' ', '.']),
        _ => &stem[..end],
    };
    let device = {
        let first = name.split('.').next().unwrap_or("").trim_end();
        let numbered = |prefix: &str| {
            first.len() == 4
                && first.is_char_boundary(3)
                && first[..3].eq_ignore_ascii_case(prefix)
                && first.ends_with(|c: char| c.is_ascii_digit())
        };
        ["con", "prn", "aux", "nul"]
            .iter()
            .any(|name| first.eq_ignore_ascii_case(name))
            || numbered("com")
            || numbered("lpt")
    };
    let nothing = stem.is_empty() && extension.is_empty();
    let guard = if device || nothing { "_" } else { "" };
    format!("{guard}{stem}{extension}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: Capabilities = Capabilities::MOUSE_STATE
        .and(Capabilities::SELECTION)
        .and(Capabilities::GRAB_SERIAL)
        .and(Capabilities::MAX_CLIPBOARD)
        .and(Capabilities::LINES_END_WITH_LF);
    const WINDOWS: Capabilities = Capabilities::MOUSE_STATE.and(Capabilities::LINES_END_WITH_CRLF);

    /// The guest's side: writes messages as an agent does, and reads the bridge's.
    fn say(peer: &mut Peer, kind: u32, fields: &[u32], data: &[u8]) -> Vec<Event> {
        let fields: Vec<u8> = fields
            .iter()
            .flat_map(|field| field.to_le_bytes())
            .collect();
        let mut writer = Writer::default();
        writer.push(kind, &fields, Bytes::copy_from_slice(data));
        let mut stream = Vec::new();
        writer.write(&mut stream, usize::MAX);
        peer.receive(&stream).unwrap()
    }

    fn heard(peer: &mut Peer) -> Vec<(u32, Vec<u8>)> {
        let mut stream = Vec::new();
        peer.write(&mut stream, usize::MAX);
        let (mut reader, mut input) = (Reader::default(), stream.as_slice());
        let mut got = Vec::new();
        while let Some((kind, body)) = reader.next(&mut input, true).unwrap() {
            got.push((kind, body.to_vec()));
        }
        got
    }

    fn with(guest: Capabilities) -> Peer {
        let mut peer = Peer::new(true);
        say(&mut peer, kind::CAPABILITIES, &[0, guest.0], b"");
        heard(&mut peer);
        peer
    }

    fn text(text: &'static str) -> Copied {
        Copied {
            kind: Kind::Text,
            data: text.into(),
        }
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    #[test]
    fn a_picture_copied_in_the_guest_is_asked_for_and_arrives() {
        let mut peer = with(LINUX);
        assert_eq!(say(&mut peer, kind::GRAB, &[0, 0, 5, 3, 2], b""), []);
        assert_eq!(
            heard(&mut peer),
            [(kind::REQUEST, vec![0, 0, 0, 0, 2, 0, 0, 0])]
        );
        let picture = Copied {
            kind: Kind::Png,
            data: PNG.into(),
        };
        assert_eq!(
            say(&mut peer, kind::CLIPBOARD, &[0, 2], PNG),
            [Event::Copied(Some(picture))]
        );
        // Only the one that was asked for, and once.
        assert_eq!(say(&mut peer, kind::CLIPBOARD, &[0, 2], PNG), []);
    }

    #[test]
    fn what_is_not_as_it_says_is_not_taken() {
        let mut peer = with(LINUX);
        for (serial, kind, data) in [(0, 2, &b"<svg>"[..]), (1, 1, b"\xff\xfe"), (2, 1, b"")] {
            say(&mut peer, kind::GRAB, &[0, serial, kind], b"");
            assert_eq!(
                say(&mut peer, kind::CLIPBOARD, &[0, kind], data),
                [Event::Copied(None)]
            );
        }
        // One larger than is carried arrives as nothing, and what is asked for next is read.
        say(&mut peer, kind::GRAB, &[0, 3, 2], b"");
        let large = [PNG, &vec![0; MAX_COPY]].concat();
        assert_eq!(
            say(&mut peer, kind::CLIPBOARD, &[0, 2], &large),
            [Event::Copied(None)]
        );
        // Another kind than the one asked for.
        say(&mut peer, kind::GRAB, &[0, 4, 1], b"");
        assert_eq!(say(&mut peer, kind::CLIPBOARD, &[0, 2], PNG), []);
    }

    #[test]
    fn the_guest_gets_what_was_offered_and_nothing_else() {
        let mut peer = with(LINUX);
        let nothing = |selection| [(kind::CLIPBOARD, vec![selection, 0, 0, 0, 0, 0, 0, 0])];
        say(&mut peer, kind::REQUEST, &[0, 1], b"");
        assert_eq!(heard(&mut peer), nothing(0));

        peer.copied(Some(text("a\r\nb")));
        assert_eq!(
            heard(&mut peer),
            [(kind::GRAB, vec![0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0])]
        );
        say(&mut peer, kind::REQUEST, &[0, 2], b"");
        assert_eq!(heard(&mut peer), nothing(0));
        say(&mut peer, kind::REQUEST, &[1, 1], b"");
        assert_eq!(heard(&mut peer), nothing(1));
        say(&mut peer, kind::REQUEST, &[0, 1], b"");
        assert_eq!(
            heard(&mut peer),
            [(kind::CLIPBOARD, b"\0\0\0\0\x01\0\0\0a\nb".to_vec())]
        );

        // Once the guest copied something itself, or the host cleared it, it is not there.
        say(&mut peer, kind::GRAB, &[0, 1, 1], b"");
        heard(&mut peer);
        say(&mut peer, kind::REQUEST, &[0, 1], b"");
        assert_eq!(heard(&mut peer), nothing(0));
        peer.copied(Some(text("c")));
        peer.copied(None);
        heard(&mut peer);
        say(&mut peer, kind::REQUEST, &[0, 1], b"");
        assert_eq!(heard(&mut peer), nothing(0));
    }

    #[test]
    fn an_agent_without_selections_and_serials_is_spoken_to_without() {
        let mut peer = with(WINDOWS);
        peer.copied(Some(text("a\nb\r\n")));
        assert_eq!(heard(&mut peer), [(kind::GRAB, vec![1, 0, 0, 0])]);
        say(&mut peer, kind::REQUEST, &[1], b"");
        assert_eq!(
            heard(&mut peer),
            [(kind::CLIPBOARD, b"\x01\0\0\0a\r\nb\r\n".to_vec())]
        );
        say(&mut peer, kind::GRAB, &[1], b"");
        assert_eq!(heard(&mut peer), [(kind::REQUEST, vec![1, 0, 0, 0])]);
        assert_eq!(
            say(&mut peer, kind::CLIPBOARD, &[1], b"x\0"),
            [Event::Copied(Some(text("x")))]
        );
        assert_eq!(
            say(&mut peer, kind::RELEASE, &[], b""),
            [Event::Copied(None)]
        );
    }

    #[test]
    fn a_clipboard_that_is_off_is_not_offered_nor_answered() {
        let mut peer = Peer::new(false);
        let hello = heard(&mut peer);
        let can = Capabilities(u32::from_le_bytes(hello[0].1[4..].try_into().unwrap()));
        // Without these the agent would not say how far it is with a file.
        assert!(can.has(Capabilities::CLIPBOARD_BY_DEMAND) && can.has(Capabilities::SELECTION));
        say(&mut peer, kind::CAPABILITIES, &[0, LINUX.0], b"");
        peer.copied(Some(text("secret")));
        say(&mut peer, kind::REQUEST, &[0, 1], b"");
        assert_eq!(say(&mut peer, kind::GRAB, &[0, 0, 1], b""), []);
        assert_eq!(say(&mut peer, kind::CLIPBOARD, &[0, 1], b"unasked"), []);
        assert_eq!(heard(&mut peer), []);
    }

    #[test]
    fn a_copy_arrives_though_the_guest_still_answers_for_the_one_before() {
        for before in [&[0, 2][..], &[0, 0]] {
            let mut peer = with(LINUX);
            say(&mut peer, kind::GRAB, &[0, 0, 2], b"");
            say(&mut peer, kind::GRAB, &[0, 1, 1], b"");
            let data = if before[1] == 0 { &b""[..] } else { PNG };
            say(&mut peer, kind::CLIPBOARD, before, data);
            assert_eq!(
                say(&mut peer, kind::CLIPBOARD, &[0, 1], b"x"),
                [Event::Copied(Some(text("x")))]
            );
        }
        // A guest without an answer has nothing to paste on the host, nor what was there before.
        let mut peer = with(LINUX);
        say(&mut peer, kind::GRAB, &[0, 0, 1], b"");
        assert_eq!(
            say(&mut peer, kind::CLIPBOARD, &[0, 0], b""),
            [Event::Copied(None)]
        );
    }

    #[test]
    fn an_agent_that_restarts_is_offered_the_copy_again() {
        let mut peer = with(LINUX);
        peer.copied(Some(text("kept")));
        peer.start_file("a", 10).unwrap();
        heard(&mut peer);
        assert_eq!(
            say(&mut peer, kind::CAPABILITIES, &[1, LINUX.0], b""),
            [Event::File(Err("the virtual machine's agent restarted"))]
        );
        assert!(!peer.takes_mouse() && !peer.takes_files());
        // What it says before its answer is of no account.
        assert_eq!(say(&mut peer, kind::GRAB, &[0, 0, 1], b""), []);
        assert_eq!(heard(&mut peer).len(), 1);
        say(&mut peer, kind::CAPABILITIES, &[0, LINUX.0], b"");
        assert_eq!(
            heard(&mut peer)[1],
            (kind::GRAB, vec![0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0])
        );
        assert!(peer.takes_mouse());
    }

    #[test]
    fn a_grab_the_bridges_own_overtook_is_discarded() {
        let mut peer = with(LINUX);
        peer.copied(Some(text("host")));
        heard(&mut peer);
        say(&mut peer, kind::GRAB, &[0, 0, 1], b"");
        assert_eq!(heard(&mut peer), []);
        say(&mut peer, kind::GRAB, &[0, 1, 1], b"");
        assert_eq!(heard(&mut peer).len(), 1);
        // Files in the guest's clipboard are not carried, and the host is told of that.
        assert_eq!(
            say(&mut peer, kind::GRAB, &[0, 2, 6], b""),
            [Event::Copied(None)]
        );
    }

    #[test]
    fn a_file_goes_once_the_agent_takes_it_and_ends_with_its_word() {
        let mut peer = with(LINUX);
        peer.start_file("dir/a.txt", 5).unwrap();
        assert!(peer.start_file("b", 1).is_err());
        assert_eq!(
            heard(&mut peer),
            [(
                kind::FILE_START,
                b"\x01\0\0\0[vdagent-file-xfer]\nname=dir/a.txt\nsize=5\n\0".to_vec()
            )]
        );
        assert_eq!(peer.wants(), None);
        say(&mut peer, kind::FILE_STATUS, &[7, 0], b"");
        assert_eq!(peer.wants(), None);
        let further = say(&mut peer, kind::FILE_STATUS, &[1, 0], b"");
        assert_eq!(further, [Event::Further]);
        assert_eq!(say(&mut peer, kind::FILE_STATUS, &[1, 0], b""), []);
        assert_eq!(peer.wants(), Some(5));
        peer.file_data(Bytes::from_static(b"hello"));
        assert_eq!(
            heard(&mut peer),
            [(
                kind::FILE_DATA,
                b"\x01\0\0\0\x05\0\0\0\0\0\0\0hello".to_vec()
            )]
        );
        assert_eq!(peer.wants(), None);
        assert_eq!(
            say(&mut peer, kind::FILE_STATUS, &[1, 3], b""),
            [Event::File(Ok(()))]
        );
        assert_eq!(say(&mut peer, kind::FILE_STATUS, &[1, 3], b""), []);

        // One without a byte takes an empty piece, and an early end is none.
        peer.start_file("empty", 0).unwrap();
        say(&mut peer, kind::FILE_STATUS, &[2, 0], b"");
        heard(&mut peer);
        assert_eq!(peer.wants(), Some(0));
        assert!(matches!(
            say(&mut peer, kind::FILE_STATUS, &[2, 3], b"")[..],
            [Event::File(Err(_))]
        ));
        assert_eq!(peer.wants(), None);
    }

    #[test]
    fn a_large_file_goes_no_further_than_the_agent_is() {
        const PIECE: usize = 1 << 16;
        let pass = |peer: &mut Peer| {
            let mut passed = 0;
            while passed < 1000 && peer.wants().is_some() {
                peer.file_data(vec![0; PIECE].into());
                peer.write(&mut Vec::new(), usize::MAX);
                passed += 1;
            }
            passed
        };
        let start = |clipboard, guest: Capabilities| {
            let mut peer = Peer::new(clipboard);
            say(&mut peer, kind::CAPABILITIES, &[0, guest.0], b"");
            peer.start_file("large", 1 << 40).unwrap();
            say(&mut peer, kind::FILE_STATUS, &[1, 0], b"");
            peer.write(&mut Vec::new(), usize::MAX);
            peer
        };
        let mut peer = start(true, LINUX);
        assert_eq!(pass(&mut peer), 2);
        // The answer to a paste is another's.
        say(&mut peer, kind::CLIPBOARD, &[0, 0], b"");
        assert_eq!(pass(&mut peer), 0);
        // A guest that is quick has more before the next question, but never much.
        for pieces in [2, 4, 8, 16, 32, 32] {
            say(&mut peer, kind::CLIPBOARD, &[2, 0], b"");
            peer.answered_after(Duration::from_millis(5));
            assert_eq!(pass(&mut peer), pieces);
        }
        // Once its disk is what it waits for, what is before a copy is a matter of time.
        for (took, pieces) in [(2000, 4), (100, 7), (200, 7), (60_000, 1)] {
            say(&mut peer, kind::CLIPBOARD, &[2, 0], b"");
            peer.answered_after(Duration::from_millis(took));
            assert_eq!(pass(&mut peer), pieces, "after {took} ms");
        }
        // One that never answers does not end it.
        assert!(peer.go_on() && !peer.go_on());
        assert_eq!(pass(&mut peer), 1000);
        // An agent that is one program takes no more than it writes.
        assert_eq!(pass(&mut start(true, WINDOWS)), 1000);
        // Nor is a clipboard that is off a reason to fill a guest's memory.
        assert_eq!(pass(&mut start(false, LINUX)), 2);

        // A copy behind it is heard of in its turn, and only there.
        let mut peer = start(true, LINUX);
        assert!(!peer.copied(Some(text("before any of it"))));
        peer.write(&mut Vec::new(), usize::MAX);
        assert_eq!(pass(&mut peer), 2);
        assert!(peer.copied(Some(text("behind"))));
        assert!(peer.copied(Some(text("and one at once"))));
        for expected in [Some(Event::Further), Some(Event::Further), None] {
            assert_eq!(
                say(&mut peer, kind::CLIPBOARD, &[2, 0], b""),
                Vec::from_iter(expected)
            );
            assert_eq!(pass(&mut peer), 0, "before its content");
        }
        assert_eq!(
            say(&mut peer, kind::CLIPBOARD, &[2, 0], b""),
            [Event::Offered]
        );
        assert_eq!(say(&mut peer, kind::CLIPBOARD, &[2, 0], b""), []);
        let asked = say(&mut peer, kind::REQUEST, &[0, Kind::Text as u32], b"");
        assert_eq!(asked, [Event::Given]);
        peer.write(&mut Vec::new(), usize::MAX);
        assert_ne!(pass(&mut peer), 0, "the file goes on after it");
    }

    #[test]
    fn names_are_harmless_on_any_system() {
        let leaf = |path: &str| file_name(path, false, MAX_NAME);
        assert_eq!(leaf("사진 😀.png"), "사진 😀.png");
        assert_eq!(leaf("folder/../../etc/passwd"), "passwd");
        assert_eq!(file_name("a/../..//b.txt", true, MAX_NAME), "a/_/_/b.txt");
        assert_eq!(leaf("a\nsize=1\r\0.txt"), "a_size=1__.txt");
        assert_eq!(leaf(r"..\..\x:y*?.exe"), ".._.._x_y__.exe");
        assert_eq!(leaf("invoice\u{202e}fdp.exe"), "invoice_fdp.exe");
        for (name, clean) in [("..", "_"), ("", "_"), ("  ", "_"), (" a. . ", "a")] {
            assert_eq!(leaf(name), clean);
        }
        for (name, clean) in [("NUL", "_NUL"), ("com1.txt", "_com1.txt"), ("com", "com")] {
            assert_eq!(leaf(name), clean);
        }
        let long = leaf(&format!("{}.tar", "한".repeat(200)));
        assert!(long.len() <= MAX_NAME && long.ends_with("한.tar"), "{long}");
        assert!(file_name(&"d/".repeat(2000), true, MAX_NAME).len() <= MAX_PATH);
        assert_eq!(leaf(&format!("{}{}", ".".repeat(300), "a".repeat(40))), "_");
    }

    #[test]
    fn a_name_too_long_for_windows_is_cut_before_its_extension() {
        let units = |name: &str| name.encode_utf16().count();
        for longest in [MAX_WINDOWS_NAME, SHORT_WINDOWS_NAME] {
            let cut = |stem: &str| file_name(&format!("{stem}.docx"), false, longest);
            assert_eq!(units(&cut(&"a".repeat(236))), longest - 1);
            assert!(cut(&"a".repeat(236)).ends_with("a.docx"));
            // The agent holds the name in 260 bytes, whatever its characters.
            assert!(cut(&"한".repeat(250)).len() <= MAX_NAME);
            // A character of two units is not halved.
            assert_eq!(
                units(&cut(&"😀".repeat(48))),
                48.min(longest / 2 - 3) * 2 + 5
            );
        }
        let fits = format!("{}.txt", "ü".repeat(100));
        assert_eq!(file_name(&fits, false, MAX_WINDOWS_NAME), fits);
        let blank = format!("{} b", "a".repeat(MAX_WINDOWS_NAME - 2));
        assert_eq!(
            file_name(&blank, false, MAX_WINDOWS_NAME),
            "a".repeat(MAX_WINDOWS_NAME - 2)
        );
    }

    #[test]
    fn a_name_windows_refuses_is_offered_shorter_once() {
        const FAILED: u32 = 2;
        let mut peer = with(WINDOWS);
        let offered = |peer: &mut Peer| {
            let heard = heard(peer);
            let [(kind::FILE_START, start)] = &heard[..] else {
                panic!("{heard:?}");
            };
            let start = String::from_utf8(start[4..].to_vec()).unwrap();
            let name = start.lines().find_map(|line| line.strip_prefix("name="));
            name.unwrap().to_owned()
        };
        let long = format!("dir/{}.txt", "n".repeat(300));
        peer.start_file(&long, 5).unwrap();
        assert_eq!(offered(&mut peer).len(), MAX_WINDOWS_NAME - 1);
        assert_eq!(say(&mut peer, kind::FILE_STATUS, &[1, FAILED], b""), []);
        let short = offered(&mut peer);
        assert!(short.len() == SHORT_WINDOWS_NAME - 1 && short.ends_with("n.txt"));
        // What the agent still says of the first is nothing to the second.
        assert_eq!(say(&mut peer, kind::FILE_STATUS, &[1, FAILED], b""), []);
        say(&mut peer, kind::FILE_STATUS, &[2, 0], b"");
        assert_eq!(peer.wants(), Some(5));
        let failed = [Event::File(Err(
            "the virtual machine could not write the file",
        ))];
        assert_eq!(say(&mut peer, kind::FILE_STATUS, &[2, FAILED], b""), failed);

        // Not where a shorter name is the same, the length is not why, or the guest is another.
        let ends = |guest, name: &str, status, with_failed: bool| {
            let mut peer = with(guest);
            peer.start_file(name, 5).unwrap();
            let events = say(&mut peer, kind::FILE_STATUS, &[1, status], b"");
            assert_eq!(events == failed, with_failed);
            assert!(matches!(events[..], [Event::File(Err(_))]));
        };
        ends(WINDOWS, "short.txt", FAILED, true);
        ends(WINDOWS, &long, 4, false);
        ends(LINUX, &long, FAILED, true);
    }

    #[test]
    fn the_agent_of_linux_sets_the_screens_that_are_on() {
        let linux = LINUX.and(Capabilities::SCREENS);
        let mut peer = with(linux);
        assert!(peer.sets_sizes());
        assert!(
            !with(LINUX).sets_sizes() && !with(WINDOWS.and(Capabilities::SCREENS)).sets_sizes()
        );

        let mut hears = |screens| {
            peer.set_sizes(screens);
            let (kind, body) = heard(&mut peer).remove(0);
            let (fields, _) = body.as_chunks();
            let fields: Vec<_> = fields
                .iter()
                .map(|field| u32::from_le_bytes(*field))
                .collect();
            (kind, fields)
        };
        let one = vec![1, 0, 900, 1500, 32, 0, 0];
        assert_eq!(hears([(1500, 900), (0, 0)]), (kind::SCREENS, one));
        let both = vec![2, 0, 900, 1500, 32, 0, 0, 600, 800, 32, 1500, 0];
        assert_eq!(hears([(1500, 900), (800, 600)]), (kind::SCREENS, both));
    }

    /// A guest that writes anything at all: messages of the types an agent has, with damage.
    #[test]
    fn no_stream_of_a_guest_panics_or_has_much_kept_for_it() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state >> 33).unwrap() % below
        };
        const NUMBERS: [u32; 9] = [
            0,
            1,
            2,
            3,
            5,
            0x7fff_ffff,
            0x8000_0000,
            u32::MAX,
            0x0001_0100,
        ];
        for round in 0..3000 {
            let guest = [LINUX, WINDOWS, Capabilities(u32::MAX), Capabilities(0)][round % 4];
            let mut peer = with(guest);
            peer.copied(Some(text("the host's\r\n")));
            let _ = peer.start_file("dir/file", 100);
            let mut stream = Vec::new();
            for _ in 0..random(12) {
                let kind = u32::try_from(random(16)).unwrap();
                let fields: Vec<u8> = (0..random(6))
                    .flat_map(|_| NUMBERS[random(NUMBERS.len())].to_le_bytes())
                    .collect();
                let mut writer = Writer::default();
                writer.push(kind, &fields, Bytes::from(vec![0xC3; random(40)]));
                writer.write(&mut stream, usize::MAX);
            }
            for _ in 0..random(4) {
                let at = random(stream.len().max(1));
                if let Some(byte) = stream.get_mut(at) {
                    *byte = u8::try_from(random(256)).unwrap();
                }
            }
            let mut input = stream.as_slice();
            while !input.is_empty() {
                let (piece, rest) = input.split_at((1 + random(64)).min(input.len()));
                input = rest;
                let Ok(events) = peer.receive(piece) else {
                    break;
                };
                assert!(events.len() <= 64);
                if let Some(wanted) = peer.wants() {
                    let some = usize::try_from(wanted).unwrap().min(7);
                    peer.file_data(vec![1; some].into());
                }
            }
            assert!(peer.reader.held() <= stream.len());
            assert!(peer.writer.len() <= 64, "{} messages", peer.writer.len());
            heard(&mut peer);
        }
    }
}
