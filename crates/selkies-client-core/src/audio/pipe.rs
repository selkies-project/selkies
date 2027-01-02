/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The way of a sound from the connection's thread to the device's: a ring, and the [`Player`] at the
//! device's side of it, which waits for nobody here.

use parking_lot::Mutex;

use super::player::Player;
use super::ring::{Ring, Word};

/// One sound's way. Whoever writes sees to it that nobody else does.
pub struct Pipe {
    ring: Ring,
    /// The device's, which only tries for it. Another takes it where the ring is full, since no
    /// device plays then.
    device: Mutex<Device>,
}

/// The player, and what it is told, at its device's side of the ring.
#[derive(Default)]
struct Device {
    player: Option<Player>,
    samples: Vec<f32>,
}

impl Device {
    fn hear(&mut self, ring: &Ring) {
        while let Some(word) = ring.take(&mut self.samples) {
            if let Word::Begin(channels) = word {
                self.player = (channels > 0).then(|| Player::new(channels));
            }
            let Some(player) = &mut self.player else {
                continue;
            };
            match word {
                Word::Begin(_) => {}
                Word::Pick(ms) => player.pick(ms),
                Word::Fill => player.fill(&self.samples),
                Word::Packet(path, ends) => {
                    player.follow(path);
                    player.push(&self.samples, ends);
                }
                Word::Empty(path, ends) => {
                    player.follow(path);
                    if ends {
                        player.quiet();
                    }
                }
            }
        }
    }
}

impl Pipe {
    /// A way with a ring of so many words.
    pub fn new(words: usize) -> Self {
        Self {
            ring: Ring::new(words),
            device: Mutex::default(),
        }
    }

    /// Tells the player, in the order of what it was told before.
    pub fn tell(&self, word: Word, samples: &[f32]) {
        if self.ring.write(word, samples) {
            return;
        }
        self.device.lock().hear(&self.ring);
        if !self.ring.write(word, samples) {
            log::debug!(target: "audio", "{} samples are too many for a packet", samples.len());
        }
    }

    /// The device takes sound: `play` is given the player, or nothing where there is no sound yet.
    /// It is for the device's thread alone.
    pub fn play<R>(&self, play: impl FnOnce(Option<&mut Player>) -> R) -> R {
        let Some(mut device) = self.device.try_lock() else {
            return play(None);
        };
        device.hear(&self.ring);
        play(device.player.as_mut())
    }

    /// Holds the device's side, as a device that plays does.
    #[cfg(test)]
    pub fn held(&self) -> impl Sized + '_ {
        self.device.lock()
    }
}
