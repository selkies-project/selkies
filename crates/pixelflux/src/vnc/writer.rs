/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What goes to the server: one queue ([`Outbox`]) that input, the clipboard, and the session's
//! own requests enter from their threads without waiting, and one thread ([`run`]) that writes
//! them to the connection in that order.
//!
//! A pointer's motion replaces the motion queued before it, so a slow link delivers where the
//! pointer is rather than where it was, and a text for the clipboard the one queued right before
//! it; presses, releases, and keys are never dropped. A queue that fills all the same, by its
//! messages or the texts among them, belongs to a server that reads nothing, and ends the
//! connection.
//!
//! The same thread watches for updates that stop coming. A server may lose the update it owed:
//! a virtual machine that replaces its display surface, as a switch to a login screen does,
//! drops the one it had queued, and with the client's one request spent it never sends another.
//! So where the picture was changing, or input went out that should change it, and nothing came
//! for a second, every pixel is asked for once ([`Stall`]); the picture's comparison (`screen`)
//! keeps that from the encoder where nothing was missed. The same request answered by silence
//! says the connection is dead, which a socket on a vanished host never does. It also sharpens a
//! picture at rest: a server whose JPEG carries the color at less than the picture's resolution
//! does without for that one answer ([`repair`]).
//!
//! An update that waits for a request costs a round trip whatever the server and the link could
//! do. A server with continuous updates is therefore told once to send what changes as it
//! changes ([`Outbound::Continuous`]), and again for each size the framebuffer takes. It has to
//! have fences as well: without their answers a server cannot tell how much of what it sent is
//! still under way, and would fill the link's buffers with pictures nobody has seen yet.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::clipboard::{Clipboard, Word};
use super::message::{self, Fence, Screen};
use super::transport::{Outgoing, Switch};

/// The most messages queued before the connection counts as dead.
const MAX_QUEUED: usize = 4096;
/// And the most bytes of texts among them.
const MAX_TEXTS: usize = 32 << 20;
/// How often a still queue looks for a stall.
const TICK: Duration = Duration::from_millis(250);

/// How long without a change marks a stall worth repairing.
const QUIET: Duration = Duration::from_secs(1);
/// The least time between two repairs.
const REPAIR_INTERVAL: Duration = Duration::from_secs(5);
/// How long without a change asks for every pixel whatever went before.
const FAILSAFE: Duration = Duration::from_secs(15);
/// How long the server may leave a request for every pixel without a byte in answer.
const DEAD: Duration = Duration::from_secs(30);

/// One message to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outbound {
    /// A key by X keysym, with its XT key number for servers that take one.
    Key {
        keysym: u32,
        down: bool,
        number: Option<u32>,
    },
    /// The pointer's place and the buttons held.
    Pointer { x: u16, y: u16, buttons: u8 },
    /// Text for the server's clipboard.
    Text(String),
    /// A size for the server's framebuffer.
    Size { width: u16, height: u16 },
    /// The answer to what the server said of its clipboard.
    Clipboard(Word),
    /// The next update, or every pixel.
    Update { whole: bool },
    /// Updates as the picture changes, for the framebuffer at its size now.
    Continuous,
    /// The answer to a fence.
    Fence(Fence),
    /// The encodings anew: whether the client draws the pointer changed.
    Encodings,
    /// The encodings with JPEG again, after a picture that came without.
    Jpeg,
    /// The answer to a WebSocket's ping.
    Pong(Vec<u8>),
}

/// What the session's reader learned of the connection, as the writer needs it.
#[derive(Default)]
pub struct Peer {
    /// The framebuffer's width and height, in the high and low half.
    size: AtomicU32,
    /// Whether the server takes key numbers.
    pub key_numbers: AtomicBool,
    pacing: Mutex<Pacing>,
    clipboard: Mutex<Clipboard>,
    sizing: Mutex<Sizing>,
    /// The server may send its pointer with transparency.
    alpha_cursor: bool,
    /// When the picture last changed, on the capture clock.
    pub changed_ns: AtomicI64,
    /// The picture changed several times within a second.
    pub busy: AtomicBool,
    /// The server's JPEG carries the color at less than the picture's resolution.
    coarse_color: AtomicBool,
    /// It was told to do without for the picture that is to come.
    exact: AtomicBool,
}

/// Who starts an update.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Pace {
    /// The client asks for each.
    #[default]
    Requested,
    /// The server was told to send them as the picture changes.
    Continuous,
    /// The server went back to waiting for requests, and is not told again.
    Reverted,
}

/// What the server showed of its extensions that let it send updates unasked.
#[derive(Default)]
struct Pacing {
    fences: bool,
    continuous: bool,
    pace: Pace,
}

impl Pacing {
    /// The server showed one of them: what to tell it once it showed both.
    fn told(&mut self) -> Option<Outbound> {
        let ready = self.fences && self.continuous && self.pace == Pace::Requested;
        ready.then(|| {
            self.pace = Pace::Continuous;
            Outbound::Continuous
        })
    }
}

/// What the server's framebuffer may be asked to be.
#[derive(Default)]
struct Sizing {
    /// The screen to name in a request, once the server said it takes any.
    screen: Option<Screen>,
    /// The size asked for before it did.
    early: Option<(u16, u16)>,
    /// One was asked for, and no refusal heard since.
    asked: bool,
}

impl Peer {
    /// The server whose screen has `name`. QEMU sends a pointer with transparency with its red and
    /// blue exchanged, so it is asked for the one with a mask alone.
    pub fn named(name: &str) -> Self {
        Self {
            alpha_cursor: !name.starts_with("QEMU"),
            ..Self::default()
        }
    }

    fn sizing(&self) -> MutexGuard<'_, Sizing> {
        self.sizing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The server takes sizes, for `screen`. The request that came too early for it, to be
    /// queued again.
    pub fn takes_size(&self, screen: Screen) -> Option<Outbound> {
        let mut sizing = self.sizing();
        sizing.screen = Some(screen);
        let (width, height) = sizing.early.take()?;
        Some(Outbound::Size { width, height })
    }

    /// The server refused a size: whether one was asked for since the last refusal. A server can
    /// send any number of them unasked.
    pub fn size_refused(&self) -> bool {
        std::mem::take(&mut self.sizing().asked)
    }

    /// This client's clipboard, as the server knows it.
    pub fn clipboard(&self) -> MutexGuard<'_, Clipboard> {
        self.clipboard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn pacing(&self) -> MutexGuard<'_, Pacing> {
        self.pacing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the server sends updates as the picture changes.
    pub fn continuous(&self) -> bool {
        self.pacing().pace == Pace::Continuous
    }

    /// The server has fences: what to tell it.
    pub fn has_fences(&self) -> Option<Outbound> {
        let mut pacing = self.pacing();
        pacing.fences = true;
        pacing.told()
    }

    /// The server said that it sends updates on request alone: what to tell it. It says so once
    /// to show that it has continuous updates, and later only having ended them.
    pub fn on_request(&self) -> Option<Outbound> {
        let mut pacing = self.pacing();
        if pacing.pace == Pace::Continuous {
            pacing.pace = Pace::Reverted;
            return Some(Outbound::Update { whole: false });
        }
        pacing.continuous = true;
        pacing.told()
    }

    /// An update came, with a JPEG that blurs the color (`coarse`) and with every pixel
    /// (`complete`): what to tell the server.
    ///
    /// Such a JPEG leaves the picture to be repaired once it rests, whoever changed it. Not so where
    /// the server was told to do without: either it was under way before, and the answer brings
    /// every pixel after it, or the server sends one all the same, and asking again would bring no
    /// other. The answer is the first whole picture without one.
    pub fn updated(&self, coarse: bool, complete: bool) -> Option<Outbound> {
        if coarse {
            self.coarse_color.store(true, Ordering::Relaxed);
            if !self.exact.load(Ordering::Relaxed) {
                self.busy.store(true, Ordering::Relaxed);
            }
            return None;
        }
        complete.then(|| self.jpeg_again()).flatten()
    }

    /// Every pixel came, or the picture is changing again: what to tell a server that was to do
    /// without JPEG meanwhile.
    pub fn jpeg_again(&self) -> Option<Outbound> {
        let exact = self.exact.swap(false, Ordering::Relaxed);
        exact.then_some(Outbound::Jpeg)
    }

    pub fn set_size(&self, width: u16, height: u16) {
        self.size.store(
            u32::from(width) << 16 | u32::from(height),
            Ordering::Relaxed,
        );
    }

    pub fn size(&self) -> (u16, u16) {
        let size = self.size.load(Ordering::Relaxed);
        ((size >> 16) as u16, size as u16)
    }
}

#[derive(Default)]
struct Queue {
    messages: VecDeque<Outbound>,
    /// Ends the connection; None while there is none.
    connection: Option<Switch>,
    /// Whether a writer takes the messages yet; they go nowhere otherwise.
    open: bool,
}

/// The queue to the server, and the switch that ends its connection.
#[derive(Default)]
pub struct Outbox {
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Outbox {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold a connection, so [`Self::cut`] ends it from here on.
    pub fn hold(&self, connection: Switch) {
        self.lock().connection = Some(connection);
    }

    /// Take messages for the connection held.
    pub fn open(&self) {
        let mut queue = self.lock();
        queue.messages.clear();
        queue.open = true;
    }

    /// End the connection: its reader and writer fail at once, and what is queued is dropped.
    pub fn cut(&self) {
        let mut queue = self.lock();
        queue.open = false;
        queue.messages.clear();
        if let Some(connection) = queue.connection.take() {
            connection.end();
        }
        self.wake.notify_all();
    }

    /// Queue `message`; false where no session takes it.
    pub fn push(&self, message: Outbound) -> bool {
        let mut queue = self.lock();
        if !queue.open {
            return false;
        }
        if let Outbound::Pointer { buttons, .. } = message
            && let Some(last) = queue.messages.back_mut()
            && matches!(last, Outbound::Pointer { buttons: held, .. } if *held == buttons)
        {
            // Only the motion since the last press or release is replaced: the event before
            // it said where that happened.
            if queue.messages.iter().rev().nth(1).is_some_and(
                |m| matches!(m, Outbound::Pointer { buttons: held, .. } if *held == buttons),
            ) {
                queue.messages.pop_back();
            }
        }
        let mut full = queue.messages.len() >= MAX_QUEUED;
        if let Outbound::Text(text) = &message {
            if matches!(queue.messages.back(), Some(Outbound::Text(_))) {
                queue.messages.pop_back();
            }
            let waiting = queue.messages.iter().map(|message| match message {
                Outbound::Text(text) => text.len(),
                _ => 0,
            });
            full |= waiting.sum::<usize>() + text.len() > MAX_TEXTS;
        }
        if full {
            drop(queue);
            self.cut();
            return false;
        }
        queue.messages.push_back(message);
        self.wake.notify_one();
        true
    }

    /// The next message, or None when none came for a [`TICK`]; an error once the connection is
    /// cut.
    fn next(&self) -> Result<Option<Outbound>, Cut> {
        let deadline = Instant::now() + TICK;
        let mut queue = self.lock();
        loop {
            if !queue.open {
                return Err(Cut);
            }
            if let Some(message) = queue.messages.pop_front() {
                return Ok(Some(message));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            queue = self
                .wake
                .wait_timeout(queue, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// The connection was ended.
struct Cut;

/// Write the queue to the server until the connection ends, and why it did where that is known
/// here. `heard` is when the server last sent anything; `draws_cursor` whether the client draws
/// the pointer itself.
pub fn run(
    outbox: &Outbox,
    to: &mut Outgoing,
    peer: &Peer,
    heard: impl Fn() -> i64,
    draws_cursor: impl Fn() -> bool,
) -> Option<String> {
    let mut stall = Stall::new(crate::clock::now_ns());
    let ended = loop {
        let message = match outbox.next() {
            Ok(message) => message,
            Err(Cut) => break None,
        };
        if let Some(message) = message {
            stall.input |= matches!(
                message,
                Outbound::Key { .. } | Outbound::Pointer { .. } | Outbound::Text(_)
            );
            if let Err(e) = write(to, &message, peer, draws_cursor()) {
                break Some(format!("write: {e}"));
            }
        }
        stall.busy |= peer.busy.swap(false, Ordering::Relaxed);
        let now = crate::clock::now_ns();
        let changed = peer.changed_ns.load(Ordering::Relaxed);
        match stall.look(changed, heard(), now) {
            Verdict::Fine => {}
            Verdict::Repair => {
                crate::log::debug!("[VNC] No change for a while; asking for every pixel");
                if let Err(e) = repair(to, peer, draws_cursor()) {
                    break Some(format!("write: {e}"));
                }
            }
            Verdict::Dead => break Some("the server stopped answering".to_string()),
        }
    };
    outbox.cut();
    ended
}

/// Ask for every pixel of a picture at rest. A server whose JPEG blurs the color is told to do
/// without until they came ([`Peer::jpeg_again`]), since no later update would bring what was lost.
/// One whose JPEG has the whole resolution is not: a new picture that looks the same would have the
/// page start again from a coarse one.
fn repair(to: &mut Outgoing, peer: &Peer, draws_cursor: bool) -> std::io::Result<()> {
    if peer.coarse_color.load(Ordering::Relaxed) {
        peer.exact.store(true, Ordering::Relaxed);
        to.write_all(&message::set_encodings(
            draws_cursor,
            peer.alpha_cursor,
            false,
        ))?;
    }
    write(to, &Outbound::Update { whole: true }, peer, draws_cursor)
}

/// Write one message as the server takes it.
fn write(
    to: &mut Outgoing,
    message: &Outbound,
    peer: &Peer,
    draws_cursor: bool,
) -> std::io::Result<()> {
    let (width, height) = peer.size();
    let bytes = match message {
        Outbound::Key {
            keysym,
            down,
            number,
        } => {
            let number = number.filter(|_| peer.key_numbers.load(Ordering::Relaxed));
            message::key(*keysym, *down, number)
        }
        Outbound::Pointer { x, y, buttons } => message::pointer(
            (*x).min(width.saturating_sub(1)),
            (*y).min(height.saturating_sub(1)),
            *buttons,
        ),
        Outbound::Text(text) => peer.clipboard().give(text.clone()),
        Outbound::Clipboard(word) => match peer.clipboard().answer(*word) {
            Some(answer) => answer,
            None => return Ok(()),
        },
        Outbound::Size { width, height } => {
            let mut sizing = peer.sizing();
            match sizing.screen {
                Some(screen) => {
                    sizing.asked = true;
                    message::set_desktop_size(*width, *height, screen)
                }
                None => {
                    // The server says that it takes sizes with an update, if at all.
                    sizing.early = Some((*width, *height));
                    crate::log::debug!("[VNC] The server has not said that it takes a size");
                    return Ok(());
                }
            }
        }
        // A server that sends them unasked ignores the request for what changed.
        Outbound::Update { whole: false } if peer.continuous() => return Ok(()),
        Outbound::Update { whole } => message::update_request(!whole, width, height),
        Outbound::Continuous => message::continuous_updates(width, height),
        Outbound::Fence(fence) => message::fence(fence),
        Outbound::Jpeg => message::set_encodings(draws_cursor, peer.alpha_cursor, true),
        Outbound::Encodings => {
            let jpeg = !peer.exact.load(Ordering::Relaxed);
            let encodings = message::set_encodings(draws_cursor, peer.alpha_cursor, jpeg);
            to.write_all(&encodings)?;
            // The pointer has to come off the picture, or onto it.
            message::update_request(false, width, height)
        }
        Outbound::Pong(payload) => return to.pong(payload),
    };
    to.write_all(&bytes)
}

/// What [`Stall::look`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Fine,
    Repair,
    Dead,
}

/// The watch for updates that stopped coming, its times on the capture clock.
struct Stall {
    /// When this connection began.
    began: i64,
    /// When every pixel was last asked for.
    repaired: Option<i64>,
    /// The oldest repair the server sent nothing after.
    unanswered: Option<i64>,
    /// The picture was changing.
    busy: bool,
    /// Input went out.
    input: bool,
}

impl Stall {
    fn new(now: i64) -> Self {
        Self {
            began: now,
            repaired: None,
            unanswered: None,
            busy: false,
            input: false,
        }
    }

    /// What to do at `now`, the picture last having `changed` and the server last having been
    /// `heard` when they were. A still screen nobody touches is left alone but for the failsafe.
    fn look(&mut self, changed: i64, heard: i64, now: i64) -> Verdict {
        if self.unanswered.is_some_and(|asked| heard >= asked) {
            self.unanswered = None;
        }
        let since = |then: i64| Duration::from_nanos(now.saturating_sub(then).max(0) as u64);
        if self.unanswered.is_some_and(|asked| since(asked) >= DEAD) {
            return Verdict::Dead;
        }
        let quiet = since(changed.max(self.began));
        let rested = |least| self.repaired.is_none_or(|at| since(at) >= least);
        let stalled = quiet >= QUIET && (self.busy || self.input) && rested(REPAIR_INTERVAL);
        if !stalled && !(quiet >= FAILSAFE && rested(FAILSAFE)) {
            return Verdict::Fine;
        }
        self.repaired = Some(now);
        self.unanswered = self.unanswered.or(Some(now));
        (self.busy, self.input) = (false, false);
        Verdict::Repair
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = 1_000_000_000;

    fn watch(busy: bool, input: bool) -> Stall {
        Stall {
            busy,
            input,
            ..Stall::new(0)
        }
    }

    #[test]
    fn a_refused_size_counts_once_for_each_that_was_asked_for() {
        let peer = Peer::default();
        assert!(!peer.size_refused(), "none was asked for");
        peer.sizing().asked = true;
        assert!(peer.size_refused());
        assert!(!peer.size_refused());
    }

    #[test]
    fn a_stall_after_activity_is_repaired_once_until_there_is_activity_again() {
        for (busy, input) in [(true, false), (false, true)] {
            let mut stall = watch(busy, input);
            assert_eq!(stall.look(0, 0, SECOND / 2), Verdict::Fine);
            assert_eq!(stall.look(0, 0, SECOND), Verdict::Repair);
            assert_eq!(stall.look(0, 2 * SECOND, 3 * SECOND), Verdict::Fine);
            stall.input = true;
            assert_eq!(
                stall.look(0, 2 * SECOND, 4 * SECOND),
                Verdict::Fine,
                "rested"
            );
            assert_eq!(stall.look(0, 2 * SECOND, 6 * SECOND), Verdict::Repair);
        }
    }

    #[test]
    fn an_idle_screen_is_asked_for_at_the_failsafe_alone() {
        let mut stall = watch(false, false);
        let asked: Vec<i64> = (0..60)
            .filter(|s| stall.look(0, s * SECOND, s * SECOND) == Verdict::Repair)
            .collect();
        assert_eq!(asked, [15, 30, 45]);
    }

    #[test]
    fn a_server_silent_after_a_repair_is_dead_and_one_that_sends_anything_is_not() {
        let mut stall = watch(false, true);
        assert_eq!(stall.look(0, 0, SECOND), Verdict::Repair);
        assert_ne!(stall.look(0, 0, 30 * SECOND), Verdict::Dead);
        assert_eq!(stall.look(0, 0, 31 * SECOND), Verdict::Dead);
        let mut stall = watch(false, true);
        assert_eq!(stall.look(0, 0, SECOND), Verdict::Repair);
        assert_ne!(stall.look(0, 2 * SECOND, 31 * SECOND), Verdict::Dead);
    }

    #[test]
    fn a_server_with_both_extensions_is_told_once_and_asked_again_once_it_ends_them() {
        for fences_first in [true, false] {
            let peer = Peer::default();
            let show = |fences: bool| {
                if fences {
                    peer.has_fences()
                } else {
                    peer.on_request()
                }
            };
            assert_eq!(show(fences_first), None);
            assert!(!peer.continuous());
            assert_eq!(show(!fences_first), Some(Outbound::Continuous));
            assert!(peer.continuous());
            assert_eq!(peer.has_fences(), None, "a later fence");
            let ended = peer.on_request();
            assert_eq!(ended, Some(Outbound::Update { whole: false }));
            assert!(!peer.continuous());
            assert_eq!((peer.on_request(), peer.has_fences()), (None, None));
        }
    }

    #[test]
    fn every_jpeg_that_blurs_is_repaired_and_none_that_comes_for_the_repair() {
        let peer = Peer::default();
        let after = |coarse, complete| {
            let told = peer.updated(coarse, complete);
            (told, peer.busy.swap(false, Ordering::Relaxed))
        };
        assert_eq!(after(false, true), (None, false), "nothing is lost");
        for _ in 0..2 {
            assert_eq!(after(true, false), (None, true), "a part of the picture");
            // As `repair` does. A picture under way before it, or one of a server that sends JPEG
            // all the same, neither ends it nor starts another.
            peer.exact.store(true, Ordering::Relaxed);
            for complete in [true, false] {
                assert_eq!(after(true, complete), (None, false));
            }
            assert_eq!(after(false, false), (None, false));
            assert_eq!(after(false, true), (Some(Outbound::Jpeg), false));
        }
    }

    fn opened() -> Outbox {
        let outbox = Outbox::default();
        outbox.open();
        outbox
    }

    fn pointer(x: u16, buttons: u8) -> Outbound {
        Outbound::Pointer { x, y: 0, buttons }
    }

    #[test]
    fn motion_that_was_not_sent_gives_way_to_newer_motion_and_presses_never_do() {
        let outbox = opened();
        for x in 1..=5 {
            outbox.push(pointer(x, 0));
        }
        outbox.push(pointer(5, 1));
        for x in 6..=9 {
            outbox.push(pointer(x, 1));
        }
        outbox.push(pointer(9, 0));
        let sent: Vec<Outbound> = outbox.lock().messages.drain(..).collect();
        assert_eq!(
            sent,
            [
                pointer(1, 0),
                pointer(5, 0),
                pointer(5, 1),
                pointer(9, 1),
                pointer(9, 0)
            ]
        );
    }

    /// A clipboard has one text: the one copied last, unless a key may have pasted the one before.
    #[test]
    fn texts_a_server_does_not_take_are_held_up_to_a_bound() {
        let outbox = opened();
        let key = Outbound::Key {
            keysym: 0x61,
            down: true,
            number: None,
        };
        let text = |n: usize| Outbound::Text(n.to_string());
        for n in 1..=3 {
            assert!(outbox.push(text(n)));
        }
        outbox.push(key.clone());
        outbox.push(text(4));
        let sent: Vec<Outbound> = outbox.lock().messages.drain(..).collect();
        assert_eq!(sent, [text(3), key.clone(), text(4)]);

        let long = "x".repeat(1 << 20);
        let taken = (0..200)
            .filter(|_| outbox.push(Outbound::Text(long.clone())) && outbox.push(key.clone()))
            .count();
        assert_eq!(taken, 32, "MiB wait");
        assert!(outbox.next().is_err(), "the connection goes on");
    }

    #[test]
    fn a_queue_nobody_empties_ends_the_connection_and_takes_no_more() {
        let outbox = opened();
        let key = Outbound::Key {
            keysym: 0x61,
            down: true,
            number: None,
        };
        let taken = (0..2 * MAX_QUEUED)
            .filter(|_| outbox.push(key.clone()))
            .count();
        assert_eq!(taken, MAX_QUEUED);
        assert!(outbox.lock().messages.is_empty());
        assert!(outbox.next().is_err());
    }
}
