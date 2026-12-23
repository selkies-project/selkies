/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One MIDI message as a page hands it over, and what a run of them leaves a listener holding.
//!
//! The bytes are the client's, so a [`Message`] is made only of exactly one whole message, and
//! nothing that plays it has to look at them again.

use std::sync::Arc;

/// The longest message carried; only a SysEx comes near it.
pub const MAX_MESSAGE: usize = 16 * 1024;
const NOTE_OFF: u8 = 0x80;
const NOTE_ON: u8 = 0x90;
const CONTROL_CHANGE: u8 = 0xB0;
pub(super) const SYSEX: u8 = 0xF0;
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
    Short([u8; 3], usize),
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
        Some(Message(Bytes::Short(short, bytes.len())))
    }

    /// The message `hex` spells, two digits a byte, or `None` unless it is exactly one.
    pub fn from_hex(hex: &str) -> Option<Message> {
        let (pairs, []) = hex.as_bytes().as_chunks::<2>() else {
            return None;
        };
        if pairs.len() > MAX_MESSAGE {
            return None;
        }
        let digit = |b: u8| char::from(b).to_digit(16);
        let bytes: Option<Vec<u8>> = pairs
            .iter()
            .map(|&[high, low]| u8::try_from(digit(high)? << 4 | digit(low)?).ok())
            .collect();
        Message::new(&bytes?)
    }

    /// The message as it goes over a MIDI cable.
    pub fn bytes(&self) -> &[u8] {
        match &self.0 {
            Bytes::Short(bytes, len) => &bytes[..*len],
            Bytes::Long(bytes) => bytes,
        }
    }

    /// A channel message made here, whose bytes are known to be one.
    fn channel(status: u8, channel: u8, first: u8, second: u8) -> Message {
        Message(Bytes::Short([status | channel, first, second], 3))
    }
}

/// What a listener may be left holding if the input fell silent: the keys that are down on each
/// channel, and the pedals.
#[derive(Default)]
pub(super) struct Held {
    keys: [u128; 16],
    pedals: [[bool; PEDALS.len()]; 16],
}

impl Held {
    /// Take in a message given to the listeners. One that a listener may have missed is not
    /// `heard`: a key or pedal it lets go of stays held, to be let go of again with the rest.
    pub(super) fn follow(&mut self, message: &Message, heard: bool) {
        let &[status, first, second] = message.bytes() else {
            return;
        };
        let channel = usize::from(status & 0x0F);
        match status & 0xF0 {
            kind @ (NOTE_ON | NOTE_OFF) => {
                let key = 1 << first;
                if kind == NOTE_ON && second > 0 || !heard {
                    self.keys[channel] |= key;
                } else {
                    self.keys[channel] &= !key;
                }
            }
            CONTROL_CHANGE => {
                if let Some(pedal) = PEDALS.iter().position(|p| *p == first) {
                    self.pedals[channel][pedal] = second >= 64 || !heard;
                }
            }
            _ => {}
        }
    }

    /// The messages that let go of everything held, which is then held no more.
    pub(super) fn release(&mut self) -> Vec<Message> {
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
    fn hex_spells_whole_messages_alone() {
        let message = |bytes: &[u8]| Message::new(bytes);
        for (hex, bytes) in [
            ("903c64", &[0x90, 60, 100][..]),
            ("F07e01f7", &[0xF0, 0x7E, 1, 0xF7]),
        ] {
            assert!(message(bytes).is_some());
            assert_eq!(Message::from_hex(hex), message(bytes), "{hex}");
        }
        let long = format!("f0{}f7", "00".repeat(MAX_MESSAGE));
        for hex in [
            "",
            "903c6",
            "903c",
            "90 3c 64",
            "9\u{20ac}64",
            "+03c64",
            &long,
        ] {
            assert_eq!(Message::from_hex(hex), None, "{hex:.20}");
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
            held.follow(&Message::new(bytes).unwrap(), true);
        }
        let released = held.release();
        let released: Vec<&[u8]> = released.iter().map(Message::bytes).collect();
        let expected: [&[u8]; 3] = [&[0x80, 64, 64], &[0xB0, 64, 0], &[0x8F, 0, 64]];
        assert_eq!(released, expected);
        assert!(held.release().is_empty(), "nothing is let go twice");
    }

    #[test]
    fn a_release_a_listener_missed_is_made_again() {
        let mut held = Held::default();
        let messages: [(&[u8], bool); 5] = [
            (&[0x90, 60, 100], true),
            (&[0x80, 60, 0], false),
            (&[0xB0, 64, 127], true),
            (&[0xB0, 64, 0], false),
            (&[0xB0, 7, 0], false),
        ];
        for (bytes, heard) in messages {
            held.follow(&Message::new(bytes).unwrap(), heard);
        }
        let expected: [&[u8]; 2] = [&[0x80, 60, 64], &[0xB0, 64, 0]];
        for heard in [false, true] {
            let released = held.release();
            let bytes: Vec<&[u8]> = released.iter().map(Message::bytes).collect();
            assert_eq!(bytes, expected);
            for message in &released {
                held.follow(message, heard);
            }
        }
        assert!(held.release().is_empty(), "until it is heard");
    }
}
