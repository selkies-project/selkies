/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The messages of a client's MIDI devices as a page sends them, in hex digits, through what reads
//! them before they are played (`src/midi/message.rs`): what is taken is one whole message, with the
//! bytes that were sent, and a synthesizer that plays a run of them and then the messages that let
//! go of what it holds is left with no key and no pedal down, whether or not it missed some of the
//! run. The input is a run of messages, each a byte with the count of its own and whether it is
//! missed, and then its bytes.
#![no_main]

use std::collections::BTreeSet;

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../src/midi/message.rs"]
mod message;

use message::{Held, Message};

/// Play `message`, keeping in `down` the keys and pedals a synthesizer then has down, each by the
/// status byte and the number of the message that put it there.
fn play(down: &mut BTreeSet<(u8, u8)>, message: &[u8]) {
    let &[status, number, value] = message else {
        return;
    };
    let (kind, channel) = (status & 0xF0, status & 0x0F);
    let pressed = match (kind, number) {
        (0x90, _) => value > 0,
        (0x80, _) => false,
        (0xB0, 64 | 66 | 69) => value >= 64,
        _ => return,
    };
    let of = (kind.max(0x90) | channel, number);
    if pressed {
        down.insert(of);
    } else {
        down.remove(&of);
    }
}

fuzz_target!(|data: &[u8]| {
    let _ = Message::from_hex(&String::from_utf8_lossy(data));

    let mut held = Held::default();
    let mut down = [BTreeSet::new(), BTreeSet::new()];
    let mut rest = data;
    while let Some((&head, after)) = rest.split_first() {
        let (len, heard) = (usize::from(head & 0x7F), head & 0x80 == 0);
        let (bytes, after) = after.split_at(after.len().min(len));
        rest = after;
        let message = Message::new(bytes);
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(Message::from_hex(&hex), message, "its digits say the same");
        if let Some(message) = message {
            assert_eq!(message.bytes(), bytes);
            held.follow(&message, heard);
            let [all, some] = &mut down;
            play(all, bytes);
            if heard {
                play(some, bytes);
            }
        }
    }
    for message in held.release() {
        for synthesizer in &mut down {
            play(synthesizer, message.bytes());
        }
    }
    assert!(down.iter().all(BTreeSet::is_empty), "still down: {down:x?}");
    assert!(held.release().is_empty(), "nothing is let go twice");
});
