/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The voices of the people in a room, each on a way of its own to the device that plays them.
//!
//! A packet is decoded as it arrives, on the connection's thread ([`Voices::hear`]), and held for the
//! device by a [`Player`](super::Player) like the session's sound, so that what evens out a path, cuts
//! the delay that stands, and keeps two clocks together is one thing for both. Somebody's packets come
//! over their network and the room's server, of neither of which anybody tells: a voice is held as the
//! sound of a path that may starve, deeper only while its packets come late.
//!
//! The device mixes them into what it plays ([`Chorus`]), beside the session's own volume: a session
//! that is muted leaves the people audible.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::opus::{
    OPUS_FRAME_SAMPLES_20MS, OPUS_MAX_FRAME_SAMPLES, OPUS_SAMPLE_RATE, OpusAudioDecoder,
};
use super::pipe::Pipe;
use super::player::SoundPath;
use super::resample::Resampler;
use super::ring::{VOICE, Word};
use super::speaking::Speaking;

/// The length of a packet, as the rooms' clients send them.
const PACKET: Duration = Duration::from_millis(20);
/// What comes after a pause this long is a new sentence, and not late.
const PAUSE: Duration = Duration::from_millis(200);
/// The rate of sound that is not coded.
const PLAIN_RATE: u32 = 16_000;
/// The voices that are heard at once at most.
const MOST: usize = 64;
/// How much faster than they speak somebody's sound may come, and how much of it at once after a path
/// that stood still. What is beyond that nobody hears, and each packet takes its time to decode, which
/// a few bytes of Opus can ask much of.
const FASTER: i64 = 2;
const AT_ONCE: i64 = OPUS_SAMPLE_RATE as i64;
/// The samples a packet counts for at least: 5 ms.
const LEAST: usize = OPUS_FRAME_SAMPLES_20MS / 4;

/// What a packet of somebody's holds, in one channel.
#[derive(Clone, Copy, Debug)]
pub enum Said<'a> {
    Opus(&'a [u8]),
    /// Samples of 16 bits at 16 kHz, least byte first.
    Samples(&'a [u8]),
}

/// Everybody's voice but the user's own. A copy is the same ones.
#[derive(Clone, Default)]
pub struct Voices(Arc<Shared>);

impl std::fmt::Debug for Voices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Voices").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Shared {
    /// Whoever has this is the one that writes to the pipes.
    people: Mutex<People>,
    /// The pipes the device plays, and how often they changed.
    pipes: Mutex<Vec<Arc<Pipe>>>,
    changes: AtomicUsize,
}

#[derive(Default)]
struct People {
    /// Who is to be heard.
    heard: BTreeSet<u64>,
    there: BTreeMap<u64, Person>,
    pcm: Vec<f32>,
}

/// Somebody whose sound came.
struct Person {
    decoder: OpusAudioDecoder,
    /// For sound that is not coded, and what of it waits to be turned.
    turn: Option<(Resampler, Vec<f32>)>,
    speaking: Speaking,
    /// Up to when [`Speaking`] has heard them, or their silence.
    until: Instant,
    came: Option<Instant>,
    /// The samples of theirs that may still come, as of the last packet: below zero by as much of that
    /// one as was too many.
    may_come: i64,
    pipe: Arc<Pipe>,
}

impl Person {
    fn new(now: Instant) -> Option<Self> {
        let pipe = Pipe::new(VOICE);
        pipe.tell(Word::Begin(1), &[]);
        Some(Self {
            decoder: OpusAudioDecoder::new_48k_mono().ok()?,
            turn: None,
            speaking: Speaking::default(),
            until: now,
            came: None,
            may_come: AT_ONCE,
            pipe: Arc::new(pipe),
        })
    }

    /// Makes samples at 48 kHz of what was said, and returns how many.
    fn decode(&mut self, said: Said<'_>, pcm: &mut Vec<f32>) -> Option<usize> {
        match said {
            Said::Opus(packet) => {
                pcm.resize(OPUS_MAX_FRAME_SAMPLES, 0.0);
                self.decoder.decode_f32(packet, pcm).ok()
            }
            Said::Samples(bytes) => {
                let (turn, waits) = self.turn.get_or_insert_with(|| {
                    (Resampler::new(1, PLAIN_RATE, OPUS_SAMPLE_RATE), Vec::new())
                });
                let samples = bytes.as_chunks::<2>().0.iter();
                waits.extend(samples.map(|s| f32::from(i16::from_le_bytes(*s)) / 32_768.0));
                let mut count = waits.len() * (OPUS_SAMPLE_RATE / PLAIN_RATE) as usize;
                while turn.needs(count) > waits.len() {
                    count -= 1;
                }
                pcm.resize(count, 0.0);
                let needed = turn.needs(count);
                turn.give(&waits[..needed], pcm);
                waits.drain(..needed);
                Some(count)
            }
        }
    }
}

impl Voices {
    /// Takes a packet of somebody's who is to be heard ([`Self::keep`]), and says whether it lit them,
    /// who did not speak before.
    pub fn hear(&self, who: u64, said: Said<'_>, now: Instant) -> bool {
        let mut people = self.0.people.lock();
        let people = &mut *people;
        if !people.heard.contains(&who) {
            return false;
        }
        if !people.there.contains_key(&who) {
            if people.there.len() >= MOST {
                return false;
            }
            let Some(person) = Person::new(now) else {
                return false;
            };
            people.there.insert(who, person);
            self.tell_device(&people.there);
        }
        let Some(person) = people.there.get_mut(&who) else {
            return false;
        };
        let since = person.came.map_or(Duration::ZERO, |came| now - came);
        person.came = Some(now);
        // More than a few seconds make no difference.
        let since_then = since.min(Duration::from_secs(10)).as_micros() as i64;
        let spoken = since_then * i64::from(OPUS_SAMPLE_RATE) / 1_000_000;
        person.may_come = (person.may_come + spoken * FASTER).min(AT_ONCE);
        if person.may_come <= 0 {
            return false;
        }
        let pcm = &mut people.pcm;
        let count = person.decode(said, pcm);
        person.may_come -= count.unwrap_or(0).max(LEAST) as i64;
        let Some(count) = count.filter(|count| *count > 0) else {
            return false;
        };
        let pause = since >= PAUSE;
        if pause {
            person.pipe.tell(Word::Empty(SoundPath::Starved, true), &[]);
        }
        let word = Word::Packet(SoundPath::Starved, false);
        person.pipe.tell(word, &pcm[..count]);
        let was_on = person.speaking.is_on();
        for part in pcm[..count].chunks(OPUS_FRAME_SAMPLES_20MS) {
            person.speaking.hear(part);
        }
        person.until = now;
        person.speaking.is_on() && !was_on
    }

    /// Hears `who` from now on and nobody else: what others say is not decoded.
    pub fn keep(&self, who: BTreeSet<u64>) {
        let mut people = self.0.people.lock();
        let before = people.there.len();
        people.there.retain(|person, _| who.contains(person));
        people.heard = who;
        if people.there.len() != before {
            self.tell_device(&people.there);
        }
    }

    /// Who speaks by `now`. Somebody of whom nothing comes any more stops a moment later, so this is to
    /// be asked again while there is anybody.
    #[must_use]
    pub fn speaking(&self, now: Instant) -> BTreeSet<u64> {
        let mut people = self.0.people.lock();
        for person in people.there.values_mut() {
            // A packet's time and some more is not a pause.
            while person.speaking.is_on() && now.duration_since(person.until) >= PACKET * 3 {
                person.until += PACKET;
                person.speaking.silence();
            }
        }
        let lit = people.there.iter();
        let lit = lit.filter(|(_, person)| person.speaking.is_on());
        lit.map(|(who, _)| *who).collect()
    }

    fn tell_device(&self, there: &BTreeMap<u64, Person>) {
        let pipes = there.values().map(|person| Arc::clone(&person.pipe));
        *self.0.pipes.lock() = pipes.collect();
        self.0.changes.fetch_add(1, Ordering::Release);
    }
}

/// The voices at the device's side, for its thread alone.
pub struct Chorus {
    voices: Voices,
    pipes: Vec<Arc<Pipe>>,
    /// The change the pipes are of.
    seen: usize,
    sound: Vec<f32>,
}

impl Chorus {
    #[must_use]
    pub const fn new(voices: Voices) -> Self {
        Self {
            voices,
            pipes: Vec::new(),
            seen: 0,
            sound: Vec::new(),
        }
    }

    /// Whether there is anybody to hear.
    pub fn is_anybody_there(&mut self) -> bool {
        let shared = &self.voices.0;
        let changes = shared.changes.load(Ordering::Acquire);
        // Where somebody is being added, they are heard from the next turn on.
        if changes != self.seen
            && let Some(pipes) = shared.pipes.try_lock()
        {
            self.pipes.clone_from(&pipes);
            self.seen = changes;
        }
        !self.pipes.is_empty()
    }

    /// Fills `out`, one channel at 48 kHz, with what everybody says next.
    pub fn play(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        self.sound.resize(out.len(), 0.0);
        for pipe in &self.pipes {
            pipe.play(|player| {
                let Some(player) = player else {
                    return;
                };
                player.pull(&mut self.sound);
                for (to, sample) in out.iter_mut().zip(&self.sound) {
                    *to += sample;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::OpusMicEncoder;

    /// What a device takes at a time: 10 ms.
    const TURN: usize = 480;

    fn tone(pitch: f32, from: usize, count: usize, rate: u32) -> Vec<f32> {
        let at = |n: usize| (std::f32::consts::TAU * pitch * n as f32 / rate as f32).sin() * 0.4;
        (from..from + count).map(at).collect()
    }

    /// How much of `pitch` is in a sound: its amplitude.
    fn strength(sound: &[f32], pitch: f32) -> f32 {
        let (mut x, mut y) = (0.0f32, 0.0f32);
        for (n, sample) in sound.iter().enumerate() {
            let turn = std::f32::consts::TAU * (n as f32 * pitch / 48_000.0).fract();
            x += sample * turn.cos();
            y += sample * turn.sin();
        }
        2.0 * x.hypot(y) / sound.len() as f32
    }

    /// Plays 10 ms for each of `turns`, before which `says` may have packets come.
    fn hear(voices: &Voices, turns: usize, mut says: impl FnMut(usize, Instant)) -> Vec<f32> {
        let (start, mut chorus) = (Instant::now(), Chorus::new(voices.clone()));
        let mut heard = Vec::new();
        for turn in 0..turns {
            says(turn, start + Duration::from_millis(10) * turn as u32);
            let mut out = [0.0; TURN];
            if chorus.is_anybody_there() {
                chorus.play(&mut out);
            }
            heard.extend(out);
        }
        heard
    }

    #[test]
    fn everybody_is_heard_at_once_but_who_is_not_to_be() {
        let voices = Voices::default();
        voices.keep(BTreeSet::from([1, 3]));
        let mut coders = [500.0, 1300.0].map(|pitch| {
            let coder = OpusMicEncoder::new_48k_mono(64_000).expect("an encoder");
            (coder, pitch)
        });
        let heard = hear(&voices, 200, |turn, now| {
            let n = turn / 2;
            if turn % 2 == 1 {
                return;
            }
            for (who, (coder, pitch)) in (1..).zip(&mut coders) {
                let sound = tone(*pitch, n * 960, 960, 48_000);
                let packet = coder.encode_f32_to_bytes(&sound).expect("a packet");
                voices.hear(who, Said::Opus(&packet), now);
            }
            let plain = tone(2_100.0, n * 320, 320, 16_000).into_iter();
            let plain: Vec<u8> = plain
                .flat_map(|sample| ((sample * 32_767.0) as i16).to_le_bytes())
                .collect();
            voices.hear(3, Said::Samples(&plain), now);
        });
        let end = &heard[TURN * 100..];
        let of = |pitch| strength(end, pitch);
        assert!(
            of(500.0) > 0.3 && of(2_100.0) > 0.3,
            "{} {}",
            of(500.0),
            of(2_100.0)
        );
        assert!(of(1_300.0) < 0.01, "{}", of(1_300.0));
        voices.keep(BTreeSet::from([3]));
        let left = hear(&voices, 10, |_, _| {});
        assert!(strength(&left, 500.0) < 0.05, "who is muted stops at once");
        assert!(!voices.hear(1, Said::Opus(&[0xFC, 0xFF, 0xFE]), Instant::now()));
    }

    #[test]
    fn who_speaks_is_lit_until_a_moment_after_the_last_packet() {
        let voices = Voices::default();
        voices.keep(BTreeSet::from([1]));
        let mut coder = OpusMicEncoder::new_48k_mono(64_000).expect("an encoder");
        let start = Instant::now();
        let mut lit = 0;
        for n in 0..10u32 {
            let sound = tone(300.0, n as usize * 960, 960, 48_000);
            let packet = coder.encode_f32_to_bytes(&sound).expect("a packet");
            lit += usize::from(voices.hear(1, Said::Opus(&packet), start + PACKET * n));
        }
        assert_eq!(lit, 1, "told once");
        let last = start + PACKET * 9;
        assert_eq!(voices.speaking(last + PACKET), BTreeSet::from([1]));
        assert!(voices.speaking(last + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn a_path_that_is_uneven_and_a_clock_that_is_fast_or_slow_leave_no_holes() {
        for fast in [1.002, 0.998] {
            let voices = Voices::default();
            voices.keep(BTreeSet::from([1]));
            let mut coder = OpusMicEncoder::new_48k_mono(64_000).expect("an encoder");
            let mut sent = 0usize;
            let heard = hear(&voices, 6_000, |turn, now| {
                loop {
                    // Most come up to 15 ms late, and every now and then one by 90.
                    let late = if sent % 97 == 96 {
                        90.0
                    } else {
                        [0.0, 11.0, 4.0, 15.0, 2.0][sent % 5]
                    };
                    if (sent as f64).mul_add(20.0 / fast, late) > turn as f64 * 10.0 {
                        return;
                    }
                    let sound = tone(440.0, sent * 960, 960, 48_000);
                    let packet = coder.encode_f32_to_bytes(&sound).expect("a packet");
                    voices.hear(1, Said::Opus(&packet), now);
                    sent += 1;
                }
            });
            let end = &heard[heard.len() - 48_000 * 20..];
            let holes = end
                .chunks(240)
                .filter(|part| part.iter().all(|s| s.abs() < 1e-3))
                .count();
            assert!(
                holes * 5 <= 100,
                "{fast}: {} ms of 20 s are missing",
                holes * 5
            );
            let held = voices.0.pipes.lock()[0].play(|player| player.expect("one").stats().held);
            assert!(held < 200, "{fast}: {held} ms are held");
        }
    }

    #[test]
    fn a_pause_is_not_taken_for_a_path_that_is_late() {
        let voices = Voices::default();
        voices.keep(BTreeSet::from([1]));
        let mut coder = OpusMicEncoder::new_48k_mono(64_000).expect("an encoder");
        // Ten sentences of 400 ms with as much between them.
        hear(&voices, 800, |turn, now| {
            if turn % 2 == 0 && turn % 80 < 40 {
                let packet = coder.encode_f32_to_bytes(&tone(440.0, turn * 480, 960, 48_000));
                voices.hear(1, Said::Opus(&packet.expect("a packet")), now);
            }
        });
        let stats = voices.0.pipes.lock()[0].play(|player| player.expect("one").stats());
        assert_eq!(stats.reserve, 10, "{stats:?}");
    }

    #[test]
    fn sound_that_comes_faster_than_anybody_speaks_is_let_go() {
        // Two bytes that stand for 120 ms.
        let flood = [0x0b, 0x06];
        let voices = Voices::default();
        voices.keep(BTreeSet::from([1, 2]));
        let start = Instant::now();
        let left = |who: u64| voices.0.people.lock().there[&who].may_come;
        let mut decoded = 0;
        for n in 0..5_000u32 {
            let now = start + Duration::from_micros(200) * n;
            let before = voices.0.people.lock().there.get(&1).map(|one| one.may_come);
            voices.hear(1, Said::Opus(&flood), now);
            decoded += usize::from(before.is_none_or(|before| left(1) < before));
        }
        // In this one second: the one at once, and two of sound.
        assert!(
            (20..=27).contains(&decoded),
            "{decoded} of 5000 were decoded"
        );
        let mut coder = OpusMicEncoder::new_48k_mono(32_000).expect("an encoder");
        let packet = coder.encode_f32_to_bytes(&tone(500.0, 0, 960, 48_000));
        let packet = packet.expect("a packet");
        // Two seconds as they are spoken, a pause of the path, and what it held, all at once.
        let held = (0..40).map(|_| 140);
        for turn in (0..100).chain(held) {
            voices.hear(2, Said::Opus(&packet), start + PACKET * turn);
            assert!(left(2) > 0, "{turn}: nothing of a voice is lost");
        }
    }
}
