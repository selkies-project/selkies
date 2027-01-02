/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a session sounds like on this device's speakers, and its microphone on the way to the server.
//!
//! The session's own task decodes the sound and keeps it in its [`Ear`]; a device takes it from
//! there on its own thread, at its own rate and with the speakers it has, and no window's thread is
//! in between. The microphone is converted to 48 kHz mono, encoded in 20 ms frames by
//! [`OpusMicEncoder`], and forwarded as raw Opus [`Bytes`] packets over a non-blocking channel.
//! The voices of a room around the session are mixed in behind its volume, and are heard whether the
//! session is or not. The room has the microphone by itself too ([`RoomMic`]): it is one device, which
//! is open while the session or the room wants it, and its packets go to whoever does.
//! If no OS audio device exists (such as in headless CI or sandboxed containers), [`AudioEngine`]
//! degrades silently to a safe no-op without failing startup.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use bytes::Bytes;
use parking_lot::Mutex;
use selkies_client_core::audio::{
    Chorus, Ear, OPUS_DEFAULT_MIC_BITRATE, OPUS_FRAME_SAMPLES_20MS, OPUS_SAMPLE_RATE,
    OpusMicEncoder, Order, Resampler, Speakers, Voices,
};
use selkies_ui::state::AudioDevicesState;

#[cfg(not(target_family = "wasm"))]
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
#[cfg(not(target_family = "wasm"))]
use cpal::{
    BufferSize, Device, ErrorKind, FromSample, Sample, SampleFormat, SizedSample, Stream,
    StreamConfig, SupportedStreamConfig,
};

#[cfg(target_os = "linux")]
use crate::pipewire::{self, Route};
#[cfg(not(target_family = "wasm"))]
use crate::sound_devices::{Alive, Devices, InUse, Opened};
#[cfg(target_os = "ios")]
use crate::sound_session::SoundSession;

/// What keeps an output open.
#[cfg(not(target_family = "wasm"))]
type Output = Box<dyn Send>;

/// What Linux's devices are asked to take at a time: left to themselves some take 100 ms.
#[cfg(not(target_family = "wasm"))]
const LINUX_PERIOD: u32 = OPUS_SAMPLE_RATE / 100;
/// The least they are asked for, where the packets are as short.
#[cfg(not(target_family = "wasm"))]
const LINUX_PERIOD_MIN: u32 = OPUS_SAMPLE_RATE / 400;
/// The most they are asked for once they ran dry with less.
#[cfg(not(target_family = "wasm"))]
const LINUX_PERIOD_MAX: u32 = 4 * LINUX_PERIOD;
/// The least `PipeWire` is asked for at a time without the user's pick: it then runs all that plays
/// on the device with as little.
#[cfg(target_os = "linux")]
const PIPEWIRE_PERIOD_MIN: u32 = 256;
/// How much of the full level the sound gets louder or quieter by with each frame: a step is heard
/// as a click, and 2 ms are not.
const GLIDE: f32 = 500.0 / OPUS_SAMPLE_RATE as f32;

/// What Linux's device is asked to take at a time for packets of so many samples: no more than one,
/// since a longer turn holds as much sound as the short packets were picked to save.
#[cfg(not(target_family = "wasm"))]
fn period_for(packet: usize) -> u32 {
    let packet = u32::try_from(packet).unwrap_or(LINUX_PERIOD);
    packet.clamp(LINUX_PERIOD_MIN, LINUX_PERIOD)
}

/// How loud the session is wanted, as the bits of an `f32`.
struct Level(AtomicU32);

impl Level {
    fn set(&self, gain: f32) {
        self.0.store(gain.to_bits(), Ordering::Relaxed);
    }

    fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// What a device plays, on its own thread.
struct Render {
    ear: Ear,
    chorus: Chorus,
    level: Arc<Level>,
    /// How loud it is by now.
    gain: f32,
    rate: u32,
    channels: usize,
    order: Order,
    /// For the channels the sound had last.
    fitted: Option<(usize, Speakers, Option<Resampler>)>,
    /// The same for the voices, which have one channel.
    voices_fitted: (Speakers, Option<Resampler>),
    sound: Vec<f32>,
    turned: Vec<f32>,
    spread: Vec<f32>,
}

/// What the devices play: the session's sound at the level wanted of it, and the voices.
#[derive(Clone)]
struct Heard {
    ear: Ear,
    voices: Voices,
    level: Arc<Level>,
}

impl Render {
    fn new(heard: Heard, rate: u32, channels: usize, order: Order) -> Self {
        let channels = channels.max(1);
        let turn = (rate != OPUS_SAMPLE_RATE).then(|| Resampler::new(1, OPUS_SAMPLE_RATE, rate));
        Self {
            ear: heard.ear,
            chorus: Chorus::new(heard.voices),
            gain: heard.level.get(),
            level: heard.level,
            rate,
            channels,
            order,
            fitted: None,
            voices_fitted: (Speakers::new(1, channels, order), turn),
            sound: Vec::new(),
            turned: Vec::new(),
            spread: Vec::new(),
        }
    }

    fn play(&mut self, out: &mut [f32]) {
        self.play_session(out);
        if self.chorus.is_anybody_there() {
            self.add_voices(out);
        }
    }

    fn add_voices(&mut self, out: &mut [f32]) {
        let frames = out.len() / self.channels;
        let (speakers, turn) = &mut self.voices_fitted;
        let needed = turn.as_ref().map_or(frames, |turn| turn.needs(frames));
        self.sound.resize(needed, 0.0);
        self.chorus.play(&mut self.sound);
        let sound = if let Some(turn) = turn {
            self.turned.resize(frames, 0.0);
            turn.give(&self.sound, &mut self.turned);
            &self.turned
        } else {
            &self.sound
        };
        self.spread.resize(frames * self.channels, 0.0);
        speakers.play(sound, &mut self.spread);
        for (to, sample) in out.iter_mut().zip(&self.spread) {
            *to += sample;
        }
    }

    fn play_session(&mut self, out: &mut [f32]) {
        let frames = out.len() / self.channels;
        let (sound, fitted) = (&mut self.sound, &mut self.fitted);
        let (rate, to, order) = (self.rate, self.channels, self.order);
        let is_there = self.ear.play(|player| {
            let Some(player) = player else {
                return false;
            };
            let from = player.channels();
            if fitted.as_ref().is_none_or(|(for_, ..)| *for_ != from) {
                let turn = (rate != OPUS_SAMPLE_RATE)
                    .then(|| Resampler::new(from, OPUS_SAMPLE_RATE, rate));
                *fitted = Some((from, Speakers::new(from, to, order), turn));
            }
            let turn = fitted.as_ref().and_then(|(.., turn)| turn.as_ref());
            let needed = turn.map_or(frames, |turn| turn.needs(frames));
            sound.resize(needed * from, 0.0);
            player.pull(sound);
            true
        });
        let Some((from, speakers, turn)) = fitted.as_mut().filter(|_| is_there) else {
            out.fill(0.0);
            return;
        };
        let sound = if let Some(turn) = turn {
            self.turned.resize(frames * *from, 0.0);
            turn.give(sound, &mut self.turned);
            &self.turned
        } else {
            &self.sound
        };
        speakers.play(sound, out);
        let wanted = self.level.get();
        for frame in out.chunks_mut(to) {
            self.gain += (wanted - self.gain).clamp(-GLIDE, GLIDE);
            frame.iter_mut().for_each(|sample| *sample *= self.gain);
        }
    }
}

/// Takes what the microphone hears for a room, a packet's samples and the packet, on the device's
/// thread.
pub type TakesVoice = Box<dyn FnMut(&[f32], &Bytes) + Send>;

/// The microphone as a room has it. A copy is the same one.
#[derive(Clone, Default)]
pub struct RoomMic(Arc<Mutex<Option<TakesVoice>>>);

impl std::fmt::Debug for RoomMic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RoomMic").field(&self.is_on()).finish()
    }
}

impl RoomMic {
    /// Has the microphone heard by `takes`, or by no room any more.
    pub fn turn(&self, takes: Option<TakesVoice>) {
        *self.0.lock() = takes;
    }

    /// Whether a room wants it.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.0.lock().is_some()
    }

    /// Hands on what the microphone heard.
    pub(crate) fn hear(&self, sound: &[f32], packet: &Bytes) {
        // It is held for no longer than another takes its place.
        if let Some(mut takes) = self.0.try_lock()
            && let Some(takes) = takes.as_mut()
        {
            takes(sound, packet);
        }
    }
}

/// Where the microphone's packets go.
#[derive(Clone)]
struct MicWays {
    session: Option<tokio::sync::mpsc::Sender<Bytes>>,
    room: RoomMic,
}

/// Plays a session's sound, and hears the microphone for it.
pub struct AudioEngine {
    heard: Heard,
    is_played: bool,
    volume: f32,
    muted: bool,
    #[cfg(target_os = "ios")]
    session: SoundSession,
    #[cfg(not(target_family = "wasm"))]
    devices: Devices,
    #[cfg(not(target_family = "wasm"))]
    output: InUse<Output>,
    #[cfg(target_os = "linux")]
    route: Route,
    /// The channels of the sound the output was opened for.
    #[cfg(not(target_family = "wasm"))]
    channels: usize,
    /// What Linux's device is asked to take at a time in this session.
    #[cfg(not(target_family = "wasm"))]
    period: u32,
    /// What its packets ask for ([`period_for`]); one that ran dry with that takes more.
    #[cfg(not(target_family = "wasm"))]
    period_asked: u32,
    #[cfg(not(target_family = "wasm"))]
    input: InUse<Stream>,
    /// Why no output is open, until somebody was told ([`Self::take_silence`]).
    silence: Option<String>,
    /// Whether that was told since an output was open last.
    is_silent: bool,
    #[cfg(not(target_family = "wasm"))]
    mic_tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
    room_mic: RoomMic,
    mic_enabled: bool,
    #[cfg(target_os = "android")]
    may_hear: crate::permission::Permission,
    /// Why the microphone that is on is not heard, until somebody was told
    /// ([`Self::take_unheard`]), and whether that was told since it was turned on or heard last.
    unheard: Option<Unheard>,
    is_unheard: bool,
}

/// Why a microphone that is on is not heard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unheard {
    /// The device's user does not let the program have it.
    NotAllowed,
    /// None opened, for this reason.
    NotOpened(String),
}

impl std::fmt::Debug for AudioEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioEngine")
            .field("ear", &self.heard.ear)
            .field("is_played", &self.is_played)
            .field("mic_enabled", &self.mic_enabled)
            .finish()
    }
}

impl AudioEngine {
    /// An engine that looks for devices to play what `ear` hears and the `voices` of a room, and to hear
    /// for its `room_mic`, and opens none before a session is there ([`Self::tend`]).
    /// Without one it takes the sound all the same, and [`Self::take_silence`] says why none is heard.
    #[must_use]
    pub fn new(ear: Ear, voices: Voices, room_mic: RoomMic) -> Self {
        let level = Arc::new(Level(AtomicU32::new(1.0f32.to_bits())));
        Self {
            heard: Heard { ear, voices, level },
            is_played: true,
            volume: 1.0,
            muted: false,
            #[cfg(target_os = "ios")]
            session: SoundSession::default(),
            #[cfg(not(target_family = "wasm"))]
            devices: Devices::begin(),
            #[cfg(not(target_family = "wasm"))]
            output: InUse::default(),
            #[cfg(target_os = "linux")]
            route: Route::default(),
            #[cfg(not(target_family = "wasm"))]
            channels: 2,
            #[cfg(not(target_family = "wasm"))]
            period: LINUX_PERIOD,
            #[cfg(not(target_family = "wasm"))]
            period_asked: LINUX_PERIOD,
            #[cfg(not(target_family = "wasm"))]
            input: InUse::default(),
            silence: None,
            is_silent: false,
            #[cfg(not(target_family = "wasm"))]
            mic_tx: None,
            room_mic,
            mic_enabled: false,
            #[cfg(target_os = "android")]
            may_hear: crate::permission::Permission::microphone(),
            unheard: None,
            is_unheard: false,
        }
    }

    /// Lets the session be heard or not.
    pub fn set_playback_enabled(&mut self, enabled: bool) {
        self.is_played = enabled;
        self.apply_volume();
    }

    /// Sets how loud the session plays, from 0 to 1.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.apply_volume();
    }

    /// Silences the session, or lets it be heard at the volume it had.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.apply_volume();
    }

    fn apply_volume(&self) {
        let heard = self.is_played && !self.muted;
        self.heard.level.set(if heard { self.volume } else { 0.0 });
    }

    /// Enables or disables microphone capture, forwarding encoded 48 kHz mono Opus frames to
    /// `mic_tx` when enabled.
    pub fn set_mic_enabled(
        &mut self,
        enabled: bool,
        mic_tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
    ) {
        self.mic_enabled = enabled;
        (self.unheard, self.is_unheard) = (None, false);
        #[cfg(not(target_family = "wasm"))]
        {
            // The device is opened with the next turn ([`Self::tend`]).
            self.input.close();
            self.mic_tx = if enabled { mic_tx } else { None };
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = mic_tx;
        }
    }

    /// Why the sound that comes is not heard, once for each time that an output was to open and none
    /// did.
    pub fn take_silence(&mut self) -> Option<String> {
        if self.silence.is_some() && self.heard.ear.came() {
            self.silence.take()
        } else {
            None
        }
    }

    /// Why the microphone is not heard, once for each time that one was to open and none did.
    pub fn take_unheard(&mut self) -> Option<Unheard> {
        self.unheard.take()
    }

    /// Whether the device's user lets the program have the microphone, who is asked where that is
    /// not known.
    #[cfg(target_os = "android")]
    fn may_hear(&mut self, now: Instant) -> bool {
        let stand = self.may_hear.look(now);
        if stand == crate::permission::Stand::Refused {
            self.unheard = Some(Unheard::NotAllowed);
        }
        stand == crate::permission::Stand::Given
    }

    /// Follows the devices: puts those there are into `known`, whose picks are the user's, and
    /// keeps the ones in use open while `in_session`. Returns whether `known` changed.
    #[cfg(not(target_family = "wasm"))]
    pub fn tend(&mut self, in_session: bool, known: &mut AudioDevicesState, now: Instant) -> bool {
        self.devices.look(in_session);
        let changed = self.devices.take(known);
        if !in_session {
            self.output.close();
            self.input.close();
            (self.period, self.period_asked) = (LINUX_PERIOD, LINUX_PERIOD);
            #[cfg(target_os = "linux")]
            if !self.route.is_new() {
                self.route = Route::default();
            }
            return changed;
        }
        let hears = self.mic_tx.is_some() || self.room_mic.is_on();
        #[cfg(target_os = "ios")]
        self.session.fit(hears);
        let channels = self.heard.ear.channels().unwrap_or(self.channels);
        let packet = self.heard.ear.packet();
        if std::mem::replace(&mut self.channels, channels) != channels {
            self.output.close();
        }
        let asked = if cfg!(target_os = "linux") && packet > 0 {
            period_for(packet)
        } else {
            self.period_asked
        };
        #[cfg(target_os = "linux")]
        let asked = if self.route.is_open() && !self.heard.ear.is_picked() {
            asked.max(PIPEWIRE_PERIOD_MIN)
        } else {
            asked
        };
        if std::mem::replace(&mut self.period_asked, asked) != asked {
            self.period = asked;
            self.output.close();
        }
        let period = if self.output.is_dry() {
            (2 * self.period).min(LINUX_PERIOD_MAX)
        } else {
            self.period
        };
        let heard = self.heard.clone();
        // One that is picked and does not open is stood in for by the system's own.
        let output = &mut self.output;
        #[cfg(target_os = "linux")]
        let route = self.route.clone();
        let tried = output.tend(&known.outputs, &known.selected_output, now, move |id| {
            #[cfg(target_os = "linux")]
            if let Some(opened) = own_output_of(id, channels, period, &heard, &route) {
                return Ok(opened);
            }
            let opened = output_of(id, channels, period, &heard);
            if id.is_some() {
                opened.or_else(|_| output_of(None, channels, period, &heard))
            } else {
                opened
            }
        });
        if tried.is_some() {
            self.period = period;
        }
        match tried {
            Some(Ok(())) => (self.silence, self.is_silent) = (None, false),
            Some(Err(reason)) if !self.is_silent => {
                log::warn!(target: "audio", "no sound output is open: {reason}");
                (self.silence, self.is_silent) = (Some(reason), true);
            }
            _ => {}
        }
        #[cfg(target_os = "android")]
        if hears && !self.may_hear(now) {
            return changed;
        }
        if !hears {
            self.input.close();
            (self.unheard, self.is_unheard) = (None, false);
        } else {
            let picked = &known.selected_input;
            let mic = MicWays {
                session: self.mic_tx.clone(),
                room: self.room_mic.clone(),
            };
            let tried = self.input.tend(&known.inputs, picked, now, move |id| {
                let opened = input_of(id, mic.clone());
                if id.is_some() {
                    opened.or_else(|_| input_of(None, mic))
                } else {
                    opened
                }
            });
            match tried {
                Some(Ok(())) => (self.unheard, self.is_unheard) = (None, false),
                Some(Err(reason)) if !self.is_unheard => {
                    log::warn!(target: "audio", "no microphone is open: {reason}");
                    (self.unheard, self.is_unheard) = (Some(Unheard::NotOpened(reason)), true);
                }
                _ => {}
            }
        }
        changed
    }
}

/// The connection that devices are looked up by for `PipeWire`'s own interface, which is kept as
/// long as it answers: the library leaves one that no stream was made of behind.
#[cfg(target_os = "linux")]
static LOOKUP: parking_lot::Mutex<Option<cpal::Host>> = parking_lot::Mutex::new(None);

/// The output by `PipeWire`'s own interface, or none where the sound goes the usual way. The
/// device and its speakers are looked up as for that one, so that a pick means the same in both.
#[cfg(target_os = "linux")]
fn own_output_of(
    asked: Option<&str>,
    channels: usize,
    period: u32,
    heard: &Heard,
    route: &Route,
) -> Option<(Output, Alive)> {
    if !route.is_open() {
        return None;
    }
    let mut lookup = LOOKUP.lock();
    let kept = lookup.take();
    let kept = kept.filter(|host| host.default_output_device().is_some());
    let host = kept.unwrap_or_else(cpal::default_host);
    if host.id() != cpal::HostId::PulseAudio || !pipewire::is_the_server() {
        route.leave("the sound server is another");
        return None;
    }
    let host = lookup.insert(host);
    let picked = asked.and_then(|id| find_device(host, id));
    let device = picked.clone().or_else(|| host.default_output_device())?;
    let count = output_config(host, &device, channels).ok()?.channels();
    let target = picked.and_then(|device| Some(device.id().ok()?.id().to_owned()));
    drop(lookup);
    let alive = Alive::by(route.clone());
    let (turns, ends) = (alive.clone(), alive.clone());
    let mut render = Render::new(heard.clone(), OPUS_SAMPLE_RATE, count.into(), Order::Wave);
    let play = move |out: &mut [f32]| {
        turns.turn();
        render.play(out);
        for sample in out {
            *sample = sample.clamp(-1.0, 1.0);
        }
    };
    let lost = move |why: &'static str| ends.leave(why);
    match pipewire::play(target.as_deref(), count.into(), period, play, lost) {
        Ok(playing) => {
            route.take();
            log::info!(
                target: "audio",
                "{channels} channels play on {device} ({OPUS_SAMPLE_RATE} Hz, {count} speakers)"
            );
            Some((Box::new(playing), alive))
        }
        Err(why) => {
            route.leave(&why);
            None
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn output_of(asked: Option<&str>, channels: usize, period: u32, heard: &Heard) -> Opened<Output> {
    let host = cpal::default_host();
    let candidates = output_candidates(&host, asked);
    let mut last_err = None;
    for device in candidates {
        match open_output_device(&host, device, channels, period, heard) {
            Ok((stream, alive)) => return Ok((Box::new(stream), alive)),
            Err(err) => {
                log::debug!(target: "audio", "audio output candidate failed: {err}");
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "the system has no device for it".to_owned()))
}

#[cfg(not(target_family = "wasm"))]
fn open_output_device(
    host: &cpal::Host,
    device: Device,
    channels: usize,
    period: u32,
    heard: &Heard,
) -> Result<(Stream, Alive), String> {
    let config =
        output_config(host, &device, channels).map_err(|err| format!("{device}: {err}"))?;
    let format = config.sample_format();
    let (rate, count) = (config.sample_rate(), config.channels());
    let alive = Alive::of_depth(cfg!(target_os = "linux") && period < LINUX_PERIOD_MAX);
    let order = order_of(host);
    let build = |buffer_size: BufferSize| {
        let config = StreamConfig {
            buffer_size,
            ..config.into()
        };
        let render = Render::new(heard.clone(), rate, count.into(), order);
        let failed = alive.listener("sound output");
        match format {
            SampleFormat::F32 => {
                output_stream::<f32>(&device, config, render, alive.clone(), failed)
            }
            SampleFormat::I16 => {
                output_stream::<i16>(&device, config, render, alive.clone(), failed)
            }
            SampleFormat::I32 => {
                output_stream::<i32>(&device, config, render, alive.clone(), failed)
            }
            SampleFormat::I24 => {
                output_stream::<cpal::I24>(&device, config, render, alive.clone(), failed)
            }
            SampleFormat::U16 => {
                output_stream::<u16>(&device, config, render, alive.clone(), failed)
            }
            SampleFormat::U8 => output_stream::<u8>(&device, config, render, alive.clone(), failed),
            _ => Err(cpal::Error::new(ErrorKind::UnsupportedConfig)),
        }
    };
    let stream = if cfg!(target_os = "linux") {
        build(BufferSize::Fixed(period)).or_else(|_| build(BufferSize::Default))
    } else {
        build(BufferSize::Default)
    };
    let stream = stream.map_err(|err| format!("{device} ({format}): {err}"))?;
    log::info!(
        target: "audio",
        "{channels} channels play on {device} ({rate} Hz, {count} speakers, {format})"
    );
    Ok((stream, alive))
}

#[cfg(not(target_family = "wasm"))]
fn output_stream<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    mut render: Render,
    alive: Alive,
    failed: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, cpal::Error> {
    let mut sound = Vec::new();
    let play = move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
        alive.turn();
        sound.resize(out.len(), 0.0);
        render.play(&mut sound);
        for (to, from) in out.iter_mut().zip(&sound) {
            *to = T::from_sample(from.clamp(-1.0, 1.0));
        }
    };
    let stream = device.build_output_stream(config, play, failed, None)?;
    stream.play()?;
    Ok(stream)
}

/// The configuration a sound of `channels` is best heard with: at its own rate, and with the
/// speakers the device has for it.
#[cfg(not(target_family = "wasm"))]
fn output_config(
    host: &cpal::Host,
    device: &Device,
    channels: usize,
) -> Result<SupportedStreamConfig, cpal::Error> {
    let own = device.default_output_config()?;
    let count = if channels <= 2 {
        2
    } else if own.channels() > 2 {
        own.channels()
    } else if is_mixed(host, device) {
        u16::try_from(channels).unwrap_or(2)
    } else {
        2
    };
    let mut fitting: Vec<_> = device
        .supported_output_configs()?
        .filter(|range| range.channels() == count && range.contains_rate(OPUS_SAMPLE_RATE))
        .collect();
    fitting.sort_by_key(|range| match range.sample_format() {
        SampleFormat::F32 => 0,
        SampleFormat::I32 => 1,
        SampleFormat::I24 => 2,
        SampleFormat::I16 => 3,
        _ => 4,
    });
    let best = fitting.into_iter().next();
    Ok(best.map_or(own, |range| range.with_sample_rate(OPUS_SAMPLE_RATE)))
}

/// Whose order the channels of a host's devices have.
#[cfg(not(target_family = "wasm"))]
fn order_of(host: &cpal::Host) -> Order {
    #[cfg(target_os = "linux")]
    if host.id() == cpal::HostId::Alsa {
        return Order::Alsa;
    }
    let _ = host;
    Order::Wave
}

/// Whether a sound server is behind a device of Linux's own interface: it takes any channels and
/// lays them on the speakers there are, where the interface says two. The list of devices has it
/// by name, for the system's own device too.
#[cfg(not(target_family = "wasm"))]
fn is_mixed(host: &cpal::Host, device: &Device) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let listed = device.id().ok().and_then(|id| host.device_by_id(&id));
    let name = listed.map_or_else(String::new, |device| device.to_string());
    let name = name.to_ascii_lowercase();
    name.contains("pulse") || name.contains("pipewire")
}

#[cfg(not(target_family = "wasm"))]
fn input_of(asked: Option<&str>, mic: MicWays) -> Result<(Stream, Alive), String> {
    let host = cpal::default_host();
    let candidates = input_candidates(&host, asked);
    let mut last_err = None;
    for device in candidates {
        match open_input_device(device, mic.clone()) {
            Ok(opened) => return Ok(opened),
            Err(err) => {
                log::debug!(target: "audio", "microphone candidate failed: {err}");
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "the system has none".to_owned()))
}

#[cfg(not(target_family = "wasm"))]
fn open_input_device(device: Device, mic: MicWays) -> Result<(Stream, Alive), String> {
    let named = |err: &dyn std::fmt::Display| format!("{device}: {err}");
    let config = device.default_input_config().map_err(|err| named(&err))?;
    let (format, rate) = (config.sample_format(), config.sample_rate());
    let channels = usize::from(config.channels()).max(1);
    let alive = Alive::default();
    let build = |buffer_size: BufferSize| {
        let config = StreamConfig {
            buffer_size,
            ..config.into()
        };
        let encoder = OpusMicEncoder::new_48k_mono(OPUS_DEFAULT_MIC_BITRATE);
        let voice = Voice {
            channels,
            encoder: encoder.map_err(|err| err.to_string())?,
            turn: Resampler::new(1, rate, OPUS_SAMPLE_RATE),
            heard: Vec::new(),
            frame: vec![0.0; OPUS_FRAME_SAMPLES_20MS],
            mic: mic.clone(),
        };
        let (device, alive) = (&device, alive.clone());
        let failed = alive.listener("microphone");
        let stream = match format {
            SampleFormat::F32 => input_stream::<f32>(device, config, voice, alive, failed),
            SampleFormat::I16 => input_stream::<i16>(device, config, voice, alive, failed),
            SampleFormat::I32 => input_stream::<i32>(device, config, voice, alive, failed),
            SampleFormat::I24 => input_stream::<cpal::I24>(device, config, voice, alive, failed),
            SampleFormat::U16 => input_stream::<u16>(device, config, voice, alive, failed),
            SampleFormat::U8 => input_stream::<u8>(device, config, voice, alive, failed),
            _ => Err(cpal::Error::new(ErrorKind::UnsupportedConfig)),
        };
        stream.map_err(|err| err.to_string())
    };
    // PulseAudio hands over up to two seconds at a time where nothing is asked of it. What is held for
    // the program is twice as much as is asked for, or as much, and what PipeWire brings at a time has
    // to fit: that is 1024 samples at 48 kHz in a virtual machine, and with 10 ms some are lost each time.
    let stream = if cfg!(target_os = "linux") {
        build(BufferSize::Fixed(rate / 50)).or_else(|_| build(BufferSize::Default))
    } else {
        build(BufferSize::Default)
    };
    let stream = stream.map_err(|err| format!("{device} ({format}): {err}"))?;
    log::info!(target: "audio", "the microphone is {device}");
    Ok((stream, alive))
}

/// Returns the ordered list of playback devices to try for `preferred_id`.
///
/// On Linux desktops running PipeWire or PulseAudio without an ALSA `default` alias
/// (`99-pipewire-default.conf` / `99-pulseaudio-default.conf`), ALSA's `default` PCM opens raw
/// hardware `dmix` and fails with `unable to open slave` while the sound server holds the card.
/// Preferring ALSA's `pipewire` and `pulse` PCMs ahead of `default` routes playback through the
/// active desktop sound server while still falling back to `default` on ALSA-only hosts.
#[cfg(not(target_family = "wasm"))]
fn output_candidates(host: &cpal::Host, preferred_id: Option<&str>) -> Vec<Device> {
    if let Some(id) = preferred_id
        && let Some(dev) = find_device(host, id)
    {
        return vec![dev];
    }
    let mut out = Vec::new();
    #[cfg(target_os = "linux")]
    if host.id() == cpal::HostId::Alsa {
        for pcm in ["pipewire", "pulse"] {
            if let Some(dev) = host.device_by_id(&cpal::DeviceId::new(host.id(), pcm)) {
                out.push(dev);
            }
        }
    }
    if let Some(dev) = host.default_output_device() {
        out.push(dev);
    }
    out
}

/// Returns the ordered list of microphone devices to try for `preferred_id`, preferring Linux
/// `pipewire` / `pulse` ALSA PCMs ahead of `default` for the same reason as [`output_candidates`].
#[cfg(not(target_family = "wasm"))]
fn input_candidates(host: &cpal::Host, preferred_id: Option<&str>) -> Vec<Device> {
    if let Some(id) = preferred_id
        && let Some(dev) = find_device(host, id)
    {
        return vec![dev];
    }
    let mut out = Vec::new();
    #[cfg(target_os = "linux")]
    if host.id() == cpal::HostId::Alsa {
        for pcm in ["pipewire", "pulse"] {
            if let Some(dev) = host.device_by_id(&cpal::DeviceId::new(host.id(), pcm)) {
                out.push(dev);
            }
        }
    }
    if let Some(dev) = host.default_input_device() {
        out.push(dev);
    }
    out
}

#[cfg(not(target_family = "wasm"))]
fn input_stream<T>(
    device: &Device,
    config: StreamConfig,
    mut voice: Voice,
    alive: Alive,
    failed: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let hear = move |sound: &[T], _: &cpal::InputCallbackInfo| {
        alive.turn();
        voice.hear(sound.iter().map(|sample| f32::from_sample(*sample)));
    };
    let stream = device.build_input_stream(config, hear, failed, None)?;
    stream.play()?;
    Ok(stream)
}

/// What the microphone hears, on its way to the server: one channel, coded in packets of 20 ms.
struct Voice {
    channels: usize,
    encoder: OpusMicEncoder,
    turn: Resampler,
    heard: Vec<f32>,
    frame: Vec<f32>,
    mic: MicWays,
}

impl Voice {
    fn hear(&mut self, sound: impl Iterator<Item = f32>) {
        let share = 1.0 / self.channels as f32;
        let mut sound = sound.peekable();
        while sound.peek().is_some() {
            self.heard
                .push(sound.by_ref().take(self.channels).sum::<f32>() * share);
        }
        loop {
            let needed = self.turn.needs(self.frame.len());
            if self.heard.len() < needed {
                return;
            }
            self.turn.give(&self.heard[..needed], &mut self.frame);
            self.heard.drain(..needed);
            if let Ok(packet) = self.encoder.encode_f32_to_bytes(&self.frame) {
                self.mic.room.hear(&self.frame, &packet);
                if let Some(session) = &self.mic.session {
                    // One that finds no room is late already.
                    let _ = session.try_send(packet);
                }
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn find_device(host: &cpal::Host, id: &str) -> Option<Device> {
    let known = id.parse::<cpal::DeviceId>().ok();
    known
        .and_then(|id| host.device_by_id(&id))
        .or_else(|| host.devices().ok()?.find(|device| device.to_string() == id))
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use selkies_client_core::AudioPacket;
    use selkies_client_core::audio::voices::Said;

    use super::*;

    fn tone(rate: u32, hertz: f32, from: usize, frames: usize) -> Vec<f32> {
        let at = |i: usize| (TAU * hertz * (from + i) as f32 / rate as f32).sin() * 0.5;
        (0..frames).map(at).collect()
    }

    #[test]
    fn a_session_plays_on_the_devices_terms() {
        let ear = Ear::default();
        let mut engine = AudioEngine::new(ear.clone(), Voices::default(), RoomMic::default());
        let samples: Vec<u8> = [0.5f32, -0.25]
            .repeat(960)
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let settings = serde_json::json!({"audio_channels": {"value": 2}});
        ear.told(settings.as_object().expect("an object"));
        let packet = AudioPacket {
            quiet: false,
            timestamp: None,
            pcm: true,
            data: samples.into(),
        };
        let play = |engine: &AudioEngine, channels: usize| {
            ear.hear(&packet);
            ear.hear(&packet);
            let mut render = Render::new(engine.heard.clone(), 48_000, channels, Order::Wave);
            let mut out = vec![9.0; 480 * channels];
            render.play(&mut out);
            out[out.len() - channels..].to_vec()
        };
        assert_eq!(play(&engine, 2), [0.5, -0.25]);
        assert_eq!(play(&engine, 1), [0.125]);
        engine.set_playback_enabled(false);
        assert_eq!(play(&engine, 2), [0.0, 0.0]);
        // One that plays gets quieter without a step.
        engine.set_playback_enabled(true);
        let mut render = Render::new(engine.heard.clone(), 48_000, 1, Order::Wave);
        engine.set_volume(0.0);
        ear.hear(&packet);
        ear.hear(&packet);
        let mut out = vec![0.0; 480];
        render.play(&mut out);
        let steps = out.windows(2).map(|pair| (pair[1] - pair[0]).abs());
        assert!(steps.fold(0.0, f32::max) < 0.01 && out[..90].iter().any(|s| *s != 0.0));
        assert_eq!(out[479], 0.0);
        ear.reset();
        let mut out = vec![9.0; 16];
        Render::new(engine.heard.clone(), 44_100, 2, Order::Wave).play(&mut out);
        assert_eq!(out, [0.0; 16], "without a session");
    }

    #[test]
    fn the_people_of_a_room_are_heard_while_the_session_is_muted() {
        let voices = Voices::default();
        let mut engine = AudioEngine::new(Ear::default(), voices.clone(), RoomMic::default());
        engine.set_muted(true);
        voices.keep(std::collections::BTreeSet::from([7]));
        let mut coder = OpusMicEncoder::new_48k_mono(64_000).expect("an encoder");
        let sound = tone(48_000, 440.0, 0, 960 * 5);
        for part in sound.chunks(960) {
            let packet = coder.encode_f32_to_bytes(part).expect("a packet");
            voices.hear(7, Said::Opus(&packet), Instant::now());
        }
        for (rate, channels) in [(48_000, 2), (44_100, 6)] {
            let mut render = Render::new(engine.heard.clone(), rate, channels, Order::Wave);
            let mut out = vec![0.0; 960 * channels];
            render.play(&mut out);
            let loudest = |channel: usize| {
                let samples = out.iter().skip(channel).step_by(channels);
                samples.fold(0.0f32, |most, sample| most.max(sample.abs()))
            };
            assert!(loudest(0) > 0.2 && loudest(0) == loudest(1), "{rate}");
            assert!((2..channels).all(|c| c == 2 || loudest(c) == 0.0), "{rate}");
        }
    }

    #[test]
    fn a_device_takes_no_more_at_a_time_than_short_packets_bring() {
        assert_eq!([120, 240, 480, 960].map(period_for), [120, 240, 480, 480]);
        assert_eq!(period_for(60), 120);
    }

    #[test]
    fn a_missing_output_is_told_once_and_only_where_there_is_sound() {
        let ear = Ear::default();
        let mut engine = AudioEngine::new(ear.clone(), Voices::default(), RoomMic::default());
        engine.silence = Some("no device".to_owned());
        assert_eq!(engine.take_silence(), None);
        ear.told(
            serde_json::json!({"audio_channels": 2})
                .as_object()
                .expect("one"),
        );
        ear.hear(&AudioPacket {
            quiet: false,
            timestamp: None,
            pcm: true,
            data: vec![0; 8].into(),
        });
        assert_eq!(engine.take_silence().as_deref(), Some("no device"));
        assert_eq!(engine.take_silence(), None);
    }

    #[test]
    fn the_microphone_is_sent_in_whole_packets_whatever_it_gives() {
        let (mic, mut sent) = tokio::sync::mpsc::channel(100);
        let room = RoomMic::default();
        let mut voice = Voice {
            channels: 2,
            encoder: OpusMicEncoder::new_48k_mono(OPUS_DEFAULT_MIC_BITRATE).expect("an encoder"),
            turn: Resampler::new(1, 44_100, OPUS_SAMPLE_RATE),
            heard: Vec::new(),
            frame: vec![0.0; OPUS_FRAME_SAMPLES_20MS],
            mic: MicWays {
                session: Some(mic),
                room: room.clone(),
            },
        };
        let (tells, told) = std::sync::mpsc::channel();
        for turn in 0..100 {
            if turn == 50 {
                let tells = tells.clone();
                room.turn(Some(Box::new(move |sound, packet| {
                    let _ = tells.send((sound.len(), packet.len()));
                })));
            }
            let sound = tone(44_100, 300.0, turn * 441, 441);
            voice.hear(sound.into_iter().flat_map(|sample| [sample, sample]));
        }
        let mut count = 0;
        while sent.try_recv().is_ok() {
            count += 1;
        }
        assert!((49..=50).contains(&count), "a second is {count} packets");
        let heard: Vec<(usize, usize)> = told.try_iter().collect();
        assert!((24..=26).contains(&heard.len()), "{heard:?}");
        assert!(
            heard
                .iter()
                .all(|(samples, bytes)| *samples == 960 && *bytes > 0)
        );
        room.turn(None);
        assert!(!room.is_on());
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    #[ignore = "requires a live host audio server with a microphone"]
    fn the_microphone_comes_whole_and_as_it_is_heard() {
        use std::time::Duration;

        let (mic, mut sent) = tokio::sync::mpsc::channel(1_000);
        let mic = MicWays {
            session: Some(mic),
            room: RoomMic::default(),
        };
        let (_stream, _alive) = input_of(None, mic).expect("a microphone");
        let _ = sent.blocking_recv().expect("sound");
        std::thread::sleep(Duration::from_secs(1));
        while sent.try_recv().is_ok() {}
        let (begun, mut last, mut longest) = (Instant::now(), Instant::now(), Duration::ZERO);
        let mut count = 0;
        while begun.elapsed() < Duration::from_secs(10) {
            while sent.try_recv().is_ok() {
                (last, count) = (Instant::now(), count + 1);
            }
            longest = longest.max(last.elapsed());
            std::thread::sleep(Duration::from_millis(1));
        }
        eprintln!("{count} packets of 500, the longest wait {longest:?}");
        assert!((490..=510).contains(&count), "{count} packets");
        assert!(longest < Duration::from_millis(200), "{longest:?}");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    #[ignore = "requires a live host audio server"]
    fn opens_default_sound_server_output() {
        let host = cpal::default_host();
        let outputs: Vec<String> = host
            .output_devices()
            .map(|iter| iter.map(|d| d.to_string()).collect())
            .unwrap_or_default();
        let inputs: Vec<String> = host
            .input_devices()
            .map(|iter| iter.map(|d| d.to_string()).collect())
            .unwrap_or_default();
        eprintln!(
            "host={:?} outputs({})={outputs:?} inputs({})={inputs:?}",
            host.id(),
            outputs.len(),
            inputs.len()
        );
        let heard = AudioEngine::new(Ear::default(), Voices::default(), RoomMic::default()).heard;
        let (_stream, alive) = output_of(None, 2, LINUX_PERIOD_MAX, &heard)
            .expect("default audio output should open on PipeWire/PulseAudio/ALSA");
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(
            alive.turns() > 0,
            "audio callback should be actively running"
        );
    }

    /// Runs `pactl`, whose streams are those of this test alone where the server is its own.
    #[cfg(target_os = "linux")]
    fn pactl(words: &[&str]) -> String {
        let ran = std::process::Command::new("pactl").args(words).output();
        String::from_utf8(ran.expect("pactl runs").stdout).expect("text")
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a live host audio server that plays nothing else, and pactl"]
    fn a_pick_is_the_same_device_whichever_way_the_sound_goes() {
        use std::time::Duration;

        let names = ["selkies-pick-a", "selkies-pick-b"];
        let modules = names.map(|name| {
            let sink = format!("sink_name={name}");
            pactl(&["load-module", "module-null-sink", &sink])
        });
        let played_on = || -> Vec<String> {
            let sinks = pactl(&["list", "short", "sinks"]);
            let of = |index: &str| {
                let mut lines = sinks.lines().map(|line| line.split('\t'));
                lines.find_map(|mut line| (line.next() == Some(index)).then(|| line.next()))
            };
            pactl(&["list", "short", "sink-inputs"])
                .lines()
                .filter_map(|line| of(line.split('\t').nth(1)?)?.map(str::to_owned))
                .collect()
        };
        let left = |what: &str| std::fs::read_dir(what).expect("its own").count();
        for goes_the_usual_way in [false, true] {
            let mut engine =
                AudioEngine::new(Ear::default(), Voices::default(), RoomMic::default());
            let mut known = AudioDevicesState::default();
            if goes_the_usual_way {
                engine.route.leave("the test says so");
            }
            let mut last = None;
            let mut begun = None;
            for turn in 0..24 {
                let name = names[turn % 2];
                known.selected_output = format!("pulseaudio:{name}");
                let from = Instant::now();
                loop {
                    engine.tend(true, &mut known, Instant::now());
                    if played_on() == [name] {
                        break;
                    }
                    let waited = from.elapsed() < Duration::from_secs(10);
                    assert!(waited, "{name} is picked and it plays on {:?}", played_on());
                    std::thread::sleep(Duration::from_millis(2));
                }
                last = Some(from.elapsed());
                if turn == 3 {
                    begun = Some((left("/proc/self/task"), left("/proc/self/fd")));
                }
            }
            std::thread::sleep(Duration::from_millis(500));
            let now = (left("/proc/self/task"), left("/proc/self/fd"));
            let (threads, files) = begun.expect("it was counted");
            let is_kept = now.0 <= threads + 4 && now.1 <= files + 8;
            assert!(is_kept, "{begun:?} threads and files became {now:?}");
            eprintln!(
                "the usual way: {goes_the_usual_way}, open: {}, a change took {last:?}; \
                 threads and files {begun:?}, then {now:?}",
                engine.route.is_open()
            );
        }
        for module in modules {
            pactl(&["unload-module", module.trim()]);
        }
    }
}
