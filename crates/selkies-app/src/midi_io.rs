/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The MIDI inputs of this machine, handed to the session while its user wants that.
//!
//! One thread ([`Midi`]) looks which inputs there are, opens each, and says what they play, past the
//! window's thread, which may be drawing: `midi,c,<port>,<base64 name>,<tab>` names an input, under a
//! number of its own and with an id by which a client that comes back finds it; `midi,m,<port>,<us>,<hex>`
//! is one whole message of it; and `midi,d,<port>` takes the input back.
//!
//! The server plays the messages of a connection by one clock, by which it keeps the spacing they were
//! played with. The systems count each input's time from another moment, so a message is stamped here,
//! as it arrives.

use std::any::Any;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::Mutex;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod system;

/// What the names of the inputs the server publishes begin with. On the server's own machine they are
/// among the ones there are, and each would be handed back.
const PUBLISHED: &str = "Selkies MIDI ";
/// Active Sensing, which some devices send several times a second. A listener that has had one lets go
/// of every note once they stop, as they would at each stall of the network.
const ACTIVE_SENSING: u8 = 0xfe;
const SYSEX: u8 = 0xf0;
const SYSEX_END: u8 = 0xf7;
/// The first of the messages that may stand within a SysEx.
const REAL_TIME: u8 = 0xf8;
/// The longest message the server takes.
const LONGEST: usize = 16 * 1024;
/// The most inputs a session has.
const MOST: usize = 32;
/// How often the inputs there are looked for.
const LOOK: Duration = Duration::from_secs(1);

/// Takes the messages of one input as they arrive.
pub type Heard = Box<dyn FnMut(&[u8]) + Send>;
/// Sends one verb to the session.
pub type Say = Arc<dyn Fn(String) + Send + Sync>;

/// An input there is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    /// What the system tells it from the others by.
    pub id: String,
    pub name: String,
}

/// The MIDI of a system.
pub trait Machine: Send {
    /// The inputs there are now.
    fn inputs(&mut self) -> Vec<Input>;
    /// Opens one for as long as what is returned is kept, or not, as where another program has it.
    fn open(&mut self, id: &str, heard: Heard) -> Option<Box<dyn Any + Send>>;
}

/// The MIDI of this system, where it has any. It is asked for on the window's thread: macOS tells of
/// devices that come and go only where the thread that was first to ask runs its events.
pub fn machine() -> Option<Box<dyn Machine>> {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    return system::machine();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    None
}

/// Whether the client has MIDI on this system at all.
pub const HERE: bool = cfg!(any(windows, target_os = "linux", target_os = "macos"));

/// What becomes of an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Played,
    /// Its user keeps it from the session.
    LeftOut,
    /// The system does not give it, as where another program has it.
    Busy,
}

/// An input as its user is shown it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub state: State,
}

/// What the thread is told.
enum Word {
    /// The server takes what is said from here on, and may know nothing of the inputs.
    Taken,
    /// The connection is gone.
    Lost,
    /// The names of the inputs to leave out.
    LeaveOut(BTreeSet<String>),
    Played {
        port: u32,
        at: u128,
        message: Vec<u8>,
    },
    /// The user has the inputs back.
    End,
}

/// The machine's inputs in the hands of the session, until this is dropped.
pub struct Midi {
    words: Sender<Word>,
    listed: Arc<Mutex<Vec<Listed>>>,
}

impl std::fmt::Debug for Midi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Midi")
    }
}

impl Midi {
    /// Begins to hand the inputs of `machine` but those `left_out` to the session, once
    /// [`Midi::taken`]. `changed` is called as there are others than before.
    pub fn begin(
        machine: Box<dyn Machine>,
        left_out: BTreeSet<String>,
        say: Say,
        changed: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (words, told) = channel();
        let listed = Arc::<Mutex<Vec<Listed>>>::default();
        let mut inputs = Inputs {
            machine,
            say,
            words: words.clone(),
            begun: Instant::now(),
            tab: id(),
            left_out,
            taken: false,
            open: Vec::new(),
            next: 0,
            busy: BTreeSet::new(),
            listed: Arc::clone(&listed),
            changed: Box::new(changed),
        };
        thread::Builder::new()
            .name("midi".to_owned())
            .spawn(move || inputs.run(&told))?;
        Ok(Self { words, listed })
    }

    /// The server takes what is said from now on. It may be told so again.
    pub fn taken(&self) {
        self.tell(Word::Taken);
    }

    /// The connection is gone, and with it all the server was told.
    pub fn lost(&self) {
        self.tell(Word::Lost);
    }

    /// Leaves out the inputs of these names, and takes the others.
    pub fn leave_out(&self, names: BTreeSet<String>) {
        self.tell(Word::LeaveOut(names));
    }

    /// The inputs there are.
    pub fn listed(&self) -> Vec<Listed> {
        self.listed.lock().clone()
    }

    fn tell(&self, word: Word) {
        // The thread ends by its last word alone.
        let _ = self.words.send(word);
    }
}

impl Drop for Midi {
    fn drop(&mut self) {
        self.tell(Word::End);
    }
}

/// A name for these inputs, by which the server gives them back after a connection that broke.
fn id() -> String {
    let mut bytes = [0u8; 16];
    // Without randomness they are as new to it each time.
    let _ = aws_lc_rs::rand::fill(&mut bytes);
    hex(&bytes)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Puts a SysEx together that a system hands over in pieces.
#[derive(Default)]
struct Whole {
    held: Vec<u8>,
}

impl Whole {
    /// The message that `piece` is or ends.
    fn take(&mut self, piece: &[u8]) -> Option<Vec<u8>> {
        let first = *piece.first()?;
        let more = first < 0x80 || first == SYSEX_END;
        if first >= REAL_TIME {
            return (first != ACTIVE_SENSING).then(|| piece.to_vec());
        }
        if !more {
            self.held.clear();
            if first != SYSEX {
                return Some(piece.to_vec());
            }
        } else if self.held.is_empty() {
            // The end of one that was given up.
            return None;
        }
        self.held.extend_from_slice(piece);
        if self.held.len() > LONGEST {
            self.held.clear();
        }
        (self.held.last() == Some(&SYSEX_END)).then(|| std::mem::take(&mut self.held))
    }
}

/// An input in the session.
struct Open {
    input: Input,
    port: u32,
    /// Closes it as it goes.
    _held: Box<dyn Any + Send>,
}

/// What the thread has.
struct Inputs {
    machine: Box<dyn Machine>,
    say: Say,
    words: Sender<Word>,
    begun: Instant,
    tab: String,
    left_out: BTreeSet<String>,
    /// Whether the server takes what is said.
    taken: bool,
    open: Vec<Open>,
    next: u32,
    /// The inputs that did not open, by their ids.
    busy: BTreeSet<String>,
    listed: Arc<Mutex<Vec<Listed>>>,
    changed: Box<dyn Fn() + Send>,
}

impl Inputs {
    fn run(&mut self, told: &Receiver<Word>) {
        self.follow();
        let mut look = Instant::now() + LOOK;
        loop {
            let wait = look.saturating_duration_since(Instant::now());
            match told.recv_timeout(wait) {
                Ok(Word::End) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(word) => self.hear(word),
                Err(RecvTimeoutError::Timeout) => {}
            }
            // Somebody who plays without a pause may plug in another.
            if Instant::now() >= look {
                self.follow();
                look = Instant::now() + LOOK;
            }
        }
        for open in std::mem::take(&mut self.open) {
            self.tell(format!("midi,d,{}", open.port));
        }
    }

    fn tell(&self, verb: String) {
        if self.taken {
            (self.say)(verb);
        }
    }

    fn name(&self, open: &Open) {
        let name = base64::engine::general_purpose::STANDARD.encode(&open.input.name);
        self.tell(format!("midi,c,{},{name},{}", open.port, self.tab));
    }

    fn hear(&mut self, word: Word) {
        match word {
            Word::Taken => {
                self.taken = true;
                for open in &self.open {
                    self.name(open);
                }
            }
            Word::Lost => self.taken = false,
            Word::LeaveOut(names) => {
                self.left_out = names;
                self.follow();
            }
            // One may still say something as it is closed.
            Word::Played { port, at, message } if self.open.iter().any(|o| o.port == port) => {
                self.tell(format!("midi,m,{port},{at},{}", hex(&message)));
            }
            Word::Played { .. } | Word::End => {}
        }
    }

    /// Brings the inputs in the session in line with the ones there are.
    fn follow(&mut self) {
        let mut there = self.machine.inputs();
        there.retain(|input| !input.name.starts_with(PUBLISHED));
        let left_out = &self.left_out;
        let stays =
            |open: &Open| there.contains(&open.input) && !left_out.contains(&open.input.name);
        let gone: Vec<Open> = self.open.extract_if(.., |open| !stays(open)).collect();
        for open in gone {
            self.tell(format!("midi,d,{}", open.port));
        }
        self.busy.retain(|id| there.iter().any(|one| one.id == *id));

        let mut listed = Vec::with_capacity(there.len());
        for input in there {
            let name = input.name.clone();
            let state = if self.left_out.contains(&name) {
                State::LeftOut
            } else if self.open.iter().any(|open| open.input == input) || self.take(input) {
                State::Played
            } else {
                State::Busy
            };
            listed.push(Listed { name, state });
        }
        let mut shown = self.listed.lock();
        if *shown != listed {
            *shown = listed;
            drop(shown);
            (self.changed)();
        }
    }

    /// Opens an input for the session; whether the system gave it.
    fn take(&mut self, input: Input) -> bool {
        if self.open.len() >= MOST {
            return false;
        }
        let port = self.next;
        let (words, begun) = (self.words.clone(), self.begun);
        let mut whole = Whole::default();
        let heard: Heard = Box::new(move |piece| {
            let at = begun.elapsed().as_micros();
            if let Some(message) = whole.take(piece) {
                let _ = words.send(Word::Played { port, at, message });
            }
        });
        let Some(held) = self.machine.open(&input.id, heard) else {
            if self.busy.insert(input.id) {
                log::warn!(target: "midi", "a MIDI input does not open, as where another program has it");
            }
            return false;
        };
        self.busy.remove(&input.id);
        self.next += 1;
        let open = Open {
            input,
            port,
            _held: held,
        };
        self.name(&open);
        self.open.push(open);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// Inputs that are played by the test, each with what closes with it.
    #[derive(Clone, Default)]
    struct Shelf {
        there: Arc<Mutex<Vec<Input>>>,
        busy: Arc<Mutex<BTreeSet<String>>>,
        keys: Arc<Mutex<Vec<(String, Heard)>>>,
    }

    struct Closes(Shelf, String);

    impl Drop for Closes {
        fn drop(&mut self) {
            self.0.keys.lock().retain(|(id, _)| *id != self.1);
        }
    }

    impl Machine for Shelf {
        fn inputs(&mut self) -> Vec<Input> {
            self.there.lock().clone()
        }

        fn open(&mut self, id: &str, heard: Heard) -> Option<Box<dyn Any + Send>> {
            if self.busy.lock().contains(id) {
                return None;
            }
            self.keys.lock().push((id.to_owned(), heard));
            Some(Box::new(Closes(self.clone(), id.to_owned())))
        }
    }

    impl Shelf {
        fn with(names: &[&str]) -> Self {
            let shelf = Self::default();
            for name in names {
                shelf.plug(name);
            }
            shelf
        }

        fn plug(&self, name: &str) {
            let input = Input {
                id: format!("id of {name}"),
                name: name.to_owned(),
            };
            self.there.lock().push(input);
        }

        fn unplug(&self, name: &str) {
            self.there.lock().retain(|input| input.name != name);
        }

        fn play(&self, name: &str, message: &[u8]) {
            let id = format!("id of {name}");
            for (key, heard) in self.keys.lock().iter_mut() {
                if *key == id {
                    heard(message);
                }
            }
        }
    }

    /// The thread's own hands, without the thread.
    fn inputs(shelf: &Shelf) -> (Inputs, Receiver<Word>, mpsc::Receiver<String>) {
        let (words, told) = channel();
        let (say, said) = channel();
        let inputs = Inputs {
            machine: Box::new(shelf.clone()),
            say: Arc::new(move |verb| {
                let _ = say.send(verb);
            }),
            words,
            begun: Instant::now(),
            tab: "me".to_owned(),
            left_out: BTreeSet::new(),
            taken: false,
            open: Vec::new(),
            next: 0,
            busy: BTreeSet::new(),
            listed: Arc::default(),
            changed: Box::new(|| {}),
        };
        (inputs, told, said)
    }

    /// What was said, with the time stamps taken out.
    fn said(inputs: &mut Inputs, told: &Receiver<Word>, said: &mpsc::Receiver<String>) -> String {
        while let Ok(word) = told.try_recv() {
            inputs.hear(word);
        }
        let verbs = said.try_iter().map(|verb| {
            let mut parts: Vec<&str> = verb.split(',').collect();
            if parts[1] == "m" {
                parts[3].parse::<u64>().expect("a time stamp");
                parts[3] = "at";
            }
            parts.join(",")
        });
        verbs.collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn an_input_is_named_played_and_taken_back() {
        let shelf = Shelf::with(&["Keys", "Selkies MIDI Keys"]);
        let (mut inputs, told, verbs) = inputs(&shelf);
        let heard = |inputs: &mut Inputs| said(inputs, &told, &verbs);

        inputs.follow();
        shelf.play("Keys", &[0x90, 60, 100]);
        assert_eq!(heard(&mut inputs), "", "nobody takes it yet");

        inputs.hear(Word::Taken);
        shelf.play("Keys", &[0x90, 60, 100]);
        shelf.play("Keys", &[ACTIVE_SENSING]);
        shelf.play("Keys", &[0xf8]);
        assert_eq!(
            heard(&mut inputs),
            "midi,c,0,S2V5cw==,me midi,m,0,at,903c64 midi,m,0,at,f8"
        );

        shelf.plug("Pads");
        inputs.follow();
        shelf.unplug("Keys");
        inputs.follow();
        shelf.plug("Keys");
        inputs.follow();
        assert_eq!(
            heard(&mut inputs),
            "midi,c,1,UGFkcw==,me midi,d,0 midi,c,2,S2V5cw==,me",
            "a number is not used twice"
        );

        inputs.hear(Word::Lost);
        shelf.play("Pads", &[0x80, 60, 0]);
        inputs.hear(Word::Taken);
        assert_eq!(
            heard(&mut inputs),
            "midi,c,1,UGFkcw==,me midi,c,2,S2V5cw==,me midi,m,1,at,803c00"
        );
    }

    #[test]
    fn an_input_left_out_is_closed_and_a_busy_one_is_tried_again() {
        let shelf = Shelf::with(&["Keys", "Pads"]);
        shelf.busy.lock().insert("id of Pads".to_owned());
        let (mut inputs, told, verbs) = inputs(&shelf);
        inputs.hear(Word::Taken);
        inputs.follow();
        let states = |inputs: &Inputs| -> Vec<State> {
            inputs.listed.lock().iter().map(|one| one.state).collect()
        };
        assert_eq!(states(&inputs), [State::Played, State::Busy]);
        assert_eq!(said(&mut inputs, &told, &verbs), "midi,c,0,S2V5cw==,me");

        shelf.busy.lock().clear();
        inputs.hear(Word::LeaveOut(BTreeSet::from(["Keys".to_owned()])));
        assert_eq!(states(&inputs), [State::LeftOut, State::Played]);
        assert_eq!(
            said(&mut inputs, &told, &verbs),
            "midi,d,0 midi,c,1,UGFkcw==,me"
        );
        assert_eq!(shelf.keys.lock().len(), 1, "another program may have it");
    }

    #[test]
    fn a_sysex_in_pieces_is_one_message() {
        let mut whole = Whole::default();
        assert_eq!(whole.take(&[SYSEX, 1, 2]), None);
        assert_eq!(whole.take(&[0xf8]), Some(vec![0xf8]), "a clock within it");
        assert_eq!(whole.take(&[3, 4]), None);
        let all = vec![SYSEX, 1, 2, 3, 4, SYSEX_END];
        assert_eq!(whole.take(&[SYSEX_END]), Some(all.clone()));
        assert_eq!(whole.take(&all), Some(all));

        assert_eq!(whole.take(&[SYSEX, 1]), None);
        assert_eq!(whole.take(&[0x90, 1, 2]), Some(vec![0x90, 1, 2]));
        assert_eq!(whole.take(&[3, SYSEX_END]), None, "it was given up");

        assert_eq!(whole.take(&[SYSEX]), None);
        assert_eq!(whole.take(&vec![0; LONGEST]), None);
        assert_eq!(whole.take(&[SYSEX_END]), None, "too long for the server");
        assert_eq!(whole.take(&[]), None);
    }

    #[test]
    fn the_thread_ends_with_its_handle_and_gives_everything_back() {
        let shelf = Shelf::with(&["Keys"]);
        let (say, said) = channel();
        let say: Say = Arc::new(move |verb| {
            let _ = say.send(verb);
        });
        let (changed, change) = channel();
        let changed = move || {
            let _ = changed.send(());
        };
        let machine = Box::new(shelf.clone());
        let midi = Midi::begin(machine, BTreeSet::new(), say, changed).expect("a thread");
        midi.taken();
        let second = Duration::from_secs(5);
        assert!(
            said.recv_timeout(second)
                .is_ok_and(|v| v.starts_with("midi,c,0,"))
        );
        change.recv_timeout(second).expect("a list");
        assert_eq!(midi.listed()[0].name, "Keys");
        drop(midi);
        assert_eq!(said.recv_timeout(second).as_deref(), Ok("midi,d,0"));
        assert!(said.recv_timeout(second).is_err(), "the thread is gone");
        assert!(shelf.keys.lock().is_empty());
    }
}
