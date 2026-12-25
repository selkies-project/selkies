/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Virtual MIDI inputs: the MIDI devices of the user's own machine, published to the session.
//!
//! Selkies hands each message of a device to [`MidiInput::send`] with the time it is to be heard,
//! and the input plays it into every sink there is:
//!
//! - a PipeWire `Midi/Source` node, see [`pipewire`], which JACK programs, patchbays, and
//!   PipeWire's own clients read;
//! - an ALSA sequencer port where `/dev/snd/seq` opens, see [`sequencer`], for programs that read
//!   ALSA MIDI alone.
//!
//! PipeWire's own bridge lists the sequencer's ports too, and calls the port of a device a physical
//! input, which is what programs that connect themselves look for. A port beside a node therefore
//! says that a program made it, so that such a program plays every key once. Where no daemon
//! answers, the port says it is a device's, as which a daemon that starts later lists it.
//!
//! Both sinks are Linux's. Another system has none yet, and an input there finds nowhere to go, as
//! in a session that lacks both.
//!
//! Each input has a thread of its own, which owns its sinks. Opening a node waits for the daemon,
//! and the sequencer is given a message when it is due, where PipeWire is given it ahead of time
//! and places it within its cycle itself. The thread also follows what the messages leave a
//! listener holding ([`Held`]), and lets go of it when the device or its page is gone.

mod message;
#[cfg(not(target_os = "linux"))]
mod no_sinks;
#[cfg(target_os = "linux")]
pub mod pipewire;
#[cfg(target_os = "linux")]
pub mod sequencer;

use std::collections::VecDeque;
use std::io;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::clock::now_ns;
use message::Held;
pub use message::{MAX_MESSAGE, Message};
#[cfg(not(target_os = "linux"))]
use no_sinks::{Node, Port};
#[cfg(target_os = "linux")]
use pipewire::Node;
#[cfg(target_os = "linux")]
use sequencer::Port;

/// What every input's name in the session begins with. A colon would end the client's name where
/// ALSA's and JACK's programs read an address, and find them another input.
pub const NAME_PREFIX: &str = "Selkies MIDI ";
/// What the sequencer keeps a name in, the zero that ends it included.
const NAME_LEN: usize = 64;
/// The longest name [`MidiInput::open`] publishes whole, in bytes: what the sequencer has room for
/// after [`NAME_PREFIX`].
pub const NAME_MAX: usize = NAME_LEN - 1 - NAME_PREFIX.len();
/// The most inputs there are at a time, those still being withdrawn included: twice what a session
/// has, so that it can change all of them at once.
const MAX_INPUTS: usize = 64;
/// Messages an input holds before it drops further ones: more than a second of a USB device
/// sending as fast as it can, which a stall of the network hands over all at once. A long SysEx
/// counts as several ([`weight`]).
const QUEUE: usize = 4096;
/// How long after an attempt an input that lacks its node tries again.
const RETRY: Duration = Duration::from_secs(5);
/// How long a closing input waits for its last messages to be played.
const DRAIN: Duration = Duration::from_millis(500);

/// A message and when it is to be heard, in `CLOCK_MONOTONIC` nanoseconds.
#[derive(Clone, Debug)]
pub struct Event {
    pub due: i64,
    pub message: Message,
}

/// The sinks an input is published in, by name, or why there is none.
pub type Opened = Result<Vec<&'static str>, String>;

enum Command {
    Play(Event),
    Release,
}

/// One of the [`MAX_INPUTS`], held by an input's thread until the input is withdrawn. Dropping an
/// input only asks for that, and a client can name and take back inputs faster than they go.
struct Slot;

/// How many slots are taken.
static TAKEN: AtomicUsize = AtomicUsize::new(0);

impl Slot {
    /// Take a slot; fails while all of them are taken.
    fn take() -> io::Result<Slot> {
        // Given back as it is dropped, by this function too where it is one too many.
        let slot = Slot;
        let taken = TAKEN.fetch_add(1, Ordering::Relaxed);
        if taken >= MAX_INPUTS {
            return Err(io::Error::other("too many inputs are open or closing"));
        }
        Ok(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        TAKEN.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One published input. Dropping it lets go of what is held and withdraws it, off the caller's
/// thread; [`MidiInput::close`] waits for that.
pub struct MidiInput {
    commands: Sender<Command>,
    /// The [`weight`] of the messages sent and not yet given to the sinks.
    waiting: Arc<AtomicUsize>,
    /// Whether the last message was dropped.
    lost: bool,
    thread: JoinHandle<()>,
}

impl MidiInput {
    /// Publish an input as [`NAME_PREFIX`] and `name`. It returns at once, and messages sent before
    /// the sinks are open wait for them; `opened` is told on the input's own thread which sinks
    /// took it. Fails where there is no thread for the input, or no [`Slot`].
    pub fn open(name: &str, opened: impl FnOnce(Opened) + Send + 'static) -> io::Result<MidiInput> {
        let slot = Slot::take()?;
        let (commands, received) = channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let mut player = Player {
            name: format!("{NAME_PREFIX}{name}"),
            node: None,
            port: None,
            retry_at: Instant::now(),
            held: Held::default(),
            waiting: VecDeque::new(),
            last_due: 0,
        };
        let thread = {
            let unplayed = waiting.clone();
            thread::Builder::new()
                .name("pixelflux-midi".into())
                .spawn(move || {
                    opened(player.open_sinks());
                    player.run(&received, &unplayed);
                    drop(player);
                    drop(slot);
                })?
        };
        Ok(MidiInput {
            commands,
            waiting,
            lost: false,
            thread,
        })
    }

    /// Play `message` at `due`, in `CLOCK_MONOTONIC` nanoseconds, or as soon as it can be once that
    /// has passed. An input plays its messages in the order they were sent, so one due before the
    /// last is played with it. False where the input holds as many as it takes and this one is
    /// lost; what the messages before it hold is then let go of, since it may have been a key's
    /// release.
    pub fn send(&mut self, due: i64, message: Message) -> bool {
        if self.waiting.load(Ordering::Relaxed) >= QUEUE {
            if !mem::replace(&mut self.lost, true) {
                self.release();
            }
            return false;
        }
        self.lost = false;
        self.waiting.fetch_add(weight(&message), Ordering::Relaxed);
        self.commands
            .send(Command::Play(Event { due, message }))
            .is_ok()
    }

    /// Let go of every key and pedal held, for an input whose page is gone while it stays.
    pub fn release(&self) {
        let _ = self.commands.send(Command::Release);
    }

    /// Let go of what is held, withdraw the input, and wait until it is gone.
    pub fn close(self) {
        drop(self.commands);
        let _ = self.thread.join();
    }
}

/// An input's thread: its sinks and what it has yet to play.
struct Player {
    /// The input's name in the session.
    name: String,
    node: Option<Node>,
    port: Option<Port>,
    retry_at: Instant,
    held: Held,
    /// What the sequencer's port has yet to play, in order.
    waiting: VecDeque<Event>,
    last_due: i64,
}

impl Player {
    /// Whether the input lacks its node: there is none, or it failed, and no port stands in for it.
    fn lacks_node(&self) -> bool {
        self.node.as_ref().is_none_or(Node::failed) && !self.port.as_ref().is_some_and(Port::alone)
    }

    /// Open the node, and the port unless it is open already.
    fn open_sinks(&mut self) -> Opened {
        let mut reasons = Vec::new();
        self.node = None;
        match Node::open(&self.name) {
            Ok(node) => self.node = Some(node),
            Err(e) => reasons.push(format!("PipeWire: {e}")),
        }
        if self.port.is_none() {
            match Port::open(&self.name, self.node.is_none()) {
                Ok(port) => self.port = Some(port),
                Err(e) => reasons.push(format!("ALSA sequencer: {e}")),
            }
        }
        self.retry_at = Instant::now() + RETRY;
        let node = self.node.is_some().then_some("PipeWire node");
        let port = self.port.is_some().then_some("ALSA sequencer port");
        let sinks: Vec<_> = node.into_iter().chain(port).collect();
        if sinks.is_empty() {
            Err(reasons.join("; "))
        } else {
            Ok(sinks)
        }
    }

    /// Play what comes until the input is dropped, then let go of what is held and play that out.
    fn run(&mut self, commands: &Receiver<Command>, unplayed: &AtomicUsize) {
        loop {
            let command = match self.waiting.front() {
                Some(event) => commands.recv_timeout(until(event.due)),
                None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match command {
                Ok(Command::Play(event)) => {
                    let weight = weight(&event.message);
                    self.play(event);
                    unplayed.fetch_sub(weight, Ordering::Relaxed);
                }
                Ok(Command::Release) => self.release(),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.play_due();
        }
        self.release();
        while let Some(event) = self.waiting.front() {
            thread::sleep(until(event.due));
            self.play_due();
        }
        if let Some(node) = &self.node {
            node.drain(DRAIN);
        }
    }

    /// Give one message to the sinks, opening the node again first where the input lacks it.
    fn play(&mut self, mut event: Event) {
        if self.lacks_node() && Instant::now() >= self.retry_at {
            let _ = self.open_sinks();
        }
        self.last_due = self.last_due.max(event.due);
        event.due = self.last_due;
        let message = event.message.clone();
        if self.port.is_some() {
            self.waiting.push_back(event.clone());
        }
        let heard = self.node.as_mut().is_none_or(|node| node.send(event));
        self.held.follow(&message, heard);
    }

    /// Let go of what is held, after everything given to the sinks so far.
    fn release(&mut self) {
        let due = self.last_due.max(now_ns());
        for message in self.held.release() {
            self.play(Event { due, message });
        }
    }

    /// Write the port the messages that have fallen due.
    fn play_due(&mut self) {
        let now = now_ns();
        while self.waiting.front().is_some_and(|event| event.due <= now) {
            if let (Some(event), Some(port)) = (self.waiting.pop_front(), &self.port) {
                port.play(&event.message);
            }
        }
    }
}

/// How many of the messages in [`QUEUE`] one stands for: one, and a further one for every 256 bytes.
fn weight(message: &Message) -> usize {
    1 + message.bytes().len() / 256
}

/// How long it is until `due`; zero once it has passed.
fn until(due: i64) -> Duration {
    Duration::from_nanos(u64::try_from(due - now_ns()).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_holds_few_long_messages_and_many_short_ones() {
        let taken = |bytes: &[u8]| {
            let (commands, _unread) = channel();
            let mut input = MidiInput {
                commands,
                waiting: Arc::default(),
                lost: false,
                thread: thread::spawn(|| {}),
            };
            let message = Message::new(bytes).unwrap();
            (0..=QUEUE)
                .take_while(|_| input.send(0, message.clone()))
                .count()
        };
        let sysex = [&[0xF0][..], &[0; MAX_MESSAGE - 2], &[0xF7]].concat();
        assert_eq!(taken(&[0xF8]), QUEUE);
        let long = taken(&sysex) * MAX_MESSAGE;
        assert!((512 << 10..=1 << 20).contains(&long), "{long} bytes");
    }

    #[test]
    fn an_input_has_its_slot_until_it_is_withdrawn() {
        let mut slots: Vec<Slot> = std::iter::from_fn(|| Slot::take().ok()).collect();
        assert_eq!(slots.len(), MAX_INPUTS);
        assert!(MidiInput::open("One more", |_| {}).is_err());
        slots.pop();
        assert!(Slot::take().is_ok());
    }
}
