// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The peer of the SPICE agent a guest runs: pictures and text on the clipboard, files, and the
//! pointer on more than one screen.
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

use std::collections::VecDeque;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use log::{info, warn};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};

use self::peer::{Event, Peer};
use self::protocol::{Copied, Mouse};
use crate::event::{CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent};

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
/// Files waiting for the one under way.
const MOST_FILES: usize = 8;
/// How long the guest may take for a file's next step: to take it, a piece of it, or the end.
const FILE_STALLS: Duration = Duration::from_secs(300);
/// How long after the guest closed the port, or wrote what makes no sense, it is served again.
const AGAIN: Duration = Duration::from_secs(1);
const AGAIN_AFTER_ERROR: Duration = Duration::from_secs(5);

/// A file for the guest.
#[derive(Debug)]
pub struct GuestFile {
    /// What the page called it, folders before it with `/`; cleaned before the guest has it.
    pub path: String,
    pub file: std::fs::File,
    pub size: u64,
    /// Told once the guest has the whole file, or why it does not.
    pub done: oneshot::Sender<Result<(), String>>,
}

/// Where files for the guest are handed over.
#[derive(Debug, Clone)]
pub struct FileSender {
    files: mpsc::Sender<GuestFile>,
    taken: watch::Receiver<bool>,
}

impl FileSender {
    /// Whether the guest has an agent that takes files now.
    pub fn is_taken(&self) -> bool {
        *self.taken.borrow()
    }

    /// Hands over the file at `path` as the page has it, and waits until the guest has it whole.
    ///
    /// # Errors
    ///
    /// Says why the guest does not have it.
    pub async fn send(&self, path: String, file: std::fs::File, size: u64) -> Result<(), String> {
        const GONE: &str = "the virtual machine's agent went away";
        let (done, ended) = oneshot::channel();
        let file = GuestFile {
            path,
            file,
            size,
            done,
        };
        self.files.send(file).await.map_err(|_| GONE.to_owned())?;
        ended.await.unwrap_or_else(|_| Err(GONE.to_owned()))
    }
}

/// Where the bridge takes the files for the guest from, over every session with a QEMU.
#[derive(Debug)]
pub struct FileReceiver {
    files: mpsc::Receiver<GuestFile>,
    taken: watch::Sender<bool>,
}

/// The two ends of the way of files to the guest.
pub fn files() -> (FileSender, FileReceiver) {
    let (sender, receiver) = mpsc::channel(MOST_FILES);
    let (told, taken) = watch::channel(false);
    (
        FileSender {
            files: sender,
            taken,
        },
        FileReceiver {
            files: receiver,
            taken: told,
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
}

/// The guest's agent as the rest of the bridge sees it.
pub struct Agent {
    clipboard: bool,
    waiting: Mutex<Waiting>,
    changed: Notify,
    mouse: AtomicBool,
}

impl Agent {
    /// An agent nobody has heard of yet; `clipboard` is whether its clipboard is carried.
    pub fn new(clipboard: bool) -> Self {
        Self {
            clipboard,
            waiting: Mutex::default(),
            changed: Notify::new(),
            mouse: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the guest's agent is there and moves the pointer.
    pub fn takes_mouse(&self) -> bool {
        self.mouse.load(Ordering::Relaxed)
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

    /// Tells the guest what the host's clipboard has now.
    pub fn copied(&self, event: ClipboardEvent) {
        let (_, copied) = event.into_copied();
        self.lock().copied = Some(copied);
        self.changed.notify_one();
    }

    /// Serves the guest's agent for as long as the future runs: `open` says whether the guest has
    /// its port open, and `plug` hands QEMU the other end of a new stream for it.
    pub async fn run<S, P, F>(
        &self,
        mut open: watch::Receiver<bool>,
        mut plug: P,
        to_wayland: Option<mpsc::Sender<ClipboardEvent>>,
        files: &mut FileReceiver,
    ) where
        S: AsyncRead + AsyncWrite,
        P: FnMut() -> F,
        F: Future<Output = Result<S, String>>,
    {
        let FileReceiver { files, taken } = files;
        // What the host had last, for an agent that comes later.
        let mut host = None;
        let mut told = String::new();
        loop {
            if open.wait_for(|open| *open).await.is_err() {
                return;
            }
            let ended = match plug().await {
                Ok(stream) => {
                    let served = Served { agent: self, taken };
                    tokio::select! {
                        ended = served.run(stream, &mut host, to_wayland.as_ref(), files) => {
                            Err(ended.to_string())
                        }
                        _ = open.wait_for(|open| !*open) => Ok(()),
                    }
                }
                Err(error) => Err(error),
            };
            match ended {
                Ok(()) => {
                    info!(target: "qemu", "the guest's agent went away");
                    told.clear();
                    sleep(AGAIN).await;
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
            peer.copied(copied);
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
}

impl Drop for Served<'_> {
    fn drop(&mut self) {
        self.agent.mouse.store(false, Ordering::Relaxed);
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
        to_wayland: Option<&mpsc::Sender<ClipboardEvent>>,
        files: &mut mpsc::Receiver<GuestFile>,
    ) -> io::Error {
        let Self { agent, taken } = self;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut peer = Peer::new(agent.clipboard);
        peer.copied(host.clone());
        let mut input = vec![0; PIECE];
        let mut output = Vec::new();
        let mut written = 0;
        let mut guests = None;
        let mut sending: Option<Sending> = None;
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
                info!(
                    target: "qemu",
                    "the guest's agent is there: files={}, clipboard={}",
                    peer.takes_files(),
                    agent.clipboard
                );
            }
            taken.send_if_modified(|taken| {
                std::mem::replace(taken, peer.takes_files()) != peer.takes_files()
            });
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
                            Event::Copied(copied) => guests = Some(copied),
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
                    match peer.start_file(&file.path, file.size) {
                        Ok(()) => sending = Some(Sending::new(file)),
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
                () = sleep_until(stalled), if sending.is_some() => {
                    if peer.go_on() {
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
    /// When the guest will have taken too long for its next step.
    stalls: Instant,
}

impl Sending {
    fn new(file: GuestFile) -> Self {
        Self {
            path: file.path,
            file: Arc::new(file.file),
            size: file.size,
            at: 0,
            reading: None,
            done: file.done,
            not_before: Instant::now(),
            stalls: Instant::now() + FILE_STALLS,
        }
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
    sending.stalls = Instant::now() + FILE_STALLS;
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
                if let Some((kind, body)) = heard {
                    return (kind, body.to_vec());
                }
                let mut piece = vec![0; 4096];
                let read = timeout(WAIT, self.stream.read(&mut piece)).await;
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
            running.spawn(async move {
                let plug = || {
                    let (ours, theirs) = UnixStream::pair().unwrap();
                    plugged.try_send(theirs).unwrap();
                    std::future::ready(Ok(ours))
                };
                served
                    .run(opened, plug, Some(to_wayland), &mut receiver)
                    .await;
            });
            Self {
                agent,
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
        let sent = tokio::spawn(async move { files.send("a\nb".into(), file, 1_000_000).await });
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
        let sent = tokio::spawn(async move { files.send("a".into(), file, 4).await });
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
