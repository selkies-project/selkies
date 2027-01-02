/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the connection's thread tells the player on the device's: words in a ring that neither
//! side waits for the other at. A device that is not served in time is heard as a gap, and the
//! system may take the processor from the other thread for longer than that, whatever lock it has.
//!
//! One side writes and one takes, which those who share a ring see to.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use super::player::SoundPath;

/// The words of a session's ring: a third of a second of eight channels, and several of the longest
/// packets.
pub const SESSION: usize = 1 << 17;
/// Those of one voice's: a third of a second.
pub const VOICE: usize = 1 << 14;
/// What of a head is a number, which comes above what it is of.
const KIND_BITS: u32 = 4;
const PATH_BITS: u32 = 2;

/// What the player is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    /// A sound of so many channels begins, or none is there any more.
    Begin(usize),
    /// The least the user wants held, in milliseconds.
    Pick(usize),
    /// A packet of as many samples as come with it, and whether it ends a sound.
    Packet(SoundPath, bool),
    /// What stands in for packets that never came.
    Fill,
    /// A packet without samples, and whether it says that the sound ended.
    Empty(SoundPath, bool),
}

impl Word {
    fn head(self, samples: usize) -> u32 {
        let path = |path: SoundPath| match path {
            SoundPath::Wide => 0,
            SoundPath::Narrowed => 1,
            SoundPath::Starved => 2,
        };
        let (kind, path, number) = match self {
            Self::Begin(channels) => (0, 0, channels),
            Self::Pick(ms) => (1, 0, ms),
            Self::Fill => (2, 0, samples),
            Self::Packet(on, ends) => (3 + u32::from(ends), path(on), samples),
            Self::Empty(on, ends) => (5 + u32::from(ends), path(on), 0),
        };
        let number = u32::try_from(number).unwrap_or(0);
        kind | path << KIND_BITS | number << (KIND_BITS + PATH_BITS)
    }

    /// What a head says, and how many samples come with it.
    fn of(head: u32) -> (Self, usize) {
        let number = (head >> (KIND_BITS + PATH_BITS)) as usize;
        let path = match head >> KIND_BITS & ((1 << PATH_BITS) - 1) {
            0 => SoundPath::Wide,
            1 => SoundPath::Narrowed,
            _ => SoundPath::Starved,
        };
        match head & ((1 << KIND_BITS) - 1) {
            0 => (Self::Begin(number), 0),
            1 => (Self::Pick(number), 0),
            2 => (Self::Fill, number),
            kind @ (3 | 4) => (Self::Packet(path, kind == 4), number),
            kind => (Self::Empty(path, kind == 6), 0),
        }
    }
}

/// The ring.
pub struct Ring {
    words: Box<[AtomicU32]>,
    /// How many words were ever taken and written, which only the side that does so moves.
    taken: AtomicUsize,
    written: AtomicUsize,
}

impl Ring {
    /// A ring of so many words, a power of two so that the counts may run over.
    pub fn new(words: usize) -> Self {
        let words = std::iter::repeat_with(AtomicU32::default).take(words.next_power_of_two());
        Self {
            words: words.collect(),
            taken: AtomicUsize::new(0),
            written: AtomicUsize::new(0),
        }
    }

    fn at(&self, word: usize) -> &AtomicU32 {
        &self.words[word % self.words.len()]
    }

    /// Writes `word` and the samples that come with it; whether there was room for all of it.
    pub fn write(&self, word: Word, samples: &[f32]) -> bool {
        let written = self.written.load(Ordering::Relaxed);
        let used = written.wrapping_sub(self.taken.load(Ordering::Acquire));
        if used + 1 + samples.len() > self.words.len() {
            return false;
        }
        let head = word.head(samples.len());
        self.at(written).store(head, Ordering::Relaxed);
        for (at, sample) in samples.iter().enumerate() {
            let place = self.at(written.wrapping_add(1 + at));
            place.store(sample.to_bits(), Ordering::Relaxed);
        }
        let end = written.wrapping_add(1 + samples.len());
        self.written.store(end, Ordering::Release);
        true
    }

    /// Takes the next word there is, and its samples into `samples`.
    pub fn take(&self, samples: &mut Vec<f32>) -> Option<Word> {
        let taken = self.taken.load(Ordering::Relaxed);
        if taken == self.written.load(Ordering::Acquire) {
            return None;
        }
        let (word, count) = Word::of(self.at(taken).load(Ordering::Relaxed));
        samples.clear();
        samples.extend((1..=count).map(|at| {
            let place = self.at(taken.wrapping_add(at));
            f32::from_bits(place.load(Ordering::Relaxed))
        }));
        self.taken
            .store(taken.wrapping_add(1 + count), Ordering::Release);
        Some(word)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_word_comes_out_as_it_went_in() {
        let ring = Ring::new(SESSION);
        let words = [
            (Word::Begin(8), &[][..]),
            (Word::Begin(0), &[]),
            (Word::Pick(1000), &[]),
            (Word::Packet(SoundPath::Wide, false), &[0.5, -0.5]),
            (Word::Packet(SoundPath::Starved, true), &[1.0]),
            (Word::Fill, &[0.25; 7]),
            (Word::Empty(SoundPath::Narrowed, true), &[]),
            (Word::Empty(SoundPath::Wide, false), &[]),
        ];
        for (word, samples) in words {
            assert!(ring.write(word, samples));
        }
        let mut heard = Vec::new();
        for (word, samples) in words {
            assert_eq!(ring.take(&mut heard), Some(word));
            assert_eq!(heard, samples);
        }
        assert_eq!(ring.take(&mut heard), None);
    }

    #[test]
    fn a_full_ring_takes_no_part_of_a_packet() {
        let ring = Ring::new(SESSION);
        let packet = [0.5; 46_080];
        let word = Word::Packet(SoundPath::Wide, false);
        assert!(ring.write(word, &packet) && ring.write(word, &packet));
        assert!(!ring.write(word, &packet));
        let mut heard = Vec::new();
        ring.take(&mut heard);
        assert!(ring.write(word, &packet), "there is room again");
        for _ in 0..2 {
            assert_eq!(ring.take(&mut heard), Some(word));
            assert_eq!(heard, packet);
        }
        assert_eq!(ring.take(&mut heard), None);
    }

    #[test]
    fn two_threads_lose_nothing_and_mix_nothing_up() {
        const PACKETS: usize = 20_000;
        let ring = Ring::new(SESSION);
        let word = Word::Packet(SoundPath::Wide, false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 0..PACKETS {
                    let packet = vec![n as f32; 1 + n % 300];
                    while !ring.write(word, &packet) {
                        std::thread::yield_now();
                    }
                }
            });
            let mut heard = Vec::new();
            for n in 0..PACKETS {
                while ring.take(&mut heard).is_none() {
                    std::thread::yield_now();
                }
                assert_eq!(heard, vec![n as f32; 1 + n % 300]);
            }
        });
    }
}
