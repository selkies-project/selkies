/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Takes the sound off the connection: decodes each packet as it arrives, on the connection's
//! thread, and hands it to the device's ([`Player`]) in a ring. The device's thread waits for
//! nothing: neither for a decoder nor for a lock that another thread has.
//!
//! Where a packet names its time and some before it never came, the decoder makes up for them.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Map, Value};

use super::opus::{OPUS_MAX_FRAME_SAMPLES, OPUS_SAMPLE_RATE, OpusAudioDecoder};
use super::player::{Player, PlayerStats, SoundPath};
use super::ring::{Ring, Word};
use crate::types::{AudioPacket, PathPacingHint, Result};

/// How long a word of the server on the path holds.
const PATH_HOLD: Duration = Duration::from_secs(1);
/// The most that is made up for, in samples, and what it is a multiple of.
const MOST_MISSING: u32 = OPUS_SAMPLE_RATE / 1000 * 60;
const PIECE: u32 = OPUS_SAMPLE_RATE / 400;
/// The sound a session is held to be stereo after, where the server did not say.
const UNTOLD: u32 = 50;
/// A picked reserve up to a packet's length is the packet's.
const LEAST_PICK_MS: f64 = 10.0;

/// A longer reserve than the packet's is the player's own to keep, 0 where it is the packet's.
fn reserve_of(ms: f64) -> usize {
    if ms > LEAST_PICK_MS {
        ms.min(1000.0) as usize
    } else {
        0
    }
}

/// What takes the sound of a session. A copy is the same one.
#[derive(Clone, Default)]
pub struct Ear(Arc<Shared>);

impl std::fmt::Debug for Ear {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ear")
            .field("channels", &self.channels())
            .field("packet", &self.packet())
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Shared {
    /// Whoever has this is the one that writes the ring.
    hearing: Mutex<Hearing>,
    ring: Ring,
    /// The device's, which only tries for it. Another takes it where the ring is full, since no
    /// device plays then.
    device: Mutex<Device>,
    /// The channels of the sound there is, or 0, and the samples per channel of a packet.
    channels: AtomicUsize,
    packet: AtomicUsize,
    /// Whether sound came, until somebody was told.
    came: AtomicBool,
    /// Whether the user picked how much is held.
    picked: AtomicBool,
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

impl Shared {
    /// Tells the player, in the order of what it was told before.
    fn tell(&self, word: Word, samples: &[f32]) {
        if self.ring.write(word, samples) {
            return;
        }
        self.device.lock().hear(&self.ring);
        if !self.ring.write(word, samples) {
            log::debug!(target: "audio", "{} samples are too many for a packet", samples.len());
        }
    }
}

#[derive(Default)]
struct Hearing {
    /// The channels of the sound, once the server said, and the packets that came before it did.
    channels: Option<u8>,
    untold: u32,
    decoder: Option<OpusAudioDecoder>,
    /// The last packet was not coded, so what the decoder remembers is older than that.
    is_stale: bool,
    pcm: Vec<f32>,
    /// When the packet after the last one begins, where packets name their time.
    due: Option<u32>,
    starved: Option<Instant>,
    narrowed: Option<Instant>,
    /// The reserve the server has clients hold, and the one the user picked instead.
    pick: usize,
    own: Option<usize>,
}

impl Ear {
    /// Takes what the settings of the server say of its sound.
    pub fn told(&self, settings: &Map<String, Value>) {
        let number = |key: &str| {
            let held = settings.get(key)?;
            let held = held.get("value").unwrap_or(held);
            held.as_f64().or_else(|| held.as_str()?.parse().ok())
        };
        let mut hearing = self.0.hearing.lock();
        if let Some(count) = number("audio_channels") {
            let channels = [1, 6, 8].into_iter().find(|n| f64::from(*n) == count);
            self.tune(&mut hearing, channels.unwrap_or(2));
        }
        if let Some(reserve) = number("audio_target_buffer_ms") {
            // A longer reserve than the packet's is this player's own to keep.
            hearing.pick = reserve_of(reserve);
            self.hold(&hearing);
        }
    }

    /// Takes the reserve the user picked, in milliseconds, which goes before the server's until the
    /// session ends; without one it is the server's again.
    pub fn choose(&self, reserve: Option<f64>) {
        let mut hearing = self.0.hearing.lock();
        hearing.own = reserve.map(reserve_of);
        self.0.picked.store(reserve.is_some(), Ordering::Relaxed);
        self.hold(&hearing);
    }

    fn hold(&self, hearing: &Hearing) {
        if self.channels().is_some() {
            let least = hearing.own.unwrap_or(hearing.pick);
            self.0.tell(Word::Pick(least), &[]);
        }
    }

    fn tune(&self, hearing: &mut Hearing, channels: u8) {
        if hearing.channels == Some(channels) {
            return;
        }
        hearing.channels = Some(channels);
        hearing.due = None;
        hearing.decoder = match OpusAudioDecoder::new(OPUS_SAMPLE_RATE, channels) {
            Ok(decoder) => Some(decoder),
            Err(err) => {
                log::warn!(target: "audio", "the sound is not decoded: {err}");
                None
            }
        };
        let count = usize::from(channels);
        self.0.tell(Word::Begin(count), &[]);
        self.0.channels.store(count, Ordering::Relaxed);
        self.0.packet.store(0, Ordering::Relaxed);
        self.hold(hearing);
        log::debug!(target: "audio", "the sound has {channels} channels");
    }

    /// Takes a packet.
    pub fn hear(&self, packet: &AudioPacket) {
        let mut hearing = self.0.hearing.lock();
        let hearing = &mut *hearing;
        if hearing.channels.is_none() {
            hearing.untold += 1;
            if hearing.untold < UNTOLD {
                return;
            }
            self.tune(hearing, 2);
        }
        let path = hearing.path(Instant::now());
        if packet.data.is_empty() {
            self.0.tell(Word::Empty(path, packet.quiet), &[]);
            // What comes next begins anew, however long after.
            hearing.due = None;
            return;
        }
        let missing = match (packet.timestamp, hearing.due) {
            (Some(at), Some(due)) => at.wrapping_sub(due),
            _ => 0,
        };
        let conceal = !packet.pcm && !hearing.is_stale && (PIECE..=MOST_MISSING).contains(&missing);
        let made_up = if conceal {
            hearing.decode(None, missing).unwrap_or(0)
        } else {
            0
        };
        if made_up > 0 {
            self.0.tell(Word::Fill, &hearing.pcm[..made_up]);
        }
        let decoded = if packet.pcm {
            hearing.is_stale = true;
            hearing.samples(&packet.data)
        } else {
            if std::mem::take(&mut hearing.is_stale)
                && let Some(decoder) = &mut hearing.decoder
            {
                let _ = decoder.reset();
            }
            hearing.decode(Some(&packet.data), 0)
        };
        let count = match decoded {
            Ok(count) => count,
            Err(err) => {
                log::debug!(target: "audio", "a packet is not heard: {err}");
                return;
            }
        };
        let channels = usize::from(hearing.channels.unwrap_or(2));
        let samples = u32::try_from(count / channels).unwrap_or(0);
        hearing.due = packet.timestamp.map(|at| at.wrapping_add(samples));
        if packet.quiet {
            hearing.due = None;
        }
        self.0
            .tell(Word::Packet(path, packet.quiet), &hearing.pcm[..count]);
        if samples > 0 {
            self.0.packet.store(count / channels, Ordering::Relaxed);
        }
        self.0.came.store(true, Ordering::Relaxed);
    }

    /// Takes the server's word that the picture is in the sound's way.
    pub fn hint(&self, hint: PathPacingHint) {
        let mut hearing = self.0.hearing.lock();
        let now = Instant::now();
        if hint.audio_starves {
            hearing.starved = Some(now);
        }
        if hint.path_narrowed {
            hearing.narrowed = Some(now);
        }
    }

    /// The session is over, or another begins.
    pub fn reset(&self) {
        let mut hearing = self.0.hearing.lock();
        *hearing = Hearing::default();
        self.0.channels.store(0, Ordering::Relaxed);
        self.0.packet.store(0, Ordering::Relaxed);
        self.0.tell(Word::Begin(0), &[]);
        self.0.came.store(false, Ordering::Relaxed);
        self.0.picked.store(false, Ordering::Relaxed);
    }

    /// Whether the user picked how much is held ([`Self::choose`]).
    #[must_use]
    pub fn is_picked(&self) -> bool {
        self.0.picked.load(Ordering::Relaxed)
    }

    /// Whether sound came since this was asked last.
    #[must_use]
    pub fn came(&self) -> bool {
        self.0.came.swap(false, Ordering::Relaxed)
    }

    /// The channels of the sound, once there is one.
    #[must_use]
    pub fn channels(&self) -> Option<usize> {
        Some(self.0.channels.load(Ordering::Relaxed)).filter(|channels| *channels > 0)
    }

    /// The samples per channel of a packet, 0 before the first.
    #[must_use]
    pub fn packet(&self) -> usize {
        self.0.packet.load(Ordering::Relaxed)
    }

    /// The figures of what is held, for who stands in for the device ([`Self::play`]).
    #[must_use]
    pub fn stats(&self) -> PlayerStats {
        self.play(|player| player.map(|player| player.stats()).unwrap_or_default())
    }

    /// The device takes sound: `play` is given the player, or nothing where there is no sound yet.
    /// It is for the device's thread alone, which waits for nobody here.
    pub fn play<R>(&self, play: impl FnOnce(Option<&mut Player>) -> R) -> R {
        let Some(mut device) = self.0.device.try_lock() else {
            return play(None);
        };
        device.hear(&self.0.ring);
        play(device.player.as_mut())
    }
}

impl Hearing {
    fn path(&self, now: Instant) -> SoundPath {
        let holds = |since: Option<Instant>| since.is_some_and(|at| now - at < PATH_HOLD);
        if holds(self.starved) {
            SoundPath::Starved
        } else if holds(self.narrowed) {
            SoundPath::Narrowed
        } else {
            SoundPath::Wide
        }
    }

    /// Decodes a packet, or makes up for `missing` samples that never came, and returns how many
    /// samples of all channels there are.
    fn decode(&mut self, packet: Option<&[u8]>, missing: u32) -> Result<usize> {
        let Some(decoder) = &mut self.decoder else {
            return Ok(0);
        };
        let channels = usize::from(decoder.channels());
        self.pcm.resize(OPUS_MAX_FRAME_SAMPLES * channels, 0.0);
        let samples = match packet {
            Some(packet) => decoder.decode_f32(packet, &mut self.pcm)?,
            None => {
                let whole = usize::try_from(missing / PIECE * PIECE).unwrap_or(0);
                decoder.decode_plc_f32(whole, &mut self.pcm)?
            }
        };
        Ok(samples * channels)
    }

    /// The samples of a packet that is not coded.
    fn samples(&mut self, data: &[u8]) -> Result<usize> {
        let (samples, rest) = data.as_chunks::<4>();
        let channels = usize::from(self.channels.unwrap_or(2));
        if !rest.is_empty() || samples.len() % channels != 0 {
            let why = format!("{} bytes are no samples of {channels} channels", data.len());
            return Err(crate::types::ClientCoreError::Codec(why));
        }
        self.pcm.clear();
        // One that is no number would be heard as whatever the device makes of it.
        let sound = samples.iter().map(|b| f32::from_le_bytes(*b));
        self.pcm
            .extend(sound.map(|s| if s.is_finite() { s } else { 0.0 }));
        Ok(samples.len())
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use serde_json::json;

    use super::*;
    use crate::audio::OpusMicEncoder;

    fn settings(channels: u32) -> Map<String, Value> {
        let settings = json!({"audio_channels": {"value": channels}});
        settings.as_object().expect("an object").clone()
    }

    fn packet(data: Vec<u8>, timestamp: Option<u32>, pcm: bool) -> AudioPacket {
        AudioPacket {
            quiet: false,
            timestamp,
            pcm,
            data: Bytes::from(data),
        }
    }

    fn pull(ear: &Ear, samples: usize) -> Vec<f32> {
        ear.play(|player| {
            let player = player.expect("a player");
            // A device takes a little at a time.
            let mut out = vec![0.0; samples * player.channels()];
            for part in out.chunks_mut(120 * player.channels()) {
                player.pull(part);
            }
            out
        })
    }

    fn tone(encoder: &mut OpusMicEncoder, n: usize) -> Vec<u8> {
        let at = |i: usize| (((n * 480 + i) as f32) * 0.05).sin() * 0.5;
        let pcm: Vec<f32> = (0..480).flat_map(|i| [at(i), at(i)]).collect();
        encoder
            .encode_f32_to_bytes(&pcm)
            .expect("a packet")
            .to_vec()
    }

    #[test]
    fn a_coded_sound_and_samples_as_they_are_both_play() {
        let ear = Ear::default();
        ear.told(&settings(2));
        let mut encoder = OpusMicEncoder::new_48k_stereo(128_000).expect("an encoder");
        for n in 0..4 {
            ear.hear(&packet(tone(&mut encoder, n), None, false));
        }
        assert!(ear.came() && !ear.came());
        let heard = pull(&ear, 1920);
        assert!(heard.iter().map(|s| s * s).sum::<f32>() > 100.0);

        ear.reset();
        ear.told(&settings(2));
        let samples: Vec<u8> = [0.25f32, -0.5]
            .repeat(480)
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        for _ in 0..4 {
            ear.hear(&packet(samples.clone(), None, true));
        }
        assert_eq!(pull(&ear, 480)[400..402], [0.25, -0.5]);
        ear.hear(&packet(vec![0; 7], None, true));
        assert_eq!(ear.stats().held, 30, "what is cut short is left out");
    }

    #[test]
    fn packets_that_never_came_are_made_up_for() {
        let ear = Ear::default();
        ear.told(&settings(2));
        let mut encoder = OpusMicEncoder::new_48k_stereo(128_000).expect("an encoder");
        let at = |n: usize| Some(u32::try_from(n * 480).expect("it is small"));
        for n in 0..6 {
            let coded = tone(&mut encoder, n);
            if n != 3 && n != 4 {
                ear.hear(&packet(coded, at(n), false));
            }
        }
        assert_eq!(ear.stats().held, 60, "of six packets four came");
        ear.hear(&packet(tone(&mut encoder, 6), at(100), false));
        assert_eq!(ear.stats().held, 70, "a pause is none that was lost");
    }

    #[test]
    fn sound_of_a_server_that_says_nothing_of_it_is_taken_for_stereo() {
        let ear = Ear::default();
        let mut encoder = OpusMicEncoder::new_48k_stereo(128_000).expect("an encoder");
        for n in 0..60 {
            ear.hear(&packet(tone(&mut encoder, n), None, false));
        }
        assert_eq!(ear.play(|p| p.map(|p| p.channels())), Some(2));
        ear.told(&settings(6));
        assert_eq!(ear.play(|p| p.map(|p| p.channels())), Some(6));
        assert_eq!(ear.channels(), Some(6));
    }

    #[test]
    fn a_sound_no_device_takes_is_bounded_and_begins_at_its_end() {
        let ear = Ear::default();
        ear.told(&settings(2));
        for n in 0..3000 {
            let sample = (n as f32 / 3000.0).to_le_bytes();
            ear.hear(&packet(sample.repeat(960), None, true));
        }
        assert_eq!((ear.channels(), ear.packet()), (Some(2), 480));
        assert!(ear.stats().held <= 110, "{:?}", ear.stats());
        assert!(pull(&ear, 480)[900] > 0.99, "the newest of 30 s");
        ear.reset();
        assert_eq!((ear.channels(), ear.packet()), (None, 0));
        assert_eq!(ear.stats(), PlayerStats::default());
    }

    #[test]
    fn a_device_waits_for_nobody() {
        let ear = Ear::default();
        ear.told(&settings(2));
        ear.hear(&packet(0.5f32.to_le_bytes().repeat(1920), None, true));
        let hearing = ear.0.hearing.lock();
        assert!(ear.play(|player| player.is_some()), "a packet is decoded");
        drop(hearing);
        let device = ear.0.device.lock();
        assert!(!ear.play(|player| player.is_some()));
        drop(device);
    }

    #[test]
    fn what_the_server_has_held_is_held() {
        let ear = Ear::default();
        let mut held = settings(2);
        held.insert("audio_target_buffer_ms".to_owned(), json!({"value": "40"}));
        ear.told(&held);
        assert_eq!(ear.stats().reserve, 40);
        held.insert("audio_target_buffer_ms".to_owned(), json!({"value": "2.5"}));
        ear.told(&held);
        assert_eq!(ear.stats().reserve, 10);
    }

    #[test]
    fn what_the_user_picked_goes_before_the_servers() {
        let ear = Ear::default();
        ear.choose(Some(80.0));
        let mut held = settings(2);
        held.insert("audio_target_buffer_ms".to_owned(), json!({"value": "40"}));
        ear.told(&held);
        assert_eq!(ear.stats().reserve, 80, "picked before the sound began");
        ear.told(&held);
        assert_eq!(ear.stats().reserve, 80, "the server repeats its own");
        ear.choose(Some(5.0));
        assert_eq!(ear.stats().reserve, 10, "the packet's");
        ear.choose(None);
        assert_eq!(ear.stats().reserve, 40);
    }
}
