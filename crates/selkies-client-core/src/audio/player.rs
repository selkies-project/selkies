/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What stands between the sound that arrives and the device that plays it.
//!
//! The reserve is what is still to play as a packet arrives that came on time. Playing starts late
//! enough to leave it. Running dry deepens it by how late the packet was that ended that, and a
//! clean stretch takes back what no arrival of it needed, so that the delay is the least where
//! packets come on time and no more than it has to be elsewhere. The server says where a sound
//! ends: what is held then plays out at once, and running dry after it is silence, not a loss.
//!
//! All is counted in samples per channel at 48 kHz, so that it means the same for packets of any
//! length. Every seam is smoothed over 2 ms, as a step at one is a click.

use std::collections::VecDeque;

/// The samples per channel in a second.
const RATE: usize = 48_000;
/// The length of a fade.
const FADE: usize = ms(2);
/// The least that standing delay is cut by.
const STEP: usize = ms(5);
/// How far past its deepest reserve what is held may go before it is cut.
const HEADROOM: usize = ms(20);
/// How deep the reserve may go where the video starves the sound of its path.
const STARVED: usize = ms(250);
/// Over how long the standing delay is looked for.
const TRIM: usize = ms(667);
/// How long a stretch must stay clean for the reserve to shrink: twice as long after it ran dry,
/// so that a path with a rare late packet is tried more rarely, and shorter on a starved one.
const CLEAN: usize = ms(16_000);
const CLEAN_STARVED: usize = ms(2_000);
/// How long past its time the next packet may stay out before the sound counts as ended, where the
/// reserve is no longer: a path may say so only with the next sound.
const OVERDUE: usize = ms(10);
/// How long a session starts, when running dry says little of the path.
const SETTLING: usize = ms(2_667);

const fn ms(ms: usize) -> usize {
    RATE / 1000 * ms
}

/// What the server says of the sound's path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SoundPath {
    #[default]
    Wide,
    /// A frame of the picture takes longer than what is held of the sound.
    Narrowed,
    /// It takes several times as long.
    Starved,
}

/// The figures of a [`Player`], in milliseconds but for the losses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlayerStats {
    pub held: usize,
    pub reserve: usize,
    /// The silence played where sound was missing, and what was cut out of it.
    pub dry: usize,
    pub cut: usize,
}

/// Holds the sound until the device takes it.
#[derive(Debug)]
pub struct Player {
    channels: usize,
    /// Interleaved samples.
    queue: VecDeque<f32>,
    /// The samples per channel of a packet, and the most the device takes at once.
    packet: usize,
    burst: usize,
    burst_seen: usize,
    picked: usize,
    least: usize,
    most: usize,
    reserve: usize,
    reserve_wide: usize,
    path: SoundPath,
    /// Nothing plays until the reserve is there.
    priming: bool,
    /// What was played since the newest packet came, while priming.
    waited: usize,
    /// The sound ended, by the server's word.
    ended: bool,
    /// It ran dry in the middle of a sound, for so long by now.
    dry: Option<usize>,
    trimmed: usize,
    trim_margin: usize,
    clean: usize,
    clean_margin: usize,
    clean_needed: usize,
    settling: usize,
    fade_in: usize,
    fade_out: usize,
    last: Vec<f32>,
    dry_total: usize,
    cut_total: usize,
}

impl Player {
    #[must_use]
    pub fn new(channels: usize) -> Self {
        let mut player = Self {
            channels: channels.max(1),
            queue: VecDeque::new(),
            packet: 0,
            burst: 0,
            burst_seen: 0,
            picked: 0,
            least: 0,
            most: 0,
            reserve: 0,
            reserve_wide: 0,
            path: SoundPath::Wide,
            priming: true,
            waited: 0,
            ended: false,
            dry: None,
            trimmed: 0,
            trim_margin: usize::MAX,
            clean: 0,
            clean_margin: usize::MAX,
            clean_needed: CLEAN,
            settling: SETTLING,
            fade_in: 0,
            fade_out: 0,
            last: vec![0.0; channels.max(1)],
            dry_total: 0,
            cut_total: 0,
        };
        player.learn_packet(ms(10));
        player
    }

    #[must_use]
    pub const fn channels(&self) -> usize {
        self.channels
    }

    /// The samples per channel of a packet, 0 before the first.
    pub fn packet(&self) -> usize {
        self.packet
    }

    #[must_use]
    pub fn stats(&self) -> PlayerStats {
        PlayerStats {
            held: self.held() / ms(1),
            reserve: self.reserve / ms(1),
            dry: self.dry_total / ms(1),
            cut: self.cut_total / ms(1),
        }
    }

    fn held(&self) -> usize {
        self.queue.len() / self.channels
    }

    /// Takes what a packet holds. `ending` is whether it is the end of a sound, sent behind the
    /// word that it ends.
    pub fn push(&mut self, pcm: &[f32], ending: bool) {
        let samples = pcm.len() / self.channels;
        if samples == 0 {
            return;
        }
        self.learn_packet(samples);
        let held = self.held();
        if ending {
            self.quiet();
        } else {
            if let Some(dry) = self.dry.take() {
                self.deepen(dry);
            } else if !self.ended && !self.priming {
                self.trim_margin = self.trim_margin.min(held);
                self.clean_margin = self.clean_margin.min(held);
            }
            self.ended = false;
        }
        if held + samples > self.most_held() {
            self.cut(samples);
        }
        self.queue.extend(&pcm[..samples * self.channels]);
        self.waited = 0;
    }

    /// The most that is held once a packet came.
    fn most_held(&self) -> usize {
        self.ceiling() + self.turn() + HEADROOM
    }

    /// Takes what stands in for packets that never came, but for as much as was silent meanwhile, and
    /// nothing where enough is held without it: where no device plays, nothing would ever end it.
    pub fn fill(&mut self, pcm: &[f32]) {
        let silent = self.dry.unwrap_or(0) * self.channels;
        if !self.ended
            && self.held() < self.most_held()
            && let Some(rest) = pcm.get(silent..)
        {
            let whole = rest.len() / self.channels * self.channels;
            self.queue.extend(&rest[..whole]);
        }
    }

    /// The larger of what comes and what the device takes at once.
    fn turn(&self) -> usize {
        self.packet.max(self.burst)
    }

    /// Whether enough is held to begin. The next packet is due a packet's length after the newest,
    /// so what is held and that packet have to cover the reserve and one turn. A sound that ended
    /// begins with what there is.
    fn covers(&self) -> bool {
        let covered = self.held() + self.waited.min(self.packet);
        self.ended
            || self.waited >= self.packet + self.reserve.max(OVERDUE)
            || (self.held() >= self.burst && covered >= self.reserve + self.turn())
    }

    /// The sound ends with what is held.
    pub fn quiet(&mut self) {
        self.ended = true;
        self.dry = None;
    }

    /// The device takes the next samples of all channels, interleaved.
    pub fn pull(&mut self, out: &mut [f32]) {
        let channels = self.channels;
        let wanted = out.len() / channels;
        self.burst = self.burst.max(wanted);
        self.burst_seen = self.burst_seen.max(wanted);
        if self.priming {
            if self.queue.is_empty() || !self.covers() {
                self.waited += wanted;
                if let Some(dry) = &mut self.dry {
                    *dry += wanted;
                }
                self.silence(out);
                return;
            }
            self.priming = false;
            (self.fade_in, self.fade_out) = (FADE, 0);
        }
        let played = wanted.min(self.held());
        let (sound, rest) = out.split_at_mut(played * channels);
        for (to, from) in sound.iter_mut().zip(self.queue.drain(..played * channels)) {
            *to = from;
        }
        for frame in sound.chunks_exact_mut(channels).take(self.fade_in) {
            let gain = share(FADE - self.fade_in + 1);
            self.fade_in -= 1;
            frame.iter_mut().for_each(|sample| *sample *= gain);
        }
        if let Some(frame) = sound.chunks_exact(channels).next_back() {
            self.last.copy_from_slice(frame);
        }
        if !rest.is_empty() {
            self.fade_out = FADE;
            self.silence(rest);
            self.priming = true;
            self.restart_trim();
            if !self.ended {
                self.dry = Some(wanted - played);
            }
            return;
        }
        self.settling = self.settling.saturating_sub(wanted);
        self.reclaim(wanted);
    }

    /// Writes silence, behind the rest of a fade from what was played last.
    fn silence(&mut self, out: &mut [f32]) {
        for frame in out.chunks_mut(self.channels) {
            let gain = if self.fade_out == 0 {
                0.0
            } else {
                share(self.fade_out)
            };
            self.fade_out = self.fade_out.saturating_sub(1);
            for (to, last) in frame.iter_mut().zip(&self.last) {
                *to = last * gain;
            }
        }
    }

    /// Takes back delay that no arrival needed.
    fn reclaim(&mut self, played: usize) {
        self.trimmed += played;
        if self.trimmed >= TRIM {
            let over = self.trim_margin.saturating_sub(self.reserve);
            if self.trim_margin != usize::MAX && over >= STEP {
                self.cut(over);
            }
            self.restart_trim();
        }
        self.clean += played;
        let needed = match self.path {
            SoundPath::Starved => CLEAN_STARVED,
            SoundPath::Wide | SoundPath::Narrowed => self.clean_needed,
        };
        if self.clean >= needed {
            // By no more than every arrival left spare, or the smaller reserve would run dry.
            let spare = self.clean_margin.min(self.reserve) - self.least.min(self.clean_margin);
            if self.clean_margin != usize::MAX && spare >= FADE {
                self.reserve -= spare;
                self.cut(spare);
                self.restart_trim();
            }
            self.restart_clean();
            // A device may take less at once than it did.
            self.burst = std::mem::take(&mut self.burst_seen);
        }
    }

    /// Cuts the next samples out of what is held, and blends what they began with into what
    /// follows them. A cut that leaves no room for that is not made.
    fn cut(&mut self, samples: usize) {
        if samples < FADE || self.held() < samples + FADE {
            return;
        }
        let blend = FADE * self.channels;
        let gone: Vec<f32> = self
            .queue
            .drain(..samples * self.channels)
            .take(blend)
            .collect();
        for (at, (next, gone)) in self.queue.iter_mut().zip(&gone).enumerate() {
            *next = gone + (*next - gone) * share(at / self.channels + 1);
        }
        self.cut_total += samples;
        for margin in [&mut self.trim_margin, &mut self.clean_margin] {
            if *margin != usize::MAX {
                *margin = margin.saturating_sub(samples);
            }
        }
    }

    /// Deepens the reserve after a packet came `dry` too late, by that and a little. One long stall
    /// is no measure of the path, nor is the beginning.
    fn deepen(&mut self, dry: usize) {
        let step = self.packet.clamp(STEP, 2 * STEP);
        let most = if self.settling > 0 { step } else { 2 * step };
        let deeper = self.reserve + (dry + step / 2).clamp(step, most);
        self.reserve = deeper.min(self.ceiling());
        self.dry_total += dry;
        if self.settling == 0 {
            self.clean_needed = 2 * CLEAN;
        }
        self.restart_clean();
    }

    fn restart_trim(&mut self) {
        (self.trimmed, self.trim_margin) = (0, usize::MAX);
    }

    fn restart_clean(&mut self) {
        (self.clean, self.clean_margin) = (0, usize::MAX);
    }

    fn learn_packet(&mut self, samples: usize) {
        if samples != self.packet {
            self.packet = samples;
            self.measure();
            self.reserve = self.least;
            self.reserve_wide = self.reserve;
        }
    }

    fn measure(&mut self) {
        self.least = self.packet.min(ms(10)).max(self.picked);
        self.most = self.picked + self.packet.max(ms(50));
    }

    /// The least the user wants held, or 0 for a packet.
    pub fn pick(&mut self, least_ms: usize) {
        let picked = ms(least_ms);
        if picked == self.picked {
            return;
        }
        self.picked = picked;
        self.measure();
        if self.least > self.reserve && !self.priming {
            (self.priming, self.fade_out) = (true, FADE);
        }
        self.reserve = self.least;
        self.reserve_wide = self.reserve;
        self.restart_trim();
        self.restart_clean();
    }

    const fn ceiling(&self) -> usize {
        match self.path {
            SoundPath::Starved if STARVED > self.most => STARVED,
            _ => self.most,
        }
    }

    /// What the server says of the path now. A path that is wide again has the delay it had
    /// before it narrowed.
    pub fn follow(&mut self, path: SoundPath) {
        let was = std::mem::replace(&mut self.path, path);
        if was == path {
            return;
        }
        if was == SoundPath::Wide {
            self.reserve_wide = self.reserve;
            return;
        }
        let (reserve, slack) = match path {
            SoundPath::Starved => return,
            SoundPath::Wide => (self.reserve_wide.max(self.least), 0),
            SoundPath::Narrowed => (self.most, HEADROOM),
        };
        self.reserve = self.reserve.min(reserve).min(self.most);
        let over = self
            .held()
            .saturating_sub(self.reserve + self.turn() + slack);
        self.cut(over);
        self.restart_trim();
        self.restart_clean();
        self.clean_needed = CLEAN;
    }
}

/// How much of a sound is heard `at` steps into a fade.
fn share(at: usize) -> f32 {
    at as f32 / (FADE + 1) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: usize = ms(10);

    /// Plays packets that come on time, `late` ms after they are due, by turns of 2.5 ms.
    fn play(player: &mut Player, packets: usize, late: impl Fn(usize) -> usize) -> Vec<f32> {
        let turn = ms(1) / 4 * 10;
        let mut heard = Vec::new();
        let mut next = 0;
        for at in 0..packets * PACKET / turn {
            while next < packets && next * PACKET + ms(late(next)) <= at * turn {
                player.push(&[0.5; PACKET * 2], false);
                next += 1;
            }
            let mut out = vec![9.0; turn * 2];
            player.pull(&mut out);
            heard.extend(out);
        }
        heard
    }

    #[test]
    fn packets_on_time_play_without_a_gap_and_with_little_held() {
        let mut player = Player::new(2);
        let heard = play(&mut player, 1000, |_| 0);
        let begin = heard.iter().position(|s| *s != 0.0).expect("a sound") / 2;
        assert!(begin <= ms(20), "it began after {begin}");
        let steady = &heard[2 * (begin + FADE)..];
        assert!(steady.iter().all(|s| *s == 0.5));
        let stats = player.stats();
        assert_eq!((stats.dry, stats.reserve), (0, 10));
        assert!(stats.held <= 25, "{stats:?}");
    }

    #[test]
    fn late_packets_deepen_the_reserve_until_none_is_missed_and_it_shrinks_again() {
        let mut player = Player::new(2);
        play(&mut player, 300, |_| 0);
        play(&mut player, 500, |n| if n % 50 == 40 { 35 } else { 0 });
        let deep = player.stats();
        assert!(deep.reserve >= 30 && deep.dry > 0, "{deep:?}");
        let heard = play(&mut player, 500, |n| if n % 50 == 40 { 35 } else { 0 });
        assert!(heard[ms(200)..].iter().all(|s| *s != 0.0), "none is missed");
        assert_eq!(player.stats().dry, deep.dry);
        play(&mut player, 7000, |_| 0);
        assert!(player.stats().reserve <= 13, "{:?}", player.stats());
    }

    #[test]
    fn the_end_of_a_sound_plays_out_and_is_no_loss() {
        let mut player = Player::new(2);
        player.push(&[0.5; PACKET * 2], false);
        player.quiet();
        let mut out = vec![0.0; PACKET * 2 * 3];
        player.pull(&mut out);
        assert!(out[2 * FADE..PACKET * 2].iter().all(|s| *s == 0.5));
        assert_eq!(out[2 * (PACKET + FADE)..].iter().copied().sum::<f32>(), 0.0);
        let reserve = player.reserve;
        player.push(&[0.5; PACKET * 2], false);
        assert_eq!((player.reserve, player.stats().dry), (reserve, 0));
    }

    #[test]
    fn a_heap_of_late_packets_is_cut_without_a_click() {
        let mut player = Player::new(1);
        let mut out = vec![0.0; ms(5)];
        let tone = |at: usize| (at as f32 * 0.02).sin() * 0.5;
        for n in 0..40 {
            let from = n * PACKET;
            let pcm: Vec<f32> = (from..from + PACKET).map(tone).collect();
            player.push(&pcm, false);
        }
        assert!(player.stats().held <= 110, "{:?}", player.stats());
        let mut heard = Vec::new();
        for _ in 0..15 {
            player.pull(&mut out);
            heard.extend_from_slice(&out);
        }
        let step = heard.windows(2).map(|w| (w[1] - w[0]).abs());
        assert!(step.fold(0.0, f32::max) < 0.03);
    }

    #[test]
    fn a_starved_path_may_hold_more_and_a_wide_one_no_longer() {
        let mut player = Player::new(2);
        play(&mut player, 300, |_| 0);
        let before = player.stats().reserve;
        player.follow(SoundPath::Starved);
        play(&mut player, 1500, |n| if n % 40 == 39 { 150 } else { 0 });
        let deep = player.stats();
        assert!(deep.held > 100 && deep.dry < 300, "{deep:?}");
        player.follow(SoundPath::Wide);
        assert_eq!(player.stats().reserve, before);
        assert!(player.stats().held <= before + 11, "{:?}", player.stats());
    }

    #[test]
    fn what_the_user_wants_held_is_held() {
        let mut player = Player::new(2);
        play(&mut player, 300, |_| 0);
        player.pick(80);
        play(&mut player, 300, |_| 0);
        assert!(
            (80..=95).contains(&player.stats().held),
            "{:?}",
            player.stats()
        );
        player.pick(0);
        play(&mut player, 300, |_| 0);
        assert!(player.stats().held <= 25, "{:?}", player.stats());
    }

    /// A stream as it was heard: when each packet was due and how long after that it played, and
    /// the silence in the sound, by when it came. All in samples.
    #[derive(Default)]
    struct Heard {
        marks: Vec<(usize, usize)>,
        dry: Vec<(usize, usize)>,
    }

    impl Heard {
        /// The least and the greatest delay of the packets due in these seconds, in milliseconds.
        fn delays(&self, seconds: std::ops::Range<usize>) -> (f64, f64) {
            let due = seconds.start * RATE..seconds.end * RATE;
            let of = self.marks.iter().filter(|(at, _)| due.contains(at));
            of.fold((f64::INFINITY, 0.0), |(least, most), (_, delay)| {
                let delay = *delay as f64 / 48.0;
                (delay.min(least), delay.max(most))
            })
        }

        fn dry_from(&self, second: usize) -> usize {
            let dry = self.dry.iter().filter(|(at, _)| *at >= second * RATE);
            dry.map(|(_, samples)| samples).sum()
        }
    }

    /// Plays `seconds` of packets of `packet` samples on a device that takes `block` at once. Packet
    /// `i` is `late(i)` samples late, in its order, and carries a mark that no fade leaves whole.
    fn mark(packet: usize, seconds: usize, block: usize, late: impl Fn(usize) -> usize) -> Heard {
        const AT: usize = FADE + 4;
        const PHASE: usize = 77;
        let (mut player, mut heard) = (Player::new(1), Heard::default());
        let (mut next, mut arrival, mut dry) = (0, PHASE + late(0), 0);
        for at in (0..seconds * RATE).step_by(block) {
            while arrival <= at {
                let mut sound = vec![0.0; packet];
                sound[AT] = (next * (FADE + 1) + 1) as f32;
                player.push(&sound, false);
                next += 1;
                arrival = arrival.max(PHASE + next * packet + late(next));
            }
            let mut out = vec![0.0; block];
            player.pull(&mut out);
            for (i, sample) in out.iter().enumerate() {
                let number = *sample as usize;
                if number > 0 && sample.fract() == 0.0 && number % (FADE + 1) == 1 {
                    let due = PHASE + number / (FADE + 1) * packet;
                    heard.marks.push((due, at + i - due - AT));
                }
            }
            if player.dry_total > dry {
                heard.dry.push((at, player.dry_total - dry));
                dry = player.dry_total;
            }
        }
        heard
    }

    #[test]
    fn packets_of_any_length_cost_one_of_them_and_a_device_what_it_takes_at_once() {
        for packet in [120, 240, 480, 960, 1920] {
            let heard = mark(packet, 60, 128, |_| 0);
            let (least, most) = heard.delays(1..59);
            let reserve = packet.min(480) as f64 / 48.0;
            assert!(
                least >= reserve && most <= reserve + 5.4,
                "{packet}: {least} to {most}"
            );
            assert_eq!(heard.dry_from(0), 0, "{packet}");
        }
        for block in [480, 512, 1024, 2048, 4800] {
            let heard = mark(480, 30, block, |_| 0);
            assert_eq!(heard.dry_from(2), 0, "{block}");
            let most = (2 * block + 960) as f64 / 48.0;
            assert!(
                heard.delays(5..29).1 <= most,
                "{block}: {:?}",
                heard.delays(5..29)
            );
        }
    }

    #[test]
    fn the_delay_a_stall_adds_is_given_back_without_a_gap() {
        // Every packet due in the stall comes at its end, at 4 s.
        for stall in [30, 90, 200, 2_000] {
            let first = 400 - stall / 10;
            let late = |i: usize| (400 - i.clamp(first, 400)) * PACKET;
            let heard = mark(480, 64, 128, |i| if i < first { 0 } else { late(i) });
            let (soon, last) = (heard.delays(17..19).1, heard.delays(60..63).1);
            assert!(
                soon <= 35.4 && last <= 17.4,
                "{stall} ms: {soon}, then {last}"
            );
            assert_eq!(heard.dry_from(5), 0, "{stall} ms");
        }
    }

    #[test]
    fn a_device_whose_clock_runs_fast_hears_a_gap_a_minute_at_the_most() {
        // 100 ppm: the queue drifts dry, and refilled no deeper would again within seconds.
        let heard = mark(480, 240, 512, |i| i * PACKET / 10_000);
        assert!(heard.dry.len() <= 4, "{} in 4 minutes", heard.dry.len());
    }

    #[test]
    fn a_short_sound_is_heard_whole_and_soon_with_a_word_that_it_ends_or_without() {
        for (count, told, reserve) in [1, 2, 5]
            .into_iter()
            .flat_map(|count| [(count, true), (count, false)])
            .flat_map(|(count, told)| [(count, told, ms(10)), (count, told, ms(50))])
        {
            let mut player = Player::new(1);
            player.reserve = reserve;
            let mut heard = Vec::new();
            for turn in 0..100 {
                if turn < count {
                    player.push(&[0.5; PACKET], false);
                } else if turn == count && told {
                    player.quiet();
                }
                let mut out = [0.0; PACKET];
                player.pull(&mut out);
                heard.extend(out);
            }
            let starts = heard.iter().position(|s| *s != 0.0).expect("it is heard");
            let whole = heard.iter().filter(|s| **s != 0.0).count();
            let soon = reserve + ms(20) + count * PACKET;
            assert!(starts <= soon, "{count}, {told}: after {starts}");
            assert!(whole >= count * PACKET, "{count}, {told}: {whole}");
        }
    }

    #[test]
    fn what_stands_in_for_a_lost_packet_is_heard_in_its_place() {
        // One is known to be lost by the next, 10 ms later.
        let (mut player, mut lost, mut silent) = (Player::new(1), 0, 0);
        for i in 0..6_000 {
            if i % 97 == 50 {
                lost += 1;
            } else {
                player.fill(&vec![0.5; lost * PACKET]);
                player.push(&[0.5; PACKET], false);
                lost = 0;
            }
            for _ in 0..5 {
                let mut out = [0.0; PACKET / 5];
                player.pull(&mut out);
                silent += out.iter().filter(|s| i > 2_000 && **s < 0.4).count();
            }
        }
        assert!(silent <= PACKET, "{silent} samples in 40 s");
        assert!(player.stats().reserve <= 30, "{:?}", player.stats());
    }

    #[test]
    fn what_nobody_plays_does_not_pile_up() {
        let mut player = Player::new(2);
        for _ in 0..10_000 {
            player.push(&[0.1; 2 * 960], false);
        }
        assert!(player.stats().held <= 110, "{:?}", player.stats());
    }

    #[test]
    fn what_stands_in_for_lost_packets_has_a_bound_where_nothing_plays() {
        let mut player = Player::new(8);
        for _ in 0..2_000 {
            player.fill(&vec![0.1; ms(60) * 8]);
            player.push(&vec![0.1; ms(5) / 2 * 8], false);
        }
        assert!(player.stats().held < 300, "{} ms", player.stats().held);
    }
}
