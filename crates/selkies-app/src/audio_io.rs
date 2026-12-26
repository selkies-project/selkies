/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cross-platform `cpal` 48 kHz stereo audio playback and optional microphone uplink engine.
//!
//! Playback drains [`AudioJitterBuffer`] into [`OpusAudioDecoder`] (invoking Opus PLC on
//! unexpected mid-stream underruns and playing clean silence on server `WS_QUIET` marks), with
//! graceful channel and sample-rate adaptation when the host audio device does not natively open
//! at 48 kHz stereo. Optional microphone capture encodes 20 ms 48 kHz mono frames via
//! [`OpusMicEncoder`] and forwards raw Opus [`Bytes`] packets over a non-blocking channel.
//! If no OS audio device exists (such as in headless CI or sandboxed containers), [`AudioEngine`]
//! degrades silently to a safe no-op without failing startup.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use parking_lot::Mutex;
use selkies_client_core::audio::{
    AudioJitterBuffer, JitterPop, JitterStats, OPUS_DEFAULT_MIC_BITRATE, OPUS_FRAME_SAMPLES_20MS,
    OPUS_MAX_FRAME_SAMPLES, OPUS_SAMPLE_RATE, OpusAudioDecoder, OpusMicEncoder,
};
use selkies_client_core::{AudioPacket, PathPacingHint};
use selkies_ui::state::{AudioDeviceEntry, AudioDevicesState};

#[cfg(not(target_family = "wasm"))]
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
#[cfg(not(target_family = "wasm"))]
use cpal::{BufferSize, Device, SampleFormat, Stream, StreamConfig};

/// Maximum buffered decoded PCM floats kept in the playback FIFO (~240 ms of 48 kHz stereo).
const MAX_PLAYBACK_FIFO_SAMPLES: usize = OPUS_FRAME_SAMPLES_20MS * 2 * 12;

/// Shared playback state accessed by the real-time `cpal` output callback and session thread.
struct PlaybackState {
    jitter: AudioJitterBuffer,
    decoder: Option<OpusAudioDecoder>,
    pcm_fifo: VecDeque<f32>,
    decode_scratch: Vec<f32>,
    resample_phase: f64,
    last_frame_lr: [f32; 2],
    curr_frame_lr: [f32; 2],
    has_curr_frame: bool,
    gain: f32,
}

impl PlaybackState {
    fn new() -> Self {
        let decoder = match OpusAudioDecoder::new_48k_stereo() {
            Ok(dec) => Some(dec),
            Err(err) => {
                log::warn!(target: "audio", "failed to initialize 48 kHz stereo Opus decoder: {err}");
                None
            }
        };
        Self {
            jitter: AudioJitterBuffer::default(),
            decoder,
            pcm_fifo: VecDeque::with_capacity(OPUS_FRAME_SAMPLES_20MS * 2 * 4),
            decode_scratch: vec![0.0; OPUS_MAX_FRAME_SAMPLES * 2],
            resample_phase: 0.0,
            last_frame_lr: [0.0; 2],
            curr_frame_lr: [0.0; 2],
            has_curr_frame: false,
            gain: 1.0,
        }
    }

    fn reset(&mut self) {
        self.jitter.reset();
        if let Some(dec) = self.decoder.as_mut() {
            let _ = dec.reset();
        }
        self.pcm_fifo.clear();
        self.resample_phase = 0.0;
        self.last_frame_lr = [0.0; 2];
        self.curr_frame_lr = [0.0; 2];
        self.has_curr_frame = false;
    }

    /// Decodes one jitter-buffer tick (20 ms stereo at 48 kHz) into `self.pcm_fifo`.
    fn refill_one_frame(&mut self) {
        match self.jitter.pop_frame() {
            JitterPop::Packet(opus) => {
                if let Some(dec) = self.decoder.as_mut()
                    && let Ok(samples_per_ch) = dec.decode_f32(&opus, &mut self.decode_scratch)
                {
                    let count = samples_per_ch * 2;
                    self.pcm_fifo
                        .extend(self.decode_scratch[..count].iter().copied());
                } else {
                    self.push_silence_frame();
                }
            }
            JitterPop::Conceal => {
                if let Some(dec) = self.decoder.as_mut()
                    && let Ok(samples_per_ch) =
                        dec.decode_plc_f32(OPUS_FRAME_SAMPLES_20MS, &mut self.decode_scratch)
                {
                    let count = samples_per_ch * 2;
                    self.pcm_fifo
                        .extend(self.decode_scratch[..count].iter().copied());
                } else {
                    self.push_silence_frame();
                }
            }
            JitterPop::Silence => {
                self.push_silence_frame();
            }
        }

        while self.pcm_fifo.len() > MAX_PLAYBACK_FIFO_SAMPLES {
            let _ = self.pcm_fifo.pop_front();
        }
    }

    fn push_silence_frame(&mut self) {
        let count = OPUS_FRAME_SAMPLES_20MS * 2;
        for _ in 0..count {
            self.pcm_fifo.push_back(0.0);
        }
    }

    fn pop_stereo_48k_frame(&mut self) -> [f32; 2] {
        if self.pcm_fifo.len() < 2 {
            self.refill_one_frame();
        }
        let l = self.pcm_fifo.pop_front().unwrap_or(0.0) * self.gain;
        let r = self.pcm_fifo.pop_front().unwrap_or(0.0) * self.gain;
        [l, r]
    }

    /// Renders `out` interleaved `f32` samples for an output stream running at `device_rate` Hz
    /// and `device_channels` channels.
    fn render_output_f32(&mut self, out: &mut [f32], device_rate: u32, device_channels: usize) {
        if device_channels == 0 || out.is_empty() {
            return;
        }
        let frames = out.len() / device_channels;
        if device_rate == OPUS_SAMPLE_RATE {
            for f in 0..frames {
                let lr = self.pop_stereo_48k_frame();
                write_frame_to_channels(
                    &mut out[f * device_channels..(f + 1) * device_channels],
                    lr,
                );
            }
            return;
        }

        let step = f64::from(OPUS_SAMPLE_RATE) / f64::from(device_rate.max(1));
        if !self.has_curr_frame {
            self.curr_frame_lr = self.pop_stereo_48k_frame();
            self.has_curr_frame = true;
        }
        for f in 0..frames {
            while self.resample_phase >= 1.0 {
                self.resample_phase -= 1.0;
                self.last_frame_lr = self.curr_frame_lr;
                self.curr_frame_lr = self.pop_stereo_48k_frame();
            }
            let frac = self.resample_phase as f32;
            let l = self.last_frame_lr[0] + (self.curr_frame_lr[0] - self.last_frame_lr[0]) * frac;
            let r = self.last_frame_lr[1] + (self.curr_frame_lr[1] - self.last_frame_lr[1]) * frac;
            write_frame_to_channels(
                &mut out[f * device_channels..(f + 1) * device_channels],
                [l, r],
            );
            self.resample_phase += step;
        }
    }
}

fn write_frame_to_channels(dst: &mut [f32], lr: [f32; 2]) {
    match dst.len() {
        0 => {}
        1 => dst[0] = (lr[0] + lr[1]) * 0.5,
        2 => {
            dst[0] = lr[0];
            dst[1] = lr[1];
        }
        _ => {
            dst[0] = lr[0];
            dst[1] = lr[1];
            for extra in &mut dst[2..] {
                *extra = 0.0;
            }
        }
    }
}

/// Cross-platform `cpal` audio playback and optional microphone capture engine.
pub struct AudioEngine {
    playback: Arc<Mutex<PlaybackState>>,
    playback_enabled: Arc<AtomicBool>,
    volume: f32,
    muted: bool,
    #[cfg(not(target_family = "wasm"))]
    output_stream: Option<Stream>,
    #[cfg(not(target_family = "wasm"))]
    input_stream: Option<Stream>,
    /// Why no output is open, until somebody was told ([`Self::take_silence`]).
    silence: Option<String>,
    #[cfg(not(target_family = "wasm"))]
    selected_output_id: Option<String>,
    #[cfg(not(target_family = "wasm"))]
    selected_input_id: Option<String>,
    #[cfg(not(target_family = "wasm"))]
    mic_tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
    mic_enabled: bool,
}

impl std::fmt::Debug for AudioEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioEngine")
            .field("playback_active", &self.is_output_stream_active())
            .field(
                "playback_enabled",
                &self.playback_enabled.load(Ordering::Relaxed),
            )
            .field("mic_enabled", &self.mic_enabled)
            .finish()
    }
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioEngine {
    /// Initializes an [`AudioEngine`] and attempts to start the default OS output stream.
    ///
    /// Without one it takes the sound all the same, and [`Self::take_silence`] says why none is heard.
    #[must_use]
    pub fn new() -> Self {
        let mut engine = Self::new_headless();
        #[cfg(not(target_family = "wasm"))]
        engine.open_output_stream(None);
        engine
    }

    /// Creates a headless [`AudioEngine`] without opening OS audio devices (useful in unit tests).
    #[must_use]
    pub fn new_headless() -> Self {
        Self {
            playback: Arc::new(Mutex::new(PlaybackState::new())),
            playback_enabled: Arc::new(AtomicBool::new(true)),
            volume: 1.0,
            muted: false,
            #[cfg(not(target_family = "wasm"))]
            output_stream: None,
            #[cfg(not(target_family = "wasm"))]
            input_stream: None,
            silence: None,
            #[cfg(not(target_family = "wasm"))]
            selected_output_id: None,
            #[cfg(not(target_family = "wasm"))]
            selected_input_id: None,
            #[cfg(not(target_family = "wasm"))]
            mic_tx: None,
            mic_enabled: false,
        }
    }

    /// Returns `true` when an OS playback stream is actively running.
    #[must_use]
    pub const fn is_output_stream_active(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            self.output_stream.is_some()
        }
        #[cfg(target_family = "wasm")]
        {
            false
        }
    }

    /// Pushes an inbound encoded Opus [`AudioPacket`] into the adaptive jitter buffer.
    pub fn push_packet(&self, packet: AudioPacket) {
        self.playback.lock().jitter.push_packet(packet);
    }

    /// Applies a `0x09` congestion/audio-starvation pacing hint to the jitter buffer.
    pub fn on_pacing_hint(&self, hint: PathPacingHint) {
        self.playback.lock().jitter.on_pacing_hint(hint);
    }

    /// Enables or mutes remote audio playback.
    pub fn set_playback_enabled(&self, enabled: bool) {
        self.playback_enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.playback.lock().pcm_fifo.clear();
        }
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
        self.playback.lock().gain = if self.muted { 0.0 } else { self.volume };
    }

    /// Resets jitter buffer and Opus decoder state (for example on disconnect or reconnect).
    pub fn reset(&self) {
        self.playback.lock().reset();
    }

    /// Returns a diagnostic snapshot of the adaptive jitter buffer.
    #[must_use]
    pub fn jitter_stats(&self) -> JitterStats {
        self.playback.lock().jitter.stats()
    }

    /// Renders one 48 kHz stereo `f32` PCM buffer directly from the jitter buffer + Opus decoder
    /// (also used by deterministic unit tests without requiring an OS audio device).
    pub fn render_stereo_48k_f32(&self, out: &mut [f32]) {
        if !self.playback_enabled.load(Ordering::Relaxed) {
            out.fill(0.0);
            return;
        }
        self.playback
            .lock()
            .render_output_f32(out, OPUS_SAMPLE_RATE, 2);
    }

    /// Enables or disables microphone capture, forwarding encoded 48 kHz mono Opus frames to
    /// `mic_tx` when enabled.
    pub fn set_mic_enabled(
        &mut self,
        enabled: bool,
        mic_tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
    ) {
        self.mic_enabled = enabled;
        #[cfg(not(target_family = "wasm"))]
        {
            self.input_stream = None;
            self.mic_tx = if enabled { mic_tx } else { None };
            if enabled && let Some(tx) = self.mic_tx.clone() {
                let id = self.selected_input_id.clone();
                self.open_input_stream(id.as_deref(), tx);
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = mic_tx;
        }
    }

    /// Selects a specific OS output device by its [`cpal::DeviceId`] string and reopens playback.
    pub fn select_output_device(&mut self, device_id: &str) {
        #[cfg(not(target_family = "wasm"))]
        {
            self.selected_output_id = (!device_id.is_empty()).then(|| device_id.to_owned());
            self.output_stream = None;
            let id = self.selected_output_id.clone();
            self.open_output_stream(id.as_deref());
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = device_id;
        }
    }

    /// Why the sound of a session is not heard, once for each time that an output was to open and
    /// none did.
    pub fn take_silence(&mut self) -> Option<String> {
        self.silence.take()
    }

    /// Selects a specific OS input device by its [`cpal::DeviceId`] string and reopens mic capture
    /// if currently active.
    pub fn select_input_device(&mut self, device_id: &str) {
        #[cfg(not(target_family = "wasm"))]
        {
            self.selected_input_id = (!device_id.is_empty()).then(|| device_id.to_owned());
            if self.mic_enabled
                && let Some(tx) = self.mic_tx.clone()
            {
                self.input_stream = None;
                let id = self.selected_input_id.clone();
                self.open_input_stream(id.as_deref(), tx);
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = device_id;
        }
    }

    /// Opens the output `preferred_id` names, or the system's own, and keeps the reason where none
    /// opens.
    #[cfg(not(target_family = "wasm"))]
    fn open_output_stream(&mut self, preferred_id: Option<&str>) {
        match self.output_of(preferred_id) {
            Ok(stream) => {
                self.output_stream = Some(stream);
                self.silence = None;
            }
            Err(reason) => {
                log::warn!(target: "audio", "no sound output is open: {reason}");
                self.silence = Some(reason);
            }
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn output_of(&self, preferred_id: Option<&str>) -> Result<Stream, String> {
        let host = cpal::default_host();
        let device = preferred_id
            .and_then(|id| find_device_by_id_str(&host, id))
            .or_else(|| host.default_output_device());
        let device = device.ok_or("the system has no device for it")?;
        let (config, sample_format) =
            select_output_config(&device).map_err(|err| format!("{device}: {err}"))?;

        let rate = config.sample_rate;
        let channels = usize::from(config.channels);
        let playback = Arc::clone(&self.playback);
        let enabled = Arc::clone(&self.playback_enabled);

        let err_fn = |err: cpal::Error| {
            log::warn!(target: "audio", "output audio stream error: {err}");
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    if !enabled.load(Ordering::Relaxed) {
                        data.fill(0.0);
                        return;
                    }
                    playback.lock().render_output_f32(data, rate, channels);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => {
                let mut f32_buf = Vec::<f32>::new();
                device.build_output_stream(
                    config,
                    move |data: &mut [i16], _| {
                        if !enabled.load(Ordering::Relaxed) {
                            data.fill(0);
                            return;
                        }
                        if f32_buf.len() < data.len() {
                            f32_buf.resize(data.len(), 0.0);
                        }
                        playback.lock().render_output_f32(
                            &mut f32_buf[..data.len()],
                            rate,
                            channels,
                        );
                        for (dst, &src) in data.iter_mut().zip(f32_buf.iter()) {
                            *dst = (src.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
                        }
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::U16 => {
                let mut f32_buf = Vec::<f32>::new();
                device.build_output_stream(
                    config,
                    move |data: &mut [u16], _| {
                        if !enabled.load(Ordering::Relaxed) {
                            data.fill(u16::MAX / 2);
                            return;
                        }
                        if f32_buf.len() < data.len() {
                            f32_buf.resize(data.len(), 0.0);
                        }
                        playback.lock().render_output_f32(
                            &mut f32_buf[..data.len()],
                            rate,
                            channels,
                        );
                        for (dst, &src) in data.iter_mut().zip(f32_buf.iter()) {
                            let norm = (src.clamp(-1.0, 1.0) + 1.0) * 0.5;
                            *dst = (norm * f32::from(u16::MAX)) as u16;
                        }
                    },
                    err_fn,
                    None,
                )
            }
            other => return Err(format!("{device} takes {other} alone")),
        }
        .map_err(|err| format!("{device}: {err}"))?;

        stream.play().map_err(|err| format!("{device}: {err}"))?;
        log::debug!(
            target: "audio",
            "audio output active on {device} ({rate} Hz, {channels} ch)"
        );
        Ok(stream)
    }

    #[cfg(not(target_family = "wasm"))]
    fn open_input_stream(
        &mut self,
        preferred_id: Option<&str>,
        mic_tx: tokio::sync::mpsc::Sender<Bytes>,
    ) {
        let host = cpal::default_host();
        let device = preferred_id
            .and_then(|id| find_device_by_id_str(&host, id))
            .or_else(|| host.default_input_device());
        let Some(device) = device else {
            log::debug!(target: "audio", "no OS microphone device available");
            return;
        };

        let Ok(default_cfg) = device.default_input_config() else {
            return;
        };
        let sample_format = default_cfg.sample_format();
        let in_rate = default_cfg.sample_rate();
        let in_channels = usize::from(default_cfg.channels()).max(1);
        let config: StreamConfig = default_cfg.into();

        let Ok(mut encoder) = OpusMicEncoder::new_48k_mono(OPUS_DEFAULT_MIC_BITRATE) else {
            return;
        };
        let mut mono_48k = Vec::<f32>::with_capacity(OPUS_FRAME_SAMPLES_20MS * 2);
        let mut phase: f64 = 0.0;
        let ratio = f64::from(OPUS_SAMPLE_RATE) / f64::from(in_rate.max(1));

        let err_fn = |err: cpal::Error| {
            log::warn!(target: "audio", "microphone stream error: {err}");
        };

        let mut push_mono_sample = move |sample: f32| {
            if in_rate == OPUS_SAMPLE_RATE {
                mono_48k.push(sample);
            } else {
                phase += ratio;
                while phase >= 1.0 {
                    mono_48k.push(sample);
                    phase -= 1.0;
                }
            }
            while mono_48k.len() >= OPUS_FRAME_SAMPLES_20MS {
                let frame: Vec<f32> = mono_48k.drain(..OPUS_FRAME_SAMPLES_20MS).collect();
                if let Ok(packet) = encoder.encode_f32_to_bytes(&frame) {
                    let _ = mic_tx.try_send(packet);
                }
            }
        };

        let stream_res = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                config,
                move |data: &[f32], _| {
                    for chunk in data.chunks(in_channels) {
                        let sum: f32 = chunk.iter().copied().sum();
                        push_mono_sample(sum / (chunk.len().max(1) as f32));
                    }
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                config,
                move |data: &[i16], _| {
                    for chunk in data.chunks(in_channels) {
                        let sum: f32 = chunk
                            .iter()
                            .map(|&s| f32::from(s) / f32::from(i16::MAX))
                            .sum();
                        push_mono_sample(sum / (chunk.len().max(1) as f32));
                    }
                },
                err_fn,
                None,
            ),
            _ => return,
        };

        if let Ok(stream) = stream_res
            && stream.play().is_ok()
        {
            self.input_stream = Some(stream);
        }
    }
}

/// Enumerates host audio input and output devices for `selkies-ui`'s device selector.
///
/// Always succeeds and returns empty lists if the OS audio daemon is unavailable.
#[must_use]
pub fn enumerate_audio_devices() -> AudioDevicesState {
    #[cfg(not(target_family = "wasm"))]
    {
        let host = cpal::default_host();
        let mut state = AudioDevicesState::default();

        if let Ok(outputs) = host.output_devices() {
            for dev in outputs {
                let label = dev.to_string();
                let id = dev
                    .id()
                    .map(|id| id.to_string())
                    .unwrap_or_else(|_| label.clone());
                state.outputs.push(AudioDeviceEntry { id, label });
            }
        }
        if let Some(def) = host.default_output_device() {
            state.selected_output = def
                .id()
                .map(|id| id.to_string())
                .unwrap_or_else(|_| def.to_string());
        }

        if let Ok(inputs) = host.input_devices() {
            for dev in inputs {
                let label = dev.to_string();
                let id = dev
                    .id()
                    .map(|id| id.to_string())
                    .unwrap_or_else(|_| label.clone());
                state.inputs.push(AudioDeviceEntry { id, label });
            }
        }
        if let Some(def) = host.default_input_device() {
            state.selected_input = def
                .id()
                .map(|id| id.to_string())
                .unwrap_or_else(|_| def.to_string());
        }
        state
    }
    #[cfg(target_family = "wasm")]
    {
        AudioDevicesState::default()
    }
}

#[cfg(not(target_family = "wasm"))]
fn find_device_by_id_str(host: &cpal::Host, id_str: &str) -> Option<Device> {
    if let Ok(parsed_id) = id_str.parse::<cpal::DeviceId>()
        && let Some(dev) = host.device_by_id(&parsed_id)
    {
        return Some(dev);
    }
    host.devices().ok()?.find(|d| d.to_string() == id_str)
}

#[cfg(not(target_family = "wasm"))]
fn select_output_config(device: &Device) -> Result<(StreamConfig, SampleFormat), cpal::Error> {
    // Prefer native 48 kHz stereo f32 when supported by the device.
    if let Ok(configs) = device.supported_output_configs() {
        for range in configs {
            if range.channels() == 2
                && range.sample_format() == SampleFormat::F32
                && range.contains_rate(OPUS_SAMPLE_RATE)
            {
                let chosen = range.with_sample_rate(OPUS_SAMPLE_RATE);
                return Ok((
                    StreamConfig {
                        channels: chosen.channels(),
                        sample_rate: chosen.sample_rate(),
                        buffer_size: BufferSize::Default,
                    },
                    SampleFormat::F32,
                ));
            }
        }
    }

    let def = device.default_output_config()?;
    let fmt = def.sample_format();
    Ok((def.into(), fmt))
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use selkies_client_core::audio::OpusMicEncoder;

    use super::*;

    #[test]
    fn a_missing_output_is_told_once() {
        let mut engine = AudioEngine::new_headless();
        assert_eq!(engine.take_silence(), None);
        engine.silence = Some("no device".to_owned());
        assert_eq!(engine.take_silence().as_deref(), Some("no device"));
        assert_eq!(engine.take_silence(), None);
    }

    #[test]
    fn headless_audio_engine_decodes_opus_packets_and_conceals_underruns() {
        let engine = AudioEngine::new_headless();
        let mut enc = OpusMicEncoder::new_48k_stereo(128_000).expect("stereo encoder");

        // Push 2 stereo 20 ms 440 Hz packets to satisfy the 40 ms jitter buffer target.
        for idx in 0..2 {
            let mut pcm = Vec::with_capacity(OPUS_FRAME_SAMPLES_20MS * 2);
            for i in 0..OPUS_FRAME_SAMPLES_20MS {
                let t = ((idx * OPUS_FRAME_SAMPLES_20MS + i) as f32) / (OPUS_SAMPLE_RATE as f32);
                let s = (TAU * 440.0 * t).sin() * 0.5;
                pcm.push(s);
                pcm.push(s);
            }
            let opus = enc.encode_f32_to_bytes(&pcm).expect("encode opus");
            engine.push_packet(AudioPacket {
                quiet: false,
                timestamp: Some(((idx + 1) * OPUS_FRAME_SAMPLES_20MS) as u32),
                opus,
            });
        }

        let mut out = vec![0.0f32; OPUS_FRAME_SAMPLES_20MS * 2 * 2];
        engine.render_stereo_48k_f32(&mut out);
        let energy: f32 = out.iter().map(|s| s * s).sum();
        assert!(energy > 1.0, "expected decoded tone energy, got {energy}");

        // Next pull with empty queue triggers Opus PLC concealment cleanly.
        let mut plc = vec![0.0f32; OPUS_FRAME_SAMPLES_20MS * 2];
        engine.render_stereo_48k_f32(&mut plc);
        assert!(plc.iter().all(|s| s.is_finite()));
        assert_eq!(engine.jitter_stats().underruns, 1);

        // Muting zeroes output deterministically.
        engine.set_playback_enabled(false);
        let mut muted = vec![1.0f32; 64];
        engine.render_stereo_48k_f32(&mut muted);
        assert!(muted.iter().all(|&s| s == 0.0));
    }
}
