/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The WASAPI sessions: what a render endpoint plays recorded in loopback for
//! [`AudioCapture`](crate::AudioCapture), and [`AudioPlayback`](crate::AudioPlayback) played into
//! one, each on the thread its handle started.
//!
//! A loopback stream delivers nothing while nothing plays, where a PulseAudio monitor delivers
//! silence. The capture therefore holds its stream to the clock ([`Timeline`]) and records the
//! pause as silence, so timestamps go on and a recording spans it.
//!
//! An endpoint is named by its endpoint ID. Without a name the default one is taken, and the
//! session moves when Windows makes another the default. A capture without a name records whatever
//! the system plays except this process instead, where Windows offers that ([`own_sound_left_out`]):
//! a microphone played here is then in no recording, whichever endpoint it goes to.

mod echo;

use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_NOT_FOUND, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, DEVICE_STATEMASK_ALL,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eAll,
    eMultimedia, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};
use windows::core::w;

use crate::capture::{DEVICE_WAIT_TRIES, RECONNECT_TRIES, START_TRIES};
use crate::{
    AudioCaptureSettings, AudioPlaybackSettings, Inner, PlayQueue, RunState, ST_IDLE, ST_RUNNING,
    StandingDepth,
};

/// How long a wait for the device lasts at most, and with it how long a stop goes unobserved.
const WAIT_MS: u32 = 20;
/// The endpoint buffer a capture asks for. What waits in it is only what this thread has not read
/// yet, so its size adds no latency, and a thread held up for less than this loses no sound.
const CAPTURE_BUFFER_MS: i32 = 200;
/// How often a session on the default endpoint asks whether it still is the default.
const DEFAULT_CHECK: Duration = Duration::from_secs(1);

/// COM on this thread, for as long as an interface of it is held: the last field of whatever
/// holds one, since fields drop in the order they are declared.
struct Com;

impl Com {
    fn new() -> Result<Self, String> {
        // SAFETY: paired with the CoUninitialize of the drop, on the same thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|e| format!("COM initialization failed: {e}"))?;
        Ok(Com)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: `new` initialized COM on this thread, which the worker never leaves.
        unsafe { CoUninitialize() };
    }
}

/// This thread's place among the audio threads of the system's multimedia scheduler, given back
/// on drop: what the raised priority of the worker is on Linux.
struct AudioPriority(HANDLE);

impl AudioPriority {
    /// `None` where the scheduler service refuses, and the thread runs as any other.
    fn raise() -> Option<Self> {
        let mut task = 0;
        // SAFETY: the task name is a NUL-terminated literal, and `task` outlives the call.
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }
            .ok()
            .map(AudioPriority)
    }
}

impl Drop for AudioPriority {
    fn drop(&mut self) {
        // SAFETY: the handle `raise` was given, returned once on the same thread.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// An auto-reset event the audio engine signals once a period.
struct Event(HANDLE);

impl Event {
    fn new() -> Result<Self, String> {
        // SAFETY: an unnamed event with default attributes.
        unsafe { CreateEventW(None, false, false, None) }
            .map(Event)
            .map_err(|e| format!("event unavailable: {e}"))
    }

    /// Wait for the engine's signal, at most [`WAIT_MS`].
    fn wait(&self) -> Result<(), String> {
        // SAFETY: the handle is this value's own and open.
        match unsafe { WaitForSingleObject(self.0, WAIT_MS) } {
            WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
            _ => Err(format!(
                "device wait failed: {}",
                windows::core::Error::from_thread()
            )),
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's own, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The sample type of a stream.
#[derive(Clone, Copy)]
enum Sample {
    F32,
    S16,
}

/// The format of a stream of `channels` interleaved, with the speaker each is: the order the
/// encoder takes surround in, which is that of the mask's bits.
fn wave_format(sample: Sample, rate: u32, channels: i32) -> WAVEFORMATEXTENSIBLE {
    let (bits, sub_format) = match sample {
        Sample::F32 => (32u16, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
        Sample::S16 => (16, KSDATAFORMAT_SUBTYPE_PCM),
    };
    let channels = channels as u16;
    let block = channels * (bits / 8);
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: bits,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: bits,
        },
        dwChannelMask: match channels {
            1 => 0x4,
            2 => 0x3,
            6 => 0x3f,
            8 => 0x63f,
            _ => 0,
        },
        SubFormat: sub_format,
    }
}

/// Why a session did not open.
struct OpenError {
    reason: String,
    /// The endpoint named is none of this system's: sooner a wrong name than one still to come, so
    /// a start waits for it only [`DEVICE_WAIT_TRIES`].
    absent: bool,
}

impl From<String> for OpenError {
    fn from(reason: String) -> Self {
        OpenError {
            reason,
            absent: false,
        }
    }
}

/// The render endpoint named, or the default one. A named one is taken from the list of all, with
/// its ID as Windows writes it: `GetDevice` takes one in capitals too, as the Device Manager shows
/// it, but no other program can play into an endpoint that is recorded under that.
fn endpoint(enumerator: &IMMDeviceEnumerator, name: Option<&str>) -> Result<IMMDevice, OpenError> {
    match name {
        Some(name) => {
            // SAFETY: calls on live interfaces.
            let named = unsafe {
                enumerator
                    .EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATEMASK_ALL))
                    .and_then(|all| {
                        (0..all.GetCount()?)
                            .filter_map(|index| all.Item(index).ok())
                            .find(|device| endpoint_id(device).eq_ignore_ascii_case(name))
                            .ok_or_else(|| ERROR_NOT_FOUND.to_hresult().into())
                    })
            };
            named.map_err(|e| OpenError {
                reason: format!("no audio endpoint '{name}': {e}"),
                absent: true,
            })
        }
        // SAFETY: a call on a live interface.
        None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) }
            .map_err(|e| format!("no default audio endpoint: {e}").into()),
    }
}

/// An endpoint's ID, empty where it cannot be read.
fn endpoint_id(device: &IMMDevice) -> String {
    // SAFETY: the string is the callee's allocation, read once and freed here.
    unsafe {
        let Ok(id) = device.GetId() else {
            return String::new();
        };
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0.cast()));
        text
    }
}

/// The device enumerator.
fn enumerator() -> Result<IMMDeviceEnumerator, String> {
    // SAFETY: COM is initialized on the threads that call this.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| format!("no audio device enumerator: {e}"))
}

/// Whether a capture of `channels` without a `device` leaves out what this process plays. The answer
/// is one opened stream, asked for once, and not the version: build 19045 opens one, though Microsoft
/// names 20348 as the first. Where none opens, the default endpoint is recorded. Surround is always the
/// endpoint's own, whose speakers it has.
fn own_sound_left_out(device: Option<&str>, channels: i32) -> bool {
    static OFFERED: OnceLock<bool> = OnceLock::new();
    device.is_none()
        && channels <= 2
        && *OFFERED.get_or_init(|| {
            let format = wave_format(Sample::F32, 48_000, 2);
            let opened = echo::client()
                .map_err(|e| e.to_string())
                .and_then(|client| {
                    let enumerator = enumerator()?;
                    Stream::on(
                        client,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        &format,
                        CAPTURE_BUFFER_MS,
                        enumerator,
                        None,
                    )
                    .map_err(|e| e.reason)
                });
            if let Err(reason) = &opened {
                elog!(
                    "[pcmflux] The default endpoint is recorded, this process included: {reason}"
                );
            }
            opened.is_ok()
        })
}

/// The render endpoint a client's microphone is to be played into, for
/// [`AudioPlaybackSettings::device_name`], while a capture of `channels` records `captured`, the
/// default endpoint without a name: `None` where the only one left is the one that is recorded,
/// which would send every client its own voice back. A virtual cable is found by itself; it is
/// looked for when this is called, so a playback already open stays where it is.
///
/// # Errors
/// [`Error::Start`](crate::Error::Start) where the system has no endpoint.
pub fn microphone_endpoint(
    captured: Option<&str>,
    channels: i32,
) -> Result<Option<String>, crate::Error> {
    let none = |reason: String| crate::Error::Start(reason);
    let _com = Com::new().map_err(none)?;
    let enumerator = enumerator().map_err(none)?;
    let default = endpoint(&enumerator, None)
        .map(|device| endpoint_id(&device))
        .map_err(|e| none(e.reason))?;
    let recorded = match captured {
        Some(name) => name,
        None if own_sound_left_out(None, channels) => "",
        None => &default,
    };
    let cables = echo::cables(&enumerator);
    Ok(echo::choose(&cables, recorded, &default).map(str::to_string))
}

/// A stream on a render endpoint, stopped when dropped.
struct Stream {
    /// Before the event it signals, so that it is gone when that closes.
    client: IAudioClient,
    event: Event,
    enumerator: IMMDeviceEnumerator,
    /// The ID of its endpoint; empty where it records them all.
    endpoint: String,
    /// The default endpoint this stream follows; `None` for one opened by name.
    follows: Option<String>,
    checked: Instant,
}

impl Stream {
    /// A shared-mode stream of the endpoint `name` names, or the default one.
    fn open(
        name: Option<&str>,
        flags: u32,
        format: &WAVEFORMATEXTENSIBLE,
        latency_ms: i32,
    ) -> Result<Self, OpenError> {
        let enumerator = enumerator()?;
        let device = endpoint(&enumerator, name)?;
        let follows = name.is_none().then(|| endpoint_id(&device));
        // SAFETY: a call on a live interface.
        let client = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("audio client unavailable: {e}"))?;
        let mut stream = Self::on(client, flags, format, latency_ms, enumerator, follows)?;
        stream.endpoint = endpoint_id(&device);
        Ok(stream)
    }

    /// A stream of `client` in `format`, which the engine converts to its own mix format, opened
    /// and not yet started.
    fn on(
        client: IAudioClient,
        flags: u32,
        format: &WAVEFORMATEXTENSIBLE,
        latency_ms: i32,
        enumerator: IMMDeviceEnumerator,
        follows: Option<String>,
    ) -> Result<Self, OpenError> {
        // SAFETY: calls on a live interface, with arguments that outlive them.
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    i64::from(if latency_ms > 0 { latency_ms } else { 20 }) * 10_000,
                    0,
                    &raw const format.Format,
                    None,
                )
                .map_err(|e| format!("audio stream refused: {e}"))?;
            let event = Event::new()?;
            client
                .SetEventHandle(event.0)
                .map_err(|e| format!("audio event refused: {e}"))?;
            Ok(Stream {
                client,
                event,
                enumerator,
                endpoint: String::new(),
                follows,
                checked: Instant::now(),
            })
        }
    }

    /// Whether the endpoint this stream follows is the default no more.
    fn moved(&mut self) -> bool {
        let Some(follows) = &self.follows else {
            return false;
        };
        if self.checked.elapsed() < DEFAULT_CHECK {
            return false;
        }
        self.checked = Instant::now();
        endpoint(&self.enumerator, None).is_ok_and(|now| endpoint_id(&now) != *follows)
    }

    fn start(&self) -> Result<(), String> {
        // SAFETY: a call on a live interface.
        unsafe { self.client.Start() }.map_err(|e| format!("audio stream start failed: {e}"))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: a call on a live interface.
        let _ = unsafe { self.client.Stop() };
    }
}

/// Where a stream stands against the clock: how much silence a pause is to be recorded as.
struct Timeline {
    /// When the stream started, moved on by the time the machine slept.
    started: Instant,
    /// When this was last asked or told anything.
    seen: Instant,
    /// When the last packet came.
    heard: Instant,
    rate: u32,
    /// Samples per channel recorded so far.
    recorded: u64,
}

impl Timeline {
    /// How long no packet comes before that is a pause and no late packet, and how far behind the
    /// clock its silence then stays, for the packets that end it.
    const SLACK: Duration = Duration::from_millis(60);
    /// The capture thread looks every [`WAIT_MS`]. Not having looked for longer than this, it slept
    /// with the machine, through which the clock ran and nothing played.
    const ASLEEP: Duration = Duration::from_secs(2);

    fn new(started: Instant, rate: u32) -> Self {
        Timeline {
            started,
            seen: started,
            heard: started,
            rate,
            recorded: 0,
        }
    }

    /// Leave a sleep of the machine out of the stream's time.
    fn look(&mut self, now: Instant) {
        let away = now.saturating_duration_since(self.seen);
        self.seen = now;
        if away > Self::ASLEEP {
            self.started += away;
        }
    }

    /// A packet of `samples` per channel came.
    fn packet(&mut self, now: Instant, samples: u32) {
        self.look(now);
        self.heard = now;
        self.recorded += u64::from(samples);
    }

    /// The silence due at `now`, in samples per channel, counted as recorded.
    fn silence_due(&mut self, now: Instant) -> u64 {
        self.look(now);
        if now.saturating_duration_since(self.heard) < Self::SLACK {
            return 0;
        }
        let played = now
            .saturating_duration_since(self.started)
            .saturating_sub(Self::SLACK);
        let due = (played.as_nanos() * u128::from(self.rate) / 1_000_000_000) as u64;
        let missing = due.saturating_sub(self.recorded);
        self.recorded += missing;
        missing
    }
}

/// One loopback recording.
struct CaptureSession {
    capture: IAudioCaptureClient,
    stream: Stream,
    timeline: Timeline,
    /// Bytes of one sample of every channel.
    block: usize,
    silence: Vec<u8>,
    _com: Com,
}

impl CaptureSession {
    /// A started recording of the endpoint the settings name, or of all that others play.
    fn open(settings: &AudioCaptureSettings) -> Result<Self, OpenError> {
        let com = Com::new()?;
        let format = wave_format(Sample::F32, settings.sample_rate, settings.channels);
        let name = settings.device_name.as_deref();
        let (flags, latency) = (
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            settings.latency_ms.max(CAPTURE_BUFFER_MS),
        );
        let stream = if own_sound_left_out(name, settings.channels) {
            let client = echo::client().map_err(|e| format!("audio client unavailable: {e}"))?;
            Stream::on(client, flags, &format, latency, enumerator()?, None)
        } else {
            Stream::open(name, flags, &format, latency)
        }?;
        // SAFETY: a call on a live interface.
        let capture = unsafe { stream.client.GetService() }
            .map_err(|e| format!("audio capture unavailable: {e}"))?;
        stream.start()?;
        Ok(CaptureSession {
            capture,
            stream,
            timeline: Timeline::new(Instant::now(), settings.sample_rate),
            block: usize::from(format.Format.nBlockAlign),
            silence: Vec::new(),
            _com: com,
        })
    }

    /// Wait for the device and hand `feed` every packet it holds, or the silence of a pause.
    fn read(&mut self, mut feed: impl FnMut(&[u8])) -> Result<(), String> {
        self.stream.event.wait()?;
        let lost = |e: windows::core::Error| format!("audio capture read failed: {e}");
        let mut any = false;
        // SAFETY: the engine's buffer is read between GetBuffer and its ReleaseBuffer, within
        // the frames it says it holds.
        unsafe {
            while self.capture.GetNextPacketSize().map_err(lost)? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(lost)?;
                let bytes = frames as usize * self.block;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    feed(zeros(&mut self.silence, bytes));
                } else {
                    feed(std::slice::from_raw_parts(data, bytes));
                }
                self.capture.ReleaseBuffer(frames).map_err(lost)?;
                self.timeline.packet(Instant::now(), frames);
                any = true;
            }
        }
        if !any {
            let missing = self.timeline.silence_due(Instant::now()) as usize * self.block;
            if missing > 0 {
                feed(zeros(&mut self.silence, missing));
            }
        }
        Ok(())
    }
}

/// `len` zero bytes, `held` grown to have them.
fn zeros(held: &mut Vec<u8>, len: usize) -> &[u8] {
    if held.len() < len {
        held.resize(len, 0);
    }
    &held[..len]
}

/// The sessions of one run: opened, held, and brought back with a growing pause between tries.
struct Attempts {
    tries: u32,
    connected: bool,
}

impl Attempts {
    fn new() -> Self {
        Attempts {
            tries: 0,
            connected: false,
        }
    }

    /// A session is up; the first publishes `ST_RUNNING`.
    fn opened(&mut self, inner: &Inner) {
        self.tries = 0;
        if !self.connected {
            self.connected = true;
            inner.started_ok.store(true, Ordering::Release);
            inner.start_state.store(ST_RUNNING, Ordering::Release);
        }
    }

    /// An attempt failed: pause, or give up with the reason where the budget is spent.
    fn failed(&mut self, inner: &Inner, what: &str, error: &OpenError) -> Result<(), String> {
        self.tries += 1;
        let reason = &error.reason;
        let (cap, goal) = match (self.connected, error.absent) {
            (true, _) => (RECONNECT_TRIES, "stay connected"),
            (false, true) => (DEVICE_WAIT_TRIES, "connect"),
            (false, false) => (START_TRIES, "connect"),
        };
        if self.tries >= cap {
            return Err(format!(
                "audio {what} could not {goal} (last error: {reason}); stopping."
            ));
        }
        let pause = Duration::from_millis((250 << (self.tries - 1).min(5)).min(5000));
        elog!(
            "[pcmflux] audio {what}: {reason}; retry {}/{cap} in {} ms",
            self.tries,
            pause.as_millis()
        );
        let until = Instant::now() + pause;
        while Instant::now() < until && !inner.stop_pending() {
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}

/// Record what the endpoint plays into `run` until a stop is pending, then hand back what closes
/// the session, or say why it cannot go on.
pub(crate) fn capture_sessions(
    run: &mut RunState<'_>,
    settings: &AudioCaptureSettings,
) -> Result<impl FnOnce() + use<>, String> {
    let inner = run.inner;
    let _priority = AudioPriority::raise();
    let mut attempts = Attempts::new();
    let mut last_log = Instant::now();
    let mut session: Option<CaptureSession> = None;
    while !inner.stop_pending() {
        let Some(active) = session.as_mut() else {
            match CaptureSession::open(settings) {
                Ok(open) => {
                    attempts.opened(inner);
                    elog!(
                        "[pcmflux] Recording what plays: {}, {} Hz, {} channels, {} kbps",
                        settings.device_name.as_ref().map_or(
                            if own_sound_left_out(None, settings.channels) {
                                "all but this process"
                            } else {
                                "the default endpoint"
                            },
                            |_| &open.stream.endpoint
                        ),
                        settings.sample_rate,
                        settings.channels,
                        settings.opus_bitrate / 1000
                    );
                    session = Some(open);
                }
                Err(error) => attempts.failed(inner, "capture", &error)?,
            }
            continue;
        };
        let lost = match active.read(|pcm| run.feed(pcm)) {
            Err(reason) => Some(reason),
            Ok(()) => active
                .stream
                .moved()
                .then(|| "the default endpoint changed".to_string()),
        };
        if let Some(reason) = lost {
            elog!("[pcmflux] audio capture: {reason}; reopening the session.");
            session = None;
            // What the frame holds is from before the gap; see the PulseAudio sessions.
            run.pcm_fill_bytes = 0;
            let at = run.coder.total_samples_processed;
            run.emit_quiet(at);
        }
        run.log_status(&mut last_log);
    }
    Ok(move || drop(session))
}

/// One playback into an endpoint.
struct PlaybackSession {
    render: IAudioRenderClient,
    stream: Stream,
    /// The endpoint buffer, in samples per channel.
    room: u32,
    /// Whether the buffer ran dry and fills up to a quarter before it plays again.
    dry: bool,
    _com: Com,
}

impl PlaybackSession {
    /// A started, still empty playback into the endpoint the settings name.
    fn open(settings: &AudioPlaybackSettings) -> Result<Self, OpenError> {
        let com = Com::new()?;
        let format = wave_format(Sample::S16, settings.sample_rate, settings.channels);
        let stream = Stream::open(
            settings.device_name.as_deref(),
            0,
            &format,
            settings.latency_ms,
        )?;
        // SAFETY: calls on live interfaces.
        let (render, room) = unsafe {
            (
                stream
                    .client
                    .GetService()
                    .map_err(|e| format!("audio playback unavailable: {e}"))?,
                stream
                    .client
                    .GetBufferSize()
                    .map_err(|e| format!("audio buffer size unavailable: {e}"))?,
            )
        };
        stream.start()?;
        Ok(PlaybackSession {
            render,
            stream,
            room,
            dry: true,
            _com: com,
        })
    }

    /// Fill what room the endpoint has from `queue`.
    fn write(
        &mut self,
        queue: &PlayQueue,
        standing: &mut StandingDepth,
        scratch: &mut Vec<u8>,
        block: usize,
    ) -> Result<(), String> {
        // A lost device may signal no more, so it is asked for its padding after a timeout too.
        self.stream.event.wait()?;
        let lost = |e: windows::core::Error| format!("audio playback write failed: {e}");
        // SAFETY: a call on a live interface.
        let queued = unsafe { self.stream.client.GetCurrentPadding() }.map_err(lost)?;
        self.dry |= queued == 0;
        if self.dry {
            let waiting = queue.buf.lock().unwrap_or_else(|e| e.into_inner()).len();
            if waiting < self.room as usize / 4 * block {
                return Ok(());
            }
            self.dry = false;
        }
        let room = self.room.saturating_sub(queued) as usize * block;
        let left = queue.drain_upto(room, scratch);
        let frames = (scratch.len() / block) as u32;
        if frames > 0 {
            // SAFETY: the engine hands out `frames` of `block` bytes, which is what is copied.
            unsafe {
                let to = self.render.GetBuffer(frames).map_err(lost)?;
                std::ptr::copy_nonoverlapping(scratch.as_ptr(), to, frames as usize * block);
                self.render.ReleaseBuffer(frames, 0).map_err(lost)?;
            }
        }
        if let Some(cut) = standing.after_drain(scratch.len(), left) {
            queue.splice_head(cut, standing.keep);
        }
        Ok(())
    }
}

/// Drive one whole microphone playback on the playback thread, the mirror of the capture.
pub(crate) fn playback_run(inner: &Inner, settings: &AudioPlaybackSettings, queue: &PlayQueue) {
    inner
        .debug_logging
        .store(settings.debug_logging, Ordering::Relaxed);
    match playback_sessions(inner, settings, queue) {
        Err(reason) => inner.fail(reason),
        Ok(()) => {
            inner.started_ok.store(false, Ordering::Release);
            inner.start_state.store(ST_IDLE, Ordering::Release);
        }
    }
}

/// Play `queue` into the endpoint until a stop is pending, or say why it cannot go on.
fn playback_sessions(
    inner: &Inner,
    settings: &AudioPlaybackSettings,
    queue: &PlayQueue,
) -> Result<(), String> {
    let _priority = AudioPriority::raise();
    let block = settings.channels as usize * 2;
    let mut standing = StandingDepth::new(settings.sample_rate as usize * block, block);
    let mut scratch = Vec::new();
    let mut attempts = Attempts::new();
    let mut session: Option<PlaybackSession> = None;
    while !inner.stop_pending() {
        let Some(active) = session.as_mut() else {
            match PlaybackSession::open(settings) {
                Ok(open) => {
                    if attempts.connected {
                        // What queued up during the outage would only play as delay.
                        queue.clear();
                        standing.reset();
                    }
                    attempts.opened(inner);
                    session = Some(open);
                }
                Err(error) => attempts.failed(inner, "playback", &error)?,
            }
            continue;
        };
        let lost = match active.write(queue, &mut standing, &mut scratch, block) {
            Err(reason) => Some(reason),
            Ok(()) => active
                .stream
                .moved()
                .then(|| "the default endpoint changed".to_string()),
        };
        if let Some(reason) = lost {
            elog!("[pcmflux] audio playback: {reason}; reopening the session.");
            session = None;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_is_float_with_a_speaker_for_every_channel() {
        // Front pair, center, LFE, back pair, side pair, as `downmix_stereo` and the encoder read.
        for (channels, speakers) in [(1, 0x4), (2, 0x3), (6, 0x3f), (8, 0x63f)] {
            let format = wave_format(Sample::F32, 48_000, channels);
            assert_eq!(
                { format.Format.nBlockAlign },
                channels as u16 * size_of::<f32>() as u16
            );
            assert_eq!({ format.SubFormat }, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
            assert_eq!({ format.dwChannelMask }, speakers);
        }
    }

    #[test]
    #[ignore = "requires a WASAPI render endpoint"]
    fn an_endpoint_named_in_capitals_is_opened_under_its_own_id() {
        let _com = Com::new().expect("COM");
        let enumerator = enumerator().expect("the enumerator");
        let id = |name| match endpoint(&enumerator, name) {
            Ok(device) => endpoint_id(&device),
            Err(e) => panic!("{}", e.reason),
        };
        let own = id(None);
        assert_eq!(id(Some(&own.to_ascii_uppercase())), own);
    }

    #[test]
    fn a_sleep_of_the_machine_is_no_pause() {
        let start = Instant::now();
        let mut timeline = Timeline::new(start, 48_000);
        assert_eq!(
            timeline.silence_due(start + Duration::from_millis(560)),
            24_000
        );
        let woke = start + Duration::from_secs(8 * 3600);
        assert_eq!(timeline.silence_due(woke), 0);
        assert_eq!(
            timeline.silence_due(woke + Duration::from_millis(100)),
            4_800
        );
    }

    #[test]
    fn a_pause_is_recorded_as_silence_and_a_late_packet_is_not() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut timeline = Timeline::new(start, 48_000);
        assert_eq!(timeline.silence_due(at(40)), 0);
        // A stream that runs behind the clock is late, and no silence goes into its sound.
        timeline.packet(at(400), 480);
        assert_eq!(timeline.silence_due(at(450)), 0);
        // One that stopped is brought up to it.
        assert_eq!(timeline.silence_due(at(1060)), 48_000 - 480);
        assert_eq!(timeline.silence_due(at(1080)), 960);
        timeline.packet(at(1090), 48_000);
        assert_eq!(timeline.silence_due(at(2060)), 0);
    }
}
