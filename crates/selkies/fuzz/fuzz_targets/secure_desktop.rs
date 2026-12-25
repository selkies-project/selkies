/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a server sends the secure-desktop helper, which runs as SYSTEM (`src/secure_desktop`): a
//! connection's messages, each behind a byte that says where the input is by then and how much
//! Windows takes at once. A message is refused or comes back byte for byte from what was read of it;
//! nothing goes in on the user's own desktop but releases of what the helper pressed, no pictures
//! are handed over there, and nothing is left held or shown once the server is gone. A reply that
//! reads at all comes back the same way.
#![no_main]

use std::cell::Cell;
use std::time::Instant;

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../src/input"]
mod input {
    pub mod windows_queue;
}
#[allow(dead_code)]
#[path = "../../src/secure_desktop"]
mod secure_desktop {
    pub mod guard;
    pub mod wire;
}

use input::windows_queue::{Event, note};
use secure_desktop::guard::{Desk, Guard, SHOWN};
use secure_desktop::wire::{Monitor, Place, REPLY, REQUEST, Refusal, Reply, Request, Shared};

/// A machine whose input is where it is told, and what became of it.
struct Machine<'a> {
    /// Where the input is, and the most events one call takes.
    now: &'a Cell<(Place, usize)>,
    held: Vec<Event>,
    shown: Vec<u32>,
}

impl Desk for Machine<'_> {
    fn look(&mut self) -> (Place, u64) {
        (self.now.get().0, 0)
    }

    fn send(&mut self, events: &[Event]) -> usize {
        let releases = events.iter().all(|event| self.held.contains(event));
        let (place, takes) = self.now.get();
        assert!(releases || place == Place::Secure, "{events:?}");
        let taken = if releases {
            events.len()
        } else {
            takes.min(events.len())
        };
        for event in &events[..taken] {
            note(&mut self.held, *event);
        }
        taken
    }

    fn show(&mut self, number: u32, monitor: Monitor) -> Result<Shared, Refusal> {
        assert_eq!(self.now.get().0, Place::Secure);
        assert!(monitor.width > 0 && monitor.height > 0);
        self.shown.push(number);
        assert!(self.shown.len() <= SHOWN);
        Ok(Shared {
            memory: 1,
            length: 1,
            wanted: 1,
            ready: 1,
        })
    }

    fn hide(&mut self, number: u32) {
        let shown = self.shown.len();
        self.shown.retain(|other| *other != number);
        assert_eq!(self.shown.len() + 1, shown);
    }

    fn attention(&mut self) -> Result<(), Refusal> {
        Ok(())
    }
}

fuzz_target!(|data: &[u8]| {
    if let Some(reply) = data.get(..REPLY).and_then(Reply::read) {
        assert_eq!(reply.write(), data[..REPLY]);
    }
    let input = Cell::new((Place::User, 0));
    let mut guard = Guard::new(Machine {
        now: &input,
        held: Vec::new(),
        shown: Vec::new(),
    });
    let now = Instant::now();
    for chunk in data.chunks(REQUEST + 1) {
        let Some((&at, message)) = chunk.split_first() else {
            break;
        };
        let place = [Place::User, Place::Secure][usize::from(at % 2)];
        input.set((place, usize::from(at / 2)));
        if let Some(request) = Request::read(message) {
            assert_eq!(&request.write()[..], message);
        }
        let Some(reply) = guard.serve(message, now) else {
            break;
        };
        assert_eq!(reply.place, place);
    }
    let desk = guard.end();
    assert!(desk.held.is_empty() && desk.shown.is_empty());
});
