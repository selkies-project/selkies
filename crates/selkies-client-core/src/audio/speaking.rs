/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Whether somebody speaks, by the measure of SealSkin's room page, so that the same people are lit in
//! a browser and here.

use std::collections::VecDeque;

use super::opus::{OPUS_FRAME_SAMPLES_20MS, OPUS_SAMPLE_RATE};

/// The samples that are looked at.
const SIZE: usize = 512;
/// The mean of the bands above which somebody speaks.
const THRESHOLD: f32 = 5.0;

/// Somebody's sound as a browser's analyser sees it: its last 512 samples under a Blackman window in
/// 256 bands, smoothed in time by 0.8 for each of 60 looks a second, and each band from -100 to -30 dB
/// as 0 to 255. They speak where the mean of those is above [`THRESHOLD`], and the smoothing is what
/// keeps them lit between words.
pub struct Speaking {
    window: [f32; SIZE],
    recent: VecDeque<f32>,
    bands: [f32; SIZE / 2],
    /// What the smoothing is worth for one look, which is a packet's 20 ms here.
    keep: f32,
    is_on: bool,
}

impl Default for Speaking {
    fn default() -> Self {
        let window = std::array::from_fn(|n| {
            let x = std::f32::consts::TAU * n as f32 / SIZE as f32;
            0.08f32.mul_add((2.0 * x).cos(), 0.42 - 0.5 * x.cos())
        });
        Self {
            window,
            recent: VecDeque::from(vec![0.0; SIZE]),
            bands: [0.0; SIZE / 2],
            keep: 0.8f32.powf(60.0 * OPUS_FRAME_SAMPLES_20MS as f32 / OPUS_SAMPLE_RATE as f32),
            is_on: false,
        }
    }
}

impl Speaking {
    /// Hears the samples of a packet, and says whether they speak now.
    pub fn hear(&mut self, samples: &[f32]) -> bool {
        self.recent.extend(samples);
        self.look()
    }

    /// Hears nothing for as long as a packet lasts.
    pub fn silence(&mut self) -> bool {
        self.recent.extend([0.0; OPUS_FRAME_SAMPLES_20MS]);
        self.look()
    }

    /// Whether they spoke at the last look.
    #[must_use]
    pub const fn is_on(&self) -> bool {
        self.is_on
    }

    fn look(&mut self) -> bool {
        self.recent.drain(..self.recent.len() - SIZE);
        let mut re = [0.0f32; SIZE];
        let mut im = [0.0f32; SIZE];
        for ((to, sample), window) in re.iter_mut().zip(&self.recent).zip(&self.window) {
            *to = sample * window;
        }
        transform(&mut re, &mut im);
        let mut sum = 0.0;
        for (band, (re, im)) in self.bands.iter_mut().zip(re.iter().zip(&im)) {
            let now = re.hypot(*im) / SIZE as f32;
            *band = self.keep * *band + (1.0 - self.keep) * now;
            let db = 20.0 * band.max(1e-9).log10();
            sum += ((db + 100.0) * 255.0 / 70.0).clamp(0.0, 255.0).floor();
        }
        self.is_on = sum / self.bands.len() as f32 > THRESHOLD;
        self.is_on
    }
}

/// The Fourier transform of a power of two of samples, in place.
fn transform(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut half = 1;
    while half < n {
        let turn = -std::f32::consts::PI / half as f32;
        for k in 0..half {
            let (sin, cos) = (turn * k as f32).sin_cos();
            for i in (k..n).step_by(half * 2) {
                let j = i + half;
                let (x, y) = (re[j] * cos - im[j] * sin, re[j] * sin + im[j] * cos);
                (re[j], im[j]) = (re[i] - x, im[i] - y);
                re[i] += x;
                im[i] += y;
            }
        }
        half *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: usize = OPUS_FRAME_SAMPLES_20MS;

    #[test]
    fn the_bands_are_the_transforms() {
        let at = |n: usize| (std::f32::consts::TAU * 5.0 * n as f32 / 64.0).cos();
        let mut re: Vec<f32> = (0..64).map(at).collect();
        let mut im = vec![0.0; 64];
        transform(&mut re, &mut im);
        for (band, (re, im)) in re.iter().zip(&im).enumerate() {
            let expected = if band == 5 || band == 59 { 32.0 } else { 0.0 };
            assert!((re.hypot(*im) - expected).abs() < 1e-3, "{band}");
        }
    }

    #[test]
    fn speech_lights_at_once_and_goes_out_a_moment_after_it() {
        let mut speaking = Speaking::default();
        assert!(!speaking.hear(&[0.0; PACKET]));
        // Something like a voice: a low tone and its overtones, quiet.
        let tone = |pitch: f32, loud: f32, n: usize| {
            loud * (std::f32::consts::TAU * pitch * n as f32 / OPUS_SAMPLE_RATE as f32).sin()
        };
        let at = |n| tone(150.0, 0.03, n) + tone(900.0, 0.02, n) + tone(2700.0, 0.01, n);
        let voice: Vec<f32> = (0..PACKET * 10).map(at).collect();
        let lit: Vec<bool> = voice.chunks(PACKET).map(|p| speaking.hear(p)).collect();
        assert!(lit[1..].iter().all(|on| *on), "{lit:?}");
        // The browser's smoothing holds it through a word's gap, and not for a second.
        let held = (0..50).take_while(|_| speaking.silence()).count() * 20;
        assert!((60..700).contains(&held), "{held} ms");
        assert!(!speaking.is_on());
    }
}
