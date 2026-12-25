/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the server and the secure-desktop helper say to each other over their pipe.
//!
//! The helper speaks first, once: a [`greeting`] with the version of the protocol. From then on the
//! server asks and the helper answers, one message for one. Every [`Request`] is [`REQUEST`] bytes
//! long and every [`Reply`] [`REPLY`] bytes, whatever they say, so neither side reads a length the
//! other chose. A message is taken as a whole or refused as a whole: each field is held to its
//! range, and what a message leaves unused is zero. Numbers are little-endian.
//!
//! Nothing in a message is text, a path, or a program: input events in the terms `SendInput` has, a
//! monitor by its place on the desktop, and numbers the two sides chose.

use crate::input::windows_queue::Event;

/// The version of the protocol, which both sides must share.
pub const VERSION: u32 = 1;
/// How long the greeting is.
pub const GREETING: usize = 12;
/// The most events of one request.
pub const EVENTS: usize = 32;
/// How long an event is.
const EVENT: usize = 12;
/// How long a request's head is: its kind, a count, and two bytes unused.
const HEAD: usize = 4;
/// How long every request is.
pub const REQUEST: usize = HEAD + EVENTS * EVENT;
/// How long every reply is.
pub const REPLY: usize = 28;

/// The farthest one event turns the wheel, a notch being 120.
const WHEEL: i32 = 120 * 100;
/// The farthest one event moves the pointer from where it is.
const STEP: i32 = 0x7fff;
/// The end of the scale a point of the desktop is given on.
const SCALE: i32 = 0xffff;
/// The widest or highest monitor, which Direct3D's largest texture bounds as well.
const SIDE: i32 = 16_384;
/// The farthest a monitor stands from the desktop's origin.
const REACH: i32 = 1 << 20;

/// What the helper says as a server connects.
pub fn greeting() -> [u8; GREETING] {
    let mut said = *b"SELKIESD\0\0\0\0";
    said[8..].copy_from_slice(&VERSION.to_le_bytes());
    said
}

/// Which desktop has the input, as the helper sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Place {
    /// The user's own, which the server reaches by itself.
    #[default]
    User,
    /// The one Windows keeps for itself: the lock screen, the sign-in, the prompt for administrator
    /// rights.
    Secure,
}

/// A monitor by its place on the desktop, in its own pixels, the size its pictures are to have, and
/// whether they are to show the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Monitor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub output_width: i32,
    pub output_height: i32,
    pub pointer: bool,
}

/// What the server asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Which desktop has the input.
    Look,
    /// Inject these events, at most [`EVENTS`], in order.
    Input(Vec<Event>),
    /// Hand over pictures of a monitor under this number, until [`Request::Hide`].
    Show { number: u32, monitor: Monitor },
    /// No more pictures under this number.
    Hide(u32),
    /// Press Ctrl+Alt+Del.
    Attention,
}

/// Why the helper does not do what it was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The desktop that has the input is the user's own, which the server reaches by itself.
    NotNeeded = 1,
    /// No monitor stands there, or too many are shown already.
    Monitor,
    /// Windows refused, as the helper's log says.
    Failed,
    /// The machine's policy allows no program to press Ctrl+Alt+Del.
    Policy,
    /// Ctrl+Alt+Del was pressed a moment ago.
    TooSoon,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refusal::NotNeeded => "the server reaches the desktop by itself",
            Refusal::Monitor => "no such monitor",
            Refusal::Failed => "Windows refused it",
            Refusal::Policy => {
                "the machine's policy \"Disable or enable software Secure Attention Sequence\" \
                 forbids it"
            }
            Refusal::TooSoon => "it was pressed a moment ago",
        })
    }
}

/// The pictures of one monitor: handles, whose upper half is never used, that are valid in the
/// server's process and nowhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shared {
    /// The memory the pictures lie in, which the server may read.
    pub memory: u32,
    /// How long it is.
    pub length: u32,
    /// Set by the server for the next picture.
    pub wanted: u32,
    /// Set by the helper once that lies there.
    pub ready: u32,
}

/// What became of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// So many of the events were injected, the first ones.
    Took(u8),
    Shown(Shared),
    Refused(Refusal),
}

/// The helper's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    /// Where the input was as the request was served.
    pub place: Place,
    /// The keyboard layout of the window in front there, 0 where none is known.
    pub layout: u64,
    pub outcome: Outcome,
}

/// Appends fields to a message.
struct Writer<const LENGTH: usize> {
    bytes: [u8; LENGTH],
    at: usize,
}

impl<const LENGTH: usize> Writer<LENGTH> {
    fn new() -> Self {
        Self {
            bytes: [0; LENGTH],
            at: 0,
        }
    }

    fn put<const N: usize>(&mut self, field: [u8; N]) -> &mut Self {
        self.bytes[self.at..self.at + N].copy_from_slice(&field);
        self.at += N;
        self
    }
}

/// Takes fields off a message.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (field, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(*field)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }

    fn i32(&mut self) -> Option<i32> {
        self.take().map(i32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.take().map(u64::from_le_bytes)
    }

    /// Whether nothing but zeros is left.
    fn ends(&self) -> Option<()> {
        self.0.iter().all(|byte| *byte == 0).then_some(())
    }
}

/// `byte` as the switch it stands for.
fn flag(byte: u8) -> Option<bool> {
    match byte {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

const DOWN: u8 = 1;
const EXTENDED: u8 = 2;

/// An event as its record: a kind, its switches, two small numbers, and two large ones.
fn write_event(event: Event) -> [u8; EVENT] {
    let mut record = Writer::<EVENT>::new();
    let (small, x, y) = match event {
        Event::Key {
            vk,
            scan,
            extended,
            down,
        } => {
            let switches = (u8::from(down) * DOWN) | (u8::from(extended) * EXTENDED);
            ([1, switches, vk, scan], 0, 0)
        }
        Event::Unicode { unit, down } => ([2, u8::from(down), 0, 0], i32::from(unit), 0),
        Event::Button { button, down } => ([3, u8::from(down), button, 0], 0, 0),
        Event::Wheel { horizontal, delta } => ([4, u8::from(horizontal), 0, 0], delta, 0),
        Event::Move { x, y, absolute } => ([5, u8::from(absolute), 0, 0], x, y),
    };
    record
        .put(small)
        .put(x.to_le_bytes())
        .put(y.to_le_bytes())
        .bytes
}

/// The event a record stands for; `None` for one that stands for none.
fn read_event(record: [u8; EVENT]) -> Option<Event> {
    let mut fields = Reader(&record);
    let [kind, switches, a, b] = fields.take()?;
    let (x, y) = (fields.i32()?, fields.i32()?);
    match (kind, a, b, x, y) {
        (1, 1..=254, scan, 0, 0) if switches <= DOWN | EXTENDED => Some(Event::Key {
            vk: a,
            scan,
            extended: switches & EXTENDED != 0,
            down: switches & DOWN != 0,
        }),
        (2, 0, 0, unit, 0) => Some(Event::Unicode {
            unit: u16::try_from(unit).ok()?,
            down: flag(switches)?,
        }),
        (3, 1..=3 | 8 | 9, 0, 0, 0) => Some(Event::Button {
            button: a,
            down: flag(switches)?,
        }),
        (4, 0, 0, _, 0) if (-WHEEL..=WHEEL).contains(&x) => Some(Event::Wheel {
            horizontal: flag(switches)?,
            delta: x,
        }),
        (5, 0, 0, _, _) => {
            let absolute = flag(switches)?;
            let range = if absolute { 0..=SCALE } else { -STEP..=STEP };
            (range.contains(&x) && range.contains(&y)).then_some(Event::Move { x, y, absolute })
        }
        _ => None,
    }
}

impl Monitor {
    /// Whether a monitor can stand there, and be shown at that size: never a larger one, as a
    /// stream's never is.
    fn possible(self) -> bool {
        let far = -REACH..=REACH;
        let side = 1..=SIDE;
        far.contains(&self.x)
            && far.contains(&self.y)
            && side.contains(&self.width)
            && side.contains(&self.height)
            && (1..=self.width).contains(&self.output_width)
            && (1..=self.height).contains(&self.output_height)
    }
}

impl Request {
    /// This request as its message. Of more than [`EVENTS`] events the first are said.
    pub fn write(&self) -> [u8; REQUEST] {
        let mut message = Writer::<REQUEST>::new();
        match self {
            Request::Look => {
                message.put([1]);
            }
            Request::Input(events) => {
                let events = &events[..events.len().min(EVENTS)];
                message.put([2, events.len() as u8, 0, 0]);
                for event in events {
                    message.put(write_event(*event));
                }
            }
            Request::Show { number, monitor } => {
                message
                    .put([3, u8::from(monitor.pointer), 0, 0])
                    .put(number.to_le_bytes());
                for side in [
                    monitor.x,
                    monitor.y,
                    monitor.width,
                    monitor.height,
                    monitor.output_width,
                    monitor.output_height,
                ] {
                    message.put(side.to_le_bytes());
                }
            }
            Request::Hide(number) => {
                message.put([4, 0, 0, 0]).put(number.to_le_bytes());
            }
            Request::Attention => {
                message.put([5]);
            }
        }
        message.bytes
    }

    /// The request a message stands for; `None` for one that stands for none, whose sender is no
    /// server of this version.
    pub fn read(message: &[u8]) -> Option<Request> {
        if message.len() != REQUEST {
            return None;
        }
        let mut fields = Reader(message);
        let [kind, count, 0, 0] = fields.take()? else {
            return None;
        };
        let request = match (kind, count) {
            (1, 0) => Request::Look,
            (2, count) if usize::from(count) <= EVENTS => {
                let mut events = Vec::with_capacity(usize::from(count));
                for _ in 0..count {
                    events.push(read_event(fields.take()?)?);
                }
                Request::Input(events)
            }
            (3, pointer) => {
                let number = fields.u32()?;
                let monitor = Monitor {
                    x: fields.i32()?,
                    y: fields.i32()?,
                    width: fields.i32()?,
                    height: fields.i32()?,
                    output_width: fields.i32()?,
                    output_height: fields.i32()?,
                    pointer: flag(pointer)?,
                };
                monitor
                    .possible()
                    .then_some(Request::Show { number, monitor })?
            }
            (4, 0) => Request::Hide(fields.u32()?),
            (5, 0) => Request::Attention,
            _ => return None,
        };
        fields.ends()?;
        Some(request)
    }
}

impl Reply {
    /// This reply as its message.
    pub fn write(&self) -> [u8; REPLY] {
        let place = match self.place {
            Place::User => 0,
            Place::Secure => 1,
        };
        let (kind, detail) = match self.outcome {
            Outcome::Done => (1, 0),
            Outcome::Took(count) => (2, count),
            Outcome::Shown(_) => (3, 0),
            Outcome::Refused(refusal) => (4, refusal as u8),
        };
        let mut message = Writer::<REPLY>::new();
        message
            .put([kind, place, detail, 0])
            .put(self.layout.to_le_bytes());
        if let Outcome::Shown(shared) = self.outcome {
            message
                .put(shared.memory.to_le_bytes())
                .put(shared.length.to_le_bytes())
                .put(shared.wanted.to_le_bytes())
                .put(shared.ready.to_le_bytes());
        }
        message.bytes
    }

    /// The reply a message stands for; `None` for one that stands for none.
    pub fn read(message: &[u8]) -> Option<Reply> {
        if message.len() != REPLY {
            return None;
        }
        let mut fields = Reader(message);
        let [kind, place, detail, 0] = fields.take()? else {
            return None;
        };
        let place = match place {
            0 => Place::User,
            1 => Place::Secure,
            _ => return None,
        };
        let layout = fields.u64()?;
        let outcome = match (kind, detail) {
            (1, 0) => Outcome::Done,
            (2, count) if usize::from(count) <= EVENTS => Outcome::Took(count),
            (3, 0) => Outcome::Shown(Shared {
                memory: fields.u32()?,
                length: fields.u32()?,
                wanted: fields.u32()?,
                ready: fields.u32()?,
            }),
            (4, 1) => Outcome::Refused(Refusal::NotNeeded),
            (4, 2) => Outcome::Refused(Refusal::Monitor),
            (4, 3) => Outcome::Refused(Refusal::Failed),
            (4, 4) => Outcome::Refused(Refusal::Policy),
            (4, 5) => Outcome::Refused(Refusal::TooSoon),
            _ => return None,
        };
        fields.ends()?;
        Some(Reply {
            place,
            layout,
            outcome,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events() -> Vec<Event> {
        vec![
            Event::Key {
                vk: 0x2e,
                scan: 0x53,
                extended: true,
                down: true,
            },
            Event::Unicode {
                unit: 0xd83d,
                down: false,
            },
            Event::Button {
                button: 9,
                down: true,
            },
            Event::Wheel {
                horizontal: true,
                delta: -40,
            },
            Event::Move {
                x: 65_535,
                y: 0,
                absolute: true,
            },
            Event::Move {
                x: -7,
                y: 3,
                absolute: false,
            },
        ]
    }

    const MONITOR: Monitor = Monitor {
        x: -1920,
        y: 0,
        width: 1920,
        height: 1080,
        output_width: 1280,
        output_height: 720,
        pointer: true,
    };

    #[test]
    fn every_request_comes_back_as_it_was() {
        for request in [
            Request::Look,
            Request::Input(Vec::new()),
            Request::Input(events()),
            Request::Input(events().into_iter().cycle().take(EVENTS).collect()),
            Request::Show {
                number: 7,
                monitor: MONITOR,
            },
            Request::Hide(u32::MAX),
            Request::Attention,
        ] {
            assert_eq!(Request::read(&request.write()).as_ref(), Some(&request));
        }
        let many = Request::Input(events().into_iter().cycle().take(EVENTS + 3).collect());
        assert!(
            matches!(Request::read(&many.write()), Some(Request::Input(e)) if e.len() == EVENTS)
        );
    }

    #[test]
    fn every_reply_comes_back_as_it_was() {
        let refusals = [
            Refusal::NotNeeded,
            Refusal::Monitor,
            Refusal::Failed,
            Refusal::Policy,
            Refusal::TooSoon,
        ];
        let shared = Shared {
            memory: 0x1f4,
            length: 1 << 26,
            wanted: 8,
            ready: 12,
        };
        let outcomes = [Outcome::Done, Outcome::Took(32), Outcome::Shown(shared)];
        for outcome in outcomes.into_iter().chain(refusals.map(Outcome::Refused)) {
            for place in [Place::User, Place::Secure] {
                let reply = Reply {
                    place,
                    layout: 0xffff_ffff_f012_0412,
                    outcome,
                };
                assert_eq!(Reply::read(&reply.write()), Some(reply));
            }
        }
    }

    #[test]
    fn a_message_of_another_length_is_none() {
        let request = Request::Look.write();
        assert_eq!(Request::read(&request[..REQUEST - 1]), None);
        assert_eq!(Request::read(&[&request[..], &[0]].concat()), None);
        assert_eq!(Request::read(&[]), None);
        assert_eq!(Reply::read(&[0; REPLY + 1]), None);
    }

    /// What a message leaves unused is zero, so one changed byte there refuses it.
    #[test]
    fn a_byte_out_of_place_refuses_the_message() {
        let requests = [
            (Request::Look, 1),
            (Request::Hide(3), 8),
            (Request::Attention, 1),
            (Request::Input(events()), HEAD + events().len() * EVENT),
        ];
        for (request, used) in requests {
            for at in used..REQUEST {
                let mut message = request.write();
                message[at] = 0xff;
                assert_eq!(Request::read(&message), None, "{request:?} at {at}");
            }
        }
    }

    #[test]
    fn an_event_out_of_its_range_refuses_the_message() {
        let record = |head: [u8; 4], x: i32, y: i32| {
            let mut record = [0; EVENT];
            record[..4].copy_from_slice(&head);
            record[4..8].copy_from_slice(&x.to_le_bytes());
            record[8..].copy_from_slice(&y.to_le_bytes());
            record
        };
        for refused in [
            record([0, 0, 0, 0], 0, 0),
            record([6, 0, 0, 0], 0, 0),
            record([1, 1, 0, 0], 0, 0),
            record([1, 1, 255, 0], 0, 0),
            record([1, 4, 65, 0], 0, 0),
            record([1, 1, 65, 0], 1, 0),
            record([2, 1, 0, 0], 0x1_0000, 0),
            record([2, 1, 0, 0], -1, 0),
            record([2, 2, 0, 0], 65, 0),
            record([3, 1, 4, 0], 0, 0),
            record([3, 1, 1, 1], 0, 0),
            record([4, 0, 0, 0], WHEEL + 1, 0),
            record([4, 0, 0, 0], 120, 1),
            record([5, 1, 0, 0], -1, 0),
            record([5, 1, 0, 0], 0, 65_536),
            record([5, 0, 0, 0], i32::MIN, 0),
            record([5, 2, 0, 0], 0, 0),
        ] {
            assert_eq!(read_event(refused), None, "{refused:?}");
            let mut message = Request::Input(events()).write();
            message[HEAD..HEAD + EVENT].copy_from_slice(&refused);
            assert_eq!(Request::read(&message), None);
        }
        let mut long = Request::Input(events()).write();
        long[1] = EVENTS as u8 + 1;
        assert_eq!(Request::read(&long), None);
    }

    #[test]
    fn a_monitor_no_desktop_has_refuses_the_message() {
        for (x, y, width, height, output_width, output_height) in [
            (0, 0, 0, 1080, 0, 1080),
            (0, 0, 1920, -1, 1920, 1),
            (0, 0, SIDE + 1, 1080, 1920, 1080),
            (i32::MIN, 0, 1920, 1080, 1920, 1080),
            (0, 0, 1920, 1080, 1921, 1080),
            (0, 0, 1920, 1080, 1920, 0),
        ] {
            let request = Request::Show {
                number: 1,
                monitor: Monitor {
                    x,
                    y,
                    width,
                    height,
                    output_width,
                    output_height,
                    pointer: false,
                },
            };
            assert_eq!(Request::read(&request.write()), None);
        }
    }

    #[test]
    fn the_greeting_names_the_version() {
        assert_eq!(&greeting()[..8], b"SELKIESD");
        assert_eq!(greeting()[8..], VERSION.to_le_bytes());
    }
}
