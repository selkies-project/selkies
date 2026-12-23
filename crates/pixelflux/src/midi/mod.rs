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
//! Each input has a thread of its own, which owns its sinks. Opening a node waits for the daemon,
//! and the sequencer is given a message when it is due, where PipeWire is given it ahead of time
//! and places it within its cycle itself. The thread also follows what the messages leave a
//! listener holding ([`Held`]), and lets go of it when the device or its page is gone.

pub mod pipewire;
pub mod sequencer;

use std::collections::VecDeque;
use std::io;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::wayland::host::now_ns;
use pipewire::Node;
use sequencer::Port;

/// What every input's name in the session begins with. A colon would end the client's name where
/// ALSA's and JACK's programs read an address, and find them another input.
pub const NAME_PREFIX: &str = "Selkies MIDI ";
/// The longest message carried; only a SysEx comes near it.
pub const MAX_MESSAGE: usize = 16 * 1024;
/// Messages an input holds before it drops further ones: more than a second of a USB device
/// sending as fast as it can, which a stall of the network hands over all at once.
const QUEUE: usize = 4096;
/// How long after an attempt an input that lacks its node tries again.
const RETRY: Duration = Duration::from_secs(5);
/// How long a closing input waits for its last messages to be played.
const DRAIN: Duration = Duration::from_millis(500);

const NOTE_OFF: u8 = 0x80;
const NOTE_ON: u8 = 0x90;
const CONTROL_CHANGE: u8 = 0xB0;
const SYSEX: u8 = 0xF0;
const SYSEX_END: u8 = 0xF7;
/// The pedals that keep notes sounding after their keys: sustain, sostenuto, and hold 2.
const PEDALS: [u8; 3] = [64, 66, 69];

/// One complete MIDI 1.0 message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message(Bytes);

/// A message's bytes: at most three in place, so that playing one allocates nothing, and a SysEx
/// shared between the sinks.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Bytes {
    Short([u8; 3], u8),
    Long(Arc<[u8]>),
}

impl Message {
    /// `bytes` as a message, or `None` unless they are exactly one: a status byte and the data
    /// bytes it takes, or a SysEx from its start to its end of at most [`MAX_MESSAGE`].
    pub fn new(bytes: &[u8]) -> Option<Message> {
        let (&status, data) = bytes.split_first()?;
        if status == SYSEX {
            let (&end, body) = data.split_last()?;
            let whole = end == SYSEX_END && body.iter().all(|b| *b < 0x80);
            return (whole && bytes.len() <= MAX_MESSAGE)
                .then(|| Message(Bytes::Long(bytes.into())));
        }
        let takes = match status {
            0x80..=0xBF | 0xE0..=0xEF | 0xF2 => 2,
            0xC0..=0xDF | 0xF1 | 0xF3 => 1,
            0xF6 | 0xF8 | 0xFA..=0xFC | 0xFE | 0xFF => 0,
            _ => return None,
        };
        if data.len() != takes || data.iter().any(|b| *b >= 0x80) {
            return None;
        }
        let mut short = [0; 3];
        short[..bytes.len()].copy_from_slice(bytes);
        Some(Message(Bytes::Short(short, bytes.len() as u8)))
    }

    /// The message as it goes over a MIDI cable.
    pub fn bytes(&self) -> &[u8] {
        match &self.0 {
            Bytes::Short(bytes, len) => &bytes[..usize::from(*len)],
            Bytes::Long(bytes) => bytes,
        }
    }

    /// A channel message made here, whose bytes are known to be one.
    fn channel(status: u8, channel: u8, first: u8, second: u8) -> Message {
        Message(Bytes::Short([status | channel, first, second], 3))
    }
}

/// A message and when it is to be heard, in `CLOCK_MONOTONIC` nanoseconds.
#[derive(Clone, Debug)]
pub struct Event {
    pub due: i64,
    pub message: Message,
}

/// What a listener would be left holding if the input fell silent: the keys that are down on each
/// channel, and the pedals.
#[derive(Default)]
struct Held {
    keys: [u128; 16],
    pedals: [[bool; PEDALS.len()]; 16],
}

impl Held {
    /// Take in a message the listeners were given.
    fn follow(&mut self, message: &Message) {
        let &[status, first, second] = message.bytes() else {
            return;
        };
        let channel = usize::from(status & 0x0F);
        match status & 0xF0 {
            NOTE_ON if second > 0 => self.keys[channel] |= 1 << first,
            NOTE_ON | NOTE_OFF => self.keys[channel] &= !(1 << first),
            CONTROL_CHANGE => {
                if let Some(pedal) = PEDALS.iter().position(|p| *p == first) {
                    self.pedals[channel][pedal] = second >= 64;
                }
            }
            _ => {}
        }
    }

    /// The messages that let go of everything held, which is then held no more.
    fn release(&mut self) -> Vec<Message> {
        let mut messages = Vec::new();
        for (channel, (keys, pedals)) in (0..).zip(self.keys.iter().zip(&self.pedals)) {
            for key in (0..128).filter(|key| keys & (1 << key) != 0) {
                messages.push(Message::channel(NOTE_OFF, channel, key, 64));
            }
            for (pedal, _) in PEDALS.iter().zip(pedals).filter(|(_, down)| **down) {
                messages.push(Message::channel(CONTROL_CHANGE, channel, *pedal, 0));
            }
        }
        *self = Held::default();
        messages
    }
}

/// The sinks an input is published in, by name, or why there is none.
pub type Opened = Result<Vec<&'static str>, String>;

enum Command {
    Play(Event),
    Release,
}

/// One published input. Dropping it lets go of what is held and withdraws it, off the caller's
/// thread; [`MidiInput::close`] waits for that.
pub struct MidiInput {
    commands: Sender<Command>,
    /// Messages sent and not yet given to the sinks.
    waiting: Arc<AtomicUsize>,
    /// Whether the last message was dropped.
    lost: bool,
    thread: JoinHandle<()>,
}

impl MidiInput {
    /// Publish an input as [`NAME_PREFIX`] and `name`. It returns at once, and messages sent before
    /// the sinks are open wait for them; `opened` is told on the input's own thread which sinks
    /// took it.
    pub fn open(name: &str, opened: impl FnOnce(Opened) + Send + 'static) -> io::Result<MidiInput> {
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
        self.waiting.fetch_add(1, Ordering::Relaxed);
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
                    self.play(event);
                    unplayed.fetch_sub(1, Ordering::Relaxed);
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
        self.held.follow(&event.message);
        self.last_due = self.last_due.max(event.due);
        event.due = self.last_due;
        if self.port.is_some() {
            self.waiting.push_back(event.clone());
        }
        if let Some(node) = &mut self.node {
            node.send(event);
        }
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

/// How long it is until `due`; zero once it has passed.
fn until(due: i64) -> Duration {
    Duration::from_nanos(u64::try_from(due - now_ns()).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_message_is_one() {
        let whole: [&[u8]; 12] = [
            &[0x90, 60, 100],
            &[0x80, 60, 0],
            &[0xE3, 0, 64],
            &[0xC0, 5],
            &[0xD9, 127],
            &[0xF1, 0x23],
            &[0xF2, 1, 2],
            &[0xF8],
            &[0xFF],
            &[0xF0, 0xF7],
            &[0xF0, 0x7E, 0x7F, 6, 1, 0xF7],
            &[0xF6],
        ];
        for bytes in whole {
            assert_eq!(
                Message::new(bytes).as_ref().map(Message::bytes),
                Some(bytes),
                "{bytes:x?}"
            );
        }
        let broken: [&[u8]; 14] = [
            &[],
            &[60, 100],
            &[0x90],
            &[0x90, 60],
            &[0x90, 60, 100, 0],
            &[0x90, 60, 0x80],
            &[0xC0, 5, 6],
            &[0xF8, 0],
            &[0xF0],
            &[0xF0, 1, 2],
            &[0xF0, 0x90, 0xF7],
            &[0xF7],
            &[0xF4],
            &[0xFD],
        ];
        for bytes in broken {
            assert_eq!(Message::new(bytes), None, "{bytes:x?}");
        }
    }

    #[test]
    fn a_sysex_is_carried_up_to_the_limit() {
        let sysex = |len: usize| {
            let mut bytes = vec![0; len];
            bytes[0] = SYSEX;
            bytes[len - 1] = SYSEX_END;
            Message::new(&bytes)
        };
        assert_eq!(sysex(MAX_MESSAGE).unwrap().bytes().len(), MAX_MESSAGE);
        assert_eq!(sysex(MAX_MESSAGE + 1), None);
    }

    #[test]
    fn what_is_held_is_let_go_once() {
        let mut held = Held::default();
        let messages: [&[u8]; 11] = [
            &[0x90, 60, 100],
            &[0x90, 64, 100],
            &[0x90, 60, 0],
            &[0x9F, 0, 1],
            &[0x91, 127, 90],
            &[0x81, 127, 0],
            &[0xB0, 64, 127],
            &[0xB0, 66, 127],
            &[0xB0, 66, 10],
            &[0xB0, 7, 127],
            &[0xF8],
        ];
        for bytes in messages {
            held.follow(&Message::new(bytes).unwrap());
        }
        let released = held.release();
        let released: Vec<&[u8]> = released.iter().map(Message::bytes).collect();
        let expected: [&[u8]; 3] = [&[0x80, 64, 64], &[0xB0, 64, 0], &[0x8F, 0, 64]];
        assert_eq!(released, expected);
        assert!(held.release().is_empty(), "nothing is let go twice");
    }
}
