/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The clipboard this device and the session share.
//!
//! What is copied on either side is put on the clipboard of the other: text, formatted text with its
//! plain text, and pictures. All of the device's side runs on a thread of its own, since an
//! application may take seconds to hand over what it copied, and a picture has to be decoded or
//! packed: [`ClipboardBridge`] leaves it orders, and it leaves the session's end ([`ClipboardSession`]) what
//! goes up. Both hold the newest copy alone, so that copies made faster than they are taken do not
//! pile up.
//!
//! The thread looks for a copy only while a session is open, and reads one only once the system says
//! that there is a new one ([`crate::clipboard_local`]). What it put there itself is no copy; where
//! the system does not tell whose a change was, its content does.
//!
//! What may cross is said by [`ClipboardPolicy`]; until the server has said what it allows, a copy
//! waits. Copies cross by themselves only while a window of the session has the focus: the last one
//! made on either side meanwhile crosses as one gets it. What this device's user copied without the
//! session's focus wins over all that the session copied in that time, whichever came later: it was
//! made to be pasted, there or here. Copies of files are left alone; a paste in the session that comes
//! after files is told so. A program may mark a copy as nobody's to keep: password managers do, and a
//! browser's private window does with all it copies. Text alone that is marked may be a password: this
//! device's stays here, and the session's stays off the clipboard until its user asks for it, and is
//! taken back from there as soon as the session lets go of it, another begins, or the program ends.
//! A picture or formatted text is none, and crosses as any other, the mark with it.
//!
//! A clipboard another program holds just then is read again a moment later, and a copy that did not
//! reach the session may be sent again. [`ClipboardBridge::way`] says whether a copy is on its way or
//! was lost, for a paste to wait for it or be dropped. Each session has a number and a way up of its
//! own, so that what is left of the last one neither gets nor changes what is the next one's.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
use arboard::Clipboard;
use parking_lot::{Condvar, Mutex};
use selkies_client_core::input::copies::Outgoing;
use selkies_client_core::input::{ClipboardContent, ClipboardPayload};
use tokio::sync::watch;

use crate::keep::cut;
use crate::picture::{self, Picture};

/// How often a new copy is looked for while a session is open.
const LOOK: Duration = Duration::from_millis(100);
/// How long the thread has to hand the clipboard over as the application ends.
const ENDING: Duration = Duration::from_millis(500);
/// How long a clipboard that cannot be read just then is tried again.
const OCCUPIED: Duration = Duration::from_secs(5);
/// How long after the focus left the session's windows a copy made in it is still put here at once: its
/// user may have copied it, and gone to paste it, faster than it came.
const LEFT: Duration = Duration::from_secs(1);
/// How much of a text the interface shows.
const SHOWN: usize = 256 * 1024;

/// The text on the clipboard of the system, for a paste into the client's own fields.
#[must_use]
pub fn read_text_once() -> Option<String> {
    #[cfg(target_os = "linux")]
    if let Some(link) = crate::clipboard_wayland::link() {
        return link.text().ok().filter(|text| !text.is_empty());
    }
    #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
    {
        Clipboard::new().ok()?.get_text().ok()
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        crate::clipboard_phone::text()
    }
    #[cfg(target_family = "wasm")]
    {
        None
    }
}

/// Puts `text` on the clipboard of the system, or says why it is not there.
pub fn write_text_once(text: String) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if let Some(link) = crate::clipboard_wayland::link() {
        return link.put_text(&text);
    }
    #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
    {
        Clipboard::new()
            .and_then(|mut held| held.set_text(text))
            .map_err(|err| err.to_string())
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        crate::clipboard_phone::put(text)
    }
    #[cfg(target_family = "wasm")]
    {
        drop(text);
        Err("the clipboard is out of reach here".to_owned())
    }
}

/// What may cross.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClipboardPolicy {
    /// This device's copies may go to the session.
    pub send: bool,
    /// The session's copies may come here.
    pub receive: bool,
    /// They do so by themselves, and not only when asked.
    pub seamless: bool,
    /// Pictures too.
    pub pictures: bool,
    /// The session takes the line ends of Windows.
    pub crlf: bool,
    /// A window of the session has the focus. Without it nothing copied here is looked at, as it is not
    /// for the session, and what is copied there waits.
    pub focused: bool,
}

/// What is on a device's clipboard.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Copied {
    /// Plain text.
    Text(String),
    /// Markup, and the text under it.
    Formatted {
        /// The markup.
        html: String,
        /// The text.
        text: String,
    },
    /// A picture.
    Picture(Picture),
    /// Files of this device.
    Files(Vec<PathBuf>),
}

/// Why a clipboard was not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unread {
    /// Another program holds it, or did not answer: it may be read in a moment.
    Occupied,
    /// What is there does not cross, and why.
    Unfit(String),
    /// Files are there, which go into a session as files and by no paste.
    Files,
}

/// A device's clipboard.
pub trait Local {
    /// Whether something was copied since the last look, which costs next to nothing.
    fn changed(&mut self) -> bool;
    /// What is there now, a picture only where `pictures` are wanted; `None` where there is nothing, or
    /// it is text that the program that copied it wants left alone.
    fn read(&mut self, pictures: bool) -> Result<Option<Copied>, Unread>;
    /// Whether the program marked what was last read as nobody's to keep.
    fn concealed(&self) -> bool {
        false
    }
    /// Puts `copy` there, marked for others to leave alone where it is a `secret`; the change that
    /// makes is not reported by [`Local::changed`].
    fn write(&mut self, copy: &Copied, secret: bool) -> Result<(), String>;
    /// Whether `copy` is still what is there, put there by [`Local::write`].
    fn holds(&mut self, copy: &Copied) -> bool;
    /// Leaves nothing there.
    fn clear(&mut self);
}

/// What a paste is to do about this device's last copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// The session has it, or there is none for it.
    Clear,
    /// It is about to be read, is being read, or is on its way.
    Busy,
    /// It did not get there, so that a paste would paste what was there before.
    Lost,
}

/// What the user asked for.
#[derive(Debug)]
enum Asked {
    /// Text for this device's clipboard.
    Put(String),
    /// The secret held back, for this device's clipboard.
    PutSecret(String),
    /// Files for this device's clipboard, unless something was put there since it had changed so many
    /// times.
    PutFiles(Vec<PathBuf>, Option<u64>),
    /// Text for the session's clipboard.
    Send(String),
}

/// What the thread is left, the newest of each.
#[derive(Debug, Default)]
struct Orders {
    /// The number of the session they are of.
    session: u64,
    policy: Option<ClipboardPolicy>,
    /// The policy lets a copy go that waited, and nothing was made of it yet.
    fresh: bool,
    asked: Option<Asked>,
    came: Option<ClipboardPayload>,
    /// A session has begun, which has none of this device's copies.
    begun: bool,
    /// The session let go of its secret, or has another, which is not put here.
    let_go: bool,
    /// The last copy did not reach the session, and why.
    unsent: Option<String>,
    /// The number of the last copy whose way to the session is over.
    settled: u64,
    ended: bool,
}

/// The way of this device's copies to the session of a number, which no other's go.
#[derive(Debug)]
struct Out {
    session: u64,
    copies: watch::Sender<Option<Outgoing>>,
}

impl Default for Out {
    fn default() -> Self {
        Self {
            session: 0,
            copies: watch::Sender::new(None),
        }
    }
}

#[derive(Debug, Default)]
struct Shared {
    out: Mutex<Out>,
    orders: Mutex<Orders>,
    left: Condvar,
    /// The secret held back.
    secret: Mutex<Option<String>>,
    /// Why a copy did not get where it was to go.
    failed: Mutex<Option<Failure>>,
    /// A copy of this device's is being read, or waits to be.
    reads: AtomicBool,
    /// The session's copies do not come here, by the server's word or the user's.
    shut: AtomicBool,
    /// How often this device's clipboard has changed, by whomever.
    changes: AtomicU64,
    /// The files that were to be put on it, and whether they are there.
    files: Mutex<Option<(Vec<PathBuf>, bool)>>,
    /// The last copy did not get to the session.
    lost: AtomicBool,
    /// The last copy was of files, and no paste was told so yet.
    only_files: AtomicBool,
    /// The number of the last copy whose way to the session is over.
    settled: AtomicU64,
}

/// A copy that did not get where it was to go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// A picture is not on this device's clipboard, and why.
    PictureNotPut(String),
    /// Something else is not on this device's clipboard, and why.
    NotPut(String),
    /// It did not go to the session, and why.
    NotSent(String),
    /// Files were copied, and a paste into the session finds what was there before.
    Files,
}

impl Shared {
    fn leave(&self, order: impl FnOnce(&mut Orders)) {
        order(&mut self.orders.lock());
        self.left.notify_one();
    }

    /// The orders left, waited for where there are none: until the next look where it `looks`, else
    /// for as long as it takes.
    fn next(&self, looks: bool) -> Orders {
        let mut orders = self.orders.lock();
        let came = orders.came.is_some() && orders.policy.is_some();
        let flagged = orders.begun
            || orders.let_go
            || orders.unsent.is_some()
            || orders.fresh
            || orders.ended;
        if !(came || flagged || orders.asked.is_some()) {
            if looks {
                self.left.wait_for(&mut orders, LOOK);
            } else {
                self.left.wait(&mut orders);
            }
        }
        if orders.fresh {
            // With the orders still held, so that nobody sees neither.
            self.reads.store(true, Ordering::Release);
        }
        // What came before the policy waits for it.
        let came = orders.policy.and_then(|_| orders.came.take());
        Orders {
            session: orders.session,
            policy: orders.policy,
            fresh: std::mem::take(&mut orders.fresh),
            asked: orders.asked.take(),
            came,
            begun: std::mem::take(&mut orders.begun),
            let_go: std::mem::take(&mut orders.let_go),
            unsent: orders.unsent.take(),
            settled: self.settled.load(Ordering::Acquire),
            ended: orders.ended,
        }
    }
}

/// What tells one copy from another: of formatted text its plain text, as systems wrap the markup.
fn print(copy: &Copied) -> u64 {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let mut hasher = DefaultHasher::new();
    match copy {
        Copied::Formatted { text, .. } if !text.is_empty() => (1, lines(text)).hash(&mut hasher),
        Copied::Text(text) => (0, lines(text)).hash(&mut hasher),
        copy => copy.hash(&mut hasher),
    }
    hasher.finish()
}

/// Text with the line ends the session's programs write.
fn lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Text with the line ends this device's programs write.
fn local_lines(text: String) -> String {
    if cfg!(windows) {
        lines(&text).replace('\n', "\r\n")
    } else {
        text
    }
}

/// What passes between a device's clipboard and a session.
struct Exchange<L> {
    local: L,
    shared: Arc<Shared>,
    /// Whether a window of the session had the focus, and since when none has.
    focused: bool,
    left: Option<Instant>,
    /// Something was copied here while none had it, which counts for more than what a program copies in
    /// the session meanwhile.
    ours: bool,
    /// The last copy of the session's that came meanwhile.
    kept: Option<ClipboardPayload>,
    /// The number of the last copy that was offered.
    number: u64,
    /// What both clipboards hold.
    same: Option<u64>,
    /// Something here was not offered to the session yet.
    waits: bool,
    /// Since when it could not be read.
    occupied: Option<Instant>,
    /// The secret put here.
    secret: Option<Copied>,
}

impl<L: Local> Exchange<L> {
    fn new(local: L, shared: Arc<Shared>) -> Self {
        Self {
            local,
            shared,
            focused: false,
            left: None,
            ours: false,
            kept: None,
            number: 0,
            same: None,
            waits: false,
            occupied: None,
            secret: None,
        }
    }

    /// Looks for a copy made here, and returns whether one is to be read now: one made before the
    /// focus left is, though it is gone by then.
    fn look(&mut self, orders: &Orders) -> bool {
        if orders.begun {
            (self.same, self.waits) = (None, true);
        }
        let policy = orders.policy.unwrap_or_default();
        if self.local.changed() {
            self.shared.changes.fetch_add(1, Ordering::AcqRel);
            if !self.focused {
                (self.ours, self.kept) = (true, None);
            }
            if self.occupied.take().is_some() && !policy.focused {
                // The one that was to be read is no longer there.
                self.shared.lost.store(true, Ordering::Release);
            }
            self.waits = true;
        }
        let now = policy.focused || orders.fresh || self.occupied.is_some();
        self.waits && now && policy.send && policy.seamless
    }

    fn step(&mut self, orders: Orders) -> Result<(), Failure> {
        let reads = self.look(&orders);
        if reads {
            self.shared.lost.store(false, Ordering::Release);
        }
        self.shared.reads.store(reads, Ordering::Release);
        let done = self.act(orders, reads);
        let waits = reads && self.waits;
        self.shared.reads.store(waits, Ordering::Release);
        done
    }

    fn act(&mut self, orders: Orders, reads: bool) -> Result<(), Failure> {
        let policy = orders.policy.unwrap_or_default();
        let moved_on = orders.begun || orders.let_go || orders.came.is_some();
        if moved_on {
            self.take_back();
        }
        if orders.policy.is_some() && !policy.send && self.number > orders.settled {
            // One that is still on its way ends there, and goes once it may again.
            self.shared.out.lock().copies.send_replace(None);
            self.shared.settled.fetch_max(self.number, Ordering::AcqRel);
            (self.same, self.waits) = (None, true);
        }
        let mut done = Ok(());
        if let Some(why) = orders.unsent {
            self.same = None;
            done = Err(Failure::NotSent(why));
        }
        if orders.let_go || orders.came.is_some() {
            // Until it is put here, this device's copy is not what the session has.
            self.same = None;
        }
        if orders.begun || orders.let_go {
            self.kept = None;
        }
        done = done.and(self.welcome(orders.came, policy));
        done = done.and(self.answer(orders.asked, policy, orders.session));
        if self.waits && reads {
            self.waits = false;
            let offered = self.offer(policy, orders.session);
            if offered.is_err() {
                self.shared.lost.store(true, Ordering::Release);
            }
            done = done.and(offered);
        }
        done
    }

    /// Puts the session's last copy here, or keeps it until a window of the session has the focus,
    /// unless something is copied here before.
    fn welcome(
        &mut self,
        came: Option<ClipboardPayload>,
        policy: ClipboardPolicy,
    ) -> Result<(), Failure> {
        if policy.focused != self.focused {
            self.focused = policy.focused;
            self.left = (!policy.focused).then(Instant::now);
            self.ours &= !policy.focused;
        }
        let new = came.is_some();
        if new && self.ours {
            log::debug!(target: "clipboard", "a copy of the session's gives way to one made here since it had the focus");
        }
        if let Some(came) = came.filter(|_| !self.ours) {
            self.kept = Some(came);
        }
        if !(policy.receive && policy.seamless) {
            self.kept = None;
        }
        let just_left = self.left.is_some_and(|left| left.elapsed() < LEFT);
        if !(policy.focused || just_left) {
            if new && self.kept.is_some() {
                log::debug!(target: "clipboard", "a copy of the session's waits for the focus");
            }
            return Ok(());
        }
        let Some(came) = self.kept.take() else {
            return Ok(());
        };
        self.receive(&came, policy.pictures)
    }

    fn answer(
        &mut self,
        asked: Option<Asked>,
        policy: ClipboardPolicy,
        session: u64,
    ) -> Result<(), Failure> {
        match asked {
            Some(Asked::Put(text)) => self.put(&Copied::Text(local_lines(text)), false),
            Some(Asked::PutSecret(text)) => {
                let secret = Copied::Text(text);
                self.put(&secret, true)?;
                self.secret = Some(secret);
                Ok(())
            }
            Some(Asked::PutFiles(files, since)) => {
                let now = self.shared.changes.load(Ordering::Acquire);
                if since.is_some_and(|since| since != now) {
                    *self.shared.files.lock() = Some((files, false));
                    return Ok(());
                }
                self.put(&Copied::Files(files.clone()), false)?;
                // The user chose them over what was copied on either side meanwhile.
                (self.ours, self.kept) = (false, None);
                *self.shared.files.lock() = Some((files, true));
                Ok(())
            }
            Some(Asked::Send(text)) if policy.send => {
                self.same = Some(print(&Copied::Text(text.clone())));
                self.send(ClipboardPayload::text(text), session);
                Ok(())
            }
            Some(Asked::Send(_)) | None => Ok(()),
        }
    }

    /// Leaves `copy` to go to `session`, unless another has begun since: this one is not for that.
    fn send(&mut self, copy: ClipboardPayload, session: u64) {
        self.number += 1;
        let number = self.number;
        let out = self.shared.out.lock();
        if out.session == session {
            out.copies.send_replace(Some(Outgoing { number, copy }));
        }
    }

    /// Puts what was copied in the session on this device's clipboard.
    fn receive(&mut self, came: &ClipboardPayload, pictures: bool) -> Result<(), Failure> {
        let copy = match came.content().map_err(|e| Failure::NotPut(e.to_string()))? {
            ClipboardContent::Text(text) if text.is_empty() => return Ok(()),
            ClipboardContent::Text(text) => Copied::Text(local_lines(text)),
            ClipboardContent::Formatted { html, text } => Copied::Formatted {
                html,
                text: local_lines(text),
            },
            ClipboardContent::Picture { .. } if !pictures => return Ok(()),
            ClipboardContent::Picture { data, .. } => {
                Copied::Picture(picture::read(&data).map_err(Failure::PictureNotPut)?)
            }
        };
        self.put(&copy, came.secret)?;
        log::debug!(target: "clipboard", "a copy of the session's is on this device's clipboard");
        Ok(())
    }

    fn put(&mut self, copy: &Copied, secret: bool) -> Result<(), Failure> {
        let not_put = match copy {
            Copied::Picture(_) => Failure::PictureNotPut,
            _ => Failure::NotPut,
        };
        self.local.write(copy, secret).map_err(not_put)?;
        self.shared.changes.fetch_add(1, Ordering::AcqRel);
        self.shared.only_files.store(false, Ordering::Release);
        (self.same, self.waits, self.secret) = (Some(print(copy)), false, None);
        Ok(())
    }

    /// Offers the session what is on this device's clipboard, unless it has that already.
    fn offer(&mut self, policy: ClipboardPolicy, session: u64) -> Result<(), Failure> {
        let begun = Instant::now();
        let read = self.local.read(policy.pictures);
        let only_files = read == Err(Unread::Files);
        self.shared.only_files.store(only_files, Ordering::Release);
        let copy = match read {
            Ok(copy) => copy,
            Err(Unread::Files) => None,
            Err(Unread::Unfit(why)) => return Err(Failure::NotSent(why)),
            Err(Unread::Occupied) => {
                let since = *self.occupied.get_or_insert(begun);
                if since.elapsed() < OCCUPIED {
                    self.waits = true;
                    return Ok(());
                }
                self.occupied = None;
                let why = "another program holds the clipboard";
                return Err(Failure::NotSent(why.to_owned()));
            }
        };
        self.occupied = None;
        let Some(copy) = copy else {
            return Ok(());
        };
        let print = print(&copy);
        if self.same == Some(print) {
            return Ok(());
        }
        let ends = |text: String| {
            if cfg!(windows) && !policy.crlf {
                lines(&text)
            } else {
                text
            }
        };
        let mut payload = match copy {
            Copied::Text(text) if text.is_empty() => return Ok(()),
            Copied::Text(text) => ClipboardPayload::text(ends(text)),
            Copied::Formatted { html, text } => ClipboardPayload::formatted(&html, &ends(text)),
            Copied::Picture(picture) => {
                ClipboardPayload::png(picture.png().map_err(Failure::NotSent)?)
            }
            Copied::Files(_) => return Ok(()),
        };
        payload.secret = self.local.concealed();
        self.same = Some(print);
        self.send(payload, session);
        Ok(())
    }

    /// Takes a secret back off this device's clipboard, where it still is.
    fn take_back(&mut self) {
        if let Some(secret) = self.secret.take()
            && self.local.holds(&secret)
        {
            self.local.clear();
        }
    }
}

/// What the interface shows of a copy made in the session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// Its text, or what it is.
    pub text: String,
    /// The text is longer.
    pub truncated: bool,
    /// It is a secret, which is not shown.
    pub secret: bool,
}

/// A session's end of the clipboard.
#[derive(Debug)]
pub struct ClipboardSession {
    shared: Arc<Shared>,
    /// Its number. What it says once another has begun is not heard.
    session: u64,
    copies: watch::Receiver<Option<Outgoing>>,
}

impl ClipboardSession {
    /// Takes in a copy made in the session, and returns what the interface shows of it: nothing where
    /// its user has the session's copies kept away.
    pub fn take(&self, copy: ClipboardPayload) -> Shown {
        let mut orders = self.shared.orders.lock();
        if orders.session != self.session || self.shared.shut.load(Ordering::Acquire) {
            return Shown::default();
        }
        if copy.secret && copy.is_text() {
            let text = String::from_utf8_lossy(&copy.data).into_owned();
            let held = !text.is_empty();
            *self.shared.secret.lock() = held.then_some(text);
            // An empty one says that the session let go of the last.
            orders.let_go = true;
            self.shared.left.notify_one();
            return Shown {
                secret: held,
                ..Shown::default()
            };
        }
        let mut hidden = None;
        let shown = match copy.content() {
            Ok(ClipboardContent::Text(text)) => text,
            Ok(ClipboardContent::Formatted { html, text }) => {
                let shown = if text.is_empty() { html } else { text };
                if copy.secret {
                    hidden = Some(shown);
                    String::new()
                } else {
                    shown
                }
            }
            Ok(ClipboardContent::Picture { mime, .. }) => mime,
            Err(_) => String::new(),
        };
        // What answers a fetch is what was there before, and not a copy made now.
        let secret = hidden.is_some();
        if copy.reply_to.is_none() {
            *self.shared.secret.lock() = hidden;
            orders.came = Some(copy);
            self.shared.left.notify_one();
        }
        drop(orders);
        let text = cut(&shown, SHOWN);
        Shown {
            truncated: text.len() < shown.len(),
            text: text.to_owned(),
            secret,
        }
    }

    /// This device's copies, for [`selkies_client_core::input::copies::send_copies`].
    pub fn copies(&self) -> watch::Receiver<Option<Outgoing>> {
        self.copies.clone()
    }

    /// What is told of the end of each of them.
    pub fn told(&self) -> impl Fn(u64, Result<(), String>) + Send + 'static {
        let (shared, session) = (Arc::clone(&self.shared), self.session);
        move |number, ended| {
            let mut orders = shared.orders.lock();
            if orders.session != session {
                return;
            }
            shared.lost.store(ended.is_err(), Ordering::Release);
            if let Err(why) = ended {
                orders.unsent = Some(why);
                shared.left.notify_one();
            }
            shared.settled.fetch_max(number, Ordering::AcqRel);
        }
    }
}

/// The application's end of the clipboard.
#[derive(Debug)]
pub struct ClipboardBridge {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    enabled: bool,
}

impl Default for ClipboardBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardBridge {
    /// The bridge to this device's clipboard, where it has one within reach.
    #[must_use]
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        if crate::clipboard_wayland::link().is_some() {
            return Self::over(crate::clipboard_wayland::Device::open);
        }
        #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
        {
            Self::over(crate::clipboard_local::Device::open)
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            Self::over(crate::clipboard_phone::Device::open)
        }
        #[cfg(target_family = "wasm")]
        {
            Self::over(|| None::<Nothing>)
        }
    }

    /// The bridge to the clipboard `open` returns, which is opened on the bridge's thread.
    fn over<L: Local>(open: impl FnOnce() -> Option<L> + Send + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let theirs = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("selkies-clipboard".to_owned())
            .spawn(move || {
                let Some(local) = open() else { return };
                let mut exchange = Exchange::new(local, Arc::clone(&theirs));
                loop {
                    let session = theirs.out.lock().copies.receiver_count() > 0;
                    let orders = theirs.next(session || exchange.secret.is_some());
                    if orders.ended {
                        exchange.take_back();
                        return;
                    }
                    if let Err(failure) = exchange.step(orders) {
                        log::warn!(target: "clipboard", "{failure:?}");
                        *theirs.failed.lock() = Some(failure);
                    }
                }
            });
        Self {
            shared,
            thread: thread.ok(),
            enabled: true,
        }
    }

    /// Whether this device has a clipboard within reach.
    #[must_use]
    pub fn has_os_clipboard(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// The end of the clipboard a new session takes, which has none of this device's copies and has
    /// not said yet what it allows.
    #[must_use]
    pub fn session(&self) -> ClipboardSession {
        let mut out = self.shared.out.lock();
        // The last session's copies end with this, wherever they are.
        *out = Out {
            session: out.session + 1,
            ..Out::default()
        };
        let (session, copies) = (out.session, out.copies.subscribe());
        drop(out);
        self.shared.shut.store(false, Ordering::Release);
        self.shared.lost.store(false, Ordering::Release);
        self.shared.only_files.store(false, Ordering::Release);
        *self.shared.secret.lock() = None;
        self.shared.leave(|orders| {
            *orders = Orders {
                session,
                begun: true,
                ..Orders::default()
            };
        });
        ClipboardSession {
            shared: Arc::clone(&self.shared),
            session,
            copies,
        }
    }

    /// Turns the exchange on or off as a whole.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// What a paste typed now is to do about this device's last copy.
    #[must_use]
    pub fn way(&self) -> Way {
        let shared = &self.shared;
        let orders = shared.orders.lock();
        if !(self.has_os_clipboard() && orders.policy.is_some_and(|policy| policy.send)) {
            return Way::Clear;
        }
        let out = shared.out.lock();
        let offered = out.copies.borrow().as_ref().map_or(0, |last| last.number);
        if orders.fresh
            || shared.reads.load(Ordering::Acquire)
            || offered > shared.settled.load(Ordering::Acquire)
        {
            Way::Busy
        } else if shared.lost.load(Ordering::Acquire) {
            Way::Lost
        } else {
            Way::Clear
        }
    }

    /// Says whether the session's copies are kept away, by the server's word or the user's.
    pub fn shut(&self, shut: bool) {
        self.shared.shut.store(shut, Ordering::Release);
    }

    /// Says what may cross, now that the server has said what it allows.
    pub fn allow(&self, policy: ClipboardPolicy) {
        let policy = if self.enabled {
            policy
        } else {
            ClipboardPolicy::default()
        };
        let mut orders = self.shared.orders.lock();
        if orders.policy.replace(policy) != Some(policy) {
            // One made before the focus came goes, though it may leave again before it was read.
            orders.fresh = policy.send && policy.seamless && (orders.fresh || policy.focused);
            self.shared.left.notify_one();
        }
    }

    /// Puts `text` on this device's clipboard.
    pub fn put_text(&self, text: String) {
        let asked = Some(Asked::Put(text));
        self.shared.leave(|orders| orders.asked = asked);
    }

    /// How often this device's clipboard has changed by now, for [`put_files`](Self::put_files).
    #[must_use]
    pub fn changes(&self) -> u64 {
        self.shared.changes.load(Ordering::Acquire)
    }

    /// Puts files of this device on its clipboard; where `since` is given, only if it has not changed
    /// since it had so many changes. [`files_put`](Self::files_put) tells what came of it.
    pub fn put_files(&self, files: Vec<PathBuf>, since: Option<u64>) {
        let asked = Some(Asked::PutFiles(files, since));
        self.shared.leave(|orders| orders.asked = asked);
    }

    /// The files that were to be put on the clipboard and whether they are there, told once.
    pub fn files_put(&self) -> Option<(Vec<PathBuf>, bool)> {
        self.shared.files.lock().take()
    }

    /// Puts the secret held back, if there is one, on this device's clipboard.
    pub fn copy_secret_to_local(&self) -> bool {
        let Some(secret) = self.shared.secret.lock().clone() else {
            return false;
        };
        let asked = Some(Asked::PutSecret(secret));
        self.shared.leave(|orders| orders.asked = asked);
        self.has_os_clipboard()
    }

    /// Puts text that was written in the interface on the session's clipboard.
    pub fn send_text(&self, text: &str) {
        let asked = Some(Asked::Send(text.to_owned()));
        self.shared.leave(|orders| orders.asked = asked);
    }

    /// Notes that the user pastes in the session, which files copied here do not get into.
    pub fn pastes(&self) {
        if self.shared.only_files.swap(false, Ordering::AcqRel) {
            *self.shared.failed.lock() = Some(Failure::Files);
        }
    }

    /// The last copy that did not get where it was to go, told once.
    pub fn take_failure(&self) -> Option<Failure> {
        self.shared.failed.lock().take()
    }
}

impl Drop for ClipboardBridge {
    /// Lets the thread hand what it has on the clipboard over to the system, for a moment: it may be
    /// waiting for an application that does not answer.
    fn drop(&mut self) {
        self.shared.leave(|orders| orders.ended = true);
        let until = Instant::now() + ENDING;
        while self.has_os_clipboard() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The clipboard of a system whose clipboard is not reached.
#[cfg(target_family = "wasm")]
enum Nothing {}

#[cfg(target_family = "wasm")]
impl Local for Nothing {
    fn changed(&mut self) -> bool {
        match *self {}
    }
    fn read(&mut self, _: bool) -> Result<Option<Copied>, Unread> {
        match *self {}
    }
    fn write(&mut self, _: &Copied, _: bool) -> Result<(), String> {
        match *self {}
    }
    fn holds(&mut self, _: &Copied) -> bool {
        match *self {}
    }
    fn clear(&mut self) {
        match *self {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: ClipboardPolicy = ClipboardPolicy {
        send: true,
        receive: true,
        seamless: true,
        pictures: true,
        crlf: false,
        focused: true,
    };
    /// The same while its user is at something else.
    const AWAY: ClipboardPolicy = ClipboardPolicy {
        focused: false,
        ..ALL
    };

    /// A clipboard in memory; it tells of its own writes where `tells_all`, as some systems do.
    #[derive(Default)]
    struct Paper {
        held: Option<Copied>,
        changed: bool,
        tells_all: bool,
        reads: usize,
        /// Another program holds it.
        occupied: bool,
    }

    impl Local for Paper {
        fn changed(&mut self) -> bool {
            std::mem::take(&mut self.changed)
        }
        fn read(&mut self, pictures: bool) -> Result<Option<Copied>, Unread> {
            self.reads += 1;
            if self.occupied {
                return Err(Unread::Occupied);
            }
            if matches!(self.held, Some(Copied::Files(_))) {
                return Err(Unread::Files);
            }
            let picture = matches!(self.held, Some(Copied::Picture(_)));
            Ok(self.held.clone().filter(|_| pictures || !picture))
        }
        fn holds(&mut self, copy: &Copied) -> bool {
            self.held.as_ref() == Some(copy)
        }
        fn write(&mut self, copy: &Copied, _: bool) -> Result<(), String> {
            self.held = Some(copy.clone());
            self.changed |= self.tells_all;
            Ok(())
        }
        fn clear(&mut self) {
            self.held = None;
        }
    }

    struct Desk {
        exchange: Exchange<Paper>,
        policy: ClipboardPolicy,
        sent: watch::Receiver<Option<Outgoing>>,
    }

    impl Desk {
        fn new(policy: ClipboardPolicy) -> Desk {
            let shared = Arc::new(Shared::default());
            let sent = shared.out.lock().copies.subscribe();
            let exchange = Exchange::new(Paper::default(), shared);
            let mut desk = Desk {
                exchange,
                policy,
                sent,
            };
            desk.step(|orders| orders.begun = true);
            desk
        }

        fn step(&mut self, order: impl FnOnce(&mut Orders)) {
            let mut orders = Orders {
                policy: Some(self.policy),
                ..Orders::default()
            };
            order(&mut orders);
            self.exchange.step(orders).expect("done");
        }

        fn copies(&mut self, copy: Copied) {
            let local = &mut self.exchange.local;
            (local.held, local.changed) = (Some(copy), true);
            self.step(|_| ());
        }

        fn comes(&mut self, copy: ClipboardPayload) {
            self.step(|orders| orders.came = Some(copy));
        }

        /// What went to the session since the last look.
        fn sent(&mut self) -> Option<ClipboardContent> {
            if !self.sent.has_changed().expect("open") {
                return None;
            }
            let copy = self.sent.borrow_and_update().clone();
            Some(copy.expect("a copy").copy.content().expect("known"))
        }

        fn held(&self) -> Option<&Copied> {
            self.exchange.local.held.as_ref()
        }
    }

    fn text(text: &str) -> Copied {
        Copied::Text(text.to_owned())
    }

    fn picture() -> Picture {
        Picture::new(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 128]).expect("a picture")
    }

    #[test]
    fn what_is_copied_on_either_side_is_on_the_other_once() {
        for tells_all in [false, true] {
            let mut desk = Desk::new(ALL);
            desk.exchange.local.tells_all = tells_all;
            desk.copies(text("ours"));
            assert_eq!(desk.sent(), Some(ClipboardContent::Text("ours".into())));
            desk.copies(text("ours"));
            assert_eq!(desk.sent(), None);

            desk.comes(ClipboardPayload::text("theirs".into()));
            assert_eq!(desk.held(), Some(&text("theirs")));
            let formatted = ClipboardPayload::formatted("<b>bold</b>", "bold");
            desk.comes(formatted);
            assert!(
                matches!(desk.held(), Some(Copied::Formatted { html, .. }) if html == "<b>bold</b>")
            );
            desk.comes(ClipboardPayload::png(picture().png().expect("packed")));
            assert_eq!(desk.held(), Some(&Copied::Picture(picture())));
            desk.step(|_| ());
            assert_eq!(desk.sent(), None, "an echo");

            desk.copies(Copied::Picture(
                Picture::new(1, 1, vec![9; 4]).expect("one"),
            ));
            let Some(ClipboardContent::Picture { mime, data }) = desk.sent() else {
                panic!("no picture");
            };
            assert_eq!(mime, "image/png");
            assert_eq!(picture::read(&data).expect("read").pixels(), [9; 4]);
        }
    }

    #[test]
    fn a_clipboard_that_did_not_change_is_not_read() {
        let mut desk = Desk::new(ALL);
        let reads = desk.exchange.local.reads;
        for _ in 0..10 {
            desk.step(|_| ());
        }
        assert_eq!(desk.exchange.local.reads, reads);
    }

    #[test]
    fn a_switch_that_is_off_keeps_its_direction_shut() {
        let mut desk = Desk::new(ClipboardPolicy { send: false, ..ALL });
        desk.copies(text("ours"));
        desk.step(|orders| orders.asked = Some(Asked::Send("typed".into())));
        assert_eq!(desk.sent(), None);
        // Opened, it takes what is there.
        desk.policy.send = true;
        desk.step(|_| ());
        assert_eq!(desk.sent(), Some(ClipboardContent::Text("ours".into())));

        desk.policy.receive = false;
        desk.comes(ClipboardPayload::text("theirs".into()));
        assert_eq!(desk.held(), Some(&text("ours")));

        // Not seamless, only what is asked for crosses.
        desk.policy = ClipboardPolicy {
            seamless: false,
            ..ALL
        };
        desk.comes(ClipboardPayload::text("theirs".into()));
        desk.copies(text("more"));
        assert_eq!(
            (desk.held(), desk.sent.has_changed().expect("open")),
            (Some(&text("more")), false)
        );
        desk.step(|orders| orders.asked = Some(Asked::Send("typed".into())));
        assert_eq!(desk.sent(), Some(ClipboardContent::Text("typed".into())));

        desk.policy = ClipboardPolicy {
            pictures: false,
            ..ALL
        };
        desk.comes(ClipboardPayload::png(picture().png().expect("packed")));
        assert_eq!(desk.held(), Some(&text("more")));
    }

    #[test]
    fn files_taken_from_the_session_stay_here_and_do_not_go_back() {
        for tells_all in [false, true] {
            let mut desk = Desk::new(ALL);
            desk.exchange.local.tells_all = tells_all;
            desk.policy = AWAY;
            desk.step(|_| ());
            // The focus left long ago, so that what comes waits for it.
            desk.exchange.left = None;
            desk.comes(ClipboardPayload::text("theirs, before".into()));
            assert_eq!(desk.held(), None);
            let files = vec![PathBuf::from("/copied/a.txt")];
            desk.step(|orders| orders.asked = Some(Asked::PutFiles(files.clone(), None)));
            desk.policy = ALL;
            desk.step(|orders| orders.fresh = true);
            assert_eq!(desk.held(), Some(&Copied::Files(files)));
            assert_eq!(desk.sent(), None, "an echo");
            desk.comes(ClipboardPayload::text("theirs, after".into()));
            assert_eq!(desk.held(), Some(&text("theirs, after")));
        }
    }

    #[test]
    fn a_paste_of_files_copied_here_is_told_once_that_they_do_not_go_that_way() {
        let (shelf, bridge, session, copies) = bridged();
        ends(&session, &copies, Ok(()));
        let shared = Arc::clone(&bridge.shared);
        let known = || shared.only_files.load(Ordering::Acquire);
        let copies_files = || {
            shelf.puts(Copied::Files(vec![PathBuf::from("/here/a.txt")]));
            assert!(soon(known));
        };
        copies_files();
        assert_eq!(bridge.take_failure(), None, "nobody pasted");
        assert_eq!(bridge.way(), Way::Clear, "the session's own is still there");
        bridge.pastes();
        assert_eq!(bridge.take_failure(), Some(Failure::Files));
        bridge.pastes();
        assert_eq!(bridge.take_failure(), None);

        // What is copied after them is what a paste finds.
        copies_files();
        session.take(theirs("more"));
        assert!(soon(|| !known()));
        copies_files();
        shelf.copies("ours");
        assert!(soon(|| !known()));
        bridge.pastes();
        assert_eq!(bridge.take_failure(), None);
    }

    #[test]
    fn files_do_not_take_the_place_of_what_was_copied_while_they_came() {
        let files = vec![PathBuf::from("/copied/a.txt")];
        let (shelf, bridge, session, copies) = bridged();
        ends(&session, &copies, Ok(()));
        // Nothing was: they are there.
        bridge.put_files(files.clone(), Some(bridge.changes()));
        let put = || {
            let mut put = None;
            assert!(soon(|| {
                put = bridge.files_put();
                put.is_some()
            }));
            put
        };
        assert_eq!(put(), Some((files.clone(), true)));
        assert!(shelf.0.lock().held == Some(Copied::Files(files.clone())));

        // Something was, here or in the session: it stays, until the user asks for them after all.
        for here in [true, false] {
            let since = bridge.changes();
            if here {
                shelf.copies("more");
            } else {
                session.take(theirs("more"));
            }
            assert!(soon(|| bridge.changes() != since));
            bridge.put_files(files.clone(), Some(since));
            assert_eq!(put(), Some((files.clone(), false)));
            assert!(shelf.has("more"));
            bridge.put_files(files.clone(), None);
            assert_eq!(put(), Some((files.clone(), true)));
            assert!(shelf.0.lock().held == Some(Copied::Files(files.clone())));
        }
    }

    #[test]
    fn a_new_session_is_offered_what_the_last_one_had() {
        let mut desk = Desk::new(ALL);
        desk.comes(ClipboardPayload::text("theirs".into()));
        desk.step(|orders| orders.begun = true);
        assert_eq!(desk.sent(), Some(ClipboardContent::Text("theirs".into())));
    }

    #[test]
    fn a_secret_is_put_here_when_asked_and_taken_back() {
        let mut desk = Desk::new(ALL);
        desk.step(|orders| orders.asked = Some(Asked::PutSecret("hunter2".into())));
        assert_eq!(desk.held(), Some(&text("hunter2")));
        desk.step(|orders| orders.let_go = true);
        assert_eq!(desk.held(), None);
        assert_eq!(desk.sent(), None);
        // Another session does not get it.
        desk.step(|orders| orders.asked = Some(Asked::PutSecret("hunter2".into())));
        desk.step(|orders| orders.begun = true);
        assert_eq!(desk.held(), None);
        assert_eq!(desk.sent(), None);
        // Something copied since stays.
        desk.step(|orders| orders.asked = Some(Asked::PutSecret("hunter2".into())));
        desk.copies(text("ours"));
        desk.step(|orders| orders.let_go = true);
        assert_eq!(desk.held(), Some(&text("ours")));
    }

    #[test]
    fn formatted_text_that_is_marked_crosses_and_is_not_shown() {
        let mut marked = ClipboardPayload::formatted("<b>hunter2</b>", "hunter2");
        marked.secret = true;
        let mut desk = Desk::new(ALL);
        desk.comes(marked.clone());
        let there = desk.held().cloned();
        assert!(matches!(there, Some(Copied::Formatted { .. })), "{there:?}");
        // It is no password: the session letting it go takes nothing away here.
        desk.step(|orders| orders.let_go = true);
        assert_eq!(desk.held().cloned(), there);

        let bridge = ClipboardBridge::over(|| None::<Paper>);
        let shown = bridge.session().take(marked);
        assert_eq!((shown.secret, shown.text.as_str()), (true, ""));
        assert!(bridge.shared.orders.lock().came.is_some(), "it is put here");
    }

    #[test]
    fn a_copy_waits_until_the_server_has_said_what_it_allows() {
        let bridge = ClipboardBridge::over(|| None::<Paper>);
        let session = bridge.session();
        let mut secret = ClipboardPayload::text("hunter2".into());
        secret.secret = true;
        let shown = session.take(secret.clone());
        assert_eq!((shown.secret, shown.text.as_str()), (true, ""));
        assert_eq!(bridge.shared.secret.lock().as_deref(), Some("hunter2"));
        secret.data = Default::default();
        assert!(!session.take(secret).secret);
        assert!(!bridge.copy_secret_to_local());

        let mut answer = ClipboardPayload::text("before".into());
        answer.reply_to = Some("cr".to_owned());
        assert_eq!(session.take(answer).text, "before");
        let _ = bridge.shared.next(false);
        assert!(bridge.shared.orders.lock().came.is_none());
        session.take(ClipboardPayload::text("now".into()));
        assert!(bridge.shared.next(true).came.is_none());
        bridge.allow(ALL);
        assert!(bridge.shared.next(false).came.is_some());
        let shown = session.take(ClipboardPayload::text("é".repeat(SHOWN)));
        assert_eq!((shown.truncated, shown.text.len()), (true, SHOWN));
    }

    #[test]
    fn a_clipboard_that_is_held_is_read_a_moment_later() {
        let mut desk = Desk::new(ALL);
        desk.exchange.local.occupied = true;
        desk.copies(text("ours"));
        desk.step(|_| ());
        assert_eq!(desk.sent(), None);
        desk.exchange.local.occupied = false;
        desk.step(|_| ());
        assert_eq!(desk.sent(), Some(ClipboardContent::Text("ours".into())));

        // For as long as it is worth waiting for.
        desk.exchange.local.occupied = true;
        desk.copies(text("more"));
        desk.exchange.occupied = Instant::now().checked_sub(OCCUPIED);
        let orders = Orders {
            policy: Some(ALL),
            ..Orders::default()
        };
        assert!(matches!(
            desk.exchange.step(orders),
            Err(Failure::NotSent(_))
        ));
        assert!(!desk.exchange.waits);
    }

    #[test]
    fn the_same_is_sent_again_where_the_session_has_it_no_more() {
        let ours = || Some(ClipboardContent::Text("ours".into()));
        let mut desk = Desk::new(ALL);
        desk.copies(text("ours"));
        assert_eq!(desk.sent(), ours());
        // It did not get there.
        let orders = Orders {
            policy: Some(ALL),
            unsent: Some("lost".into()),
            ..Orders::default()
        };
        assert!(desk.exchange.step(orders).is_err());
        assert_eq!(desk.sent(), None, "not by itself");
        desk.copies(text("ours"));
        assert_eq!(desk.sent(), ours());
        // The session has a secret, or something that is not put here.
        desk.step(|orders| orders.let_go = true);
        desk.copies(text("ours"));
        assert_eq!(desk.sent(), ours());
        desk.policy.receive = false;
        desk.comes(ClipboardPayload::text("theirs".into()));
        desk.copies(text("ours"));
        assert_eq!(desk.sent(), ours());
    }

    /// A clipboard the test sees while the bridge has it.
    #[derive(Clone, Default)]
    struct Shelf(Arc<Mutex<Paper>>);

    impl Local for Shelf {
        fn changed(&mut self) -> bool {
            self.0.lock().changed()
        }
        fn read(&mut self, pictures: bool) -> Result<Option<Copied>, Unread> {
            self.0.lock().read(pictures)
        }
        fn holds(&mut self, copy: &Copied) -> bool {
            self.0.lock().holds(copy)
        }
        fn write(&mut self, copy: &Copied, secret: bool) -> Result<(), String> {
            self.0.lock().write(copy, secret)
        }
        fn clear(&mut self) {
            self.0.lock().clear();
        }
    }

    impl Shelf {
        fn copies(&self, what: &str) {
            self.puts(text(what));
        }

        fn puts(&self, copy: Copied) {
            let mut paper = self.0.lock();
            (paper.held, paper.changed) = (Some(copy), true);
        }

        fn has(&self, what: &str) -> bool {
            self.0.lock().held == Some(text(what))
        }
    }

    fn soon(mut is: impl FnMut() -> bool) -> bool {
        (0..400).any(|_| {
            std::thread::sleep(Duration::from_millis(5));
            is()
        })
    }

    /// Gives the thread the time of a few looks.
    fn rest() {
        std::thread::sleep(3 * LOOK);
    }

    fn theirs(what: &str) -> ClipboardPayload {
        ClipboardPayload::text(what.to_owned())
    }

    /// The bridge, a session that has this device's copy `ours`, and its end of the copies.
    fn bridged() -> (
        Shelf,
        ClipboardBridge,
        ClipboardSession,
        watch::Receiver<Option<Outgoing>>,
    ) {
        let shelf = Shelf::default();
        shelf.copies("ours");
        let own = shelf.clone();
        let bridge = ClipboardBridge::over(move || Some(own));
        let session = bridge.session();
        let mut copies = session.copies();
        assert!(soon(|| bridge.way() == Way::Clear), "nothing may go yet");
        bridge.allow(ALL);
        assert_eq!(bridge.way(), Way::Busy, "at once");
        assert_eq!(sent(&mut copies).as_deref(), Some("ours"));
        rest();
        assert_eq!(bridge.way(), Way::Busy, "until the server has it");
        (shelf, bridge, session, copies)
    }

    /// The text that goes to the session next, or nothing where one that was on its way ends.
    fn sent(copies: &mut watch::Receiver<Option<Outgoing>>) -> Option<String> {
        assert!(soon(|| copies.has_changed().expect("open")));
        let copy = copies.borrow_and_update().clone()?.copy;
        Some(String::from_utf8_lossy(&copy.data).into_owned())
    }

    /// Has the session told how the last copy ended.
    fn ends(
        session: &ClipboardSession,
        copies: &watch::Receiver<Option<Outgoing>>,
        ended: Result<(), String>,
    ) {
        let number = copies.borrow().as_ref().expect("a copy").number;
        session.told()(number, ended);
    }

    #[test]
    fn a_paste_is_told_of_a_copy_on_its_way() {
        let (_, bridge, session, mut copies) = bridged();
        ends(&session, &copies, Ok(()));
        assert_eq!(bridge.way(), Way::Clear);

        bridge.shut(true);
        assert_eq!(session.take(theirs("theirs")), Shown::default());

        // One that is on its way as the user, or the server, forbids it ends there, and is not waited
        // for; it goes once it may.
        let (_, bridge, _session, mut again) = bridged();
        for _ in 0..2 {
            bridge.allow(ClipboardPolicy::default());
            assert_eq!(bridge.way(), Way::Clear);
            assert_eq!(sent(&mut again), None);
            bridge.allow(ALL);
            assert_eq!(sent(&mut again).as_deref(), Some("ours"));
            assert_eq!(bridge.way(), Way::Busy);
        }
        assert!(copies.has_changed().is_ok(), "the other's go on");
        copies.mark_unchanged();
    }

    #[test]
    fn a_copy_that_did_not_get_there_is_no_paste() {
        let (shelf, bridge, session, copies) = bridged();
        ends(&session, &copies, Err("lost".to_owned()));
        assert_eq!(bridge.way(), Way::Lost);
        assert!(soon(|| bridge.take_failure().is_some()));
        assert_eq!(bridge.way(), Way::Lost);
        shelf.0.lock().occupied = true;
        shelf.copies("more");
        assert!(
            soon(|| bridge.way() == Way::Busy),
            "while it is tried again"
        );
        // Another takes its place while its user is away.
        bridge.allow(AWAY);
        rest();
        assert_eq!(bridge.way(), Way::Busy);
        shelf.copies("not for the session");
        assert!(soon(|| bridge.way() == Way::Lost));
    }

    #[test]
    fn a_copy_goes_on_as_the_focus_leaves_and_goes_once() {
        let (shelf, bridge, session, copies) = bridged();
        bridge.allow(AWAY);
        rest();
        assert_eq!(bridge.way(), Way::Busy, "it is finished");
        assert!(!copies.has_changed().expect("open"));
        ends(&session, &copies, Ok(()));
        assert_eq!(bridge.way(), Way::Clear);

        // The session's newer copy stays, however often the focus goes and comes.
        bridge.allow(ALL);
        session.take(theirs("theirs"));
        assert!(soon(|| shelf.has("theirs")));
        for policy in [AWAY, ALL, AWAY, ALL] {
            bridge.allow(policy);
            rest();
        }
        assert!(!copies.has_changed().expect("open"));
        assert!(shelf.has("theirs"));
    }

    #[test]
    fn what_the_session_copies_meanwhile_waits_for_the_focus() {
        let (shelf, bridge, session, mut copies) = bridged();
        ends(&session, &copies, Ok(()));
        // Copied there, and the user is gone to paste it here before it came.
        bridge.allow(AWAY);
        session.take(theirs("late"));
        assert!(soon(|| shelf.has("late")));
        // What is copied here then is not replaced, at once or later.
        shelf.copies("mine");
        rest();
        session.take(theirs("a program's"));
        rest();
        assert!(shelf.has("mine"));
        bridge.allow(ALL);
        assert_eq!(sent(&mut copies).as_deref(), Some("mine"));
        ends(&session, &copies, Ok(()));
        assert!(shelf.has("mine"));

        bridge.allow(AWAY);
        std::thread::sleep(LEFT + 2 * LOOK);
        for copy in ["first", "second"] {
            session.take(theirs(copy));
            rest();
        }
        assert!(shelf.has("mine"), "nobody is there");
        bridge.allow(ALL);
        assert!(soon(|| shelf.has("second")));
        rest();
        assert!(!copies.has_changed().expect("open"), "an echo");

        // Copied here after it came, this device's own counts.
        bridge.allow(AWAY);
        std::thread::sleep(LEFT + 2 * LOOK);
        session.take(theirs("third"));
        rest();
        shelf.copies("newer");
        rest();
        bridge.allow(ALL);
        assert_eq!(sent(&mut copies).as_deref(), Some("newer"));
        assert!(shelf.has("newer"));
    }

    #[test]
    fn a_session_that_is_over_has_no_part_in_the_next_ones() {
        let (shelf, bridge, first, copies) = bridged();
        let told = first.told();
        let second = bridge.session();
        let mut next = second.copies();
        assert!(copies.has_changed().is_err(), "its copies end");
        bridge.allow(ALL);
        assert_eq!(sent(&mut next).as_deref(), Some("ours"));
        // What it says still is not heard: neither of its copies nor of this device's.
        assert_eq!(first.take(theirs("stale")), Shown::default());
        let number = next.borrow().as_ref().expect("a copy").number;
        told(number, Err("closed".to_owned()));
        rest();
        assert!(shelf.has("ours"));
        assert_eq!((bridge.way(), bridge.take_failure()), (Way::Busy, None));
        ends(&second, &next, Ok(()));
        assert_eq!(bridge.way(), Way::Clear);
    }
}
