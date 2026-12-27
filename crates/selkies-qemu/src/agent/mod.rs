// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The peer of the SPICE agent a guest runs: pictures and text on the clipboard, files, the pointer
//! on more than one screen, and the size of a guest that does not follow the page's ([`size`]).
//!
//! QEMU has a peer of its own for the agent (`-chardev qemu-vdagent`), which carries text and the
//! pointer alone. Where the agent's port has a character device of the type `dbus` with the port's
//! name ([`PORT_NAME`]) in its place, the bridge is the peer. [`protocol`] is what is written on
//! the port, [`peer`] what it leads to, both without I/O, and [`Agent`] runs them on the port's
//! stream for as long as the guest has the port open.
//!
//! What waits for the guest waits here, not in the stream: the last position of the pointer and
//! the last copy replace the ones before them, and neither who moves the pointer nor who copies
//! waits for a guest that does not read. A file goes in pieces, between which both go.

pub mod peer;
pub mod protocol;
pub mod size;

use std::collections::VecDeque;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use log::{debug, info, warn};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};

use self::peer::{Event, Peer};
use self::protocol::{Copied, Mouse};
use self::size::{Follow, Screens};
use crate::event::{CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent};
use crate::seldom::Seldom;

/// The name of the agent's port, and of the character device that makes the bridge its peer.
pub const PORT_NAME: &str = "com.redhat.spice.0";

/// How much is read, written, or taken from a file at a time.
const PIECE: usize = 64 * 1024;
/// What the stream to QEMU holds: the pointer waits behind it, so no more than keeps a file going.
pub(crate) const STREAM_HOLDS: usize = 2 * PIECE;
/// How long after a move the pointer counts as in use, and how long a piece of a file then waits
/// behind the one before it, 16 MB/s. The agent takes one thing after another and does not say how
/// far it is, so at full speed some megabytes are on their way to it and a move behind them all,
/// 55 ms on a fast host.
const POINTER_IN_USE: Duration = Duration::from_millis(500);
const PIECE_WAITS: Duration = Duration::from_millis(4);
/// Pointer states kept for a guest that does not read; the oldest go first.
const MOST_MOVES: usize = 256;
/// Files waiting for the one under way, each held open however long the guest takes: one more is
/// refused, or a guest that takes none would have the host run out of descriptors and disk.
const MOST_FILES: usize = 64;
/// How long the guest may take for a file's next step: to take it, a piece of it, or the end. There
/// is no limit to all of them together.
const FILE_STALLS: Duration = Duration::from_secs(300);
/// How long a file waits, once the agent heard of a copy, for the guest to ask for its content: the
/// key that pastes goes to the guest just then.
const PASTE_ASKS: Duration = Duration::from_millis(500);
/// How long the keys wait for the agent to hear of a copy that is behind a file.
const COPY_WAITS: Duration = Duration::from_secs(3);
/// How long an agent takes to claim the guest's clipboard for the first copy: 70 ms were measured
/// with Debian's, which does it at once for those after.
const FIRST_CLAIM: Duration = Duration::from_millis(200);
/// How long after the guest closed the port, or wrote what makes no sense, it is served again.
const AGAIN: Duration = Duration::from_secs(1);
const AGAIN_AFTER_ERROR: Duration = Duration::from_secs(5);
/// The agent's coming and going, in the log.
static SAID: Seldom = Seldom::new();

/// A file for the guest.
#[derive(Debug)]
pub struct GuestFile {
    /// What the page called it, folders before it with `/`; cleaned before the guest has it.
    pub path: String,
    pub file: std::fs::File,
    pub size: u64,
    /// Told once its turn has come.
    pub begun: oneshot::Sender<()>,
    /// Told once the guest has the whole file, or why it does not.
    pub done: oneshot::Sender<Result<(), String>>,
}

/// Where files for the guest are handed over.
#[derive(Debug, Clone)]
pub struct FileSender {
    files: mpsc::Sender<GuestFile>,
    taken: watch::Receiver<bool>,
    presence: Presence,
    /// The files that may still be handed over ([`MOST_FILES`]).
    places: Arc<Semaphore>,
}

impl FileSender {
    /// Whether the guest has an agent that takes files now.
    pub fn is_taken(&self) -> bool {
        *self.taken.borrow()
    }

    /// Whether the guest has an agent at all.
    pub fn presence(&self) -> Presence {
        self.presence.clone()
    }

    /// Hands over the file at `path` as the page has it, and waits until the guest has it whole.
    /// `begun` is told once the files before it are through.
    ///
    /// # Errors
    ///
    /// Says why the guest does not have it.
    pub async fn send(
        &self,
        path: String,
        file: std::fs::File,
        size: u64,
        begun: oneshot::Sender<()>,
    ) -> Result<(), String> {
        const GONE: &str = "the virtual machine's agent went away";
        const FULL: &str = "the virtual machine has yet to take the uploads before it";
        let _place = self.places.try_acquire().map_err(|_| FULL.to_owned())?;
        if !self.is_taken() {
            return Err(GONE.to_owned());
        }
        let (done, ended) = oneshot::channel();
        let file = GuestFile {
            path,
            file,
            size,
            begun,
            done,
        };
        let through = async {
            self.files.send(file).await.map_err(|_| GONE.to_owned())?;
            ended.await.unwrap_or_else(|_| Err(GONE.to_owned()))
        };
        let mut taken = self.taken.clone();
        tokio::select! {
            biased;
            ended = through => ended,
            // One that waits for its turn has nobody to wait for then.
            _ = taken.wait_for(|taken| !*taken) => Err(GONE.to_owned()),
        }
    }
}

/// Where the bridge takes the files for the guest from, over every session with a QEMU.
#[derive(Debug)]
pub struct FileReceiver {
    files: mpsc::Receiver<GuestFile>,
    taken: watch::Sender<bool>,
    presence: Presence,
}

/// How long after the first key or click an agent may take to come: a guest that boots, or waits
/// for its user to sign in, has none yet.
const COMES_LATE: Duration = Duration::from_secs(120);

/// Whether the guest was ever heard to have an agent, over every session with a QEMU.
#[derive(Clone, Debug, Default)]
pub struct Presence(Arc<Heard>);

#[derive(Debug, Default)]
struct Heard {
    agent: AtomicBool,
    /// When somebody first typed or clicked in the guest.
    used: OnceLock<Instant>,
}

impl Presence {
    /// Whether the guest is without one, rather than has one that is yet to start.
    pub fn is_missing(&self) -> bool {
        let used = self.0.used.get();
        !self.0.agent.load(Ordering::Relaxed)
            && used.is_some_and(|used| used.elapsed() >= COMES_LATE)
    }
}

/// The two ends of the way of files to the guest.
pub fn files() -> (FileSender, FileReceiver) {
    let (sender, receiver) = mpsc::channel(MOST_FILES);
    let (told, taken) = watch::channel(false);
    let presence = Presence::default();
    (
        FileSender {
            files: sender,
            taken,
            presence: presence.clone(),
            places: Arc::new(Semaphore::new(MOST_FILES)),
        },
        FileReceiver {
            files: receiver,
            taken: told,
            presence,
        },
    )
}

/// What waits for the guest.
#[derive(Default)]
struct Waiting {
    /// What the host's clipboard has now, where the guest was not told yet.
    copied: Option<Option<Copied>>,
    /// Pointer states, each with whether it is a mere move from the one before.
    moves: VecDeque<(Mouse, bool)>,
    /// What the last of all had held.
    held: u32,
    /// When it was moved last.
    moved: Option<Instant>,
    follow: Follow,
}

/// The guest's agent as the rest of the bridge sees it.
pub struct Agent {
    clipboard: bool,
    waiting: Mutex<Waiting>,
    changed: Notify,
    mouse: AtomicBool,
    /// Whether the agent has yet to hear of the host's copy.
    copying: watch::Sender<bool>,
    /// Whether the agent has claimed the guest's clipboard for no copy yet.
    fresh: AtomicBool,
    presence: OnceLock<Presence>,
}

impl Agent {
    /// An agent nobody has heard of yet; `clipboard` is whether its clipboard is carried.
    pub fn new(clipboard: bool) -> Self {
        Self {
            clipboard,
            waiting: Mutex::default(),
            changed: Notify::new(),
            mouse: AtomicBool::new(false),
            copying: watch::Sender::new(false),
            fresh: AtomicBool::new(false),
            presence: OnceLock::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the guest's agent is there and moves the pointer.
    pub fn takes_mouse(&self) -> bool {
        self.mouse.load(Ordering::Relaxed)
    }

    /// Somebody types or clicks in the guest.
    pub fn used(&self) {
        if let Some(presence) = self.presence.get() {
            presence.0.used.get_or_init(Instant::now);
        }
    }

    /// Whether the pointer is in use, so that a file is not to be in its way.
    fn is_pointing(&self) -> bool {
        let moved = self.lock().moved;
        moved.is_some_and(|moved| moved.elapsed() < POINTER_IN_USE)
    }

    /// Moves the guest's pointer. A move the guest did not take yet gives way to a newer one; where
    /// something was pressed or let go stays.
    pub fn point(&self, mouse: Mouse) {
        let mut waiting = self.lock();
        waiting.moved = Some(Instant::now());
        let moves = std::mem::replace(&mut waiting.held, mouse.buttons) == mouse.buttons;
        match waiting.moves.back_mut() {
            Some((last, true)) if moves => *last = mouse,
            _ => waiting.moves.push_back((mouse, moves)),
        }
        if waiting.moves.len() > MOST_MOVES {
            waiting.moves.pop_front();
        }
        drop(waiting);
        self.changed.notify_one();
    }

    /// QEMU offered the guest `screens`, which the agent sets where the guest does not take them.
    pub fn offered(&self, screens: Screens) {
        self.lock().follow.offer(screens, Instant::now());
        self.changed.notify_one();
    }

    /// Tells the guest what the host's clipboard has now.
    pub fn copied(&self, event: ClipboardEvent) {
        let (_, copied) = event.into_copied();
        self.copying.send_replace(self.takes_mouse());
        self.lock().copied = Some(copied);
        self.changed.notify_one();
    }

    /// Waits until the agent heard of the last copy where a file is before it, so that a key
    /// pressed to paste does not overtake it, but not for long. After the first copy an agent that
    /// started is given its time to claim the clipboard, too.
    pub async fn heard_of_copy(&self) {
        let mut copying = self.copying.subscribe();
        let _ = tokio::time::timeout(COPY_WAITS, copying.wait_for(|copying| !*copying)).await;
        if self.takes_mouse() && self.fresh.swap(false, Ordering::Relaxed) {
            sleep(FIRST_CLAIM).await;
        }
    }

    /// Serves the guest's agent for as long as the future runs: `open` says whether the guest has
    /// its port open, `plug` hands QEMU the other end of a new stream for it, and `shows` what the
    /// guest's screens are.
    ///
    /// The port is taken before the guest opens it, and again as soon as an agent has left: the one
    /// of Windows writes as it starts, ends where nobody holds the other end, and is started ten
    /// times at most. Nothing is said there until the guest listens.
    pub async fn run<S, P, F, G>(
        &self,
        mut open: watch::Receiver<bool>,
        mut plug: P,
        shows: G,
        to_wayland: Option<mpsc::Sender<ClipboardEvent>>,
        files: &mut FileReceiver,
    ) where
        S: AsyncRead + AsyncWrite,
        P: FnMut() -> F,
        F: Future<Output = Result<S, String>>,
        G: Fn() -> Screens,
    {
        let FileReceiver {
            files,
            taken,
            presence,
        } = files;
        let presence = self.presence.get_or_init(|| presence.clone());
        // What the host had last, for an agent that comes later.
        let mut host = None;
        let mut told = String::new();
        loop {
            let mut plugged = plug().await;
            if plugged.is_err() && !*open.borrow() {
                // It matters once there is an agent.
                if open.wait_for(|open| *open).await.is_err() {
                    return;
                }
                plugged = plug().await;
            }
            if plugged.is_ok() && open.wait_for(|open| *open).await.is_err() {
                return;
            }
            let begun = Instant::now();
            let ended = match plugged {
                Ok(stream) => {
                    let served = Served {
                        agent: self,
                        taken,
                        presence,
                    };
                    tokio::select! {
                        ended = served.run(stream, &mut host, &shows, to_wayland.as_ref(), files) => {
                            Err(ended.to_string())
                        }
                        _ = open.wait_for(|open| !*open) => Ok(()),
                    }
                }
                Err(error) => Err(error),
            };
            // Who sent those that waited was told. Kept, each would hold its place on the disk until
            // the next agent, which a guest that was shut down never has.
            while files.try_recv().is_ok() {}
            match ended {
                Ok(()) => {
                    if SAID.may() {
                        info!(target: "qemu", "the guest's agent went away");
                    }
                    told.clear();
                    // One that comes and goes is not followed faster than this.
                    sleep_until(begun + AGAIN).await;
                }
                Err(error) => {
                    if error != told {
                        warn!(target: "qemu", "the guest's agent is not served: {error}");
                        told = error;
                    }
                    sleep(AGAIN_AFTER_ERROR).await;
                }
            }
        }
    }

    /// Hands the peer what waits for the guest.
    fn pass_on(&self, peer: &mut Peer, host: &mut Option<Copied>) {
        let mut waiting = self.lock();
        if let Some(copied) = waiting.copied.take() {
            host.clone_from(&copied);
            if !peer.copied(copied) {
                self.copying.send_replace(false);
            }
        }
        for (mouse, _) in waiting.moves.drain(..) {
            peer.point(mouse);
        }
    }
}

/// An agent while it is served. However that ends, nobody takes it for there afterwards.
struct Served<'a> {
    agent: &'a Agent,
    /// Whether it takes files, for who hands them over.
    taken: &'a watch::Sender<bool>,
    presence: &'a Presence,
}

impl Drop for Served<'_> {
    fn drop(&mut self) {
        self.agent.mouse.store(false, Ordering::Relaxed);
        self.agent.copying.send_replace(false);
        self.agent.lock().moves.clear();
        self.taken.send_replace(false);
    }
}

impl Served<'_> {
    /// Serves one agent until its stream ends, and returns why it did.
    async fn run<S: AsyncRead + AsyncWrite>(
        &self,
        stream: S,
        host: &mut Option<Copied>,
        shows: &impl Fn() -> Screens,
        to_wayland: Option<&mpsc::Sender<ClipboardEvent>>,
        files: &mut mpsc::Receiver<GuestFile>,
    ) -> io::Error {
        let Self {
            agent,
            taken,
            presence,
        } = self;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut peer = Peer::new(agent.clipboard);
        peer.copied(host.clone());
        let mut input = vec![0; PIECE];
        let mut output = Vec::new();
        let mut written = 0;
        let mut guests = None;
        let mut sending: Option<Sending> = None;
        let mut sets_sizes = false;
        loop {
            if written == output.len() {
                output.clear();
                written = 0;
                agent.pass_on(&mut peer, host);
                peer.write(&mut output, PIECE);
            }
            if peer.takes_mouse() != agent.mouse.swap(peer.takes_mouse(), Ordering::Relaxed)
                && peer.takes_mouse()
            {
                agent.fresh.store(true, Ordering::Relaxed);
                if SAID.may() {
                    info!(
                        target: "qemu",
                        "the guest's agent is there: files={}, clipboard={}",
                        peer.takes_files(),
                        agent.clipboard
                    );
                }
            }
            if peer.takes_mouse() || peer.takes_files() {
                presence.0.agent.store(true, Ordering::Relaxed);
            }
            taken.send_if_modified(|taken| {
                std::mem::replace(taken, peer.takes_files()) != peer.takes_files()
            });
            if peer.sets_sizes() != std::mem::replace(&mut sets_sizes, peer.sets_sizes())
                && sets_sizes
            {
                agent.lock().follow.restart(Instant::now());
            }
            let look = agent.lock().follow.due().filter(|_| sets_sizes);
            let wanted = sending.is_some().then(|| peer.wants()).flatten();
            let stalled = sending
                .as_ref()
                .map_or_else(Instant::now, |file| file.stalls);
            tokio::select! {
                read = reader.read(&mut input), if !peer.congested() => {
                    let events = match read {
                        Ok(0) => return io::Error::other("QEMU closed the stream"),
                        Ok(size) => match peer.receive(&input[..size]) {
                            Ok(events) => events,
                            Err(error) => return io::Error::other(error),
                        },
                        Err(error) => return error,
                    };
                    for event in events {
                        match event {
                            Event::Copied(copied) => {
                                host.clone_from(&copied);
                                peer.copied_here(copied.clone());
                                guests = Some(copied);
                            }
                            Event::Offered => {
                                agent.copying.send_replace(false);
                                if let Some(file) = sending.as_mut() {
                                    file.not_before = Instant::now() + PASTE_ASKS;
                                }
                            }
                            // Its content is before whatever of the file is passed on next.
                            Event::Given => {
                                if let Some(file) = sending.as_mut() {
                                    file.not_before = Instant::now();
                                }
                            }
                            Event::Further => {
                                if let Some(file) = sending.as_mut() {
                                    peer.answered_after(file.answered.elapsed());
                                    file.answered = Instant::now();
                                    file.went_on();
                                }
                            }
                            Event::File(ended) => {
                                if let Some(file) = sending.take() {
                                    file.end(ended.map_err(str::to_owned));
                                }
                            }
                        }
                    }
                }
                wrote = writer.write(&output[written..]), if written < output.len() => match wrote {
                    Ok(size) => written += size,
                    Err(error) => return error,
                },
                () = agent.changed.notified(), if output.is_empty() => {}
                room = room(to_wayland), if guests.is_some() => {
                    if let (Some(room), Some(copied)) = (room, guests.take()) {
                        room.send(ClipboardEvent::of(CLIPBOARD_SELECTION_CLIPBOARD, copied));
                    }
                }
                Some(file) = files.recv(), if sending.is_none() && peer.takes_files() => {
                    if file.done.is_closed() {
                        continue;
                    }
                    match peer.start_file(&file.path, file.size) {
                        Ok(()) => {
                            let (begun, file) = Sending::new(file);
                            let _ = begun.send(());
                            sending = Some(file);
                        }
                        Err(error) => { let _ = file.done.send(Err(error.to_owned())); }
                    }
                }
                piece = read_piece(&mut sending, wanted), if wanted.is_some() => match piece {
                    Ok(piece) => {
                        peer.file_data(piece);
                        if let Some(file) = sending.as_mut().filter(|_| agent.is_pointing()) {
                            file.not_before = Instant::now() + PIECE_WAITS;
                        }
                    }
                    Err(error) => {
                        peer.cancel_file();
                        if let Some(file) = sending.take() {
                            file.end(Err(format!("the upload could not be read: {error}")));
                        }
                    }
                },
                () = sleep_until(look.unwrap_or_else(Instant::now)), if look.is_some() => {
                    let screens = agent.lock().follow.look(shows(), Instant::now());
                    if let Some(screens) = screens {
                        debug!(
                            target: "qemu",
                            "the guest does not take the size it is offered; its agent sets {screens:?}"
                        );
                        peer.set_sizes(screens);
                    }
                }
                () = sleep_until(stalled), if sending.is_some() => {
                    if peer.go_on() {
                        if let Some(file) = sending.as_mut() {
                            file.went_on();
                        }
                        continue;
                    }
                    peer.cancel_file();
                    if let Some(file) = sending.take() {
                        file.end(Err("the virtual machine does not take the file".to_owned()));
                    }
                }
            }
        }
    }
}

/// Room for a copy on the way to the host; `None` once nobody takes them.
async fn room(
    to_wayland: Option<&mpsc::Sender<ClipboardEvent>>,
) -> Option<mpsc::Permit<'_, ClipboardEvent>> {
    to_wayland?.reserve().await.ok()
}

/// The file on its way to the guest.
struct Sending {
    path: String,
    file: Arc<std::fs::File>,
    size: u64,
    at: u64,
    /// The next piece, while it is read.
    reading: Option<JoinHandle<io::Result<Vec<u8>>>>,
    done: oneshot::Sender<Result<(), String>>,
    /// When the next piece may go.
    not_before: Instant,
    /// When the agent last said how far it is.
    answered: Instant,
    /// When the guest will have taken too long for its next step.
    stalls: Instant,
}

impl Sending {
    /// The file as its turn comes, and who is told of that.
    fn new(file: GuestFile) -> (oneshot::Sender<()>, Self) {
        let sending = Self {
            path: file.path,
            file: Arc::new(file.file),
            size: file.size,
            at: 0,
            reading: None,
            done: file.done,
            not_before: Instant::now(),
            answered: Instant::now(),
            stalls: Instant::now() + FILE_STALLS,
        };
        (file.begun, sending)
    }

    /// Gives the guest its time for the next step.
    fn went_on(&mut self) {
        self.stalls = Instant::now() + FILE_STALLS;
    }

    /// Says how it ended.
    fn end(self, ended: Result<(), String>) {
        match &ended {
            Ok(()) => info!(target: "qemu", "the guest has {:?} ({} bytes)", self.path, self.size),
            Err(error) => warn!(target: "qemu", "{:?} did not reach the guest: {error}", self.path),
        }
        let _ = self.done.send(ended);
    }
}

/// Reads the next piece of the file once it may go, of `wanted` bytes at most. A wait given up goes
/// on with the next call.
async fn read_piece(sending: &mut Option<Sending>, wanted: Option<u64>) -> io::Result<Bytes> {
    let (Some(sending), Some(wanted)) = (sending.as_mut(), wanted) else {
        return std::future::pending().await;
    };
    sleep_until(sending.not_before).await;
    let reading = sending.reading.get_or_insert_with(|| {
        let size = usize::try_from(wanted).unwrap_or(PIECE).min(PIECE);
        let (file, at) = (Arc::clone(&sending.file), sending.at);
        tokio::task::spawn_blocking(move || {
            let mut piece = vec![0; size];
            file.read_exact_at(&mut piece, at).map(|()| piece)
        })
    });
    let piece = reading.await;
    sending.reading = None;
    let piece = piece.map_err(io::Error::other)??;
    sending.at += piece.len() as u64;
    sending.went_on();
    Ok(piece.into())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tokio::net::UnixStream;
    use tokio::time::timeout;

    use super::protocol::{Capabilities, Reader, Writer, kind};
    use super::*;

    const WAIT: Duration = Duration::from_secs(10);
    const CAN: u32 = Capabilities::MOUSE_STATE.0
        | Capabilities::SELECTION.0
        | Capabilities::GRAB_SERIAL.0
        | Capabilities::LINES_END_WITH_LF.0;

    /// The guest's side of one opening of the port.
    struct Guest {
        stream: UnixStream,
        reader: Reader,
        left: Vec<u8>,
        /// How long it waits for the bridge to write.
        patience: Duration,
        /// Whether it says how far it is, as an agent does once it is there.
        answers: bool,
    }

    impl Guest {
        async fn say(&mut self, kind: u32, fields: &[u32], data: &[u8]) {
            let fields: Vec<u8> = fields.iter().flat_map(|f| f.to_le_bytes()).collect();
            let mut writer = Writer::default();
            writer.push(kind, &fields, Bytes::copy_from_slice(data));
            let mut out = Vec::new();
            writer.write(&mut out, usize::MAX);
            self.stream.write_all(&out).await.unwrap();
        }

        async fn hear(&mut self) -> (u32, Vec<u8>) {
            loop {
                let left = std::mem::take(&mut self.left);
                let mut input = left.as_slice();
                let heard = self.reader.next(&mut input, true).unwrap();
                self.left = input.to_vec();
                if let Some((kind, body)) = heard.map(|(kind, body)| (kind, body.to_vec())) {
                    if self.answers && kind == kind::REQUEST && body[0] == 2 {
                        self.say(kind::CLIPBOARD, &[2, 0], b"").await;
                    }
                    return (kind, body);
                }
                let mut piece = vec![0; 4096];
                let read = timeout(self.patience, self.stream.read(&mut piece)).await;
                let size = read.expect("a message").unwrap();
                assert!(size > 0, "the bridge closed the stream");
                self.left.extend_from_slice(&piece[..size]);
            }
        }

        /// The next message of type `wanted`.
        async fn hears(&mut self, wanted: u32) -> Vec<u8> {
            loop {
                let (kind, body) = self.hear().await;
                if kind == wanted {
                    return body;
                }
            }
        }
    }

    /// The bridge's side, with the port in the test's hands.
    struct Bridge {
        agent: Arc<Agent>,
        /// What the guest's screens are.
        shows: Arc<Mutex<Screens>>,
        open: watch::Sender<bool>,
        streams: mpsc::Receiver<UnixStream>,
        copied: mpsc::Receiver<ClipboardEvent>,
        files: FileSender,
        running: tokio::task::JoinSet<()>,
    }

    impl Bridge {
        fn start() -> Self {
            let agent = Arc::new(Agent::new(true));
            let (open, opened) = watch::channel(false);
            let (plugged, streams) = mpsc::channel(4);
            let (to_wayland, copied) = mpsc::channel(4);
            let (files, mut receiver) = files();
            let mut running = tokio::task::JoinSet::new();
            let served = Arc::clone(&agent);
            let shows = Arc::new(Mutex::new(Screens::default()));
            let shown = Arc::clone(&shows);
            running.spawn(async move {
                let plug = || {
                    let (ours, theirs) = UnixStream::pair().unwrap();
                    plugged.try_send(theirs).unwrap();
                    std::future::ready(Ok(ours))
                };
                served
                    .run(
                        opened,
                        plug,
                        || *shown.lock().unwrap(),
                        Some(to_wayland),
                        &mut receiver,
                    )
                    .await;
            });
            Self {
                agent,
                shows,
                open,
                streams,
                copied,
                files,
                running,
            }
        }

        /// The guest opens its port, and an agent says there what it can do.
        async fn guest(&mut self) -> Guest {
            self.open.send_replace(true);
            let stream = timeout(WAIT, self.streams.recv()).await.unwrap().unwrap();
            let mut guest = Guest {
                stream,
                reader: Reader::default(),
                left: Vec::new(),
                patience: WAIT,
                answers: true,
            };
            guest.hears(kind::CAPABILITIES).await;
            guest.say(kind::CAPABILITIES, &[0, CAN], b"").await;
            self.until(|bridge| bridge.agent.takes_mouse()).await;
            guest
        }

        async fn until(&self, holds: impl Fn(&Self) -> bool) {
            let wait = async {
                while !holds(self) {
                    sleep(Duration::from_millis(1)).await;
                }
            };
            timeout(WAIT, wait).await.expect("it comes to hold");
        }
    }

    fn upload(data: &[u8]) -> std::fs::File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(data).unwrap();
        file
    }

    #[tokio::test]
    async fn a_file_reaches_the_guest_whole_and_the_pointer_meanwhile() {
        let mut bridge = Bridge::start();
        let mut guest = bridge.guest().await;
        let data: Vec<u8> = (0..=255).cycle().take(1_000_000).collect();
        let (files, file) = (bridge.files.clone(), upload(&data));
        let sent = tokio::spawn(async move {
            files
                .send("a\nb".into(), file, 1_000_000, oneshot::channel().0)
                .await
        });
        let start = guest.hears(kind::FILE_START).await;
        assert_eq!(
            &start[4..],
            b"[vdagent-file-xfer]\nname=a_b\nsize=1000000\n\0"
        );
        guest.say(kind::FILE_STATUS, &[1, 0], b"").await;
        let (mut got, mut moved) = (Vec::new(), false);
        while got.len() < data.len() || !moved {
            match guest.hear().await {
                (kind::FILE_DATA, piece) => {
                    if got.is_empty() {
                        bridge.agent.point(Mouse::default());
                    }
                    got.extend_from_slice(&piece[12..]);
                }
                (kind, _) => moved |= kind == kind::MOUSE_STATE,
            }
        }
        assert!(got == data);
        assert!(!sent.is_finished());
        guest.say(kind::FILE_STATUS, &[1, 3], b"").await;
        assert_eq!(timeout(WAIT, sent).await.unwrap().unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn an_agent_that_leaves_fails_its_file_and_the_next_has_the_copy() {
        let mut bridge = Bridge::start();
        assert!(!bridge.files.is_taken());
        bridge.agent.copied(ClipboardEvent::SetText {
            selection: 0,
            text: "kept".into(),
        });
        let mut guest = bridge.guest().await;
        assert!(bridge.files.is_taken());
        guest.hears(kind::GRAB).await;
        let (files, file) = (bridge.files.clone(), upload(b"data"));
        let sent =
            tokio::spawn(
                async move { files.send("a".into(), file, 4, oneshot::channel().0).await },
            );
        guest.hears(kind::FILE_START).await;

        bridge.open.send_replace(false);
        assert!(timeout(WAIT, sent).await.unwrap().unwrap().is_err());
        bridge.until(|bridge| !bridge.files.is_taken()).await;
        assert!(!bridge.agent.takes_mouse());

        let mut guest = bridge.guest().await;
        guest.hears(kind::GRAB).await;
        guest.say(kind::REQUEST, &[0, 1], b"").await;
        assert_eq!(guest.hears(kind::CLIPBOARD).await[8..], *b"kept");
        guest.say(kind::GRAB, &[0, 1, 1], b"").await;
        guest.hears(kind::REQUEST).await;
        guest.say(kind::CLIPBOARD, &[0, 1], "한😀".as_bytes()).await;
        let copied = timeout(WAIT, bridge.copied.recv()).await.unwrap();
        assert_eq!(
            copied,
            Some(ClipboardEvent::SetText {
                selection: 0,
                text: "한😀".into()
            })
        );

        // The guest is reset: its own copy is what the host has now, not the one before.
        bridge.open.send_replace(false);
        bridge.until(|bridge| !bridge.files.is_taken()).await;
        let mut guest = bridge.guest().await;
        guest.hears(kind::GRAB).await;
        guest.say(kind::REQUEST, &[0, 1], b"").await;
        assert_eq!(guest.hears(kind::CLIPBOARD).await[8..], *"한😀".as_bytes());
    }

    #[tokio::test]
    async fn keys_wait_for_a_copy_that_is_behind_a_file() {
        let mut bridge = Bridge::start();
        let mut guest = bridge.guest().await;
        let copy = || ClipboardEvent::SetText {
            selection: 0,
            text: "new".into(),
        };
        // Without a file it is not waited for, but for an agent's first.
        for (least, most) in [(FIRST_CLAIM, COPY_WAITS / 2), (Duration::ZERO, FIRST_CLAIM)] {
            bridge.agent.copied(copy());
            let begun = Instant::now();
            let heard = bridge.agent.heard_of_copy();
            timeout(most, heard).await.expect("no wait");
            assert!(begun.elapsed() >= least);
        }

        let (files, file) = (bridge.files.clone(), upload(&[7; 1_000_000]));
        let _sent = tokio::spawn(async move {
            files
                .send("a".into(), file, 1_000_000, oneshot::channel().0)
                .await
        });
        guest.hears(kind::FILE_START).await;
        guest.say(kind::FILE_STATUS, &[1, 0], b"").await;
        guest.hears(kind::FILE_DATA).await;
        guest.answers = false;
        bridge.agent.copied(copy());
        let agent = Arc::clone(&bridge.agent);
        let heard = tokio::spawn(async move { agent.heard_of_copy().await });
        guest.hears(kind::GRAB).await;
        guest.hears(kind::REQUEST).await;
        assert!(!heard.is_finished(), "the key overtakes the copy");
        // The file's own question may be before the copy's.
        for _ in 0..3 {
            guest.say(kind::CLIPBOARD, &[2, 0], b"").await;
        }
        timeout(COPY_WAITS / 2, heard)
            .await
            .expect("heard")
            .unwrap();
    }

    #[tokio::test]
    async fn a_file_that_waits_for_its_turn_ends_with_the_agent_too() {
        let mut bridge = Bridge::start();
        let mut guest = bridge.guest().await;
        let send = |name: &str| {
            let (files, name, file) = (bridge.files.clone(), name.to_owned(), upload(b"data"));
            tokio::spawn(async move { files.send(name, file, 4, oneshot::channel().0).await })
        };
        let first = send("a");
        guest.hears(kind::FILE_START).await;
        let (files, file) = (bridge.files.clone(), upload(b"data"));
        let (begun, mut turn) = oneshot::channel();
        let second = tokio::spawn(async move { files.send("b".into(), file, 4, begun).await });
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(turn.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        bridge.open.send_replace(false);
        for sent in [first, second] {
            assert!(timeout(WAIT, sent).await.unwrap().unwrap().is_err());
        }
        // Nobody waits for the second any more, so the next agent is not given it.
        let mut guest = bridge.guest().await;
        let (files, file) = (bridge.files.clone(), upload(b"data"));
        let _third =
            tokio::spawn(
                async move { files.send("c".into(), file, 4, oneshot::channel().0).await },
            );
        let start = guest.hears(kind::FILE_START).await;
        assert!(start[4..].starts_with(b"[vdagent-file-xfer]\nname=c\n"));
    }

    #[tokio::test]
    async fn files_that_wait_are_let_go_with_the_agent() {
        let mut bridge = Bridge::start();
        let mut guest = bridge.guest().await;
        let mut held = Vec::new();
        let mut sent = tokio::task::JoinSet::new();
        for _ in 0..3 {
            // A file whose other end tells when nobody has it open any more.
            let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            held.push(UnixStream::from_std(ours).unwrap());
            let file = std::fs::File::from(std::os::fd::OwnedFd::from(theirs));
            let files = bridge.files.clone();
            sent.spawn(async move { files.send("a".into(), file, 4, oneshot::channel().0).await });
        }
        guest.hears(kind::FILE_START).await;
        bridge.open.send_replace(false);
        while let Some(ended) = timeout(WAIT, sent.join_next()).await.unwrap() {
            assert!(ended.unwrap().is_err());
        }
        for mut file in held {
            let end = timeout(AGAIN / 2, file.read(&mut [0])).await;
            assert_eq!(end.expect("it is let go").unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn files_a_guest_does_not_take_wait_up_to_a_bound() {
        let mut bridge = Bridge::start();
        let mut guest = bridge.guest().await;
        let mut waiting = tokio::task::JoinSet::new();
        for _ in 0..100 {
            let (files, file) = (bridge.files.clone(), upload(b"data"));
            waiting
                .spawn(async move { files.send("a".into(), file, 4, oneshot::channel().0).await });
        }
        for _ in 0..100 - MOST_FILES {
            let refused = timeout(WAIT, waiting.join_next()).await.unwrap();
            assert!(refused.unwrap().unwrap().is_err());
        }
        // The rest wait until the guest takes them, the next with them.
        guest.hears(kind::FILE_START).await;
        assert!(waiting.try_join_next().is_none());
        guest.say(kind::FILE_STATUS, &[1, 5], b"").await;
        let locked = timeout(WAIT, waiting.join_next()).await.unwrap();
        assert!(locked.unwrap().unwrap().unwrap_err().contains("locked"));
        guest.hears(kind::FILE_START).await;
        let (files, file) = (bridge.files.clone(), upload(b"data"));
        waiting.spawn(async move { files.send("a".into(), file, 4, oneshot::channel().0).await });
        tokio::task::yield_now().await;
        assert!(waiting.try_join_next().is_none());
    }

    #[tokio::test]
    async fn a_file_is_told_when_its_turn_comes() {
        let mut bridge = Bridge::start();
        let mut guest = bridge.guest().await;
        let send = |name: &str| {
            let (files, name, file) = (bridge.files.clone(), name.to_owned(), upload(b"data"));
            let (begun, turn) = oneshot::channel();
            tokio::spawn(async move { files.send(name, file, 4, begun).await });
            turn
        };
        assert_eq!(timeout(WAIT, send("a")).await.unwrap(), Ok(()));
        guest.hears(kind::FILE_START).await;
        let mut turn = send("b");
        guest.say(kind::FILE_STATUS, &[1, 0], b"").await;
        guest.hears(kind::FILE_DATA).await;
        assert_eq!(turn.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        guest.say(kind::FILE_STATUS, &[1, 3], b"").await;
        assert_eq!(timeout(WAIT, turn).await.unwrap(), Ok(()));
    }

    /// Runs `file` through a guest that takes `each` for a step, and says how long it took.
    async fn paced(size: u64, each: Duration, answers: bool) -> (Result<(), String>, Duration) {
        let mut bridge = Bridge::start();
        let mut guest = bridge.guest().await;
        guest.patience = FILE_STALLS * 2;
        guest.answers = false;
        let file = tempfile::tempfile().unwrap();
        file.set_len(size).unwrap();
        let files = bridge.files.clone();
        let sent = tokio::spawn(async move {
            files
                .send("slow".into(), file, size, oneshot::channel().0)
                .await
        });
        guest.hears(kind::FILE_START).await;
        let begun = Instant::now();
        sleep(each).await;
        guest.say(kind::FILE_STATUS, &[1, 0], b"").await;
        let mut got = 0;
        while got < size {
            match guest.hear().await {
                (kind::FILE_DATA, piece) => got += piece.len() as u64 - 12,
                (kind::REQUEST, _) if answers => {
                    sleep(each).await;
                    guest.say(kind::CLIPBOARD, &[2, 0], b"").await;
                }
                (kind::FILE_STATUS, _) => break,
                _ => {}
            }
        }
        if got == size {
            sleep(each).await;
            guest.say(kind::FILE_STATUS, &[1, 3], b"").await;
        }
        (sent.await.unwrap(), begun.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_guest_has_its_time_for_each_step_and_a_stalled_one_not() {
        const LARGE: u64 = 200 * 1024 * 1024;
        let slow = FILE_STALLS - Duration::from_secs(10);
        let (ended, took) = paced(LARGE, slow, true).await;
        assert_eq!(ended, Ok(()));
        assert!(took > FILE_STALLS * 3, "{took:?}");
        // One that never says how far it is goes on without.
        let (ended, _) = paced(LARGE, Duration::from_secs(1), false).await;
        assert_eq!(ended, Ok(()));
        let (ended, took) = paced(4, FILE_STALLS * 2, true).await;
        assert!(ended.is_err() && took >= FILE_STALLS, "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_guest_is_without_an_agent_only_where_none_comes_after_its_user() {
        let mut bridge = Bridge::start();
        let presence = bridge.files.presence();
        sleep(COMES_LATE * 100).await;
        assert!(!presence.is_missing(), "it boots, or nobody signed in");
        bridge.agent.used();
        sleep(COMES_LATE / 2).await;
        bridge.agent.used();
        assert!(!presence.is_missing());
        sleep(COMES_LATE / 2).await;
        assert!(presence.is_missing());

        // One that came is there to stay, whether or not it runs at the time.
        drop(bridge.guest().await);
        bridge.running.shutdown().await;
        assert!(!presence.is_missing());
    }

    #[tokio::test]
    async fn the_port_is_taken_before_the_guest_opens_it() {
        let mut bridge = Bridge::start();
        for _ in 0..3 {
            let mut early = timeout(WAIT, bridge.streams.recv()).await.unwrap().unwrap();
            // An agent that writes as it starts has somebody to take it, who is silent until then.
            let heard = timeout(Duration::from_millis(50), early.read_u8()).await;
            assert!(heard.is_err(), "nobody listens yet");
            bridge.open.send_replace(true);
            timeout(WAIT, early.read_u8()).await.unwrap().unwrap();
            bridge.open.send_replace(false);
            let mut left = Vec::new();
            timeout(WAIT, early.read_to_end(&mut left))
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn an_agent_no_longer_served_is_not_taken_for_there() {
        let mut bridge = Bridge::start();
        let _guest = bridge.guest().await;
        bridge.running.shutdown().await;
        assert!(!bridge.files.is_taken() && !bridge.agent.takes_mouse());
    }

    #[tokio::test]
    async fn a_guest_that_does_not_read_holds_up_nobody_and_gets_the_last_position() {
        let mut bridge = Bridge::start();
        let mut guest = bridge.guest().await;
        for at in 0..100_000 {
            let buttons = u32::from(at % 1000 > 500);
            let (x, y, display) = (at, 0, 0);
            bridge.agent.point(Mouse {
                x,
                y,
                buttons,
                display,
            });
            assert!(bridge.agent.lock().moves.len() <= MOST_MOVES);
            if at % 64 == 0 {
                tokio::task::yield_now().await;
            }
        }
        while guest.hears(kind::MOUSE_STATE).await[..4] != 99_999_u32.to_le_bytes() {}
    }

    #[tokio::test(start_paused = true)]
    async fn the_agent_sets_a_size_the_guest_does_not_take_and_no_other() {
        let mut bridge = Bridge::start();
        let screens = |width| [(width, 900), (0, 0)];
        // Offered before there is an agent, as while the guest starts.
        bridge.agent.offered(screens(1500));
        let mut guest = bridge.guest().await;
        guest.patience = 3 * WAIT;
        guest.say(kind::CAPABILITIES, &[1, CAN | 2], b"").await;
        guest.hears(kind::CAPABILITIES).await;
        guest.say(kind::CAPABILITIES, &[0, CAN | 2], b"").await;
        let set = guest.hears(kind::SCREENS).await;
        assert_eq!(set[8..16], [132, 3, 0, 0, 220, 5, 0, 0]);

        // The guest takes this one by itself, and the next message is about the one after it.
        *bridge.shows.lock().unwrap() = screens(1210);
        bridge.agent.offered(screens(1210));
        sleep(WAIT).await;
        bridge.agent.offered(screens(1720));
        let set = guest.hears(kind::SCREENS).await;
        assert_eq!(set[12..16], 1720_u32.to_le_bytes());
    }

    #[test]
    fn a_click_stays_where_it_was_while_the_pointer_goes_on() {
        let agent = Agent::new(true);
        for (x, buttons) in [(1, 0), (2, 0), (2, 2), (2, 0), (3, 0), (4, 0)] {
            agent.point(Mouse {
                x,
                buttons,
                ..Mouse::default()
            });
        }
        let moves: Vec<_> = agent
            .lock()
            .moves
            .iter()
            .map(|(m, _)| (m.x, m.buttons))
            .collect();
        assert_eq!(moves, [(2, 0), (2, 2), (2, 0), (4, 0)]);
    }
}
