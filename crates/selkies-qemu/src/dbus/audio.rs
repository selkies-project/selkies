// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! QEMU D-Bus PCM playback and capture, with bounded latency-sensitive handoff.
//!
//! `AudioOutListener.Write` only aligns, applies guest mute/volume, and queues PCM; a dedicated
//! output thread owns the sink and restarts `pacat` on transient PulseAudio disruptions so
//! backpressure or server restarts cannot stall QEMU or permanently silence playback. Every
//! stream of the guest has a queue and a thread of its own, and the sound server mixes them.
//! `AudioInListener.Read` never waits: an underrun returns an empty byte array immediately, as
//! QEMU's synchronous audio timer requires.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

use crate::config::{AudioMode, Config};
use crate::seldom::Seldom;

/// Default PCM format before QEMU sends `Init`: 48 kHz signed 16-bit stereo, little-endian.
pub const DEFAULT_PCM_FORMAT: PcmFormat = PcmFormat {
    rate: 48_000,
    channels: 2,
    bits: 16,
    signed: true,
    float: false,
    big_endian: false,
    frame_bytes: 4,
};
/// Maximum queued microphone bytes, 500 ms at the default format.
pub const MICROPHONE_CAPACITY: usize = 96_000;
/// Streams the guest may have open each way, far above what its sound devices have.
const STREAMS: usize = 16;
const OUTPUT_CHUNKS: usize = 8;
const OUTPUT_BYTES: usize = 256 * 1024;
const MAX_READ_BYTES: usize = 65_536;
const PULSE_RETRY_BACKOFF: Duration = Duration::from_millis(500);
/// The guest's streams, in the log.
static SAID: Seldom = Seldom::new();

/// A validated PCM stream layout from `AudioOutListener.Init` or `AudioInListener.Init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u8,
    pub bits: u8,
    pub signed: bool,
    pub float: bool,
    pub big_endian: bool,
    pub frame_bytes: u32,
}

impl Default for PcmFormat {
    fn default() -> Self {
        DEFAULT_PCM_FORMAT
    }
}

impl PcmFormat {
    /// Validates and converts QEMU's stream description.
    pub fn new(
        bits: u8,
        signed: bool,
        float: bool,
        rate: u32,
        channels: u8,
        frame_bytes: u32,
        big_endian: bool,
    ) -> Option<Self> {
        if !(8_000..=192_000).contains(&rate) || !(1..=8).contains(&channels) {
            return None;
        }
        let bytes_per_sample = u32::from(bits).checked_div(8)?;
        let expected = bytes_per_sample.checked_mul(u32::from(channels))?;
        let frame_bytes = if frame_bytes == 0 {
            expected
        } else {
            frame_bytes
        };
        if frame_bytes != expected || !(1..=64).contains(&frame_bytes) {
            return None;
        }
        match (bits, signed, float) {
            (8, false, false)
            | (16, true, false)
            | (24, true, false)
            | (32, true, false)
            | (32, _, true) => {}
            _ => return None,
        }
        Some(Self {
            rate,
            channels,
            bits,
            signed,
            float,
            big_endian,
            frame_bytes,
        })
    }

    /// Whole frames of silence, at most `bytes` long.
    fn silence(self, bytes: usize) -> Vec<u8> {
        let frame = usize::try_from(self.frame_bytes).unwrap_or(1).max(1);
        let level = if self.bits == 8 { 0x80 } else { 0 };
        vec![level; bytes / frame * frame]
    }

    /// The sample format name understood by PulseAudio utilities.
    pub fn pulse_name(self) -> &'static str {
        match (self.bits, self.signed, self.float, self.big_endian) {
            (8, false, false, _) => "u8",
            (16, true, false, false) => "s16le",
            (16, true, false, true) => "s16be",
            (24, true, false, false) => "s24le",
            (24, true, false, true) => "s24be",
            (32, true, false, false) => "s32le",
            (32, true, false, true) => "s32be",
            (32, _, true, false) => "float32le",
            (32, _, true, true) => "float32be",
            _ => "s16le",
        }
    }
}

/// One frame-aligned playback chunk and its negotiated format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChunk {
    pub format: PcmFormat,
    pub data: Vec<u8>,
}

#[derive(Debug, Default)]
struct OutputState {
    chunks: VecDeque<AudioChunk>,
    total_bytes: usize,
    format: PcmFormat,
    closed: bool,
    dropped: u64,
}

impl OutputState {
    fn clear(&mut self) {
        self.chunks.clear();
        self.total_bytes = 0;
    }

    fn pop(&mut self) -> Option<AudioChunk> {
        let chunk = self.chunks.pop_front()?;
        self.total_bytes = self.total_bytes.saturating_sub(chunk.data.len());
        Some(chunk)
    }

    fn drop_oldest(&mut self) {
        if self.pop().is_some() {
            self.dropped = self.dropped.saturating_add(1);
        }
    }
}

#[derive(Debug, Default)]
struct OutputShared {
    state: Mutex<OutputState>,
    ready: Condvar,
}

/// The non-blocking playback queue of one stream, shared with its output thread.
#[derive(Debug, Clone, Default)]
struct PcmQueue {
    shared: Arc<OutputShared>,
}

impl PcmQueue {
    /// Creates an empty queue with the default negotiated format.
    fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, OutputState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn set_format(&self, format: PcmFormat) {
        let mut state = self.lock();
        if state.format != format {
            state.clear();
            state.format = format;
        }
    }

    fn push(&self, mut data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let format = state.format;
        let frame_bytes = usize::try_from(format.frame_bytes).unwrap_or(1).max(1);
        let maximum_chunk = OUTPUT_BYTES / frame_bytes * frame_bytes;
        let data = if data.len() > maximum_chunk {
            data.split_off(data.len() - maximum_chunk)
        } else {
            data
        };
        while !state.chunks.is_empty()
            && (state.chunks.len() >= OUTPUT_CHUNKS
                || state.total_bytes.saturating_add(data.len()) > OUTPUT_BYTES)
        {
            state.drop_oldest();
        }
        state.total_bytes = state.total_bytes.saturating_add(data.len());
        state.chunks.push_back(AudioChunk { format, data });
        drop(state);
        self.shared.ready.notify_one();
    }

    fn clear(&self) {
        self.lock().clear();
    }

    /// Closes the queue and wakes the output thread.
    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.clear();
        drop(state);
        self.shared.ready.notify_all();
    }

    /// Takes the next queued chunk without waiting.
    fn try_pop(&self) -> Option<AudioChunk> {
        self.lock().pop()
    }

    /// Number of chunks shed to keep playback current.
    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.lock().dropped
    }

    fn pop_blocking(&self) -> Option<AudioChunk> {
        let mut state = self.lock();
        loop {
            if let Some(chunk) = state.pop() {
                return Some(chunk);
            }
            if state.closed {
                return None;
            }
            state = self
                .shared
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Converts arbitrary QEMU writes into whole PCM frames without copying aligned steady-state data.
#[derive(Debug)]
struct FrameAligner {
    frame_bytes: usize,
    remainder: Vec<u8>,
}

impl Default for FrameAligner {
    fn default() -> Self {
        Self {
            frame_bytes: 4,
            remainder: Vec::new(),
        }
    }
}

impl FrameAligner {
    fn set_frame_bytes(&mut self, frame_bytes: u32) {
        let frame_bytes = usize::try_from(frame_bytes).unwrap_or(1).max(1);
        if self.frame_bytes != frame_bytes {
            self.frame_bytes = frame_bytes;
            self.remainder.clear();
        }
    }

    fn push(&mut self, mut data: Vec<u8>) -> Option<Vec<u8>> {
        if !self.remainder.is_empty() {
            let mut joined = Vec::with_capacity(self.remainder.len() + data.len());
            joined.extend_from_slice(&self.remainder);
            joined.extend_from_slice(&data);
            self.remainder.clear();
            data = joined;
        }
        let whole = data.len() / self.frame_bytes * self.frame_bytes;
        self.remainder.extend_from_slice(&data[whole..]);
        data.truncate(whole);
        (!data.is_empty()).then_some(data)
    }

    fn clear(&mut self) {
        self.remainder.clear();
    }
}

/// One stream of the guest: what it asked for, and the queue of its player.
struct OutStream {
    format: PcmFormat,
    aligner: FrameAligner,
    enabled: bool,
    muted: bool,
    volume: Vec<u8>,
    queue: PcmQueue,
    player: Option<AudioOutputThread>,
}

#[derive(Default)]
struct OutStreams {
    open: HashMap<u64, OutStream>,
    closed: bool,
}

/// The guest's playback streams by QEMU's id for them, shared with [`AudioOutListener`].
#[derive(Clone, Default)]
pub struct AudioOut {
    streams: Arc<Mutex<OutStreams>>,
    config: Option<Arc<Config>>,
}

impl AudioOut {
    /// Streams that nothing plays: their sound waits for [`Self::try_pop`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Streams played through the output `config` selects.
    pub fn playing(config: &Config) -> Self {
        Self {
            config: Some(Arc::new(config.clone())),
            ..Self::default()
        }
    }

    fn lock(&self) -> MutexGuard<'_, OutStreams> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Opens stream `id`, or gives an open one its new format.
    fn open(&self, id: u64, format: PcmFormat) -> Result<(), String> {
        let mut streams = self.lock();
        if streams.closed {
            return Err("the session ended".to_owned());
        }
        if !streams.open.contains_key(&id) {
            if streams.open.len() >= STREAMS {
                return Err(format!("{STREAMS} streams are open"));
            }
            let queue = PcmQueue::new();
            let player = match self.config.as_deref() {
                Some(config) => Some(AudioOutputThread::start(config, queue.clone())?),
                None => None,
            };
            let stream = OutStream {
                format,
                aligner: FrameAligner::default(),
                enabled: true,
                muted: false,
                volume: Vec::new(),
                queue,
                player,
            };
            streams.open.insert(id, stream);
        }
        if let Some(stream) = streams.open.get_mut(&id) {
            stream.format = format;
            stream.aligner.clear();
            stream.aligner.set_frame_bytes(format.frame_bytes);
            stream.enabled = true;
            stream.muted = false;
            stream.volume.clear();
            stream.queue.set_format(format);
        }
        Ok(())
    }

    fn close_stream(&self, id: u64) {
        let stream = self.lock().open.remove(&id);
        // Ending a player waits for the sound server, and QEMU's calls do not.
        if let Some(player) = stream.and_then(|stream| stream.player) {
            thread::spawn(move || drop(player));
        }
    }

    /// Ends every stream and its player; none opens after it.
    pub fn close(&self) {
        let mut streams = self.lock();
        streams.closed = true;
        let open = std::mem::take(&mut streams.open);
        drop(streams);
        for stream in open.values() {
            stream.queue.close();
        }
        let ends: Vec<_> = open
            .into_values()
            .filter_map(|stream| stream.player)
            .map(|player| thread::spawn(move || drop(player)))
            .collect();
        for end in ends {
            let _ = end.join();
        }
    }

    /// Takes a chunk queued by any stream without waiting.
    pub fn try_pop(&self) -> Option<AudioChunk> {
        let streams = self.lock();
        streams
            .open
            .values()
            .find_map(|stream| stream.queue.try_pop())
    }
}

/// The client-side `org.qemu.Display1.AudioOutListener` service.
pub struct AudioOutListener {
    output: AudioOut,
}

impl AudioOutListener {
    /// Creates a listener delivering PCM to `output`.
    pub fn new(output: AudioOut) -> Self {
        Self { output }
    }
}

#[zbus::interface(name = "org.qemu.Display1.AudioOutListener", spawn = false)]
impl AudioOutListener {
    #[expect(
        clippy::too_many_arguments,
        reason = "QEMU's AudioOutListener.Init signature is fixed"
    )]
    fn init(
        &self,
        id: u64,
        bits: u8,
        is_signed: bool,
        is_float: bool,
        freq: u32,
        nchannels: u8,
        bytes_per_frame: u32,
        _bytes_per_second: u32,
        be: bool,
    ) -> zbus::fdo::Result<()> {
        let format = PcmFormat::new(
            bits,
            is_signed,
            is_float,
            freq,
            nchannels,
            bytes_per_frame,
            be,
        )
        .ok_or_else(|| zbus::fdo::Error::InvalidArgs("unsupported PCM format".to_owned()))?;
        self.output.open(id, format).map_err(|error| {
            if SAID.may() {
                warn!(target: "audio", "QEMU playback stream {id} is not played: {error}");
            }
            zbus::fdo::Error::Failed(error)
        })?;
        if SAID.may() {
            info!(
                target: "audio",
                "QEMU playback stream {id} active: {} Hz, {} ch, {}",
                format.rate,
                format.channels,
                format.pulse_name()
            );
        }
        Ok(())
    }

    fn fini(&self, id: u64) {
        self.output.close_stream(id);
    }

    fn set_enabled(&self, id: u64, enabled: bool) {
        if let Some(stream) = self.output.lock().open.get_mut(&id) {
            stream.enabled = enabled;
            if !enabled {
                stream.queue.clear();
            }
        }
    }

    fn set_volume(&self, id: u64, mute: bool, volume: Vec<u8>) {
        if let Some(stream) = self.output.lock().open.get_mut(&id) {
            stream.muted = mute;
            stream.volume = volume;
            if mute {
                stream.queue.clear();
            }
        }
    }

    fn write(&self, id: u64, data: Vec<u8>) {
        let mut streams = self.output.lock();
        let Some(stream) = streams
            .open
            .get_mut(&id)
            .filter(|stream| stream.enabled && !stream.muted)
        else {
            return;
        };
        let Some(mut aligned) = stream.aligner.push(data) else {
            return;
        };
        if stream.volume.iter().any(|&v| v != u8::MAX) {
            apply_volume(stream.format, &stream.volume, &mut aligned);
        }
        stream.queue.push(aligned);
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        Vec::new()
    }
}

fn apply_volume(format: PcmFormat, volume: &[u8], pcm: &mut [u8]) {
    let channels = usize::from(format.channels).max(1);
    let gain = |ch: usize| -> u8 {
        volume
            .get(ch)
            .or_else(|| volume.first())
            .copied()
            .unwrap_or(u8::MAX)
    };
    match (format.bits, format.signed, format.float, format.big_endian) {
        (8, false, false, _) => {
            for (index, sample) in pcm.iter_mut().enumerate() {
                let g = i32::from(gain(index % channels));
                let centered = i32::from(*sample) - 128;
                let scaled = 128 + (centered * g) / 255;
                *sample = scaled.clamp(0, 255) as u8;
            }
        }
        (16, true, false, false) => {
            for (index, sample) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let g = i32::from(gain(index % channels));
                let raw = i32::from(i16::from_le_bytes(*sample));
                let scaled = (raw * g) / 255;
                *sample = (scaled as i16).to_le_bytes();
            }
        }
        (16, true, false, true) => {
            for (index, sample) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let g = i32::from(gain(index % channels));
                let raw = i32::from(i16::from_be_bytes(*sample));
                let scaled = (raw * g) / 255;
                *sample = (scaled as i16).to_be_bytes();
            }
        }
        (24, true, false, false) => {
            for (index, sample) in pcm.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let g = i64::from(gain(index % channels));
                let sign = if sample[2] & 0x80 != 0 { 0xff } else { 0x00 };
                let raw = i64::from(i32::from_le_bytes([sample[0], sample[1], sample[2], sign]));
                let scaled = ((raw * g) / 255).clamp(-8_388_608, 8_388_607) as i32;
                let bytes = scaled.to_le_bytes();
                sample.copy_from_slice(&bytes[..3]);
            }
        }
        (24, true, false, true) => {
            for (index, sample) in pcm.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let g = i64::from(gain(index % channels));
                let sign = if sample[0] & 0x80 != 0 { 0xff } else { 0x00 };
                let raw = i64::from(i32::from_be_bytes([sign, sample[0], sample[1], sample[2]]));
                let scaled = ((raw * g) / 255).clamp(-8_388_608, 8_388_607) as i32;
                let bytes = scaled.to_be_bytes();
                sample.copy_from_slice(&bytes[1..]);
            }
        }
        (32, true, false, false) => {
            for (index, sample) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let g = i64::from(gain(index % channels));
                let raw = i64::from(i32::from_le_bytes(*sample));
                let scaled =
                    ((raw * g) / 255).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                *sample = scaled.to_le_bytes();
            }
        }
        (32, true, false, true) => {
            for (index, sample) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let g = i64::from(gain(index % channels));
                let raw = i64::from(i32::from_be_bytes(*sample));
                let scaled =
                    ((raw * g) / 255).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                *sample = scaled.to_be_bytes();
            }
        }
        (32, _, true, false) => {
            for (index, sample) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let g = f32::from(gain(index % channels)) / 255.0;
                let raw = f32::from_le_bytes(*sample);
                *sample = (raw * g).to_le_bytes();
            }
        }
        (32, _, true, true) => {
            for (index, sample) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let g = f32::from(gain(index % channels)) / 255.0;
                let raw = f32::from_be_bytes(*sample);
                *sample = (raw * g).to_be_bytes();
            }
        }
        _ => {}
    }
}

#[derive(Debug)]
struct MicrophoneState {
    bytes: VecDeque<u8>,
    frame_bytes: usize,
    format: PcmFormat,
}

/// A bounded, frame-aligned microphone ring whose reads never block QEMU.
#[derive(Debug)]
pub struct Microphone {
    state: Mutex<MicrophoneState>,
    capacity: usize,
    format: watch::Sender<PcmFormat>,
}

impl Microphone {
    /// Creates an empty ring with `capacity` bytes at the default format.
    pub fn new(capacity: usize) -> Arc<Self> {
        let (format, _) = watch::channel(PcmFormat::default());
        Arc::new(Self {
            state: Mutex::new(MicrophoneState {
                bytes: VecDeque::with_capacity(capacity),
                frame_bytes: 4,
                format: PcmFormat::default(),
            }),
            capacity: capacity.max(4),
            format,
        })
    }

    fn lock(&self) -> MutexGuard<'_, MicrophoneState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Appends capture PCM, dropping the oldest whole frames on overflow.
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = self.lock();
        let frame = state.frame_bytes.max(1);
        let capacity = self.capacity / frame * frame;
        state.bytes.extend(bytes.iter().copied());
        let overflow = state.bytes.len().saturating_sub(capacity);
        if overflow > 0 {
            let drop = overflow.div_ceil(frame) * frame;
            let available = state.bytes.len();
            state.bytes.drain(..drop.min(available));
        }
    }

    /// Drains at most `requested` bytes, rounded down to complete PCM frames.
    pub fn read(&self, requested: usize) -> Vec<u8> {
        let mut state = self.lock();
        let count = requested.min(state.bytes.len()) / state.frame_bytes * state.frame_bytes;
        state.bytes.drain(..count).collect()
    }

    /// Current negotiated capture format.
    #[cfg(test)]
    fn format(&self) -> PcmFormat {
        self.lock().format
    }

    /// Subscribes to guest format changes for the capture process.
    pub fn subscribe_format(&self) -> watch::Receiver<PcmFormat> {
        self.format.subscribe()
    }

    fn set_format(&self, format: PcmFormat) {
        {
            let mut state = self.lock();
            state.bytes.clear();
            state.frame_bytes = usize::try_from(format.frame_bytes).unwrap_or(1).max(1);
            state.format = format;
        }
        // This updates the stored value even when `run_microphone` has not subscribed yet, and
        // restarts its capture for another format alone.
        self.format
            .send_if_modified(|current| std::mem::replace(current, format) != format);
    }

    fn clear(&self) {
        self.lock().bytes.clear();
    }
}

/// One recording stream of the guest.
#[derive(Debug)]
struct InStream {
    format: PcmFormat,
    enabled: bool,
    muted: bool,
    volume: Vec<u8>,
}

#[derive(Debug, Default)]
struct InStreams {
    open: HashMap<u64, InStream>,
    /// The stream that has the microphone.
    recording: Option<u64>,
}

/// The client-side `org.qemu.Display1.AudioInListener` service. The microphone goes to the
/// stream that began to record last, and back to another that still does when that one stops.
pub struct AudioInListener {
    microphone: Arc<Microphone>,
    streams: Mutex<InStreams>,
}

impl AudioInListener {
    /// Creates a listener reading from `microphone`.
    pub fn new(microphone: Arc<Microphone>) -> Self {
        Self {
            microphone,
            streams: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, InStreams> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands the microphone to `id` where that stream records, else to any that does. What was
    /// captured before is dropped.
    fn hand_over(&self, streams: &mut InStreams, id: u64) {
        let records = |id: &u64| streams.open.get(id).is_some_and(|stream| stream.enabled);
        streams.recording = Some(id)
            .filter(records)
            .or_else(|| streams.open.keys().copied().find(records));
        self.microphone.clear();
        if let Some(stream) = streams.recording.and_then(|id| streams.open.get(&id)) {
            self.microphone.set_format(stream.format);
        }
    }
}

#[zbus::interface(name = "org.qemu.Display1.AudioInListener", spawn = false)]
impl AudioInListener {
    #[expect(
        clippy::too_many_arguments,
        reason = "QEMU's AudioInListener.Init signature is fixed"
    )]
    fn init(
        &self,
        id: u64,
        bits: u8,
        is_signed: bool,
        is_float: bool,
        freq: u32,
        nchannels: u8,
        bytes_per_frame: u32,
        _bytes_per_second: u32,
        be: bool,
    ) -> zbus::fdo::Result<()> {
        let format = PcmFormat::new(
            bits,
            is_signed,
            is_float,
            freq,
            nchannels,
            bytes_per_frame,
            be,
        )
        .ok_or_else(|| zbus::fdo::Error::InvalidArgs("unsupported PCM format".to_owned()))?;
        let mut streams = self.lock();
        if streams.open.len() >= STREAMS && !streams.open.contains_key(&id) {
            return Err(zbus::fdo::Error::Failed(format!(
                "{STREAMS} streams are open"
            )));
        }
        let stream = InStream {
            format,
            enabled: true,
            muted: false,
            volume: Vec::new(),
        };
        streams.open.insert(id, stream);
        // QEMU announces the streams the guest has open and then which of them record.
        let holder = streams.recording.unwrap_or(id);
        self.hand_over(&mut streams, holder);
        if SAID.may() {
            info!(
                target: "audio",
                "QEMU capture stream {id} active: {} Hz, {} ch, {}",
                format.rate,
                format.channels,
                format.pulse_name()
            );
        }
        Ok(())
    }

    fn fini(&self, id: u64) {
        let mut streams = self.lock();
        streams.open.remove(&id);
        if streams.recording == Some(id) {
            self.hand_over(&mut streams, id);
        }
    }

    fn set_enabled(&self, id: u64, enabled: bool) {
        let mut streams = self.lock();
        let Some(stream) = streams.open.get_mut(&id) else {
            return;
        };
        stream.enabled = enabled;
        if enabled || streams.recording == Some(id) {
            self.hand_over(&mut streams, id);
        }
    }

    fn set_volume(&self, id: u64, mute: bool, volume: Vec<u8>) {
        if let Some(stream) = self.lock().open.get_mut(&id) {
            stream.muted = mute;
            stream.volume = volume;
        }
    }

    fn read(&self, id: u64, size: u64) -> Vec<u8> {
        let streams = self.lock();
        let Some(stream) = streams.open.get(&id).filter(|stream| stream.enabled) else {
            return Vec::new();
        };
        let requested = usize::try_from(size)
            .unwrap_or(MAX_READ_BYTES)
            .min(MAX_READ_BYTES);
        if streams.recording != Some(id) || stream.muted {
            // Without any, the guest's sound card stands still and its program fails.
            return stream.format.silence(requested);
        }
        let mut data = self.microphone.read(requested);
        if stream.volume.iter().any(|&v| v != u8::MAX) {
            apply_volume(stream.format, &stream.volume, &mut data);
        }
        data
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        Vec::new()
    }
}

trait PcmSink: Send {
    fn write(&mut self, chunk: &AudioChunk) -> Result<(), String>;
}

struct StdoutSink {
    output: std::io::Stdout,
}

impl PcmSink for StdoutSink {
    fn write(&mut self, chunk: &AudioChunk) -> Result<(), String> {
        let mut output = self.output.lock();
        output
            .write_all(&chunk.data)
            .map_err(|error| error.to_string())?;
        output.flush().map_err(|error| error.to_string())
    }
}

struct NullSink;

impl PcmSink for NullSink {
    fn write(&mut self, _chunk: &AudioChunk) -> Result<(), String> {
        Ok(())
    }
}

/// The playback helper, held by the sink that feeds it and by the thread that stops both.
type SharedChild = Arc<Mutex<Option<Child>>>;

/// How long a helper takes sound before it counts as working: one that is refused its sink ends
/// at once, after the pipe took the first of it.
const PLAYS: Duration = Duration::from_secs(5);

/// How long stopping playback waits for a sink that cannot be interrupted.
const STOP_PATIENCE: Duration = Duration::from_secs(1);

/// Lazy-starting, self-healing `pacat` playback sink.
///
/// Defers spawning `pacat` until the first guest PCM chunk arrives (using its exact negotiated
/// format) and transparently respawns with backoff if PulseAudio restarts or rejects a write.
struct PulseSink {
    child: SharedChild,
    input: Option<ChildStdin>,
    format: PcmFormat,
    sink: Option<String>,
    server: Option<String>,
    next_retry: Option<Instant>,
    /// When the helper that runs was started.
    started: Instant,
    warned: bool,
}

impl PulseSink {
    fn new(sink: Option<String>, server: Option<String>) -> Self {
        Self {
            child: SharedChild::default(),
            input: None,
            format: PcmFormat::default(),
            sink,
            server,
            next_retry: None,
            started: Instant::now(),
            warned: false,
        }
    }

    #[cfg(test)]
    fn with_child(mut child: Child, format: PcmFormat) -> Self {
        let mut sink = Self::new(None, None);
        sink.input = child.stdin.take();
        sink.child = Arc::new(Mutex::new(Some(child)));
        sink.format = format;
        sink
    }

    fn reset(&mut self) {
        self.input = None;
        stop_child(&self.child);
    }

    fn ensure_started(&mut self, format: PcmFormat) -> bool {
        if self.input.is_some() && self.format == format {
            return true;
        }
        if let Some(next_retry) = self.next_retry
            && Instant::now() < next_retry
        {
            return false;
        }
        self.reset();
        match spawn_playback(format, self.sink.as_deref(), self.server.as_deref()) {
            Ok((child, input)) => {
                *self.child.lock().unwrap_or_else(PoisonError::into_inner) = Some(child);
                self.input = Some(input);
                self.format = format;
                self.next_retry = None;
                self.started = Instant::now();
                true
            }
            Err(error) => {
                if !self.warned {
                    self.warned = true;
                    warn!(target: "audio", "PulseAudio playback unavailable ({error}); will retry");
                }
                self.next_retry = Some(Instant::now() + PULSE_RETRY_BACKOFF);
                false
            }
        }
    }
}

impl PcmSink for PulseSink {
    fn write(&mut self, chunk: &AudioChunk) -> Result<(), String> {
        if !self.ensure_started(chunk.format) {
            return Ok(());
        }
        let Some(input) = self.input.as_mut() else {
            return Ok(());
        };
        if let Err(error) = input.write_all(&chunk.data) {
            debug!(target: "audio", "PulseAudio playback pipe lost ({error}); restarting pacat");
            // None where playback is being stopped, which takes the helper away.
            let child = self
                .child
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(child) = child
                && !std::mem::replace(&mut self.warned, true)
            {
                let why = last_words(child);
                warn!(target: "audio", "the guest's sound is not played, will retry: {why}");
            }
            self.reset();
            self.next_retry = Some(Instant::now() + PULSE_RETRY_BACKOFF);
        } else if self.started.elapsed() >= PLAYS {
            self.warned = false;
        }
        Ok(())
    }
}

impl Drop for PulseSink {
    fn drop(&mut self) {
        if let Some(mut input) = self.input.take() {
            let _ = input.flush();
        }
        stop_child(&self.child);
    }
}

/// A running playback output thread, stopped and joined on drop.
struct AudioOutputThread {
    output: PcmQueue,
    child: SharedChild,
    thread: Option<JoinHandle<()>>,
}

impl AudioOutputThread {
    /// Starts the selected sink on its own blocking-I/O thread.
    fn start(config: &Config, output: PcmQueue) -> Result<Self, String> {
        let sink: Box<dyn PcmSink> = match config.audio_mode {
            AudioMode::Pulse => {
                let sink = PulseSink::new(config.audio_sink.clone(), config.pulse_server.clone());
                return Self::with_sink(Arc::clone(&sink.child), Box::new(sink), output);
            }
            AudioMode::Stdout => Box::new(StdoutSink {
                output: std::io::stdout(),
            }),
            AudioMode::Null | AudioMode::Off => Box::new(NullSink),
        };
        Self::with_sink(SharedChild::default(), sink, output)
    }

    fn with_sink(
        child: SharedChild,
        mut sink: Box<dyn PcmSink>,
        output: PcmQueue,
    ) -> Result<Self, String> {
        let thread_output = output.clone();
        let thread = thread::Builder::new()
            .name("qemu-audio-out".to_owned())
            .spawn(move || {
                while let Some(chunk) = thread_output.pop_blocking() {
                    if let Err(error) = sink.write(&chunk) {
                        warn!(target: "audio", "audio output stopped: {error}");
                        break;
                    }
                }
            })
            .map_err(|error| format!("start audio output thread: {error}"))?;
        Ok(Self {
            output,
            child,
            thread: Some(thread),
        })
    }
}

impl Drop for AudioOutputThread {
    fn drop(&mut self) {
        self.output.close();
        let Some(thread) = self.thread.take() else {
            return;
        };
        // A write to a stalled sound server returns once the helper reading it is gone.
        let deadline = Instant::now() + STOP_PATIENCE;
        while !thread.is_finished() {
            stop_child(&self.child);
            if Instant::now() >= deadline {
                debug!(target: "audio", "audio output did not stop in time");
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if thread.join().is_err() {
            debug!(target: "audio", "audio output thread panicked during shutdown");
        }
    }
}

fn spawn_playback(
    format: PcmFormat,
    sink: Option<&str>,
    server: Option<&str>,
) -> Result<(Child, ChildStdin), String> {
    let mut command = Command::new("pacat");
    command.args([
        "--playback".to_owned(),
        "--raw".to_owned(),
        format!("--format={}", format.pulse_name()),
        format!("--rate={}", format.rate),
        format!("--channels={}", format.channels),
        "--latency-msec=24".to_owned(),
        "--process-time-msec=8".to_owned(),
        "--client-name=selkies-qemu".to_owned(),
        "--stream-name=guest".to_owned(),
    ]);
    if let Some(sink) = sink {
        command.arg(format!("--device={sink}"));
    }
    if let Some(server) = server {
        command.env("PULSE_SERVER", server);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("start pacat: {error}"))?;
    let input = child
        .stdin
        .take()
        .ok_or_else(|| "pacat did not provide a PCM input pipe".to_owned())?;
    Ok((child, input))
}

/// Ends a helper that failed and returns why, by the last line it wrote.
fn last_words(mut child: Child) -> String {
    let _ = child.kill();
    let ended = child
        .wait()
        .map_or_else(|error| error.to_string(), |status| status.to_string());
    let mut said = Vec::new();
    if let Some(output) = child.stderr.take() {
        let _ = output.take(4096).read_to_end(&mut said);
    }
    let said = String::from_utf8_lossy(&said);
    said.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or(ended, str::to_owned)
}

fn stop_child(child: &SharedChild) {
    let child = child.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(mut child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Captures PulseAudio PCM into `microphone`, following QEMU's negotiated format.
///
/// The function returns on shutdown. A missing or failing `parec` is retried without affecting
/// display or playback; a format change restarts capture immediately rather than mixing layouts.
pub async fn run_microphone(
    config: &Config,
    microphone: Arc<Microphone>,
    mut shutdown: watch::Receiver<bool>,
) {
    if !config.audio_mode.captures_input() {
        return;
    }
    let mut formats = microphone.subscribe_format();
    let mut buffer = vec![0_u8; 8192];
    while !*shutdown.borrow() {
        let format = *formats.borrow_and_update();
        let mut child = match spawn_capture(config, format) {
            Ok(child) => child,
            Err(error) => {
                warn!(target: "audio", "microphone capture unavailable ({error}); retrying");
                if wait_or_shutdown(Duration::from_secs(1), &mut shutdown).await {
                    return;
                }
                continue;
            }
        };
        let Some(mut output) = child.stdout.take() else {
            let _ = child.kill().await;
            continue;
        };
        let mut restart = false;
        loop {
            tokio::select! {
                result = output.read(&mut buffer) => {
                    match result {
                        Ok(0) => break,
                        Ok(count) => microphone.push(&buffer[..count]),
                        Err(error) => {
                            debug!(target: "audio", "microphone read failed: {error}");
                            break;
                        }
                    }
                }
                changed = formats.changed() => {
                    if changed.is_err() {
                        let _ = child.kill().await;
                        return;
                    }
                    restart = true;
                    break;
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return;
                    }
                }
            }
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
        if !restart && wait_or_shutdown(Duration::from_secs(1), &mut shutdown).await {
            return;
        }
    }
}

fn spawn_capture(config: &Config, format: PcmFormat) -> Result<tokio::process::Child, String> {
    let mut command = tokio::process::Command::new("parec");
    command.args([
        "--raw".to_owned(),
        format!("--format={}", format.pulse_name()),
        format!("--rate={}", format.rate),
        format!("--channels={}", format.channels),
        "--latency-msec=24".to_owned(),
        "--process-time-msec=8".to_owned(),
        "--client-name=selkies-qemu".to_owned(),
        "--stream-name=guest-mic".to_owned(),
    ]);
    if let Some(source) = config.audio_source.as_deref() {
        command.arg(format!("--device={source}"));
    }
    if let Some(server) = config.pulse_server.as_deref() {
        command.env("PULSE_SERVER", server);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("start parec: {error}"))
}

async fn wait_or_shutdown(duration: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        () = tokio::time::sleep(duration) => false,
        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_formats_validate_layout_and_pulse_names() {
        let s16 = PcmFormat::new(16, true, false, 48_000, 2, 4, false).unwrap();
        assert_eq!(s16.pulse_name(), "s16le");
        let f32 = PcmFormat::new(32, true, true, 44_100, 1, 0, true).unwrap();
        assert_eq!(f32.frame_bytes, 4);
        assert_eq!(f32.pulse_name(), "float32be");
        assert!(PcmFormat::new(16, false, false, 48_000, 2, 4, false).is_none());
        assert!(PcmFormat::new(16, true, false, 4_000, 2, 4, false).is_none());
        assert!(PcmFormat::new(16, true, false, 48_000, 2, 6, false).is_none());
    }

    #[test]
    fn frame_aligner_carries_partial_frames_without_copying_aligned_data() {
        let mut aligner = FrameAligner::default();
        assert_eq!(aligner.push(vec![1, 2, 3, 4, 5]), Some(vec![1, 2, 3, 4]));
        assert_eq!(aligner.push(vec![6, 7]), None);
        assert_eq!(
            aligner.push(vec![8, 9, 10, 11, 12]),
            Some(vec![5, 6, 7, 8, 9, 10, 11, 12])
        );
    }

    #[test]
    fn stopping_playback_does_not_wait_for_a_stalled_sound_server() {
        let mut command = Command::new("sleep");
        command.arg("30").stdin(Stdio::piped());
        let output = PcmQueue::new();
        let sink = PulseSink::with_child(command.spawn().unwrap(), PcmFormat::default());
        let thread =
            AudioOutputThread::with_sink(Arc::clone(&sink.child), Box::new(sink), output.clone())
                .unwrap();
        // More than a pipe holds, so the sink's write blocks.
        output.push(vec![0; 200_000]);
        thread::sleep(Duration::from_millis(200));
        let (stopped, wait) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(thread);
            let _ = stopped.send(());
        });
        assert!(
            wait.recv_timeout(Duration::from_secs(3)).is_ok(),
            "dropping the playback thread waits for the sound server"
        );
    }

    #[test]
    fn a_helper_that_ends_by_itself_is_told_of_once_and_why() {
        let refused = || {
            let mut command = Command::new("sh");
            command
                .args(["-c", "echo 'Stream error: No such entity' >&2; exit 1"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped());
            command.spawn().unwrap()
        };
        let mut ended = refused();
        ended.wait().unwrap();
        assert_eq!(last_words(ended), "Stream error: No such entity");

        let chunk = AudioChunk {
            format: PcmFormat::default(),
            data: vec![0; 64],
        };
        for (stopped, told) in [(false, true), (true, false)] {
            let mut sink = PulseSink::with_child(refused(), PcmFormat::default());
            if stopped {
                stop_child(&sink.child);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            // The pipe takes what comes before the helper is gone.
            while sink.next_retry.is_none() && Instant::now() < deadline {
                sink.write(&chunk).unwrap();
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(sink.warned, told, "stopped: {stopped}");
        }
    }

    #[test]
    fn playback_queue_drops_oldest_and_preserves_newest() {
        let queue = PcmQueue::new();
        for index in 0..12_u8 {
            queue.push(vec![index; 4]);
        }
        assert_eq!(queue.dropped(), 4);
        let first = queue.try_pop().unwrap();
        assert_eq!(first.data, vec![4; 4]);
    }

    #[test]
    fn playback_queue_evicts_by_bytes_and_caps_an_oversized_chunk() {
        let queue = PcmQueue::new();
        queue.push(vec![1; 150 * 1024]);
        queue.push(vec![2; 150 * 1024]);
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.try_pop().unwrap().data.len(), 150 * 1024);

        let oversized = OUTPUT_BYTES + 12;
        let mut data = vec![0xaa; oversized];
        data[oversized - 4..].copy_from_slice(&[1, 2, 3, 4]);
        queue.push(data);
        let chunk = queue.try_pop().unwrap();
        assert_eq!(chunk.data.len(), OUTPUT_BYTES);
        assert_eq!(&chunk.data[chunk.data.len() - 4..], &[1, 2, 3, 4]);
    }

    /// A listener with open 48 kHz stereo streams of these ids.
    fn listening(ids: &[u64]) -> (AudioOut, AudioOutListener) {
        let out = AudioOut::new();
        let listener = AudioOutListener::new(out.clone());
        for &id in ids {
            listener
                .init(id, 16, true, false, 48_000, 2, 4, 192_000, false)
                .unwrap();
        }
        (out, listener)
    }

    #[test]
    fn streams_play_side_by_side_whatever_the_others_do() {
        let (out, listener) = listening(&[1, 2]);
        // QEMU says so of every voice the guest does not use.
        listener.set_enabled(2, false);
        listener.write(1, vec![1; 4]);
        assert_eq!(out.try_pop().unwrap().data, vec![1; 4]);

        listener.set_enabled(2, true);
        listener.set_volume(2, true, vec![0, 0]);
        listener.write(1, vec![1; 4]);
        listener.write(2, vec![2; 4]);
        assert_eq!(out.try_pop().unwrap().data, vec![1; 4]);
        assert!(out.try_pop().is_none(), "stream 2 is muted");

        listener.write(1, vec![1; 4]);
        listener.fini(2);
        assert_eq!(out.try_pop().unwrap().data, vec![1; 4]);
        listener.write(2, vec![2; 4]);
        assert!(out.try_pop().is_none(), "stream 2 is closed");
    }

    #[test]
    fn a_streams_volume_and_format_are_its_own() {
        let (out, listener) = listening(&[1]);
        listener
            .init(2, 8, false, false, 22_050, 1, 1, 22_050, false)
            .unwrap();
        listener.set_volume(1, false, vec![128, 128]);
        let sample = 2000_i16.to_le_bytes();
        listener.write(1, [sample, sample].concat());
        let chunk = out.try_pop().unwrap();
        let scaled = i16::from_le_bytes([chunk.data[0], chunk.data[1]]);
        assert!((995..=1010).contains(&scaled));
        listener.write(2, vec![7]);
        let chunk = out.try_pop().unwrap();
        assert_eq!((chunk.format.rate, chunk.data), (22_050, vec![7]));
    }

    #[test]
    fn streams_are_bounded_and_none_opens_after_the_end() {
        let ids: Vec<u64> = (0..STREAMS as u64).collect();
        let (out, listener) = listening(&ids);
        let open = |id| listener.init(id, 16, true, false, 48_000, 2, 4, 192_000, false);
        assert!(open(99).is_err());
        assert!(open(0).is_ok(), "an open stream may change its format");
        out.close();
        assert!(open(0).is_err());
    }

    #[test]
    fn microphone_ring_is_aligned_bounded_and_nonblocking() {
        let mic = Microphone::new(16);
        assert!(mic.read(8).is_empty());
        mic.push(&[
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
        ]);
        assert_eq!(mic.read(10), vec![5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(mic.read(16), vec![13, 14, 15, 16, 17, 18, 19, 20]);
        assert!(mic.read(16).is_empty());
    }

    #[test]
    fn format_changes_flush_stale_microphone_bytes() {
        let mic = Microphone::new(64);
        mic.push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mono = PcmFormat::new(16, true, false, 48_000, 1, 2, false).unwrap();
        mic.set_format(mono);
        assert!(mic.read(8).is_empty());
        assert_eq!(mic.format(), mono);
    }

    #[test]
    fn apply_volume_scales_all_supported_pcm_layouts() {
        // u8 unsigned (128-centered)
        let u8_fmt = PcmFormat::new(8, false, false, 48_000, 1, 1, false).unwrap();
        let mut buf = vec![228u8, 28u8];
        apply_volume(u8_fmt, &[128], &mut buf);
        assert!((176..=180).contains(&buf[0]));
        assert!((76..=80).contains(&buf[1]));

        // s16be
        let s16be = PcmFormat::new(16, true, false, 48_000, 1, 2, true).unwrap();
        let mut buf = 2000_i16.to_be_bytes().to_vec();
        apply_volume(s16be, &[128], &mut buf);
        assert!((995..=1010).contains(&i16::from_be_bytes([buf[0], buf[1]])));

        // s24le & s24be (negative value tests sign extension)
        let s24le = PcmFormat::new(24, true, false, 48_000, 1, 3, false).unwrap();
        let mut buf = (-200_000_i32).to_le_bytes()[..3].to_vec();
        apply_volume(s24le, &[128], &mut buf);
        let sign = if buf[2] & 0x80 != 0 { 0xff } else { 0x00 };
        let val = i32::from_le_bytes([buf[0], buf[1], buf[2], sign]);
        assert!((-101_000..=-99_500).contains(&val));

        let s24be = PcmFormat::new(24, true, false, 48_000, 1, 3, true).unwrap();
        let mut buf = (-200_000_i32).to_be_bytes()[1..].to_vec();
        apply_volume(s24be, &[128], &mut buf);
        let sign = if buf[0] & 0x80 != 0 { 0xff } else { 0x00 };
        let val = i32::from_be_bytes([sign, buf[0], buf[1], buf[2]]);
        assert!((-101_000..=-99_500).contains(&val));

        // s32le & s32be
        let s32le = PcmFormat::new(32, true, false, 48_000, 1, 4, false).unwrap();
        let mut buf = 20_000_000_i32.to_le_bytes().to_vec();
        apply_volume(s32le, &[128], &mut buf);
        assert!((9_950_000..=10_100_000).contains(&i32::from_le_bytes(buf.try_into().unwrap())));

        let s32be = PcmFormat::new(32, true, false, 48_000, 1, 4, true).unwrap();
        let mut buf = (-20_000_000_i32).to_be_bytes().to_vec();
        apply_volume(s32be, &[128], &mut buf);
        assert!((-10_100_000..=-9_950_000).contains(&i32::from_be_bytes(buf.try_into().unwrap())));

        // f32be
        let f32be = PcmFormat::new(32, true, true, 48_000, 1, 4, true).unwrap();
        let mut buf = 1.0_f32.to_be_bytes().to_vec();
        apply_volume(f32be, &[128], &mut buf);
        let val = f32::from_be_bytes(buf.try_into().unwrap());
        assert!((val - (128.0 / 255.0)).abs() < 1e-5);
    }

    #[test]
    fn microphone_format_negotiated_before_subscribe_is_preserved() {
        let mic = Microphone::new(64);
        let negotiated = PcmFormat::new(16, true, false, 16_000, 1, 2, false).unwrap();
        // No subscriber exists yet (mirrors AudioInListener::init arriving during connect).
        mic.set_format(negotiated);
        let mut rx = mic.subscribe_format();
        assert_eq!(*rx.borrow_and_update(), negotiated);
    }

    #[test]
    fn the_microphone_goes_to_the_stream_that_records() {
        let mic = Microphone::new(64);
        let listener = AudioInListener::new(Arc::clone(&mic));
        for (id, rate) in [(1, 48_000), (2, 16_000)] {
            listener
                .init(id, 16, true, false, rate, 1, 2, rate * 2, false)
                .unwrap();
        }
        listener.set_enabled(1, true);
        // QEMU says so of every stream the guest does not use.
        listener.set_enabled(2, false);
        assert_eq!(mic.format().rate, 48_000);
        mic.push(&[1, 2]);
        assert!(listener.read(2, 2).is_empty(), "stream 2 records nothing");
        assert_eq!(listener.read(1, 2), vec![1, 2]);

        listener.set_enabled(2, true);
        assert_eq!(
            listener.read(1, 5),
            vec![0; 4],
            "stream 1 goes on in silence"
        );
        assert_eq!(mic.format().rate, 16_000);
        mic.push(&[3, 4]);
        assert_eq!(listener.read(2, 2), vec![3, 4]);
        listener.set_volume(2, true, Vec::new());
        assert_eq!(listener.read(2, 2), vec![0; 2]);

        listener.fini(2);
        assert_eq!(mic.format().rate, 48_000);
        mic.push(&[5, 6]);
        assert_eq!(listener.read(1, 2), vec![5, 6]);
    }

    #[test]
    fn audio_in_listener_applies_per_channel_volume_gains() {
        let mic = Microphone::new(64);
        let listener = AudioInListener::new(Arc::clone(&mic));
        listener
            .init(1, 16, true, false, 48_000, 2, 4, 192_000, false)
            .unwrap();
        listener.set_volume(1, false, vec![128, 255]);
        let sample = 2000_i16.to_le_bytes();
        mic.push(&[sample[0], sample[1], sample[0], sample[1]]);
        let out = listener.read(1, 4);
        let left = i16::from_le_bytes([out[0], out[1]]);
        let right = i16::from_le_bytes([out[2], out[3]]);
        assert!((995..=1010).contains(&left));
        assert_eq!(right, 2000);
    }
}
