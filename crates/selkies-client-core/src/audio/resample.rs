/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Conversion between the 48 kHz of the session's sound and the rate a device runs at.
//!
//! Each sample out is the sum of the samples in around its place, weighted by a sinc under a Kaiser
//! window: what the lower of the two rates can carry passes, and what it cannot, which would come
//! back as false tones, does not. The weights are kept for [`PHASES`] places between two samples and
//! drawn straight between them. The place is counted in whole numbers, so it never drifts.

/// The places between two samples that weights are kept for.
const PHASES: usize = 256;
/// The weights on each side of a place, at the lower of the two rates.
const REACH: usize = 24;
/// The window's shape: about 70 dB under the tones that pass.
const KAISER: f64 = 7.0;
/// How much of the lower rate's band passes, so that the slope ends about where it folds over.
const PASS: f64 = 0.95;

/// A converter of interleaved sound from one rate to another.
#[derive(Debug)]
pub struct Resampler {
    channels: usize,
    /// How far a sample out moves among the samples in, `step / whole` each, and how far the next
    /// one is past the first of `held`.
    step: usize,
    whole: usize,
    at: usize,
    /// The weights on each side of a place.
    reach: usize,
    /// `PHASES + 1` rows of `2 * reach` weights.
    weights: Box<[f32]>,
    /// The frames in still needed.
    held: Vec<f32>,
}

/// The zeroth modified Bessel function of the first kind.
fn bessel(x: f64) -> f64 {
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..32 {
        term *= (x / (2.0 * f64::from(k))).powi(2);
        sum += term;
    }
    sum
}

impl Resampler {
    /// A converter of `channels` from `from` to `to` samples a second.
    #[must_use]
    pub fn new(channels: usize, from: u32, to: u32) -> Self {
        let channels = channels.max(1);
        let (mut a, mut b) = (from.max(1), to.max(1));
        let (step, whole) = (a, b);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let (step, whole) = ((step / a) as usize, (whole / a) as usize);
        let ratio = (whole as f64 / step as f64).min(1.0);
        let reach = (REACH as f64 / ratio).ceil() as usize;
        let cutoff = ratio * PASS;
        let mut weights = Vec::with_capacity((PHASES + 1) * 2 * reach);
        for phase in 0..=PHASES {
            let row = weights.len();
            for tap in 0..2 * reach {
                let x = phase as f64 / PHASES as f64 + (reach as f64 - 1.0) - tap as f64;
                let angle = std::f64::consts::PI * cutoff * x;
                let sinc = if angle.abs() < 1e-9 {
                    1.0
                } else {
                    angle.sin() / angle
                };
                let edge = (1.0 - (x / reach as f64).powi(2)).max(0.0).sqrt();
                weights.push(sinc * bessel(KAISER * edge));
            }
            // A level stays what it is at every place.
            let sum: f64 = weights[row..].iter().sum();
            weights[row..].iter_mut().for_each(|w| *w /= sum);
        }
        Self {
            channels,
            step,
            whole,
            at: 0,
            reach,
            weights: weights.into_iter().map(|w| w as f32).collect(),
            held: vec![0.0; (2 * reach - 1) * channels],
        }
    }

    /// How many frames are to be given for the next `frames` to come out.
    #[must_use]
    pub fn needs(&self, frames: usize) -> usize {
        let Some(last) = frames.checked_sub(1) else {
            return 0;
        };
        let end = (self.at + last * self.step) / self.whole + 2 * self.reach;
        end.saturating_sub(self.held.len() / self.channels)
    }

    /// Takes as many frames as it needs ([`Self::needs`]), and gives those that fill `out`.
    pub fn give(&mut self, sound: &[f32], out: &mut [f32]) {
        self.held.extend_from_slice(sound);
        let width = 2 * self.reach;
        for frame in out.chunks_exact_mut(self.channels) {
            let from = self.at / self.whole * self.channels;
            let place = (self.at % self.whole) as f32 / self.whole as f32 * PHASES as f32;
            let (row, part) = (place as usize * width, place.fract());
            let (near, far) = self.weights[row..row + 2 * width].split_at(width);
            frame.fill(0.0);
            let held = self.held[from..].chunks_exact(self.channels);
            for ((held, a), b) in held.zip(near).zip(far) {
                let weight = a + (b - a) * part;
                for (to, sample) in frame.iter_mut().zip(held) {
                    *to += sample * weight;
                }
            }
            self.at += self.step;
        }
        let done = (self.at / self.whole).min(self.held.len() / self.channels);
        self.held.drain(..done * self.channels);
        self.at -= done * self.whole;
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;

    /// A tone of `hz` at `rate`, converted to `to` in pieces of `block`, its beginning left out. The
    /// second of the two channels has it upside down.
    fn tone(hz: f64, rate: u32, to: u32, block: usize) -> Vec<f64> {
        let mut resampler = Resampler::new(2, rate, to);
        let (mut n, mut heard) = (0.0, Vec::new());
        while heard.len() < to as usize / 2 {
            let mut sound = Vec::new();
            for _ in 0..resampler.needs(block) {
                let sample = (TAU * hz * n / f64::from(rate)).sin() as f32;
                sound.extend([sample, -sample]);
                n += 1.0;
            }
            let mut out = vec![9.0; 2 * block];
            resampler.give(&sound, &mut out);
            assert!(
                out.chunks(2)
                    .all(|frame| (frame[0] + frame[1]).abs() < 1e-6)
            );
            heard.extend(out.iter().step_by(2).map(|sample| f64::from(*sample)));
        }
        heard.split_off(2_000)
    }

    /// The loudness of `hz` in `sound`, and of everything else, over the tone's own 1.0.
    fn apart(sound: &[f64], hz: f64, rate: u32) -> (f64, f64) {
        let turn = |i: usize| TAU * hz * i as f64 / f64::from(rate);
        let half = sound.len() as f64 / 2.0;
        let (mut a, mut b) = (0.0, 0.0);
        for (i, s) in sound.iter().enumerate() {
            a += s * turn(i).sin() / half;
            b += s * turn(i).cos() / half;
        }
        let rest = sound.iter().enumerate();
        let rest: f64 = rest
            .map(|(i, s)| (s - a * turn(i).sin() - b * turn(i).cos()).powi(2))
            .sum();
        (a.hypot(b), (rest / half).sqrt())
    }

    #[test]
    fn a_tone_keeps_its_loudness_and_gains_no_other() {
        for to in [16_000, 32_000, 44_100, 88_200, 96_000, 192_000] {
            for hz in [440.0, 6_000.0, 18_000.0] {
                if hz > f64::from(to) * 0.42 {
                    continue;
                }
                // Whole turns, so that the two sums above part cleanly.
                let sound = tone(hz, 48_000, to, 441);
                let whole = sound.len() - sound.len() % (to as usize / 100);
                let (level, rest) = apart(&sound[..whole], hz, to);
                assert!((level - 1.0).abs() < 0.01, "{hz} Hz at {to}: {level}");
                assert!(rest < 0.001, "{hz} Hz at {to}: {rest} beside it");
            }
        }
    }

    #[test]
    fn what_the_lower_rate_cannot_carry_does_not_come_back_as_another_tone() {
        for (hz, to) in [(12_000.0, 16_000), (20_000.0, 32_000), (23_900.0, 44_100)] {
            let sound = tone(hz, 48_000, to, 160);
            let loudest = sound.iter().fold(0.0f64, |most, s| most.max(s.abs()));
            assert!(loudest < 0.1, "{hz} Hz at {to}: {loudest}");
        }
    }

    #[test]
    fn nothing_is_made_up_or_lost_whatever_a_device_takes_at_once() {
        for (from, to, all) in [(48_000, 44_100, 480_000), (16_000, 48_000, 147_000)] {
            let mut resampler = Resampler::new(1, from, to);
            let mut taken = 0;
            for block in [441, 1, 77, 0, 1_245].into_iter().cycle().take(1_250) {
                let needed = resampler.needs(block);
                taken += needed;
                resampler.give(&vec![0.0; needed], &mut vec![0.0; block]);
            }
            assert!((all - 1..all + 110).contains(&taken), "{from}: {taken}");
        }
    }
}
