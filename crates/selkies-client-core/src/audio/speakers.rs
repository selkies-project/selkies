/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which speaker of a device plays which channel of the sound.
//!
//! The server sends two channels, or six or eight in one order. A device has as many as it has, and
//! its system orders them. A channel without a speaker of its own goes to the nearest ones, by the
//! levels of ITU-R BS.775; the low effects are left out then, as they are made to be.

/// Where a speaker stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaker {
    Left,
    Right,
    Center,
    Low,
    BackLeft,
    BackRight,
    SideLeft,
    SideRight,
}

use Speaker::{BackLeft, BackRight, Center, Left, Low, Right, SideLeft, SideRight};

/// A channel's level at a speaker that stands in for its own.
const FOLDED: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// The order of the server's channels, and of a device's but for [`ORDER_LINUX`].
const ORDER: [Speaker; 8] = [
    Left, Right, Center, Low, BackLeft, BackRight, SideLeft, SideRight,
];
/// The order of Linux's own sound interface.
const ORDER_LINUX: [Speaker; 8] = [
    Left, Right, BackLeft, BackRight, Center, Low, SideLeft, SideRight,
];

/// Whose order a device's channels have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Linux's own sound interface's.
    Alsa,
    /// Every other's, a sound server's on Linux among them.
    Wave,
}

/// The speakers of a device with so many channels. One that has more has the others idle.
#[must_use]
pub fn speakers(channels: usize, order: Order) -> Vec<Speaker> {
    match (channels, order) {
        // Four are the corners everywhere.
        (4, _) => vec![Left, Right, BackLeft, BackRight],
        (5, Order::Wave) => vec![Left, Right, Center, BackLeft, BackRight],
        (n, Order::Wave) => ORDER[..n.min(8)].to_vec(),
        (n, Order::Alsa) => ORDER_LINUX[..n.min(8)].to_vec(),
    }
}

/// Lays the server's channels on a device's.
#[derive(Clone, Debug, PartialEq)]
pub struct Speakers {
    from: usize,
    to: usize,
    /// For each channel played, those it is made of and their levels.
    mix: Vec<Vec<(usize, f32)>>,
}

impl Speakers {
    /// For `from` channels of the server on a device with `to`.
    #[must_use]
    pub fn new(from: usize, to: usize, order: Order) -> Self {
        Self::on(from, to, &speakers(to, order))
    }

    fn on(from: usize, to: usize, device: &[Speaker]) -> Self {
        let mut mix = vec![Vec::new(); to];
        if to == 1 {
            // Both sides of what two speakers would play.
            let pair = Self::on(from, 2, &[Left, Right]);
            for (channel, level) in pair.mix.into_iter().flatten() {
                mix[0].push((channel, level / 2.0));
            }
            return Self { from, to, mix };
        }
        let mut play = |channel: usize, speaker: Speaker, level: f32| {
            let at = device.iter().position(|have| *have == speaker);
            if let Some(at) = at {
                mix[at].push((channel, level));
            }
            at.is_some()
        };
        if from == 1 {
            play(0, Left, 1.0);
            play(0, Right, 1.0);
            return Self { from, to, mix };
        }
        for (channel, speaker) in ORDER.iter().enumerate().take(from) {
            if play(channel, *speaker, 1.0) {
                continue;
            }
            let nearest: &[Speaker] = match speaker {
                Left | Right | Low => &[],
                Center => &[Left, Right],
                BackLeft => &[SideLeft, Left],
                BackRight => &[SideRight, Right],
                SideLeft => &[BackLeft, Left],
                SideRight => &[BackRight, Right],
            };
            for stand_in in nearest {
                // The center goes to both, the others to the first there is.
                if play(channel, *stand_in, FOLDED) && *speaker != Center {
                    break;
                }
            }
        }
        Self { from, to, mix }
    }

    /// Plays the frames of `sound` on `out`, both interleaved.
    pub fn play(&self, sound: &[f32], out: &mut [f32]) {
        let frames = sound.chunks_exact(self.from);
        for (frame, out) in frames.zip(out.chunks_exact_mut(self.to)) {
            for (to, mix) in out.iter_mut().zip(&self.mix) {
                *to = mix
                    .iter()
                    .map(|(channel, level)| frame[*channel] * level)
                    .sum();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(from: usize, device: &[Speaker], channel: usize) -> Vec<f32> {
        let mut sound = vec![0.0; from];
        sound[channel] = 1.0;
        let mut out = vec![9.0; device.len()];
        Speakers::on(from, device.len(), device).play(&sound, &mut out);
        out
    }

    #[test]
    fn a_channel_plays_on_its_own_speaker_whatever_the_order() {
        for order in [ORDER, ORDER_LINUX] {
            for channels in [2, 6, 8] {
                for (channel, speaker) in ORDER.iter().enumerate().take(channels) {
                    let out = heard(channels, &order[..channels], channel);
                    let own = order.iter().position(|s| s == speaker);
                    for (at, level) in out.iter().enumerate() {
                        assert_eq!(*level, f32::from(Some(at) == own), "{channel} at {at}");
                    }
                }
            }
        }
        let on_linux = Speakers::on(6, 6, &ORDER_LINUX[..6]);
        let mut out = [0.0; 6];
        on_linux.play(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], &mut out);
        assert_eq!(out, [1.0, 2.0, 5.0, 6.0, 3.0, 4.0]);
        Speakers::new(6, 6, Order::Wave).play(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], &mut out);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0, 5.0, 6.0], "a sound server's");
        assert_eq!(heard(6, &speakers(5, Order::Wave), 4)[3], 1.0);
    }

    #[test]
    fn a_channel_without_a_speaker_goes_to_the_nearest() {
        let pair = [Left, Right];
        assert_eq!(heard(6, &pair, 2), [FOLDED, FOLDED], "the center");
        assert_eq!(heard(6, &pair, 3), [0.0, 0.0], "the low effects");
        assert_eq!(heard(6, &pair, 4), [FOLDED, 0.0], "the back's left");
        assert_eq!(heard(8, &pair, 7), [0.0, FOLDED], "the right side");
        let six = &ORDER[..6];
        assert_eq!(heard(8, six, 6), [0.0, 0.0, 0.0, 0.0, FOLDED, 0.0]);
        assert_eq!(heard(6, &speakers(4, Order::Wave), 5), [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn two_channels_stay_in_front_and_one_is_heard_on_both_sides() {
        assert_eq!(
            heard(2, &ORDER, 1),
            [0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(heard(1, &[Left, Right], 0), [1.0, 1.0]);
        let mut out = [0.0];
        Speakers::new(2, 1, Order::Wave).play(&[1.0, 0.5], &mut out);
        assert_eq!(out, [0.75]);
        Speakers::new(1, 1, Order::Wave).play(&[0.5], &mut out);
        assert_eq!(out, [0.5]);
        assert_eq!(speakers(10, Order::Alsa).len(), 8);
        let mut wide = [9.0; 10];
        Speakers::new(2, 10, Order::Wave).play(&[1.0, 0.5], &mut wide);
        assert_eq!(wide[2..], [0.0; 8]);
    }
}
