/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What an iPhone is told the program's sound is for.
//!
//! Told nothing, the phone takes it for an effect of a game: its silent switch silences it, it
//! stops the music of other programs, and no microphone opens. A session's sound is what the
//! program is there for, so it plays past the switch, and beside what other programs play.

use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionCategoryOptions as Options, AVAudioSessionCategoryPlayAndRecord,
    AVAudioSessionCategoryPlayback,
};

/// The phone's sound session, as it was told last.
#[derive(Default)]
pub struct SoundSession {
    /// Whether the microphone is wanted beside the sound.
    hears: Option<bool>,
}

impl SoundSession {
    /// Has the phone play the sound, and hear the microphone where that is wanted. Devices that are
    /// open are lost with a change and open anew.
    pub fn fit(&mut self, hears: bool) {
        if self.hears.replace(hears) == Some(hears) {
            return;
        }
        // SAFETY: constants of the system's, which it may lack.
        let (category, options) = unsafe {
            if hears {
                // The sound would come from the earpiece, as a call's does. Headphones without a
                // wire keep their full sound, and the phone's own microphone hears.
                let options = Options::DefaultToSpeaker | Options::AllowBluetoothA2DP;
                (AVAudioSessionCategoryPlayAndRecord, options)
            } else {
                (AVAudioSessionCategoryPlayback, Options::empty())
            }
        };
        let Some(category) = category else {
            return;
        };
        // SAFETY: the session is the program's one, there as long as the program, and takes any of
        // the system's categories.
        let answer = unsafe {
            let session = AVAudioSession::sharedInstance();
            session.setCategory_withOptions_error(category, options | Options::MixWithOthers)
        };
        match answer {
            Ok(()) => log::info!(target: "audio", "the phone's sound is for {category}"),
            Err(err) => log::warn!(target: "audio", "the phone does not take {category}: {err}"),
        }
    }
}
