/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The clipboard of a directly driven Mutter, carried by the remote-desktop session that already
//! drives its input (`PortalSession::open_mutter`): such a Mutter offers its clients no
//! data-control protocol, so `dcclient` finds nothing on its socket.
//!
//! A [`Hub`] belongs to the host session whose Mutter offers the clipboard methods
//! (`portal::MutterOffers::carries_clipboard`), and outlives the remote-desktop sessions, which
//! open and close with the pages: what this side offers, what the desktop holds, the watch, and a
//! write made while no session is open stay with the hub. Each session gets a worker thread
//! ([`carry`]) that makes every call in order and keeps draining the session's signals while it
//! waits for a reply: a zbus connection whose signal queue is full reads nothing more, so the
//! reply and the input calls on the same connection would wait too. Callers wait for the worker
//! with a bound; the bytes of a transfer never pass it. A read is drained by its caller and each
//! paste is served by a thread of its own, so a program that hangs on its end of a pipe holds up
//! nothing else.
//!
//! A session enables its clipboard (`EnableClipboard`) once anything has watched, read, or
//! written it, never for a clear, so a server whose policy moves no clipboard never turns it on.
//! It is never disabled: after `DisableClipboard` Mutter keeps the session's clipboard marked
//! enabled and refuses to enable it again.
//!
//! This side's own selections are not reported to the watch, and are read back from here: Mutter
//! refuses a session the read of its own selection.
//!
//! A caller asks for the types, decides from them whether the bytes are a password, and reads them
//! in another call, while Mutter reads whatever selection it holds when the read reaches it. So a
//! read is served only for the selection its caller was told the types of: one the desktop changed
//! since, at any step before the bytes come back, reads as nothing, and its change reaches the
//! watch as any other. Mutter keeps a copy of every selection and
//! puts it in place when the owner goes, this side's own included; that copy reaches the watch as
//! the change of owner it is, except the copy of a password, which reads as nothing ([`Owner`]),
//! in the session that saw the password go and in every session after it.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::os::fd::OwnedFd;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use zbus::export::futures_core::Stream;
use zbus::proxy::SignalStream;
use zbus::{Message, OwnedVariant, Proxy, Variant};

use crate::sink::SelectionWatch;
use crate::wayland::frontend::CLIPBOARD_SECRET_HINTS;
use crate::wayland::portal::PortalSession;
use crate::wayland::wlclient::{IO_TIMEOUT, READ_CAP_MAX, read_fd_within, write_fd_all};

/// One flavor of a selection: its mime and its bytes.
type Entry = (String, Vec<u8>);

/// How long one read of the desktop's selection may take. Mutter ends a transfer after 15 s by
/// closing the pipe (`meta-selection.c`, 46 and 50), which reads like the end of the data, so a
/// read that is still running then has to fail before that.
const READ_TOTAL: Duration = Duration::from_secs(10);
/// Pastes served at once, each on a thread of its own; one more is answered with nothing at once.
/// A program asking in a loop and never reading holds no more threads and buffers than these.
const PASTES_MAX: usize = 8;
/// Signals held while a call waits for its reply, past which the rest are dropped: a burst of them
/// comes from a program copying or fetching in a loop, and Mutter gives up by itself on a transfer
/// nobody answers. A change of owner dropped leaves [`Event::Lost`] in its place, so [`Owner`]
/// knows the order it reads has a gap.
const SIGNALS_MAX: usize = 256;
/// How long a call on Mutter's session may wait for its reply. A caller waits as long for the
/// worker, so a call past it has failed for its caller already; the session's connection sets no
/// limit of its own.
const CALL_TIMEOUT: Duration = IO_TIMEOUT;
/// Types taken from one selection: a program announcing more is not one a page could use.
const MIMES_MAX: usize = 256;
/// The types Mutter's clipboard manager keeps a copy of a selection under, the one it prefers
/// last: a copy of its private `supported_mimetypes` (`meta-clipboard-manager.c`, the same in 46.0
/// and 50.1), whose patterns hold no wildcard, so [`kept_mime`] compares them whole.
const KEPT_MIMES: [&str; 9] = [
    "image/tiff",
    "image/bmp",
    "image/gif",
    "image/jpeg",
    "image/webp",
    "image/png",
    "image/svg+xml",
    "text/plain",
    "text/plain;charset=utf-8",
];

/// Which change of owner, after a password's owner went, may be Mutter's copy of the password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    /// One offering this type alone, the one Mutter keeps that password under.
    Under(&'static str),
    /// One offering any single type Mutter keeps a copy under: changes were lost, so which
    /// password, if any, went is not known.
    Unknown,
}

impl Kept {
    fn may_be_copy(self, mimes: &[String]) -> bool {
        match self {
            Kept::Under(kept) => mimes == [kept],
            Kept::Unknown => mimes.len() == 1 && kept_mime(mimes).is_some(),
        }
    }
}

/// The type Mutter keeps its copy of a selection offering `mimes` under, if it keeps one.
fn kept_mime(mimes: &[String]) -> Option<&'static str> {
    KEPT_MIMES
        .iter()
        .rev()
        .copied()
        .find(|kept| mimes.iter().any(|m| m == kept))
}

/// Whether a selection offering `mimes` is marked a secret, by any spelling of the hint.
fn is_secret(mimes: &[String]) -> bool {
    mimes
        .iter()
        .any(|m| CLIPBOARD_SECRET_HINTS.contains(&m.as_str()))
}

/// What this side offers, and the number of the write that offered it.
#[derive(Clone)]
struct Offer {
    no: u64,
    entries: Arc<[Entry]>,
}

impl Offer {
    fn mimes(&self) -> Vec<String> {
        self.entries.iter().map(|(m, _)| m.clone()).collect()
    }

    fn get(&self, mime: &str) -> Option<&[u8]> {
        self.entries
            .iter()
            .find(|(m, _)| m == mime)
            .map(|(_, d)| d.as_slice())
    }
}

/// What Mutter has yet to be told: the selection of [`State::ours`], or that there is none.
#[derive(Clone, Copy)]
enum Todo {
    Offer,
    Clear,
}

/// A read of the desktop's selection waiting for the worker.
struct ReadRequest {
    mime: String,
    /// The [`State::shown`] its caller was told the types of.
    shown: u64,
    /// Where the pipe goes; None where the desktop's selection changed first.
    reply: mpsc::SyncSender<Result<Option<OwnedFd>, String>>,
}

/// Which selection a caller was told the types of: this side's own, by the number of the write
/// that made it, or the desktop's, by [`State::shown`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    Ours(u64),
    Held(u64),
}

thread_local! {
    /// The hub, and the selection on it whose types this thread was last told.
    static SHOWN: Cell<Option<(usize, Shown)>> = const { Cell::new(None) };
}

#[derive(Default)]
struct State {
    /// Something watched, read, or wrote the clipboard, so a session enables it.
    wanted: bool,
    /// The session that carries the clipboard, while one is open.
    link: Option<Arc<Link>>,
    /// Why the session open now carries no clipboard, where Mutter refused it.
    refused: Option<String>,
    watch: Option<Arc<dyn SelectionWatch>>,
    /// This side's selection, until another takes its place.
    ours: Option<Offer>,
    /// The types the desktop's own selection offers.
    held: Vec<String>,
    /// Numbers each `held`, so a read can be held to the one its caller saw.
    shown: u64,
    /// Which owner may be Mutter's copy of a password, as the last session left it: the next
    /// session is told of that copy as the owner it finds ([`Owner::carried`]).
    secret_kept: Option<Kept>,
    /// Numbers the writes and clears; `settled` is the last one Mutter answered.
    no: u64,
    settled: u64,
    todo: Option<(u64, Todo)>,
    /// The last change the worker took up: it is made, however late Mutter answers.
    begun: u64,
    /// A change was withdrawn, so what the desktop did meanwhile has yet to be taken in.
    recheck: bool,
    failed: Option<(u64, String)>,
    read: Option<ReadRequest>,
}

impl State {
    fn carried_by(&self, link: &Arc<Link>) -> bool {
        self.link.as_ref().is_some_and(|l| Arc::ptr_eq(l, link))
    }

    /// The selection the clipboard offers now.
    fn selection(&self) -> Shown {
        self.ours
            .as_ref()
            .map_or(Shown::Held(self.shown), |o| Shown::Ours(o.no))
    }

    /// The desktop's selection is now one offering `mimes`, or none known.
    fn hold(&mut self, mimes: Vec<String>) {
        self.held = mimes;
        self.shown += 1;
    }
}

/// A host's clipboard across the remote-desktop sessions that carry it in turn.
#[derive(Default)]
pub(crate) struct Hub {
    state: Mutex<State>,
    changed: Condvar,
    /// Mutter serves a session one read at a time.
    reading: Mutex<()>,
}

/// A session's worker as the hub wakes and stops it.
#[derive(Default)]
struct Link {
    stopped: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Link {
    fn wake(&self) {
        let waker = self.waker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

/// A session's hold on the clipboard; dropping it ends the worker, and leaves a change still
/// waiting for Mutter to the next session.
pub(crate) struct ClipboardLink {
    hub: Arc<Hub>,
    link: Arc<Link>,
}

impl Drop for ClipboardLink {
    fn drop(&mut self) {
        self.link.stopped.store(true, Ordering::Release);
        self.hub.detach(&self.link);
        self.link.wake();
    }
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Have `session` carry the clipboard, where it is Mutter's own remote-desktop session. The
    /// worker does all that waits on Mutter, so this returns at once.
    pub(crate) fn attach(self: &Arc<Self>, session: &PortalSession) -> Option<ClipboardLink> {
        let remote = session.mutter_remote()?;
        let (hub, link) = (self.clone(), Arc::new(Link::default()));
        hub.link(&link);
        let held = ClipboardLink {
            hub: hub.clone(),
            link: link.clone(),
        };
        std::thread::Builder::new()
            .name("pf-mutter-clip".into())
            .spawn(move || match MutterBus::new(remote) {
                Ok(bus) => carry(&hub, &link, bus),
                Err(e) => hub.refuse(&link, e),
            })
            .ok()?;
        Some(held)
    }

    /// Sessions enable the clipboard from now on, the one open now included.
    fn want(&self) -> MutexGuard<'_, State> {
        let mut s = self.lock();
        if !s.wanted {
            s.wanted = true;
            self.changed.notify_all();
        }
        s
    }

    /// The types the clipboard offers, none for nothing copied or no session. The calling thread's
    /// reads that follow are held to the selection these are the types of.
    pub(crate) fn types(&self) -> Result<Vec<String>, String> {
        let s = self.want();
        if let Some(e) = &s.refused {
            return Err(e.clone());
        }
        SHOWN.set(Some((self.addr(), s.selection())));
        Ok(s.ours.as_ref().map_or_else(|| s.held.clone(), Offer::mimes))
    }

    /// The clipboard's content as `mime`, or None where it does not offer that type. A selection,
    /// this side's or the desktop's, is read only where it is still the one the calling thread was
    /// last told the types of ([`Self::types`]), and the desktop's reads as nothing where it
    /// changed before the bytes came.
    pub(crate) fn read(&self, mime: &str) -> Result<Option<Vec<u8>>, String> {
        let _one = self.reading.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut s = self.want();
            if SHOWN.get() != Some((self.addr(), s.selection())) {
                return Ok(None);
            }
            if let Some(ours) = &s.ours {
                return Ok(ours.get(mime).map(<[u8]>::to_vec));
            }
            if s.link.is_none() || !s.held.iter().any(|m| m == mime) {
                return Ok(None);
            }
            s.read = Some(ReadRequest {
                mime: mime.to_string(),
                shown: s.shown,
                reply: tx,
            });
            if let Some(link) = &s.link {
                link.wake();
            }
        }
        let fd = rx
            .recv_timeout(IO_TIMEOUT)
            .map_err(|_| "Mutter did not answer the clipboard read")??;
        let Some(fd) = fd else {
            return Ok(None);
        };
        read_fd_within(&fd, IO_TIMEOUT, READ_TOTAL, READ_CAP_MAX).map(Some)
    }

    fn addr(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    /// Take the selection with `entries`, or hold them for the next session where none is open.
    /// Mutter has the selection when this returns, so a paste may follow at once.
    pub(crate) fn write(&self, entries: Vec<Entry>) -> Result<(), String> {
        if entries.is_empty() {
            return self.clear();
        }
        let mut s = self.want();
        s.no += 1;
        let before = s.ours.take();
        s.ours = Some(Offer {
            no: s.no,
            entries: entries.into(),
        });
        self.settle(s, Todo::Offer, before)
    }

    /// Drop this side's selection. A clipboard nothing has used yet is left alone, and so is a
    /// program's selection: Mutter keeps it and announces no change, so what the desktop holds
    /// stays as the watch was told.
    pub(crate) fn clear(&self) -> Result<(), String> {
        let mut s = self.lock();
        if !s.wanted {
            return Ok(());
        }
        s.no += 1;
        let before = s.ours.take();
        self.settle(s, Todo::Clear, before)
    }

    /// Hand the worker the change numbered last and wait for Mutter to have it. With no session,
    /// or with one that ends meanwhile, the change stays for the next. One the worker did not get to
    /// in time, or that Mutter's refusal of the clipboard leaves nobody to make, is withdrawn, which
    /// leaves the clipboard as it was, `before` included: its caller is told it failed, so it must
    /// not happen later.
    fn settle(
        &self,
        mut s: MutexGuard<'_, State>,
        todo: Todo,
        before: Option<Offer>,
    ) -> Result<(), String> {
        if let Some(e) = s.refused.clone() {
            s.ours = before;
            return Err(e);
        }
        let no = s.no;
        if matches!(todo, Todo::Offer) || before.is_some() {
            s.hold(Vec::new());
        }
        s.todo = Some((no, todo));
        if let Some(link) = &s.link {
            link.wake();
        }
        let (mut s, _) = self
            .changed
            .wait_timeout_while(s, IO_TIMEOUT, |s| s.settled < no && s.link.is_some())
            .unwrap_or_else(|e| e.into_inner());
        if s.settled < no && s.begun < no && s.no == no && s.link.is_some() {
            s.todo = None;
            s.ours = before;
            s.recheck = true;
            if let Some(link) = &s.link {
                link.wake();
            }
        }
        match (&s.refused, &s.failed) {
            (Some(e), _) => Err(e.clone()),
            (None, Some((failed, e))) if *failed == no => Err(e.clone()),
            _ if s.settled < no && s.link.is_some() => {
                Err("Mutter did not answer the clipboard change".into())
            }
            _ => Ok(()),
        }
    }

    /// Report every change the desktop makes to `watch`, in place of the watch before it. A copy
    /// made before the watch was is nobody's news, so it is only told to look.
    pub(crate) fn watch(&self, watch: Arc<dyn SelectionWatch>) {
        let look = {
            let mut s = self.want();
            s.watch = Some(watch.clone());
            !s.held.is_empty()
        };
        if look {
            watch.mimes(Vec::new());
        }
    }

    /// Stop the watch.
    pub(crate) fn unwatch(&self) {
        self.lock().watch = None;
    }

    /// Have the session behind `link` carry the clipboard from now on, in place of any before it.
    /// What the desktop held is not known until its worker hears, and a read waiting for the
    /// session before is dropped, which fails its caller at once.
    fn link(&self, link: &Arc<Link>) {
        let mut s = self.lock();
        s.link = Some(link.clone());
        s.refused = None;
        s.hold(Vec::new());
        s.read = None;
    }

    /// The session behind `link` carries the clipboard no more. Where it still did, what the
    /// desktop holds is no longer known and a waiting read is dropped; a change waiting for Mutter
    /// stays for the next session, and its caller is woken to see that none is open.
    fn detach(&self, link: &Arc<Link>) {
        let mut s = self.lock();
        if s.carried_by(link) {
            s.link = None;
            s.hold(Vec::new());
            s.read = None;
        }
        self.changed.notify_all();
    }

    /// Mutter gave this session no clipboard: calls fail with `why` until another session opens.
    fn refuse(&self, link: &Arc<Link>, why: String) {
        let mut s = self.lock();
        if s.carried_by(link) && !link.stopped() {
            eprintln!("[HostCapture] Mutter's session carries no clipboard: {why}");
            s.refused = Some(why);
            s.link = None;
        }
        self.changed.notify_all();
    }

    /// The session's worker folded in a change of owner, after which `kept` may be Mutter's copy of
    /// a password. A session that closed still takes in the signals queued before the close, and
    /// what they leave counts until another session carries the clipboard.
    fn keep_secret(&self, link: &Arc<Link>, kept: Option<Kept>) {
        let mut s = self.lock();
        if s.carried_by(link) || (s.link.is_none() && link.stopped()) {
            s.secret_kept = kept;
        }
    }

    /// Wait until the clipboard is wanted; false once the session ended first.
    fn wait_wanted(&self, link: &Link) -> bool {
        let s = self
            .changed
            .wait_while(self.lock(), |s| !s.wanted && !link.stopped())
            .unwrap_or_else(|e| e.into_inner());
        s.wanted && !link.stopped()
    }

    fn has_work(&self, link: &Arc<Link>) -> bool {
        let s = self.lock();
        s.carried_by(link) && (s.todo.is_some() || s.read.is_some() || s.recheck)
    }

    fn todo(&self, link: &Arc<Link>) -> Option<(u64, Todo, Option<Offer>)> {
        let mut s = self.lock();
        let (no, todo) = s.todo.filter(|_| s.carried_by(link))?;
        s.begun = no;
        Some((no, todo, s.ours.clone()))
    }

    /// Mutter answered change `no`. One a newer change overtook only lets its own caller go.
    fn settled(&self, link: &Arc<Link>, no: u64, outcome: Result<(), String>) {
        let mut s = self.lock();
        if !s.carried_by(link) {
            return;
        }
        s.settled = no;
        s.todo = s.todo.filter(|(n, _)| *n != no);
        if let Err(e) = outcome {
            if s.ours.as_ref().is_some_and(|o| o.no == no) {
                s.ours = None;
            }
            s.failed = Some((no, e));
        }
        self.changed.notify_all();
    }

    /// The desktop's selection is now one of its own, offering `mimes`; the watch hears of it as
    /// a copy, or is told to look. Nothing where this side has a newer change under way.
    fn desktop_holds(&self, link: &Arc<Link>, mimes: Vec<String>, report: Report) -> bool {
        let (watch, told) = {
            let mut s = self.lock();
            if !s.carried_by(link) || s.todo.is_some() {
                return false;
            }
            s.ours = None;
            let told = match report {
                Report::Copy => mimes.clone(),
                Report::Look => Vec::new(),
            };
            s.hold(mimes);
            (s.watch.clone(), told)
        };
        if let Some(watch) = watch
            && !crate::SHUTDOWN.load(Ordering::Relaxed)
        {
            watch.mimes(told);
        }
        true
    }
}

/// A connected host's socket and the clipboard its Mutter session carries, if it carries one.
pub(crate) struct HostClipboard {
    socket: String,
    hub: Option<Arc<Hub>>,
}

impl HostClipboard {
    pub(crate) fn new(socket: &str, hub: Option<Arc<Hub>>) -> Self {
        HostClipboard {
            socket: socket.to_string(),
            hub,
        }
    }
}

/// The clipboard of the host the compositor captures, for the `clipboard_*_app` calls of other
/// threads: the compositor thread, which owns the host session, fills it when the host connects
/// and empties it when the host goes.
///
/// A host that comes back on the same socket, as a restarted GNOME Shell does, gets a new hub,
/// and the watch of the one before goes over to it: the caller keeps its watch armed while the
/// socket answers, so it would never arm one on the new hub itself.
#[derive(Default)]
pub(crate) struct HostSlot {
    host: Mutex<Option<HostClipboard>>,
    /// The socket of the host that went last, and the watch its hub had.
    departed: Mutex<Option<(String, Arc<dyn SelectionWatch>)>>,
}

impl HostSlot {
    /// Make `host` the connected host, or none. The watch of the host that goes is kept with its
    /// socket, and armed on the next host on that socket whose session carries the clipboard: a
    /// restarted GNOME Shell comes back on its socket with a new hub, and the caller, whose watch
    /// stays armed while the socket answers, never arms another itself.
    pub(crate) fn set(&self, host: Option<HostClipboard>) {
        let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
        let mut departed = self.departed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = slot.take()
            && let Some(watch) = old.hub.as_ref().and_then(|hub| hub.lock().watch.clone())
        {
            *departed = Some((old.socket, watch));
        }
        if let Some(new) = &host
            && let Some(hub) = &new.hub
            && departed
                .as_ref()
                .is_some_and(|(socket, _)| same_socket(socket, &new.socket))
            && let Some((_, watch)) = departed.take()
        {
            hub.watch(watch);
        }
        *slot = host;
    }

    /// The hub that carries the clipboard of the app compositor on `socket`: None where that is
    /// not the connected host, or where the host's session carries no clipboard; an error while
    /// no host is connected.
    pub(crate) fn hub_for(&self, socket: &str) -> Result<Option<Arc<Hub>>, String> {
        let slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
        let host = slot.as_ref().ok_or("no host compositor is connected")?;
        Ok(host
            .hub
            .clone()
            .filter(|_| same_socket(&host.socket, socket)))
    }

    /// Stop the host hub's watch, as the process ends.
    pub(crate) fn unwatch(&self) {
        *self.departed.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hub) = slot.as_ref().and_then(|h| h.hub.as_ref()) {
            hub.unwatch();
        }
    }
}

/// Whether two socket paths name one socket: the host is named by an absolute path or by a name
/// under `XDG_RUNTIME_DIR`, and the caller may spell it the other way, so the files are compared,
/// and the spellings only where either cannot be resolved.
fn same_socket(a: &str, b: &str) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// What the watch is to be told of a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Report {
    /// The owner changed: its types, none for nothing held.
    Copy,
    /// The clipboard may hold something else, though nobody is known to have copied.
    Look,
}

/// The clipboard's owner as Mutter's `SelectionOwnerChanged` signals tell it, folded one by one
/// so that a burst of them is reported once, as what it came to.
///
/// When an owner goes, Mutter's clipboard manager puts its own copy of the selection in its place,
/// under one type ([`KEPT_MIMES`]) and without the type that marked a password as one, so a
/// password would come back as plain text. Mutter sets that copy synchronously inside the change
/// that drops the owner, and the session hears of each change before the manager does, so its
/// signals are the owner going (no types), then the copy, with nothing between: the owner after a
/// marked one went, offering only the type Mutter keeps it under, is that copy and reads as
/// nothing. A session Mutter enables is told of the owner it holds, so the next session is seeded
/// from the hub with what this one left ([`Owner::carried`]): the copy found there reads as
/// nothing too, and so does one found after a password the last session saw as the owner. The
/// rule mirrors Mutter's private table rather than any interface, and it has two
/// gaps, both on the safe side: where Mutter's fetch had not finished there is no copy, and a
/// person's next copy offering that one type alone reads as nothing too; and Mutter 46 does not
/// cancel the fetch from an earlier owner, which may land late and become the copy of a later
/// selection, so that what is hidden is another text, never a password shown.
#[derive(Default)]
struct Owner {
    /// This session owns the selection.
    own: bool,
    /// The types the selection offers.
    mimes: Vec<String>,
    /// Which next change of owner may be Mutter's copy of a password, while one may be.
    secret_kept: Option<Kept>,
    /// The owner is what may be Mutter's copy of a password, which read as nothing.
    hidden: Option<Kept>,
    report: Option<Report>,
    /// Counts the changes folded in, so a read can tell whether one came while it was served.
    changes: u64,
}

impl Owner {
    /// Fold in one change of owner, to one offering `mimes`; `own` where it is this session.
    fn changed(&mut self, mimes: Vec<String>, own: bool) {
        let before = std::mem::replace(&mut self.mimes, mimes);
        let secret_kept = self.secret_kept.take();
        let hidden = self.hidden.take();
        self.changes += 1;
        self.own = own;
        self.report = (!own).then_some(Report::Copy);
        if own {
            return;
        }
        if self.mimes.is_empty() {
            self.secret_kept = if is_secret(&before) {
                kept_mime(&before).map(Kept::Under)
            } else {
                hidden.or(secret_kept.filter(|_| before.is_empty()))
            };
        } else if secret_kept.is_some_and(|kept| kept.may_be_copy(&self.mimes)) {
            self.mimes.clear();
            self.hidden = secret_kept;
        }
    }

    /// Which owner may be Mutter's copy of a password for a session that starts now: Mutter
    /// announces the owner it holds to a session it enables, so where the owner is a password, or
    /// the copy of one that read as nothing, that copy may be what the next session finds.
    fn carried(&self) -> Option<Kept> {
        self.secret_kept.or(self.hidden).or_else(|| {
            is_secret(&self.mimes)
                .then(|| kept_mime(&self.mimes))
                .flatten()
                .map(Kept::Under)
        })
    }

    /// Changes of owner were dropped, so who owns the selection is not known: it reads as nothing
    /// until the next change, which may be Mutter's copy of a password that went meanwhile.
    fn lost(&mut self) {
        self.mimes.clear();
        self.own = false;
        self.changes += 1;
        self.secret_kept = Some(Kept::Unknown);
        self.hidden = None;
        self.report = Some(Report::Look);
    }
}

/// What a session's signals and the hub have for the worker.
enum Event {
    Owner {
        mimes: Vec<String>,
        own: bool,
    },
    Transfer {
        mime: String,
        serial: u32,
    },
    /// Changes of owner were dropped here ([`SIGNALS_MAX`]).
    Lost,
    /// The hub has a change or a read for Mutter.
    Work,
    Ended,
}

/// The clipboard methods of Mutter's session, and its signals in the order it sent them. Each
/// call returns with the signals sent before its reply queued.
trait Bus {
    /// `EnableClipboard`, taking the selection with `mimes` at once where there are any.
    fn enable(&mut self, mimes: &[String]) -> Result<(), String>;
    /// `SetSelection`; no mimes drop this session's selection.
    fn select(&mut self, mimes: &[String]) -> Result<(), String>;
    /// `SelectionRead`: the pipe the selection's content comes through.
    fn read(&mut self, mime: &str) -> Result<OwnedFd, String>;
    /// `SelectionWrite`: the pipe the content asked for under `serial` goes into.
    fn transfer(&mut self, serial: u32) -> Result<OwnedFd, String>;
    /// `SelectionWriteDone` for `serial`, to be called from any thread.
    fn finisher(&self, serial: u32) -> Box<dyn FnOnce(bool) + Send>;
    /// The next event. Without `wait`, None where nothing is there yet. Once the session is
    /// closed, the signals already there, then `Ended`.
    fn next(&mut self, hub: &Hub, link: &Arc<Link>, wait: bool) -> Option<Event>;
    /// The next signal already there.
    fn ready(&mut self) -> Option<Event>;
}

/// The worker of one session: enables its clipboard once it is wanted, then carries changes,
/// reads, and pastes until the session ends.
fn carry(hub: &Arc<Hub>, link: &Arc<Link>, bus: impl Bus) {
    if hub.wait_wanted(link) {
        let mut worker = Worker {
            hub,
            link,
            bus,
            owner: Owner {
                secret_kept: hub.lock().secret_kept,
                ..Owner::default()
            },
            offered: None,
            pastes: Arc::default(),
            ended: false,
        };
        match worker.begin() {
            Ok(()) => {
                println!("[HostCapture] Mutter's session carries the clipboard.");
                while worker.step() {}
            }
            Err(e) if !worker.ended => hub.refuse(link, e),
            Err(_) => {}
        }
    }
    hub.detach(link);
}

struct Worker<'a, B: Bus> {
    hub: &'a Arc<Hub>,
    link: &'a Arc<Link>,
    bus: B,
    owner: Owner,
    /// The selection Mutter was last given.
    offered: Option<Offer>,
    /// How many pastes are being served.
    pastes: Arc<AtomicUsize>,
    ended: bool,
}

impl<B: Bus> Worker<'_, B> {
    /// Enable the clipboard, taking the selection at once with a write still waiting for Mutter.
    /// Otherwise what this side offered went with the session before, and what the desktop holds
    /// now was there before this session: no copy to report, only something to look at.
    fn begin(&mut self) -> Result<(), String> {
        if let Some((no, Todo::Offer, Some(offer))) = self.hub.todo(self.link) {
            let enabled = self.offer(&offer, true);
            self.drain();
            if !self.ended {
                self.hub.settled(self.link, no, enabled.clone());
            }
            return enabled;
        }
        let enabled = self.bus.enable(&[]);
        self.drain();
        enabled?;
        if !self.owner.own {
            self.owner.report = Some(Report::Look);
        }
        Ok(())
    }

    /// One event, or, once no more are there, the report of those before, which waits for a
    /// change of this side's still under way. False once the session has ended.
    fn step(&mut self) -> bool {
        match self
            .bus
            .next(self.hub, self.link, self.owner.report.is_none())
        {
            Some(Event::Work) => self.work(),
            Some(event) => self.event(event),
            None => {
                if let Some(report) = self.owner.report.take() {
                    if self
                        .hub
                        .desktop_holds(self.link, self.owner.mimes.clone(), report)
                    {
                        self.offered = None;
                    } else if self.hub.has_work(self.link) {
                        self.owner.report = Some(report);
                    }
                }
            }
        }
        !self.ended
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Owner { mimes, own } => {
                self.owner.changed(mimes, own);
                self.hub.keep_secret(self.link, self.owner.carried());
            }
            Event::Lost => {
                self.owner.lost();
                self.hub.keep_secret(self.link, self.owner.carried());
            }
            Event::Transfer { mime, serial } => self.paste(mime, serial),
            Event::Work => {}
            Event::Ended => self.ended = true,
        }
    }

    /// Take in the signals a call left queued.
    fn drain(&mut self) {
        while let Some(event) = self.bus.ready() {
            self.event(event);
        }
    }

    /// The hub's change, or else its read. A change the session ended under stays with the hub.
    fn work(&mut self) {
        if let Some((no, todo, ours)) = self.hub.todo(self.link) {
            let outcome = match (todo, ours) {
                (Todo::Offer, Some(offer)) => self.offer(&offer, false),
                _ => self.clear(),
            };
            self.drain();
            if !self.ended {
                self.hub.settled(self.link, no, outcome);
            }
            return;
        }
        if std::mem::take(&mut self.hub.lock().recheck) && !self.owner.own {
            self.owner.report.get_or_insert(Report::Look);
            return;
        }
        let read = self.hub.lock().read.take();
        if let Some(request) = read {
            let _ = request.reply.try_send(self.read(&request));
        }
    }

    /// Serve `request` where the selection is still the one its caller was told of: no change of
    /// owner is waiting to be reported, and none came before Mutter's reply, which it sends after
    /// the signal of any change made before it served the read.
    fn read(&mut self, request: &ReadRequest) -> Result<Option<OwnedFd>, String> {
        self.drain();
        if self.owner.report.is_some() || self.hub.lock().shown != request.shown {
            return Ok(None);
        }
        let changes = self.owner.changes;
        let fd = self.bus.read(&request.mime);
        self.drain();
        fd.map(|fd| (self.owner.changes == changes).then_some(fd))
    }

    /// Take the selection with `offer`, as part of enabling the clipboard where `enable`: Mutter
    /// announces that change of owner to every session but the one it enables. Pastes are served
    /// from `offer` once Mutter took it, and from nothing where the call failed: Mutter may still
    /// hold this side's selection before, whose bytes the hub dropped with the failed write, or
    /// have taken this one after a deadline.
    fn offer(&mut self, offer: &Offer, enable: bool) -> Result<(), String> {
        let mimes = offer.mimes();
        self.offered = None;
        if enable {
            self.bus.enable(&mimes)?;
            self.owner.changed(mimes, true);
            self.hub.keep_secret(self.link, self.owner.carried());
        } else {
            self.bus.select(&mimes)?;
        }
        self.offered = Some(offer.clone());
        Ok(())
    }

    /// Drop this session's selection.
    fn clear(&mut self) -> Result<(), String> {
        self.offered = None;
        self.bus.select(&[])
    }

    /// Serve `mime` of this side's selection on a thread of its own. A type it does not have, one
    /// paste too many at once, and one no thread could be started for get an end of data right
    /// away. A transfer Mutter refuses is
    /// one a newer selection canceled, and nobody waits for it.
    fn paste(&mut self, mime: String, serial: u32) {
        let Ok(fd) = self.bus.transfer(serial) else {
            return;
        };
        let done = Finish(Some(self.bus.finisher(serial)));
        let offer = self
            .offered
            .clone()
            .filter(|o| o.get(&mime).is_some())
            .filter(|_| self.pastes.load(Ordering::Acquire) < PASTES_MAX);
        let Some(offer) = offer else {
            drop(fd);
            done.done(false);
            return;
        };
        let serving = Serving::begin(&self.pastes);
        let _ = std::thread::Builder::new()
            .name("pf-mutter-paste".into())
            .spawn(move || serve(&offer, &mime, fd, done, serving));
    }
}

/// Write `mime` of `offer` into a paster's pipe and tell Mutter how it went, once the pipe is
/// closed and the paster has seen the end of the data. The paste stops counting before the
/// paster sees that end, so a paster that has its data holds no room.
fn serve(offer: &Offer, mime: &str, fd: OwnedFd, done: Finish, serving: Serving) {
    let data = offer.get(mime).unwrap_or_default();
    let sent = write_fd_all(&fd, data, IO_TIMEOUT).is_ok();
    drop(serving);
    drop(fd);
    done.done(sent);
}

/// Mutter's `SelectionWriteDone` for one paste, sent as failed where it was dropped unsent: a
/// paste whose thread could not be started still ends for Mutter and its paster.
struct Finish(Option<Box<dyn FnOnce(bool) + Send>>);

impl Finish {
    fn done(mut self, sent: bool) {
        if let Some(done) = self.0.take() {
            done(sent);
        }
    }
}

impl Drop for Finish {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() {
            done(false);
        }
    }
}

/// One paste being served, counted until dropped.
struct Serving(Arc<AtomicUsize>);

impl Serving {
    fn begin(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Serving(count.clone())
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// [`Bus`] over the session's own D-Bus connection.
struct MutterBus {
    remote: Proxy<'static>,
    signals: Signals,
    /// Wakes a call at its deadline ([`deadlines`]); none where its thread could not start.
    deadline: Option<mpsc::Sender<(Instant, Waker)>>,
}

/// A thread that wakes the waker it was last handed once its instant has passed, until the
/// sender is dropped: the worker's calls follow one another, so one deadline is pending at a time.
fn deadlines() -> Option<mpsc::Sender<(Instant, Waker)>> {
    let (tx, rx) = mpsc::channel::<(Instant, Waker)>();
    std::thread::Builder::new()
        .name("pf-mutter-clip-deadline".into())
        .spawn(move || {
            let mut next: Option<(Instant, Waker)> = None;
            loop {
                let got = match &next {
                    None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                    Some((at, _)) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
                };
                match got {
                    Ok(deadline) => next = Some(deadline),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some((_, waker)) = next.take() {
                            waker.wake();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        })
        .ok()?;
    Some(tx)
}

/// The session's signals: one stream of them all, since two would lose the order between a change
/// of owner and the transfers that follow it.
struct Signals {
    stream: SignalStream<'static>,
    queue: VecDeque<Event>,
    ended: bool,
}

impl Signals {
    /// Queue every signal that is there, and have `cx` woken for the next.
    fn gather(&mut self, cx: &mut Context<'_>) {
        while !self.ended {
            let event = match Pin::new(&mut self.stream).poll_next(cx) {
                Poll::Pending => return,
                Poll::Ready(Some(message)) => signal(&message),
                Poll::Ready(None) => Some(Event::Ended),
            };
            let Some(event) = event else { continue };
            self.ended = matches!(event, Event::Ended);
            if self.queue.len() < SIGNALS_MAX {
                self.queue.push_back(event);
            } else if matches!(event, Event::Owner { .. })
                && !matches!(self.queue.back(), Some(Event::Lost))
            {
                self.queue.push_back(Event::Lost);
            }
        }
    }
}

/// The event a signal of Mutter's session stands for, if it concerns the clipboard.
fn signal(message: &Message) -> Option<Event> {
    let header = message.header();
    match header.member()?.as_str() {
        "SelectionOwnerChanged" => {
            let (options,): (HashMap<String, OwnedVariant>,) = message.body().deserialize().ok()?;
            Some(owner_event(&options))
        }
        "SelectionTransfer" => {
            let (mime, serial) = message.body().deserialize().ok()?;
            Some(Event::Transfer { mime, serial })
        }
        "Closed" => Some(Event::Ended),
        _ => None,
    }
}

/// The owner a `SelectionOwnerChanged` signal names; without types nothing is copied.
fn owner_event(options: &HashMap<String, OwnedVariant>) -> Event {
    let mut mimes = Vec::new();
    if let Some(v) = options.get("mime-types") {
        strings(v, &mut mimes);
    }
    Event::Owner {
        mimes,
        own: matches!(
            options.get("session-is-owner").map(|v| &**v),
            Some(Variant::Bool(true))
        ),
    }
}

/// The strings in `v`: Mutter documents an array of them and sends a structure holding one.
fn strings(v: &Variant<'_>, out: &mut Vec<String>) {
    match v {
        Variant::Str(s) if out.len() < MIMES_MAX => out.push(s.to_string()),
        Variant::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Variant::Structure(s) => s.fields().iter().for_each(|v| strings(v, out)),
        Variant::Variant(v) => strings(v, out),
        _ => {}
    }
}

impl MutterBus {
    fn new(remote: Proxy<'static>) -> Result<Self, String> {
        let stream = zbus::block_on(remote.receive_all_signals()).map_err(|e| e.to_string())?;
        Ok(MutterBus {
            remote,
            signals: Signals {
                stream,
                queue: VecDeque::new(),
                ended: false,
            },
            deadline: deadlines(),
        })
    }

    /// Call `method`, gathering signals until the reply is in and once more after it; a reply not
    /// in by [`CALL_TIMEOUT`] fails the call.
    fn call<B>(&mut self, method: &'static str, body: &B) -> Result<Message, String>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        let Self {
            remote,
            signals,
            deadline,
        } = self;
        let at = Instant::now() + CALL_TIMEOUT;
        let mut armed = false;
        zbus::block_on(async {
            let mut reply = pin!(remote.call_method(method, body));
            std::future::poll_fn(|cx| {
                signals.gather(cx);
                if let Poll::Ready(reply) = reply.as_mut().poll(cx) {
                    signals.gather(cx);
                    return Poll::Ready(reply.map_err(|e| e.to_string()));
                }
                if Instant::now() >= at {
                    return Poll::Ready(Err("no reply in time".into()));
                }
                if !armed && let Some(deadline) = deadline {
                    armed = deadline.send((at, cx.waker().clone())).is_ok();
                }
                Poll::Pending
            })
            .await
        })
        .map_err(|e| format!("Mutter {method}: {e}"))
    }

    fn call_with_mimes(&mut self, method: &'static str, mimes: &[String]) -> Result<(), String> {
        let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
        if !mimes.is_empty() {
            options.insert("mime-types", Variant::from(mimes.to_vec()));
        }
        self.call(method, &(options,)).map(drop)
    }

    fn call_for_pipe<B>(&mut self, method: &'static str, body: &B) -> Result<OwnedFd, String>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        let fd: zbus::OwnedFd = self
            .call(method, body)?
            .body()
            .deserialize()
            .map_err(|e| format!("Mutter {method}: {e}"))?;
        Ok(fd.into())
    }
}

impl Bus for MutterBus {
    fn enable(&mut self, mimes: &[String]) -> Result<(), String> {
        self.call_with_mimes("EnableClipboard", mimes)
    }

    fn select(&mut self, mimes: &[String]) -> Result<(), String> {
        self.call_with_mimes("SetSelection", mimes)
    }

    fn read(&mut self, mime: &str) -> Result<OwnedFd, String> {
        self.call_for_pipe("SelectionRead", &(mime,))
    }

    fn transfer(&mut self, serial: u32) -> Result<OwnedFd, String> {
        self.call_for_pipe("SelectionWrite", &(serial,))
    }

    fn finisher(&self, serial: u32) -> Box<dyn FnOnce(bool) + Send> {
        let remote = self.remote.clone();
        Box::new(move |sent| {
            let _ = zbus::block_on(remote.call_noreply("SelectionWriteDone", &(serial, sent)));
        })
    }

    /// The waker is stored before the checks, so a change the hub makes right after them still
    /// wakes this wait.
    fn next(&mut self, hub: &Hub, link: &Arc<Link>, wait: bool) -> Option<Event> {
        if let Some(event) = self.signals.queue.pop_front() {
            return Some(event);
        }
        let signals = &mut self.signals;
        zbus::block_on(std::future::poll_fn(|cx| {
            *link.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
            if link.stopped() || signals.ended {
                signals.gather(cx);
                return Poll::Ready(Some(signals.queue.pop_front().unwrap_or(Event::Ended)));
            }
            if hub.has_work(link) {
                return Poll::Ready(Some(Event::Work));
            }
            signals.gather(cx);
            match signals.queue.pop_front() {
                None if wait => Poll::Pending,
                event => Poll::Ready(event),
            }
        }))
    }

    fn ready(&mut self) -> Option<Event> {
        self.signals.gather(&mut Context::from_waker(Waker::noop()));
        self.signals.queue.pop_front()
    }
}

#[cfg(test)]
#[path = "mutterclip_tests.rs"]
mod tests;
