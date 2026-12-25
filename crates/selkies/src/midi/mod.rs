/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! MIDI input: the MIDI devices of the user's own machine, as MIDI inputs of the session.
//!
//! A page names each MIDI input its browser has and forwards what it plays over the input channel,
//! and [`MidiInputs`] publishes an input of that name in the session ([`pixelflux::midi`]): a
//! PipeWire node, and an ALSA sequencer port where the session has a sequencer. The verbs are
//! `midi,c,<port>,<base64 name>,<tab>` (the browser has this input; the number is the page's own,
//! and the tab is the id the page takes its display back with, empty where it has none),
//! `midi,d,<port>` (it went), and `midi,m,<port>,<us>,<hex>` (one whole MIDI message, with the
//! browser's time stamp in microseconds). A controller may send them; where the operator has
//! `midi_enabled` locked off there is no table, and they do nothing.
//!
//! The table is made once for the process, like the gamepad slots, and outlives every transport.
//! An input whose connection ends lets go of the keys and pedals it held and stays for the next
//! page with a device of its name, so what the user connected it to in a patchbay survives a
//! reload and a switch of transport. The tab that had it comes first, and need not wait for the
//! end of the connection it left: one that died on the page's side alone, as when the client
//! changes networks, stands here until it is found dead. An input leaves the session when its
//! device does, when the page turns MIDI off, and when there turns out to be nowhere to publish
//! it, on which word ([`UNAVAILABLE`]) the page that has it by then turns MIDI off.
//!
//! A network hands messages over unevenly, so each is played by its time stamp rather than by its
//! arrival ([`Clock`]).

#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use base64::Engine as _;
use log::{debug, info, warn};
use parking_lot::Mutex;
use pixelflux::midi::{Message, MidiInput, NAME_MAX};

use crate::gamepad::ConnId;
use crate::stats::now_ns;

/// The most inputs a session has, those waiting for their page included.
pub const MAX_INPUTS: usize = 32;
/// The most a message waits to be heard in step with those around it, in nanoseconds.
pub const HOLD_MAX: i64 = 20_000_000;
/// A page's delays count for one to two of these, in nanoseconds.
const SPAN: i64 = 10_000_000_000;
/// The most of a name that is read as its page sends it, in base64, whatever its length: many times
/// what is kept of it.
const NAME_SENT_MAX: usize = 1024;
/// The longest id of a tab, in characters.
const TAB_MAX: usize = 64;
/// The system action that tells a page its input could be published nowhere.
const UNAVAILABLE: &str = "midi_unavailable";

/// The least and the greatest delay seen over one [`SPAN`].
#[derive(Clone, Copy)]
struct Span {
    least: i64,
    most: i64,
}

impl Span {
    const EMPTY: Span = Span {
        least: i64::MAX,
        most: i64::MIN,
    };
}

/// Turns a page's time stamps into the times its messages are heard, on this machine's clock.
///
/// A message's delay is its arrival less its stamp, which means nothing by itself, since the two
/// clocks have nothing to do with each other. The least delay seen lately is that of a message
/// nothing held up, and the greatest says how late the path makes one. Every message is heard at
/// its stamp plus the greatest, so one that came through quickly waits as long as a late one was
/// held up, and a run keeps the spacing it was played with. The wait follows the path that way,
/// and is close to none on a local network.
///
/// It ends at [`HOLD_MAX`], past which it would be felt in the playing. A message later than that
/// met a stall rather than what the path does all the time: it is due as it arrives, and leaves the
/// wait of the others as it was. It is not due before that, though its stamp says so: a sink plays
/// what is overdue at the start of its next cycle, and the keys of a chord that arrive on either
/// side of one would be heard a cycle apart.
struct Clock {
    /// The span before, and the one that runs until `turns_at`.
    spans: [Span; 2],
    turns_at: i64,
}

impl Default for Clock {
    fn default() -> Self {
        Clock {
            spans: [Span::EMPTY; 2],
            turns_at: i64::MIN,
        }
    }
}

impl Clock {
    /// When a message stamped `stamp` and arriving at `now` is due, all in nanoseconds: from now to
    /// [`HOLD_MAX`] later, whatever the stamp says.
    fn due(&mut self, stamp: i64, now: i64) -> i64 {
        if now >= self.turns_at {
            let idle = now.saturating_sub(self.turns_at) >= SPAN;
            let before = if idle { Span::EMPTY } else { self.spans[1] };
            self.spans = [before, Span::EMPTY];
            self.turns_at = now + SPAN;
        }
        let delay = now.saturating_sub(stamp);
        let [before, current] = &mut self.spans;
        current.least = current.least.min(delay);
        let least = current.least.min(before.least);
        if delay.saturating_sub(least) <= HOLD_MAX {
            current.most = current.most.max(delay);
        }
        let most = current.most.max(before.most);
        let hold = most.saturating_sub(least).clamp(0, HOLD_MAX);
        (now - delay.saturating_sub(least) + hold).max(now)
    }
}

/// A published input as the table drives it.
trait Output: Send {
    fn send(&mut self, due: i64, message: Message) -> bool;
    fn release(&self);
    fn close(self: Box<Self>);
}

impl Output for MidiInput {
    fn send(&mut self, due: i64, message: Message) -> bool {
        MidiInput::send(self, due, message)
    }

    fn release(&self) {
        MidiInput::release(self);
    }

    fn close(self: Box<Self>) {
        MidiInput::close(*self);
    }
}

/// What is called, on a thread of the input's own, where an input cannot be published.
type Failed = Box<dyn FnOnce() + Send>;
/// Sends a page a system action.
type Answer = Box<dyn FnOnce(&str) + Send>;
/// Publishes an input under a name.
type Opener = Box<dyn Fn(&str, Failed) -> io::Result<Box<dyn Output>> + Send + Sync>;

/// Publish an input called `name` in the session, and log where it can be found there.
fn publish(name: &str, failed: Failed) -> io::Result<Box<dyn Output>> {
    let label = name.to_string();
    let input = MidiInput::open(name, move |opened| match opened {
        Ok(sinks) => {
            info!(target: "midi", "MIDI input '{label}' published: {}.", sinks.join(", "))
        }
        Err(reasons) => {
            warn!(target: "midi", "MIDI input '{label}' cannot be published: {reasons}.");
            failed();
        }
    })?;
    Ok(Box::new(input))
}

/// One input of the session.
struct Source {
    /// The browser's name for the device.
    device: String,
    /// The name it is published under: `device`, with a number where that was taken
    /// ([`numbered`]).
    name: String,
    output: Box<dyn Output>,
    /// The connection playing it and the page's number for it; none while it waits for a page.
    player: Option<(ConnId, u32)>,
    /// Sends that page a system action. It keeps the page's transport, so it goes with the page.
    answer: Option<Answer>,
    /// The tab of the page that has it or had it last; empty where that has no id.
    tab: String,
    /// Its own among all the table ever had, which neither its page nor its name is.
    id: u64,
}

#[derive(Default)]
struct Table {
    sources: Vec<Source>,
    /// How many inputs were opened so far.
    opened: u64,
    clocks: HashMap<ConnId, Clock>,
}

/// The session's MIDI inputs, and the pages playing them.
pub struct MidiInputs {
    open: Opener,
    table: Arc<Mutex<Table>>,
}

impl MidiInputs {
    /// An empty table, which publishes nothing until a page names an input; none where the
    /// operator has `midi_enabled` locked off.
    pub fn from_settings() -> Option<Arc<MidiInputs>> {
        let enabled = crate::settings::settings().midi_enabled();
        (enabled.on || !enabled.locked).then(|| Self::with(Box::new(publish)))
    }

    fn with(open: Opener) -> Arc<MidiInputs> {
        Arc::new(MidiInputs {
            open,
            table: Arc::default(),
        })
    }

    /// Act on one `midi,` message of `conn`, already admitted; the error says what is wrong with
    /// it, and `answer` sends the page a system action.
    pub fn handle(
        &self,
        conn: ConnId,
        msg: &str,
        answer: impl FnOnce(&str) + Send + 'static,
    ) -> Result<(), String> {
        let mut fields = msg.split(',').skip(1);
        let mut field = |what: &str| fields.next().ok_or(format!("no {what}"));
        let verb = field("verb")?;
        let port = field("port")?.parse().map_err(|_| "no port number")?;
        let player = (conn, port);
        match verb {
            "c" => {
                let name = device_name(field("name")?)?;
                let tab: String = fields.next().unwrap_or("").chars().take(TAB_MAX).collect();
                self.connect(player, tab, &name, Box::new(answer))
            }
            "d" => {
                self.table
                    .lock()
                    .sources
                    .retain(|s| s.player != Some(player));
                Ok(())
            }
            "m" => {
                let stamp: i64 = field("time stamp")?.parse().map_err(|_| "no time stamp")?;
                let message =
                    Message::from_hex(field("message")?).ok_or("not one whole MIDI message")?;
                self.play(player, stamp.saturating_mul(1_000), message, now_ns());
                Ok(())
            }
            _ => Err("an unknown verb".into()),
        }
    }

    /// Give `player` the input of its `device`: the one its `tab` had, whether or not the
    /// connection it had it on has ended, the one another page left in the session, or a new one,
    /// in place of an input nobody plays where the session has [`MAX_INPUTS`].
    fn connect(
        &self,
        player: (ConnId, u32),
        tab: String,
        device: &str,
        answer: Answer,
    ) -> Result<(), String> {
        let Table {
            sources, opened, ..
        } = &mut *self.table.lock();
        if let Some(at) = sources.iter().position(|s| s.player == Some(player)) {
            if sources[at].device == device {
                return Ok(());
            }
            sources.remove(at);
        }
        let left = |s: &Source| match s.player {
            None => true,
            Some((conn, _)) => conn != player.0 && s.tab == tab && !tab.is_empty(),
        };
        if let Some(source) = sources
            .iter_mut()
            .filter(|s| s.device == device && left(s))
            .min_by_key(|s| s.tab != tab)
        {
            if source.player.replace(player).is_some() {
                source.output.release();
            }
            source.answer = Some(answer);
            source.tab = tab;
            debug!(target: "midi", "MIDI input '{}' has a page again.", source.name);
            return Ok(());
        }
        if sources.len() >= MAX_INPUTS {
            let left = sources
                .iter()
                .position(|s| s.player.is_none())
                .ok_or("the session has as many MIDI inputs as it takes")?;
            sources.remove(left);
        }
        let mut name = device.to_string();
        let mut number = 1;
        while sources.iter().any(|s| s.name == name) {
            number += 1;
            name = numbered(device, number);
        }
        *opened += 1;
        let id = *opened;
        let table = self.table.clone();
        let failed = Box::new(move || Self::withdraw(&table, id));
        let output = (self.open)(&name, failed).map_err(|e| format!("no room for it: {e}"))?;
        sources.push(Source {
            device: device.to_string(),
            name,
            output,
            player: Some(player),
            answer: Some(answer),
            tab,
            id,
        });
        Ok(())
    }

    /// Take the input `id` out of `table`, as there is nowhere to publish it, and tell the page
    /// that has it. That can take seconds to show, in which the page may have reloaded or gone, or
    /// have closed this input and opened another by the same number.
    fn withdraw(table: &Mutex<Table>, id: u64) {
        let answer = {
            let sources = &mut table.lock().sources;
            let at = sources.iter().position(|s| s.id == id);
            at.and_then(|at| sources.remove(at).answer)
        };
        if let Some(answer) = answer {
            answer(UNAVAILABLE);
        }
    }

    /// Have `player`'s input play `message`, stamped `stamp` by its page and here at `now`. It is
    /// nobody's where the page's input was refused, or is another page's by now; the page goes on
    /// sending in either case, so nothing is said of each message.
    fn play(&self, player: (ConnId, u32), stamp: i64, message: Message, now: i64) {
        let Table {
            sources, clocks, ..
        } = &mut *self.table.lock();
        let Some(source) = sources.iter_mut().find(|s| s.player == Some(player)) else {
            return;
        };
        let due = clocks.entry(player.0).or_default().due(stamp, now);
        if !source.output.send(due, message) {
            debug!(target: "midi", "MIDI input '{}' is behind and lost a message.", source.name);
        }
    }

    /// Let go of what `conn`'s inputs hold and leave them to the next page with their devices.
    pub fn release_conn(&self, conn: ConnId) {
        let Table {
            sources, clocks, ..
        } = &mut *self.table.lock();
        clocks.remove(&conn);
        for source in sources {
            if source.player.is_some_and(|(of, _)| of == conn) {
                source.output.release();
                source.player = None;
                source.answer = None;
            }
        }
    }

    /// Blocking. Let go of what every input holds and withdraw them all.
    pub fn close(&self) {
        let sources = std::mem::take(&mut self.table.lock().sources);
        // All at once, since closing one waits until what it held has been let go of.
        for source in &sources {
            source.output.release();
        }
        for source in sources {
            source.output.close();
        }
    }
}

/// The name of a device as its page sends it, in base64, fit to be shown and to be part of a
/// client's name, in which a colon has no place ([`pixelflux::midi::NAME_PREFIX`]): Firefox on
/// Linux names a device by its port on the sequencer, `Pads:Pads MIDI 1 24:0`.
fn device_name(encoded: &str) -> Result<String, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cut(encoded, NAME_SENT_MAX))
        .map_err(|_| "a name that is not base64")?;
    let name: String = String::from_utf8_lossy(&bytes)
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == ':' { ' ' } else { c })
        .collect();
    match cut(name.trim(), NAME_MAX).trim_end() {
        "" => Ok("input".to_string()),
        name => Ok(name.to_string()),
    }
}

/// `device` told apart from others of its name, by a number that is never what is cut off.
fn numbered(device: &str, number: u32) -> String {
    let number = format!(" ({number})");
    format!("{}{number}", cut(device, NAME_MAX - number.len()))
}

/// The start of `name`, whole characters of at most `len` bytes together.
fn cut(name: &str, len: usize) -> &str {
    let mut end = name.len().min(len);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// A table whose inputs record what is asked of them, for this module's tests and the dispatcher's.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Every call a table made to the inputs it published, by their names.
    #[derive(Clone, Default)]
    pub(crate) struct Calls {
        made: Arc<Mutex<Vec<String>>>,
        /// What each input opened as [`NOWHERE`] has yet to call.
        failures: Arc<Mutex<Vec<Failed>>>,
    }

    impl Calls {
        pub(crate) fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.made.lock())
        }

        /// Have it turn out that the inputs opened as [`NOWHERE`] can be published nowhere.
        pub(crate) fn fail(&self) {
            for failed in std::mem::take(&mut *self.failures.lock()) {
                failed();
            }
        }
    }

    struct Recorder {
        name: String,
        calls: Calls,
    }

    impl Recorder {
        fn note(&self, call: &str) {
            self.calls.made.lock().push(format!("{call} {}", self.name));
        }
    }

    impl Output for Recorder {
        fn send(&mut self, _due: i64, message: Message) -> bool {
            self.note(&format!("{:02x?}", message.bytes()));
            true
        }

        fn release(&self) {
            self.note("release");
        }

        fn close(self: Box<Self>) {
            self.note("close");
        }
    }

    impl Drop for Recorder {
        fn drop(&mut self) {
            self.note("gone");
        }
    }

    /// The name of an input there is nowhere to publish.
    pub(crate) const NOWHERE: &str = "Nowhere";

    pub(crate) fn table() -> (Arc<MidiInputs>, Calls) {
        let calls = Calls::default();
        let recorded = calls.clone();
        let inputs = MidiInputs::with(Box::new(move |name, failed| {
            if name == NOWHERE {
                recorded.failures.lock().push(failed);
            }
            let input = Recorder {
                name: name.to_string(),
                calls: recorded.clone(),
            };
            input.note("open");
            Ok(Box::new(input))
        }));
        (inputs, calls)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const MS: i64 = 1_000_000;

    fn handle(inputs: &MidiInputs, conn: ConnId, msg: &str) -> Result<(), String> {
        inputs.handle(conn, msg, |action| panic!("answered {action}"))
    }

    fn connect(inputs: &MidiInputs, conn: ConnId, port: u32, name: &str) -> Result<(), String> {
        let name = base64::engine::general_purpose::STANDARD.encode(name);
        handle(inputs, conn, &format!("midi,c,{port},{name}"))
    }

    #[test]
    fn a_run_keeps_its_spacing_over_an_uneven_path() {
        // A note every 25 ms by a clock that has nothing to do with this one, on a path that takes
        // 30 to 42 ms.
        const DELAYS: [i64; 12] = [38, 31, 42, 30, 35, 41, 33, 30, 39, 36, 42, 31];
        let mut clock = Clock::default();
        let mut last = None;
        for n in 0..60 {
            let stamp = 7_000 * MS + n * 25 * MS;
            let now = 900_000 * MS + n * 25 * MS + DELAYS[n as usize % DELAYS.len()] * MS;
            let due = clock.due(stamp, now);
            assert!(due <= now + 12 * MS, "no longer than the path's own spread");
            if n >= 4 {
                assert!(due >= now, "note {n} is not due before it is here");
                if let Some(last) = last {
                    assert_eq!(due - last, 25 * MS, "note {n}");
                }
                last = Some(due);
            }
        }
    }

    #[test]
    fn an_even_path_is_not_waited_for() {
        let mut clock = Clock::default();
        for n in 0..1_000 {
            let now = n * 5 * MS;
            assert_eq!(clock.due(now - 700 * MS, now), now);
        }
    }

    #[test]
    fn a_stall_is_played_at_once_and_forgotten() {
        let mut clock = Clock::default();
        let mut now = 0;
        let mut hear = |stamp: i64, at: i64| {
            now = at;
            clock.due(stamp, now) - now
        };
        assert_eq!(hear(0, 10 * MS), 0);
        assert_eq!(hear(100 * MS, 113 * MS), 0, "the latest so far");
        assert_eq!(hear(200 * MS, 210 * MS), 3 * MS);
        // Three notes a 400 ms stall held up arrive together, the last a millisecond behind.
        assert_eq!(hear(300 * MS, 710 * MS), 0);
        assert_eq!(hear(400 * MS, 710 * MS), 0);
        assert_eq!(hear(500 * MS, 711 * MS), 0);
        assert_eq!(hear(800 * MS, 810 * MS), 3 * MS, "the wait is what it was");
    }

    #[test]
    fn a_path_that_grew_longer_is_followed() {
        let mut clock = Clock::default();
        let mut wait = |n: i64, path: i64| {
            let now = n * 100 * MS + path;
            clock.due(n * 100 * MS, now) - now
        };
        for n in 0..300 {
            let path = if n < 20 { 10 * MS } else { 90 * MS };
            assert_eq!(wait(n, path), 0, "message {n}");
        }
        assert_eq!(wait(300, 95 * MS), 0, "the latest on the longer path");
        assert_eq!(wait(301, 90 * MS), 5 * MS);
    }

    #[test]
    fn no_stamp_makes_a_message_wait_longer_than_the_limit() {
        let mut clock = Clock::default();
        let mut now = 5_000 * MS;
        for stamp in [0, i64::MAX, 3 * MS, i64::MIN, -1, i64::MAX, 0, 9_000 * MS] {
            for _ in 0..3 {
                now += 4_000 * MS;
                let due = clock.due(stamp, now);
                let wait = due - now;
                assert!((0..=HOLD_MAX).contains(&wait), "stamp {stamp} waits {wait}");
            }
        }
    }

    #[test]
    fn an_input_is_published_played_and_withdrawn() {
        let (inputs, calls) = table();
        connect(&inputs, 1, 0, "Keystation 49").unwrap();
        connect(&inputs, 1, 0, "Keystation 49").unwrap();
        assert_eq!(
            calls.take(),
            ["open Keystation 49"],
            "named twice, one input"
        );
        handle(&inputs, 1, "midi,m,0,1000,903c64").unwrap();
        handle(&inputs, 1, "midi,m,0,1500,F07E7F0601F7").unwrap();
        assert_eq!(
            calls.take(),
            [
                "[90, 3c, 64] Keystation 49",
                "[f0, 7e, 7f, 06, 01, f7] Keystation 49"
            ]
        );
        handle(&inputs, 2, "midi,m,0,1000,903c64").unwrap();
        handle(&inputs, 2, "midi,d,0").unwrap();
        assert!(calls.take().is_empty(), "another page's number is its own");
        handle(&inputs, 1, "midi,d,0").unwrap();
        handle(&inputs, 1, "midi,m,0,2000,803c40").unwrap();
        assert_eq!(calls.take(), ["gone Keystation 49"]);
    }

    #[test]
    fn an_input_waits_for_its_page_to_come_back() {
        let (inputs, calls) = table();
        connect(&inputs, 1, 0, "Keys").unwrap();
        connect(&inputs, 1, 1, "Pads").unwrap();
        connect(&inputs, 2, 0, "Faders").unwrap();
        calls.take();
        inputs.release_conn(1);
        assert_eq!(calls.take(), ["release Keys", "release Pads"]);
        let kept = |s: &Source| s.player.is_none() && s.answer.is_some();
        let kept = inputs.table.lock().sources.iter().any(kept);
        assert!(!kept, "nothing keeps the transport of the page that left");
        connect(&inputs, 3, 0, "Pads").unwrap();
        connect(&inputs, 3, 1, "Keys").unwrap();
        assert!(calls.take().is_empty(), "both were there");
        handle(&inputs, 3, "midi,m,1,0,903c64").unwrap();
        assert_eq!(calls.take(), ["[90, 3c, 64] Keys"]);
    }

    /// A page whose connection died can be back before the server hears of it.
    #[test]
    fn a_tab_takes_its_inputs_back_from_the_connection_it_left() {
        let (inputs, calls) = table();
        let connect =
            |conn, tab| handle(&inputs, conn, &format!("midi,c,0,S2V5cw==,{tab}")).unwrap();
        connect(1, "one");
        connect(2, "other");
        assert_eq!(calls.take(), ["open Keys", "open Keys (2)"]);
        connect(3, "other");
        handle(&inputs, 2, "midi,m,0,0,903c64").unwrap();
        assert_eq!(calls.take(), ["release Keys (2)"], "its own, let go of");
        inputs.release_conn(2);
        handle(&inputs, 3, "midi,m,0,0,903c64").unwrap();
        assert_eq!(calls.take(), ["[90, 3c, 64] Keys (2)"], "and kept");

        inputs.release_conn(1);
        inputs.release_conn(3);
        calls.take();
        connect(4, "other");
        connect(5, "one");
        handle(&inputs, 4, "midi,m,0,0,903c64").unwrap();
        handle(&inputs, 5, "midi,m,0,0,903c64").unwrap();
        assert_eq!(
            calls.take(),
            ["[90, 3c, 64] Keys (2)", "[90, 3c, 64] Keys"],
            "each its own again, whoever is first"
        );
        connect(6, "");
        connect(7, "");
        assert_eq!(
            calls.take(),
            ["open Keys (3)", "open Keys (4)"],
            "a page that has no id is no other's"
        );
    }

    #[test]
    fn a_page_is_told_where_there_is_nowhere_to_publish() {
        let (inputs, calls) = table();
        let (answer, answers) = std::sync::mpsc::channel();
        let name = base64::engine::general_purpose::STANDARD.encode(NOWHERE);
        let nowhere = |conn: ConnId| {
            let answer = answer.clone();
            let answer = move |action: &str| answer.send((conn, action.to_string())).unwrap();
            inputs
                .handle(conn, &format!("midi,c,0,{name}"), answer)
                .unwrap();
        };
        nowhere(1);
        calls.fail();
        assert_eq!(answers.try_recv(), Ok((1, UNAVAILABLE.to_string())));
        handle(&inputs, 1, "midi,d,0").unwrap();
        connect(&inputs, 1, 1, "Keys").unwrap();

        nowhere(2);
        nowhere(3);
        inputs.release_conn(2);
        handle(&inputs, 3, "midi,d,0").unwrap();
        calls.fail();
        assert!(
            answers.try_recv().is_err(),
            "a page gone, and one that turned MIDI off"
        );
    }

    /// It can take seconds to show, in which the page may have reloaded, or closed the input and
    /// opened another by the same number.
    #[test]
    fn who_has_an_input_by_then_is_told_there_is_nowhere_for_it() {
        let (inputs, calls) = table();
        let (answer, answers) = std::sync::mpsc::channel();
        let name = base64::engine::general_purpose::STANDARD.encode(NOWHERE);
        let nowhere = |conn: ConnId| {
            let answer = answer.clone();
            let answer = move |action: &str| answer.send((conn, action.to_string())).unwrap();
            inputs
                .handle(conn, &format!("midi,c,0,{name},tab"), answer)
                .unwrap();
        };
        nowhere(1);
        nowhere(2);
        calls.fail();
        assert_eq!(answers.try_recv(), Ok((2, UNAVAILABLE.to_string())));
        assert!(answers.try_recv().is_err(), "the tab's page alone");

        calls.take();
        nowhere(3);
        assert_eq!(
            calls.take(),
            [format!("open {NOWHERE}")],
            "tried again, not taken over"
        );
        handle(&inputs, 3, "midi,d,0").unwrap();
        connect(&inputs, 3, 0, "Keys").unwrap();
        calls.fail();
        assert!(
            answers.try_recv().is_err(),
            "nothing is amiss with this one"
        );
        calls.take();
        handle(&inputs, 3, "midi,m,0,0,903c64").unwrap();
        assert_eq!(calls.take(), ["[90, 3c, 64] Keys"]);
    }

    /// Windows has none of the sinks yet, so a page hears there what one hears in a session of
    /// Linux without them.
    #[cfg(windows)]
    #[test]
    fn a_page_is_told_there_is_nowhere_for_an_input_on_windows() {
        let inputs = MidiInputs::with(Box::new(publish));
        let (answer, answers) = std::sync::mpsc::channel();
        let answer = move |action: &str| answer.send(action.to_string()).unwrap();
        inputs.handle(1, "midi,c,0,S2V5cw==,tab", answer).unwrap();
        let told = answers.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(told.as_deref(), Ok(UNAVAILABLE));
        assert!(inputs.table.lock().sources.is_empty());
    }

    #[test]
    fn devices_of_one_name_are_told_apart() {
        let (inputs, calls) = table();
        connect(&inputs, 1, 0, "Keys").unwrap();
        connect(&inputs, 1, 1, "Keys").unwrap();
        connect(&inputs, 2, 0, "Keys").unwrap();
        assert_eq!(
            calls.take(),
            ["open Keys", "open Keys (2)", "open Keys (3)"]
        );
        handle(&inputs, 1, "midi,d,1").unwrap();
        connect(&inputs, 2, 1, "Keys").unwrap();
        assert_eq!(calls.take(), ["gone Keys (2)", "open Keys (2)"]);
        connect(&inputs, 2, 1, "Pads").unwrap();
        assert_eq!(
            calls.take(),
            ["gone Keys (2)", "open Pads"],
            "a number that names another device now"
        );
    }

    #[test]
    fn a_full_table_gives_up_what_nobody_plays() {
        let (inputs, calls) = table();
        connect(&inputs, 1, 0, "Left").unwrap();
        inputs.release_conn(1);
        for port in (1..).take(MAX_INPUTS - 1) {
            connect(&inputs, 2, port, &format!("Input {port}")).unwrap();
        }
        calls.take();
        connect(&inputs, 2, 0, "Input 0").unwrap();
        assert_eq!(calls.take(), ["gone Left", "open Input 0"]);
        assert!(connect(&inputs, 3, 0, "One more").is_err());
        assert!(calls.take().is_empty());
    }

    #[test]
    fn closing_lets_go_of_everything_first() {
        let (inputs, calls) = table();
        connect(&inputs, 1, 0, "Keys").unwrap();
        connect(&inputs, 1, 1, "Pads").unwrap();
        calls.take();
        inputs.close();
        assert_eq!(
            calls.take(),
            [
                "release Keys",
                "release Pads",
                "close Keys",
                "gone Keys",
                "close Pads",
                "gone Pads"
            ]
        );
    }

    #[test]
    fn a_malformed_message_plays_nothing() {
        let (inputs, calls) = table();
        connect(&inputs, 1, 0, "Keys").unwrap();
        calls.take();
        for msg in [
            "midi",
            "midi,m",
            "midi,m,0",
            "midi,m,0,0",
            "midi,m,0,0,",
            "midi,m,0,0,903c6",
            "midi,m,0,0,903c",
            "midi,m,0,1.5,903c64",
            "midi,m,x,0,903c64",
            "midi,m,-1,0,903c64",
            "midi,c,1,not base64",
            "midi,h,0",
        ] {
            assert!(handle(&inputs, 1, msg).is_err(), "{msg:.40}");
        }
        assert!(calls.take().is_empty());
    }

    #[test]
    fn a_device_s_name_is_made_fit_to_show() {
        let name = |name: &str| {
            device_name(&base64::engine::general_purpose::STANDARD.encode(name)).unwrap()
        };
        assert_eq!(name("Clavier maître 61"), "Clavier maître 61");
        assert_eq!(name(" a\u{0}b\nc "), "abc");
        assert_eq!(name("Pads:Pads MIDI 1 24:0"), "Pads Pads MIDI 1 24 0");
        assert_eq!(name(""), "input");
        assert_eq!(name("\n"), "input");
        assert_eq!(name(&"é".repeat(200)), "é".repeat(NAME_MAX / 2));
        assert_eq!(name(&"Keys".repeat(NAME_SENT_MAX)).len(), NAME_MAX);
    }

    #[test]
    fn long_names_are_told_apart_where_the_sequencer_cuts_them() {
        let (inputs, calls) = table();
        let device = "鍵盤".repeat(20);
        for port in 0..3 {
            connect(&inputs, 1, port, &device).unwrap();
        }
        connect(&inputs, 1, 3, &format!("{device} the other")).unwrap();
        let mut names = calls.take();
        assert!(
            names
                .iter()
                .all(|name| name.len() <= "open ".len() + NAME_MAX),
            "{names:?}"
        );
        assert!(names[1].ends_with(" (2)"), "{names:?}");
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 4);
    }
}
