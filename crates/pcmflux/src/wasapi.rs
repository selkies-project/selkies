/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Windows audio backend: WASAPI render and capture clients driving the same encoder,
//! RED framing, delivery ring, and playback queue the PulseAudio backend uses. Only the sound
//! server at the two ends differs; the wire format and the lifecycle contract are shared.
//!
//! Each worker thread initializes COM itself and holds its device interfaces for the whole run.
//! Capture waits on the client's event handle, so stop is observed within one buffer period
//! rather than on a poll. Playback fills the render buffer from the drop-oldest queue, which
//! sheds a backlog the way the PulseAudio backend's standing-depth trim does.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, EDataFlow,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    WAVEFORMATEX, eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::{CreateEventA, WaitForSingleObject};
use windows::core::GUID;

use super::coder::FrameCoder;
use super::{
    AudioFrame, AudioSink, DeliveryRing, DeliveryThread, Inner, MAX_OPUS_PACKET, PcmEncoder,
    PlayQueue, PoolTaker, RED_PREFIX_MAX, RunState, ST_IDLE, ST_RUNNING, StandingDepth, gettid,
    multiopus_layout,
};

/// `CLSID_MMDeviceEnumerator`, which the generated bindings do not name.
const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xBCDE0395_E52F_467C_8E3D_C4579291692E);

/// One hundred nanoseconds in a WASAPI buffer duration.
const HNS_PER_MS: i64 = 10_000;
/// Longest a device wait may hold up its stop before the worker owns its exit again.
const DEVICE_WAIT_MS: u32 = 200;
/// How long a fresh capture or playback session is given to come up before the worker gives up.
const OPEN_TRIES: usize = 12;
/// How long a lost device may stay away before the worker reports a failure.
const RECONNECT_TRIES: usize = 40;

/// COM ownership: initialize once per worker thread and uninitialize on drop, after every
/// device interface the worker holds has been dropped.
struct Com;
impl Com {
    fn new() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|e| format!("COM initialization failed: {e:?}"))?;
        Ok(Com)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// A 16-bit PCM format descriptor for a capture or render client.
fn wave_format(sample_rate: u32, channels: i32) -> WAVEFORMATEX {
    let block = (channels as u16) * 2;
    WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: channels as u16,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// Open the default audio endpoint of `flow`, or the endpoint whose id is `name` when one is
/// named. A name that does not resolve falls back to the default, the way an unset
/// `device_name` selects it: the server names a virtual device where one exists and otherwise
/// asks for whatever the host owns.
fn endpoint(flow: EDataFlow, name: Option<&str>) -> Result<IMMDevice, String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&CLSID_MMDEVICE_ENUMERATOR, None, CLSCTX_ALL) }
            .map_err(|e| format!("no WASAPI device enumerator: {e:?}"))?;
    if let Some(name) = name
        && !name.is_empty()
    {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let id = windows::core::PCWSTR::from_raw(wide.as_ptr());
        if let Ok(device) = unsafe { enumerator.GetDevice(id) } {
            return Ok(device);
        }
    }
    unsafe { enumerator.GetDefaultAudioEndpoint(flow, eMultimedia) }
        .map_err(|e| format!("no default WASAPI endpoint: {e:?}"))
}

/// How long the client is alive but no data arrives. A bounded wait lets the worker's stop
/// state finish a run instead of leaving `AudioCapture::stop` or `AudioPlayback::stop` blocked
/// on a silent or removed endpoint.
fn event_ready(event: HANDLE) -> Result<bool, String> {
    let status = unsafe { WaitForSingleObject(event, DEVICE_WAIT_MS) };
    if status == WAIT_OBJECT_0 {
        Ok(true)
    } else if status == WAIT_TIMEOUT {
        Ok(false)
    } else {
        Err(format!("WASAPI event wait failed: {status:?}"))
    }
}

/// A capture session: the client, its capture client, the buffer-ready event, and the frame
/// size of the buffer in samples. The event is signaled when captured frames are available.
struct CaptureSession {
    _com: Com,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
    block_align: usize,
}

impl CaptureSession {
    fn open(
        name: Option<&str>,
        sample_rate: u32,
        channels: i32,
        latency_ms: i32,
    ) -> Result<Self, String> {
        let com = Com::new()?;
        // Desktop audio is what the render endpoint plays, captured through WASAPI loopback,
        // the Windows equivalent of the PulseAudio monitor source the Linux backend records.
        let device = endpoint(eRender, name)?;
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("WASAPI capture client unavailable: {e:?}"))?;
        let format = wave_format(sample_rate, channels);
        let duration = if latency_ms > 0 {
            i64::from(latency_ms) * HNS_PER_MS
        } else {
            20 * HNS_PER_MS
        };
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                duration,
                0,
                &format,
                None,
            )
        }
        .map_err(|e| format!("WASAPI capture initialize failed: {e:?}"))?;
        let event = unsafe { CreateEventA(None, false, false, None) }
            .map_err(|e| format!("WASAPI capture event failed: {e:?}"))?;
        unsafe { client.SetEventHandle(event) }
            .map_err(|e| format!("WASAPI capture event registration failed: {e:?}"))?;
        let capture: IAudioCaptureClient = unsafe { client.GetService() }
            .map_err(|e| format!("WASAPI capture service unavailable: {e:?}"))?;
        unsafe { client.Start() }.map_err(|e| format!("WASAPI capture start failed: {e:?}"))?;
        Ok(Self {
            _com: com,
            client,
            capture,
            event,
            block_align: format.nBlockAlign as usize,
        })
    }

    /// Wait for one buffer period and return the captured PCM bytes. An empty slice is an
    /// underrun, which the caller treats as a gap rather than an error.
    fn read(&self) -> Result<Vec<u8>, String> {
        if !event_ready(self.event)? {
            return Ok(Vec::new());
        }
        let mut ptr = std::ptr::null_mut();
        let mut frames = 0u32;
        let mut flags = 0u32;
        unsafe {
            self.capture
                .GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)
        }
        .map_err(|e| format!("WASAPI capture read failed: {e:?}"))?;
        let bytes = if ptr.is_null() || frames == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(ptr, frames as usize * self.block_align) }.to_vec()
        };
        unsafe { self.capture.ReleaseBuffer(frames) }
            .map_err(|e| format!("WASAPI capture release failed: {e:?}"))?;
        let _ = flags;
        Ok(bytes)
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// A playback session: the client, its render client, and the event that signals room in the
/// render buffer.
struct PlaybackSession {
    _com: Com,
    client: IAudioClient,
    render: IAudioRenderClient,
    event: HANDLE,
    buffer_frames: u32,
}

impl PlaybackSession {
    fn open(
        name: Option<&str>,
        sample_rate: u32,
        channels: i32,
        latency_ms: i32,
    ) -> Result<Self, String> {
        let com = Com::new()?;
        let device = endpoint(eRender, name)?;
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("WASAPI render client unavailable: {e:?}"))?;
        let format = wave_format(sample_rate, channels);
        let duration = i64::from(latency_ms.max(1)) * HNS_PER_MS;
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                duration,
                0,
                &format,
                None,
            )
        }
        .map_err(|e| format!("WASAPI render initialize failed: {e:?}"))?;
        let event = unsafe { CreateEventA(None, false, false, None) }
            .map_err(|e| format!("WASAPI render event failed: {e:?}"))?;
        unsafe { client.SetEventHandle(event) }
            .map_err(|e| format!("WASAPI render event registration failed: {e:?}"))?;
        let render: IAudioRenderClient = unsafe { client.GetService() }
            .map_err(|e| format!("WASAPI render service unavailable: {e:?}"))?;
        let buffer_frames = unsafe { client.GetBufferSize() }
            .map_err(|e| format!("WASAPI render buffer size unavailable: {e:?}"))?;
        unsafe { client.Start() }.map_err(|e| format!("WASAPI render start failed: {e:?}"))?;
        Ok(Self {
            _com: com,
            client,
            render,
            event,
            buffer_frames,
        })
    }
}

impl Drop for PlaybackSession {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Backoff between session attempts, capped at five seconds and observed in short steps so a
/// stop is never held up by a retry sleep.
fn backoff(inner: &Inner, tries: usize) {
    let wait = Duration::from_millis((250u64 * (1u64 << tries.min(4))).min(5000));
    let until = std::time::Instant::now() + wait;
    while std::time::Instant::now() < until && !inner.stop_pending() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Capture from WASAPI into the shared Opus encoder and delivery ring. The mirror of the
/// PulseAudio `capture_run`; everything below the device read is the same code.
pub(crate) fn capture_run(
    inner: &Arc<Inner>,
    settings: &super::AudioCaptureSettings,
    sink: Option<Arc<dyn AudioSink>>,
) {
    inner
        .opus_bitrate
        .store(settings.opus_bitrate, Ordering::Release);
    inner
        .use_silence_gate
        .store(settings.use_silence_gate, Ordering::Release);
    inner
        .debug_logging
        .store(settings.debug_logging, Ordering::Release);
    inner
        .emit_audio_header
        .store(!settings.omit_audio_header, Ordering::Release);

    let mut encoder = match PcmEncoder::new(
        settings.sample_rate,
        settings.channels,
        settings.use_vbr,
        settings.opus_bitrate,
        settings.opus_complexity,
    ) {
        Ok(e) => e,
        Err(e) => {
            inner.fail(format!("Opus encoder: {e}"));
            return;
        }
    };
    let lookahead = encoder.lookahead();
    let frame_size_per_channel =
        (f64::from(settings.sample_rate) * settings.frame_duration_ms / 1000.0) as usize;
    let channels = settings.channels as usize;

    let ring = Arc::new(DeliveryRing::new(8));
    let max_pkt = multiopus_layout(settings.channels).map_or(1, |(streams, _, _)| streams as usize)
        * MAX_OPUS_PACKET;
    let pool = Arc::new(super::BufferPool::new(RED_PREFIX_MAX + max_pkt));
    let delivery = match sink {
        None => {
            ring.close();
            None
        }
        Some(sink) => {
            let deliver_ring = Arc::clone(&ring);
            let deliver_pool = Arc::clone(&pool);
            let deliver_inner = Arc::clone(inner);
            let spawned = std::thread::Builder::new()
                .name("pcmflux-deliver".into())
                .spawn(move || {
                    deliver_inner.deliver_tid.store(gettid(), Ordering::Release);
                    while let Some((data, pts, channels)) = deliver_ring.pop() {
                        sink.frame(AudioFrame {
                            data,
                            pts,
                            channels,
                            pool: Some(Arc::clone(&deliver_pool)),
                        });
                    }
                    deliver_inner.deliver_tid.store(0, Ordering::Release);
                });
            match spawned {
                Ok(join) => Some(DeliveryThread {
                    ring: Arc::clone(&ring),
                    inner,
                    join: Some(join),
                }),
                Err(e) => {
                    inner.fail(format!("delivery thread: {e}"));
                    return;
                }
            }
        }
    };

    let mut run = RunState {
        inner,
        ring: &ring,
        coder: FrameCoder {
            encoder,
            frame_size_per_channel,
            channels,
            accum: vec![0f32; frame_size_per_channel * channels],
            pool: PoolTaker::new(Arc::clone(&pool)),
            red_history: std::collections::VecDeque::new(),
            red_spare: Vec::new(),
            red_distance: settings.red_distance.max(0) as usize,
            sounding: false,
            tail_sounding: false,
            lookahead: lookahead.max(0) as usize,
            companion: if channels > 2 {
                match PcmEncoder::new(
                    settings.sample_rate,
                    2,
                    settings.use_vbr,
                    settings.opus_bitrate,
                    settings.opus_complexity,
                ) {
                    Ok(e) => Some((e, vec![0f32; frame_size_per_channel * 2])),
                    Err(e) => {
                        elog!("[pcmflux] stereo companion unavailable: {e}");
                        None
                    }
                }
            } else {
                None
            },
            companion_bitrate: settings.opus_bitrate,
            total_samples_processed: 0,
            ogg: None,
            ogg_scale: 1,
        },
        pcm_fill_bytes: 0,
        first_sound_detected: false,
        current_applied_bitrate: settings.opus_bitrate,
        chunks_read: 0,
        chunks_silent: 0,
        chunks_encoded: 0,
        bytes_encoded: 0,
    };

    let mut session = None;
    let mut tries = 0usize;
    let mut ever_connected = false;
    while !inner.stop_pending() {
        if session.is_none() {
            match CaptureSession::open(
                settings.device_name.as_deref(),
                settings.sample_rate,
                settings.channels,
                settings.latency_ms,
            ) {
                Ok(open) => {
                    session = Some(open);
                    tries = 0;
                    if !ever_connected {
                        ever_connected = true;
                        inner.started_ok.store(true, Ordering::Release);
                        inner.start_state.store(ST_RUNNING, Ordering::Release);
                    }
                    elog!("[pcmflux] WASAPI capture open ({} ch).", settings.channels);
                }
                Err(e) => {
                    tries += 1;
                    if tries >= OPEN_TRIES {
                        inner.fail(e);
                        break;
                    }
                    backoff(inner, tries);
                    continue;
                }
            }
        }

        let Some(active) = session.as_ref() else {
            continue;
        };
        match active.read() {
            Ok(bytes) => {
                run.feed(&bytes);
                tries = 0;
            }
            Err(e) => {
                elog!("[pcmflux] WASAPI capture lost: {e}");
                session = None;
                tries += 1;
                if tries >= RECONNECT_TRIES {
                    inner.fail(e);
                    break;
                }
                backoff(inner, tries);
            }
        }
    }

    drop(session);
    drop(run);
    drop(delivery);
    if !inner.stop_pending() {
        inner.start_state.store(ST_IDLE, Ordering::Release);
    }
    inner.started_ok.store(false, Ordering::Release);
}

/// Play back mic packets from the shared drop-oldest queue through WASAPI. The decode and RED
/// recovery happen on the writer thread in `AudioPlayback`, so this loop only serves bytes.
pub(crate) fn playback_run(
    inner: &Inner,
    settings: &super::AudioPlaybackSettings,
    queue: &PlayQueue,
) {
    let block_align = (settings.channels as usize) * 2;
    let mut standing = StandingDepth::new(
        (u64::from(settings.sample_rate) * settings.channels as u64 * 2) as usize,
        block_align,
    );
    let mut scratch = Vec::new();

    let mut session = None;
    let mut tries = 0usize;
    let mut ever_connected = false;
    while !inner.stop_pending() {
        if session.is_none() {
            match PlaybackSession::open(
                settings.device_name.as_deref(),
                settings.sample_rate,
                settings.channels,
                settings.latency_ms,
            ) {
                Ok(open) => {
                    session = Some(open);
                    tries = 0;
                    if !ever_connected {
                        ever_connected = true;
                        inner.started_ok.store(true, Ordering::Release);
                        inner.start_state.store(ST_RUNNING, Ordering::Release);
                    }
                    queue.clear();
                    standing.reset();
                    elog!("[pcmflux] WASAPI playback open ({} ch).", settings.channels);
                }
                Err(e) => {
                    tries += 1;
                    if tries >= OPEN_TRIES {
                        inner.fail(e);
                        break;
                    }
                    backoff(inner, tries);
                    continue;
                }
            }
        }

        let Some(active) = session.as_ref() else {
            continue;
        };
        let ready = match event_ready(active.event) {
            Ok(ready) => ready,
            Err(e) => {
                elog!("[pcmflux] {e}");
                session = None;
                tries += 1;
                if tries >= RECONNECT_TRIES {
                    inner.fail(e);
                    break;
                }
                backoff(inner, tries);
                continue;
            }
        };
        if !ready {
            continue;
        }
        let padding = match unsafe { active.client.GetCurrentPadding() } {
            Ok(v) => v,
            Err(e) => {
                elog!("[pcmflux] WASAPI playback padding failed: {e:?}");
                session = None;
                tries += 1;
                if tries >= RECONNECT_TRIES {
                    inner.fail(format!("WASAPI playback padding: {e:?}"));
                    break;
                }
                backoff(inner, tries);
                continue;
            }
        };
        let room = active.buffer_frames.saturating_sub(padding);
        if room == 0 {
            continue;
        }
        let wanted = (room as usize) * block_align;
        scratch.clear();
        let left = queue.drain_upto(wanted, &mut scratch);
        if scratch.is_empty() {
            continue;
        }
        let frames = (scratch.len() / block_align) as u32;
        match unsafe { active.render.GetBuffer(frames) } {
            Ok(ptr) if !ptr.is_null() => {
                unsafe { std::ptr::copy_nonoverlapping(scratch.as_ptr(), ptr, scratch.len()) };
                if let Err(e) = unsafe { active.render.ReleaseBuffer(frames, 0) } {
                    elog!("[pcmflux] WASAPI playback release failed: {e:?}");
                    session = None;
                }
                if let Some(cut) = standing.after_drain(scratch.len(), left) {
                    queue.splice_head(cut, standing.keep);
                }
            }
            Ok(_) => {
                session = None;
            }
            Err(e) => {
                elog!("[pcmflux] WASAPI playback write failed: {e:?}");
                session = None;
                tries += 1;
                if tries >= RECONNECT_TRIES {
                    inner.fail(format!("WASAPI playback write: {e:?}"));
                    break;
                }
                backoff(inner, tries);
            }
        }
    }

    drop(session);
    if !inner.stop_pending() {
        inner.start_state.store(ST_IDLE, Ordering::Release);
    }
    inner.started_ok.store(false, Ordering::Release);
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::SetEvent;

    /// Track descriptions come from the encoder itself and retain the single- and multistream
    /// channel mappings the recorder needs ahead of the first packet.
    #[test]
    fn opus_stream_info_matches_the_encoder_and_channel_layout() {
        for channels in [1, 2, 6, 8] {
            let info = crate::opus_stream_info(&crate::AudioCaptureSettings {
                channels,
                ..Default::default()
            })
            .expect("Opus stream description");
            assert_eq!(usize::from(info.channels), channels as usize);
            assert!(info.pre_skip > 0);
            assert_eq!(info.input_sample_rate, 48_000);
            if channels > 2 {
                assert_eq!(info.mapping_family, 1);
                assert_eq!(info.mapping.len(), channels as usize + 2);
            } else {
                assert_eq!(info.mapping_family, 0);
                assert!(info.mapping.is_empty());
            }
        }
        for sample_rate in [8_000, 12_000, 16_000, 24_000, 48_000] {
            let settings = crate::AudioCaptureSettings {
                sample_rate,
                ..Default::default()
            };
            let mut encoder = PcmEncoder::new(sample_rate, 2, true, 128_000, None)
                .expect("reference Opus encoder");
            let expected =
                (encoder.lookahead().max(0) as u64 * u64::from(48_000 / sample_rate)) as u16;
            let info = crate::opus_stream_info(&settings).expect("Opus stream description");
            assert_eq!(info.pre_skip, expected);
        }
    }

    #[test]
    fn device_events_are_ready_without_an_infinite_wait() {
        let event = unsafe { CreateEventA(None, false, false, None) }.expect("test event");
        let started = std::time::Instant::now();
        assert!(!event_ready(event).expect("unsignaled wait"));
        assert!(started.elapsed() < Duration::from_secs(1));
        unsafe { SetEvent(event) }.expect("signal event");
        assert!(event_ready(event).expect("signaled wait"));
        unsafe {
            let _ = CloseHandle(event);
        }
    }

    #[test]
    #[ignore = "requires a Windows interactive render endpoint"]
    fn capture_reports_running_during_capture_and_stops_cleanly() {
        let capture = crate::AudioCapture::new();
        capture
            .start(&crate::AudioCaptureSettings::default(), None)
            .expect("WASAPI capture");
        assert!(capture.is_capturing());
        assert_eq!(capture.state(), crate::State::Running);
        let started = std::time::Instant::now();
        capture.stop();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!capture.is_capturing());
        assert_eq!(capture.state(), crate::State::Idle);
    }

    #[test]
    #[ignore = "requires a Windows interactive render endpoint"]
    fn playback_reports_running_and_stops_when_the_endpoint_is_idle() {
        let playback = crate::AudioPlayback::new();
        let settings = crate::AudioPlaybackSettings {
            device_name: None,
            debug_logging: true,
            ..crate::AudioPlaybackSettings::default()
        };
        playback.start(&settings).expect("WASAPI playback");
        for _ in 0..150 {
            if playback.is_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        println!(
            "playback state {:?}, last error {:?}",
            playback.state(),
            playback.last_error()
        );
        assert!(playback.is_running());
        assert_eq!(playback.state(), crate::State::Running);
        let started = std::time::Instant::now();
        playback.stop();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!playback.is_running());
        assert_eq!(playback.state(), crate::State::Idle);
    }
}
