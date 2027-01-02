/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Whether what a microphone hears goes to a room: a voice does, and the noise of the place it is in
//! does not, which everybody would hear from everybody.

/// Tells a packet that is clearly louder than the place's own noise, and those of a moment after it,
/// from the rest. The noise is what is heard at the quietest times, and what is as loud as speech
/// always passes.
pub struct Gate {
    noise: f32,
    open_for: u32,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            noise: Self::QUIET / Self::CLEAR,
            open_for: 0,
        }
    }
}

impl Gate {
    /// Below this nothing passes, however quiet the place is: -54 dB.
    const QUIET: f32 = 65.0 / 32_768.0;
    /// From this on everything does: -34 dB.
    const LOUD: f32 = 650.0 / 32_768.0;
    /// How much louder than the noise a voice is: 9 dB.
    const CLEAR: f32 = 2.8;
    /// The packets of 20 ms that pass after the last loud one: 400 ms.
    const HOLD: u32 = 20;
    /// How fast the noise is taken to grow, for a packet: twice as loud in 5 seconds.
    const GROWS: f32 = 1.0028;

    /// Hears the samples of a packet, and says whether it passes.
    pub fn hear(&mut self, samples: &[f32]) -> bool {
        let sum: f32 = samples.iter().map(|sample| sample * sample).sum();
        let level = (sum / samples.len().max(1) as f32).sqrt();
        let quietest = 1.0 / 32_768.0;
        self.noise = level.max(quietest).min(self.noise * Self::GROWS);
        let least = (self.noise * Self::CLEAR).clamp(Self::QUIET, Self::LOUD);
        if level >= least {
            self.open_for = Self::HOLD;
        } else {
            self.open_for = self.open_for.saturating_sub(1);
        }
        self.open_for > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packet whose level is `level` of 32768.
    fn packet(level: f32) -> Vec<f32> {
        let sample = level / 32_768.0;
        [sample, -sample].repeat(480)
    }

    #[test]
    fn a_voice_passes_with_the_moment_after_it_and_the_noise_of_the_place_does_not() {
        for noise in [0.0, 20.0, 120.0] {
            let mut gate = Gate::default();
            // What the place is like is learned in a moment.
            for _ in 0..250 {
                gate.hear(&packet(noise));
            }
            assert!(!gate.hear(&packet(noise)), "{noise}");
            assert!(gate.hear(&packet(1_500.0)), "{noise}: speech");
            let after = (0..100).take_while(|_| gate.hear(&packet(noise))).count();
            assert_eq!(after, 19, "{noise}: no word is cut short");
        }
    }

    #[test]
    fn a_long_speech_is_not_taken_for_noise() {
        let mut gate = Gate::default();
        // A minute of words and the gaps between them.
        let passes =
            (0..3_000).all(|n| gate.hear(&packet(if n % 15 < 11 { 1_500.0 } else { 30.0 })));
        assert!(passes);
    }
}
