/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The PulseAudio sessions: the capture and playback runs of [`AudioCapture`](crate::AudioCapture)
//! and [`AudioPlayback`](crate::AudioPlayback) against the sound server, each on the thread its
//! handle started. Everything the crate says to libpulse is said here.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::channelmap::Map as ChannelMap;
use pulse::context::{Context, FlagSet as CtxFlags};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::Mainloop;
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlags, PeekResult, Stream};
use pulse::time::MicroSeconds;

use crate::{
    AudioCaptureSettings, AudioFrame, AudioPlaybackSettings, AudioSink, BufferPool, DeliveryRing,
    DeliveryThread, Inner, MAX_OPUS_PACKET, PcmEncoder, PlayQueue, PoolTaker, RED_PREFIX_MAX,
    RunState, ST_IDLE, ST_RUNNING, StandingDepth, coder, gettid, multiopus_layout, ogg_sink,
};

/// PulseAudio mainloop pump timeout (~20 ms) — upper bound on how long a pending
/// stop can go unobserved even when the audio source delivers nothing.
const PUMP_TIMEOUT_US: u64 = 20 * 1000;

/// Run one bounded iteration of a PulseAudio standard mainloop:
/// `prepare(timeout_us)` → `poll` → `dispatch`. Returns `false` if any stage errors.
///
/// The `timeout_us` bound is what makes a pending stop observable within ~20 ms even when
/// the audio source delivers nothing, since every loop that calls this re-checks
/// `stop_pending()` between pumps.
fn pump(ml: &mut pulse::mainloop::standard::Mainloop, timeout_us: u64) -> bool {
    if ml.prepare(Some(MicroSeconds(timeout_us))).is_err() {
        return false;
    }
    if ml.poll().is_err() {
        return false;
    }
    if ml.dispatch().is_err() {
        return false;
    }
    true
}

/// The speaker positions the surround encoder takes its input channels as, in order, as a
/// PulseAudio channel map: Chromium's 5.1 and 7.1 orders (left, right, center, LFE, then the
/// surround pair, and at 7.1 the back pair before the side one), which its `multiopus`
/// decoder hands to the output layout. The record stream asks for this map, so the sound
/// server remixes the source's own layout into it. Without one, libpulse gives a stream its
/// AIFF default, which at six channels names front-left-of-center, front-right-of-center, and
/// rear-center instead of the surround pair and LFE, and at eight has no map at all, so the
/// stream cannot even be created. `None` for mono and stereo, whose defaults are right.
fn surround_channel_map(channels: i32) -> Option<&'static str> {
    match channels {
        6 => Some("front-left,front-right,front-center,lfe,rear-left,rear-right"),
        8 => Some(
            "front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right",
        ),
        _ => None,
    }
}

/// Own one whole capture run end to end on a dedicated thread — connect PulseAudio,
/// encode, and deliver — until stopped. It runs on its own thread because the PulseAudio
/// mainloop must be pumped continuously and independently of the caller: sharing the
/// caller's thread would tie capture cadence to it and let any stall starve the audio.
/// The body handed to `spawn_worker`.
///
/// Publishes `start_state` for the handshake (`RUNNING` on entering the hot loop, `FAILED`
/// with a `last_error` on any terminal error, `IDLE` on a clean stop) and returns when
/// `stop_state` leaves `STOP_NONE` or on a fatal error. The startup sequence, in order:
///
/// 1. **Seed the mirrors**: copies the settings snapshot (already validated by
///    `AudioCaptureSettings::validate`) into the `Inner` per-frame atomics.
/// 2. **Buffer attr / latency**: a configured `latency_ms` uses `ADJUST_LATENCY` with
///    `fragsize` set to that latency; otherwise `fragsize` is floored at ~20 ms, which yields
///    a prompt first frame and avoids PipeWire's ~2 s default fragment.
/// 3. **Connect + probe**: drives the context to `Ready` on the bounded pump (re-checking
///    `stop_pending` each turn), and up-front validates a NAMED device via an introspect
///    probe — an async `connect_record` would not fail synchronously on a bad name. The probe
///    closure is called from C inside mainloop dispatch, so its body is `catch_unwind`-guarded
///    to keep a panic from unwinding across the FFI boundary.
/// 4. **Encoder + record stream**: creates the `PcmEncoder` (mono/stereo or surround) and
///    drives the record stream to `Ready`.
/// 5. **Delivery thread**: spawns the delivery thread that pops from the `DeliveryRing` and
///    calls the sink there, so a stalled sink cannot back up the PA pump. The buffer pool is
///    sized to the worst-case body — RED prefix plus a max Opus packet, scaled by stream
///    count for surround (one self-delimited packet per stream). A run without a sink spawns
///    no delivery thread: its ring starts closed, so every encoded frame goes back to the
///    pool and only the output socket is served.
/// 6. **Hot loop**: `pump`s on the ~20 ms bound, then drains every buffered fragment via
///    peek/discard (a `Hole` is an xrun — the read index is just advanced), feeding each into
///    `RunState`. A stop is observed within the pump bound even when the source is wedged. On
///    exit it disconnects the stream, drops the encoder, closes and joins the delivery ring,
///    and reports any dropped stale frames.
///
/// One PulseAudio session for capture: mainloop, context, and the record stream,
/// all recreated together on reconnect.
/// Drop order matters (declaration order): the stream must die first, then its
/// owning context, then the mainloop both pulse threads pump — the reverse of
/// the build. A wrong order is a use-after-free on the libpulse side.
struct PaCaptureSession {
    stream: Stream,
    /// Must outlive the stream (the connection owns it); never read after open.
    #[allow(dead_code)]
    context: Context,
    mainloop: Mainloop,
}

/// Why a session failed to open: drives the retry policy of the caller.
enum SessionOpenError {
    /// The named source is absent at startup (misconfiguration-ish); the caller gives it
    /// only its short bring-up window rather than the full startup retry budget.
    DeviceNotFound(String),
    /// Server down, busy, or a bring-up race: retryable.
    Transient(String),
    /// stop_pending observed while opening; caller must shut down cleanly.
    Aborted,
}

/// Open a capture session: mainloop + context + record stream driven to `Ready` on the
/// bounded pump, honoring `stop_pending` at every turn. A NAMED device is validated by
/// an introspect probe on every call (an async connect_record would not fail
/// synchronously on a bad name, and on reconnect this is also what notices the device
/// reappearing after an outage). `device_was_present` distinguishes initial bring-up
/// from reconnect: a named device missing at startup is probably a misconfiguration, so
/// it is reported as `DeviceNotFound` and the caller spends only a short window on it;
/// the same device vanishing mid-run (PulseAudio/PipeWire restart kills every source) is
/// transient and must be retried or audio never comes back.
fn pa_capture_session_open(
    inner: &Inner,
    spec: &Spec,
    device: Option<&str>,
    attr: &BufferAttr,
    adjust_latency: bool,
    device_was_present: bool,
) -> Result<PaCaptureSession, SessionOpenError> {
    let tr = |e: &str| SessionOpenError::Transient(e.to_string());
    let mut mainloop = match Mainloop::new() {
        Some(m) => m,
        None => return Err(tr("pa_mainloop_new() failed")),
    };
    let mut context = match Context::new(&mainloop, "pcmflux") {
        Some(c) => c,
        None => return Err(tr("pa_context_new() failed")),
    };
    if context.connect(None, CtxFlags::NOFLAGS, None).is_err() {
        return Err(tr("pa_context_connect() failed"));
    }
    loop {
        let st = context.get_state();
        if st == pulse::context::State::Ready {
            break;
        }
        if !st.is_good() {
            return Err(tr("PulseAudio context connection failed"));
        }
        if inner.stop_pending() {
            return Err(SessionOpenError::Aborted);
        }
        if !pump(&mut mainloop, PUMP_TIMEOUT_US) {
            return Err(tr("mainloop iterate failed during connect"));
        }
    }

    if let Some(dev) = device {
        let probe = Arc::new(Mutex::new((false, false)));
        let p2 = probe.clone();
        let op = context
            .introspect()
            .get_source_info_by_name(dev, move |res| {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut g = p2.lock().unwrap_or_else(|e| e.into_inner());
                    match res {
                        ListResult::Item(_) => g.0 = true,
                        ListResult::End | ListResult::Error => g.1 = true,
                    }
                }));
            });
        loop {
            if probe.lock().unwrap_or_else(|e| e.into_inner()).1 {
                break;
            }
            if inner.stop_pending() {
                drop(op);
                return Err(SessionOpenError::Aborted);
            }
            if !context.get_state().is_good() {
                drop(op);
                return Err(tr("context failed during source probe"));
            }
            if !pump(&mut mainloop, PUMP_TIMEOUT_US) {
                drop(op);
                return Err(tr("mainloop iterate failed during source probe"));
            }
        }
        drop(op);
        if !probe.lock().unwrap_or_else(|e| e.into_inner()).0 {
            let msg = format!("PulseAudio source not found: '{dev}'");
            return Err(if device_was_present {
                // Mid-run: the server was just restarted; its sources are all
                // gone for now, not misconfigured.
                SessionOpenError::Transient(msg)
            } else {
                SessionOpenError::DeviceNotFound(msg)
            });
        }
    }

    let map = surround_channel_map(i32::from(spec.channels))
        .and_then(|m| ChannelMap::new_from_string(m).ok());
    let mut stream = match Stream::new(&mut context, "Audio Capture", spec, map.as_ref()) {
        Some(s) => s,
        None => return Err(tr("pa_stream_new() failed")),
    };
    let flags = if adjust_latency {
        StreamFlags::ADJUST_LATENCY
    } else {
        StreamFlags::NOFLAGS
    };
    if stream.connect_record(device, Some(attr), flags).is_err() {
        return Err(tr("pa_stream_connect_record() failed"));
    }
    loop {
        let st = stream.get_state();
        if st == pulse::stream::State::Ready {
            break;
        }
        if !st.is_good() {
            return Err(SessionOpenError::Transient(format!(
                "PulseAudio record stream failed (device '{}')",
                device.unwrap_or("default")
            )));
        }
        if inner.stop_pending() {
            return Err(SessionOpenError::Aborted);
        }
        if !pump(&mut mainloop, PUMP_TIMEOUT_US) {
            return Err(tr("mainloop iterate failed during stream connect"));
        }
    }
    Ok(PaCaptureSession {
        stream,
        context,
        mainloop,
    })
}

pub(crate) fn capture_run(
    inner: &Arc<Inner>,
    settings: &AudioCaptureSettings,
    sink: Option<Arc<dyn AudioSink>>,
) {
    inner
        .opus_bitrate
        .store(settings.opus_bitrate, Ordering::Relaxed);
    inner
        .use_silence_gate
        .store(settings.use_silence_gate, Ordering::Relaxed);
    inner
        .debug_logging
        .store(settings.debug_logging, Ordering::Relaxed);
    inner
        .emit_audio_header
        .store(!settings.omit_audio_header, Ordering::Relaxed);

    // Sample rate, channel count, and frame duration were validated by `validate`.
    let spec = Spec {
        format: Format::F32le,
        rate: settings.sample_rate,
        channels: settings.channels as u8,
    };

    let mut attr = BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: u32::MAX,
    };
    let adjust_latency = settings.latency_ms > 0;
    if adjust_latency {
        attr.fragsize = spec.usec_to_bytes(MicroSeconds(settings.latency_ms as u64 * 1000)) as u32;
    } else {
        attr.fragsize = spec.usec_to_bytes(MicroSeconds(20 * 1000)) as u32;
    }

    let device = settings.device_name.as_deref();

    let encoder = match PcmEncoder::new(
        settings.sample_rate,
        settings.channels,
        settings.use_vbr,
        settings.opus_bitrate,
        settings.opus_complexity,
    ) {
        Ok(e) => e,
        Err(e) => {
            inner.fail(e);
            return;
        }
    };
    elog!(
        "[pcmflux] SUCCESS: Opus encoder created ({} ch).",
        settings.channels
    );

    let frame_size_per_channel =
        (f64::from(settings.sample_rate) * settings.frame_duration_ms / 1000.0) as usize;
    let channels = settings.channels as usize;

    let ring = Arc::new(DeliveryRing::new(8));
    // Surround encodes one self-delimited packet per multistream stream (4 for 5.1, 5 for
    // 7.1), so the worst-case body scales with the stream count of the actual layout.
    let max_pkt = multiopus_layout(settings.channels).map_or(1, |(streams, _, _)| streams as usize)
        * MAX_OPUS_PACKET;
    let pool = Arc::new(BufferPool::new(RED_PREFIX_MAX + max_pkt));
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
                    unsafe {
                        let _ = libc::setpriority(libc::PRIO_PROCESS, gettid() as libc::id_t, -10);
                    }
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
                    inner.fail(format!("delivery thread spawn failed: {e}"));
                    return;
                }
            }
        }
    };

    let ogg_scale = 48_000 / u64::from(settings.sample_rate.max(1));
    let mut encoder = encoder;
    let ogg = if settings.output_socket.is_empty() {
        None
    } else {
        match ogg_sink::OggSink::bind(
            &settings.output_socket,
            &ogg_sink::OpusHead {
                channels: channels as u8,
                pre_skip: (encoder.lookahead().max(0) as u64 * ogg_scale).min(u64::from(u16::MAX))
                    as u16,
                input_sample_rate: settings.sample_rate,
                mapping: multiopus_layout(channels as i32).map(|(streams, coupled, table)| {
                    (streams as u8, coupled as u8, table.to_vec())
                }),
            },
        ) {
            Ok(sink) => Some(sink),
            Err(e) => {
                inner.fail(e);
                return;
            }
        }
    };
    let lookahead = encoder.lookahead().max(0) as usize;
    let mut run = RunState {
        inner,
        ring: &ring,
        coder: coder::FrameCoder {
            encoder,
            frame_size_per_channel,
            channels,
            accum: vec![0.0; frame_size_per_channel * channels],
            pool: PoolTaker::new(Arc::clone(&pool)),
            red_history: VecDeque::new(),
            red_spare: Vec::new(),
            red_distance: settings.red_distance.max(0) as usize,
            sounding: false,
            tail_sounding: false,
            lookahead,
            companion: if channels > 2 {
                match PcmEncoder::new(
                    settings.sample_rate,
                    2,
                    settings.use_vbr,
                    settings.opus_bitrate,
                    settings.opus_complexity,
                ) {
                    Ok(e) => Some((e, vec![0.0; frame_size_per_channel * 2])),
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
            ogg,
            ogg_scale,
        },
        pcm_fill_bytes: 0,
        first_sound_detected: false,
        current_applied_bitrate: settings.opus_bitrate,
        chunks_read: 0,
        chunks_silent: 0,
        chunks_encoded: 0,
        bytes_encoded: 0,
    };

    let mut last_log = Instant::now();

    // Session loop: the record stream CAN die mid-run (PulseAudio/PipeWire restart,
    // source unplugged) and a plain `break` there leaves audio dead until some
    // unrelated settings change restarts the capture. Reopen with backoff instead.
    // Three retry budgets, shortest first:
    //   - DEVICE_WAIT_TRIES: a start that finds the NAMED source missing. The sink whose
    //     monitor is being recorded may still be materializing (container bring-up, or a
    //     capture start that raced a server restart), but a misconfigured name must still
    //     surface quickly, so this window is only a few seconds.
    //   - START_TRIES: any other failure to bring the first session up.
    //   - RECONNECT_TRIES: a mid-run reconnect, which has to outlast a whole
    //     PulseAudio/PipeWire restart or audio never comes back.
    const DEVICE_WAIT_TRIES: u32 = 6;
    const START_TRIES: u32 = 12;
    const RECONNECT_TRIES: u32 = 40;
    let mut session: Option<PaCaptureSession> = None;
    let mut ever_connected = false;
    let mut tries: u32 = 0;
    let mut backoff_ms: u64 = 250;
    let mut terminal_error: Option<String> = None;

    loop {
        if inner.stop_pending() {
            break;
        }
        if session.is_none() {
            let opened = pa_capture_session_open(
                inner,
                &spec,
                device,
                &attr,
                adjust_latency,
                ever_connected,
            );
            let cap = match (&opened, ever_connected) {
                (Err(SessionOpenError::DeviceNotFound(_)), _) => DEVICE_WAIT_TRIES,
                (_, true) => RECONNECT_TRIES,
                (_, false) => START_TRIES,
            };
            match opened {
                Ok(s) => {
                    session = Some(s);
                    tries = 0;
                    backoff_ms = 250;
                    if !ever_connected {
                        ever_connected = true;
                        inner.started_ok.store(true, Ordering::Release);
                        inner.start_state.store(ST_RUNNING, Ordering::Release);
                        elog!(
                            "[pcmflux] Capture loop started. Device: {}, Rate: {}, Channels: {}, Bitrate: {} kbps, \
                             VBR: {}, Silence Gate: {}",
                            device.unwrap_or("system_default"),
                            settings.sample_rate,
                            settings.channels,
                            settings.opus_bitrate / 1000,
                            if settings.use_vbr { "On" } else { "Off" },
                            if settings.use_silence_gate {
                                "On"
                            } else {
                                "Off"
                            }
                        );
                    } else {
                        elog!("[pcmflux] audio capture reconnected; resuming.");
                    }
                }
                Err(SessionOpenError::Aborted) => break,
                Err(SessionOpenError::DeviceNotFound(e)) | Err(SessionOpenError::Transient(e)) => {
                    tries += 1;
                    if tries >= cap {
                        terminal_error = Some(e);
                        break;
                    }
                    elog!(
                        "[pcmflux] audio capture open failed ({e}); retry {tries}/{cap} in {backoff_ms}ms"
                    );
                    let mut slept = 0u64;
                    while slept < backoff_ms && !inner.stop_pending() {
                        std::thread::sleep(Duration::from_millis(50));
                        slept += 50;
                    }
                    backoff_ms = (backoff_ms * 2).min(5000);
                    continue;
                }
            }
        }
        let s = session.as_mut().expect("session checked above");
        if !pump(&mut s.mainloop, PUMP_TIMEOUT_US) {
            elog!("[pcmflux] ERROR: mainloop iterate failed; reopening the session.");
            session = None;
            // Drop the partially reassembled frame: the next fragments come from after
            // the outage, and stitching them onto pre-outage PCM would emit one frame
            // with a discontinuity in the middle, charged to the wrong pts.
            run.pcm_fill_bytes = 0;
            let at = run.coder.total_samples_processed;
            run.emit_quiet(at);
            continue;
        }
        let sstate = s.stream.get_state();
        if sstate != pulse::stream::State::Ready {
            elog!("[pcmflux] record stream lost; reopening the session.");
            session = None;
            run.pcm_fill_bytes = 0;
            let at = run.coder.total_samples_processed;
            run.emit_quiet(at);
            continue;
        }

        loop {
            let mut discard = false;
            let mut done = false;
            match s.stream.peek() {
                Ok(PeekResult::Empty) => done = true,
                Ok(PeekResult::Hole(_)) => discard = true,
                Ok(PeekResult::Data(buf)) => {
                    run.feed(buf);
                    discard = true;
                }
                Err(_) => {
                    elog!("[pcmflux] ERROR: pa_stream_peek() failed.");
                    done = true;
                }
            }
            if discard {
                let _ = s.stream.discard();
            }
            if done {
                break;
            }
        }

        if run.inner.debug_logging.load(Ordering::Relaxed) {
            let elapsed = last_log.elapsed();
            if elapsed >= Duration::from_secs(2) {
                let secs = elapsed.as_secs_f64();
                let kbps = (run.bytes_encoded * 8) as f64 / (secs * 1000.0);
                let silent_pct = if run.chunks_read > 0 {
                    100.0 * run.chunks_silent as f64 / run.chunks_read as f64
                } else {
                    0.0
                };
                elog!(
                    "[pcmflux] Status | Read: {}, Silent: {} ({:.1}%), Encoded: {}, Rate: {:.2} kbps",
                    run.chunks_read,
                    run.chunks_silent,
                    silent_pct,
                    run.chunks_encoded,
                    kbps
                );
                last_log = Instant::now();
                run.chunks_read = 0;
                run.chunks_silent = 0;
                run.chunks_encoded = 0;
                run.bytes_encoded = 0;
            }
        }
    }

    if let Some(e) = terminal_error {
        inner.fail(format!(
            "audio capture could not {} (last error: {e}); stopping.",
            if ever_connected {
                "stay connected"
            } else {
                "connect"
            }
        ));
    } else {
        elog!("[pcmflux] Stop requested. Cleaning up capture loop...");
        inner.started_ok.store(false, Ordering::Release);
        // A stop before the first session came up must also resolve the startup
        // handshake, or the waiting `start_capture` polls out with the run still STARTING.
        inner.start_state.store(ST_IDLE, Ordering::Release);
    }
    if let Some(s) = session.as_mut() {
        let _ = s.stream.disconnect();
    }
    drop(session);
    drop(run);
    drop(delivery);
    let dropped = ring.dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        elog!("[pcmflux] Delivery ring dropped {dropped} stale frame(s) to a slow consumer.");
    }
    elog!("[pcmflux] Audio capture loop finished. Resources released.");
}

/// One PulseAudio session for playback: mainloop, context, and the playback stream, all
/// recreated together on reconnect — the mirror of `PaCaptureSession`, with the same
/// drop-order requirement (stream first, then its context, then the mainloop).
struct PaPlaybackSession {
    stream: Stream,
    /// Must outlive the stream (the connection owns it); never read after open.
    #[allow(dead_code)]
    context: Context,
    mainloop: Mainloop,
}

/// Open a playback session: mainloop + context + playback stream driven to `Ready` on the
/// bounded pump, honoring `stop_pending` at every turn. The mirror of
/// `pa_capture_session_open`.
///
/// Every failure is `Transient`: `connect_playback` resolves a sink name asynchronously,
/// so a wrong device name and a server that is still coming up are the same failed stream
/// state here, and the caller's retry budget is what bounds either one.
fn pa_playback_session_open(
    inner: &Inner,
    spec: &Spec,
    device: Option<&str>,
    attr: &BufferAttr,
) -> Result<PaPlaybackSession, SessionOpenError> {
    let tr = |e: &str| SessionOpenError::Transient(e.to_string());
    let mut mainloop = match Mainloop::new() {
        Some(m) => m,
        None => return Err(tr("pa_mainloop_new() failed (playback)")),
    };
    let mut context = match Context::new(&mainloop, "pcmflux") {
        Some(c) => c,
        None => return Err(tr("pa_context_new() failed (playback)")),
    };
    if context.connect(None, CtxFlags::NOFLAGS, None).is_err() {
        return Err(tr("pa_context_connect() failed (playback)"));
    }
    loop {
        let st = context.get_state();
        if st == pulse::context::State::Ready {
            break;
        }
        if !st.is_good() {
            return Err(tr("PulseAudio context connection failed (playback)"));
        }
        if inner.stop_pending() {
            return Err(SessionOpenError::Aborted);
        }
        if !pump(&mut mainloop, PUMP_TIMEOUT_US) {
            return Err(tr("mainloop iterate failed during connect (playback)"));
        }
    }

    let mut stream = match Stream::new(&mut context, "Microphone Playback", spec, None) {
        Some(s) => s,
        None => return Err(tr("pa_stream_new() failed (playback)")),
    };
    if stream
        .connect_playback(device, Some(attr), StreamFlags::ADJUST_LATENCY, None, None)
        .is_err()
    {
        return Err(SessionOpenError::Transient(format!(
            "pa_stream_connect_playback() failed (device '{}')",
            device.unwrap_or("default")
        )));
    }
    loop {
        let st = stream.get_state();
        if st == pulse::stream::State::Ready {
            break;
        }
        if !st.is_good() {
            return Err(SessionOpenError::Transient(format!(
                "PulseAudio playback stream failed (device '{}')",
                device.unwrap_or("default")
            )));
        }
        if inner.stop_pending() {
            return Err(SessionOpenError::Aborted);
        }
        if !pump(&mut mainloop, PUMP_TIMEOUT_US) {
            return Err(tr(
                "mainloop iterate failed during stream connect (playback)",
            ));
        }
    }
    Ok(PaPlaybackSession {
        stream,
        context,
        mainloop,
    })
}

/// Drive one whole mic-playback run on the playback thread. The body handed to
/// `spawn_worker`; the mirror of `capture_run` for the uplink.
///
/// This thread solely owns the PA playback stream, so writes are serialized structurally
/// with no executor. It mirrors `capture_run`'s lifecycle: `start_state` goes `RUNNING`
/// once the first session is up, `FAILED` (with a `last_error`) when the run gives up, and
/// `IDLE` on a clean stop; it returns when `stop_state` leaves `STOP_NONE` or the retry
/// budget is spent.
///
/// **Session loop**: the sink can die under a live stream (PulseAudio/PipeWire restart,
/// sink removed). Breaking out there would leave the mic uplink dead until something
/// upstream noticed and restarted the whole playback, losing every packet in between, so
/// the session is reopened with the same backoff and budgets capture uses.
///
/// **Buffer sizing and the prebuf timing rule** (load-bearing): `tlength` is the target
/// latency in bytes, and `prebuf` is a quarter of it, floored to one frame. `prebuf` must
/// NOT be zero: with `prebuf == 0` PulseAudio starts playback instantly, the realtime read
/// pointer then runs ahead of the write index, and every `SeekMode::Relative` write lands
/// "in the past" — the server silently discards it forever (observed as bytes flowing at
/// exactly realtime rate while the sink monitor stayed silent). A quarter-buffer prebuf makes
/// the stream wait for data before starting and re-prebuffer after each underrun, so a late
/// chunk plays slightly delayed instead of vanishing.
///
/// **Hot loop**: `pump`s on the ~20 ms bound, then, whenever the server is writable, drains
/// that many bytes from the `PlayQueue` (clamped and frame-aligned) and writes them with
/// `free_cb = None`, so PA copies the bytes and the `scratch` buffer is reused next
/// iteration. Newly queued bytes are picked up on the next pump — no cross-thread wakeup is
/// needed, mirroring capture's poll style — and a stop is observed within the pump bound.
/// Each drain feeds `StandingDepth`, and depth that stood through a whole window is
/// spliced out of the queue's head, so the uplink's delay returns to the sink's own
/// buffer after a burst and does not grow with a client clock running fast.
pub(crate) fn playback_run(inner: &Inner, settings: &AudioPlaybackSettings, queue: &PlayQueue) {
    inner
        .debug_logging
        .store(settings.debug_logging, Ordering::Relaxed);

    // Sample rate and channel count were validated by `validate`.
    let spec = Spec {
        format: Format::S16le,
        rate: settings.sample_rate,
        channels: settings.channels as u8,
    };

    let device = settings.device_name.as_deref();
    elog!(
        "[pcmflux] Attempting to connect playback to PulseAudio device: {} (latency {}ms)",
        device.unwrap_or("system_default"),
        settings.latency_ms
    );

    let tlength = spec.usec_to_bytes(MicroSeconds(settings.latency_ms.max(0) as u64 * 1000)) as u32;
    let attr = BufferAttr {
        maxlength: u32::MAX,
        tlength,
        prebuf: (tlength / 4).max(spec.frame_size() as u32),
        minreq: u32::MAX,
        fragsize: u32::MAX,
    };

    // Retry budgets, matching capture: a start gets a short window, a mid-run reconnect
    // one long enough to outlast a whole PulseAudio/PipeWire restart.
    const START_TRIES: u32 = 12;
    const RECONNECT_TRIES: u32 = 40;
    let mut session: Option<PaPlaybackSession> = None;
    let mut ever_connected = false;
    let mut tries: u32 = 0;
    let mut backoff_ms: u64 = 250;
    let mut terminal_error: Option<String> = None;

    let mut scratch: Vec<u8> = Vec::new();
    let mut bytes_written: u64 = 0;
    let mut bytes_cut: u64 = 0;
    let mut writable_hits: u64 = 0;
    let mut last_pb_log = Instant::now();
    let mut standing = StandingDepth::new(spec.bytes_per_second(), spec.frame_size());

    loop {
        if inner.stop_pending() {
            break;
        }
        if session.is_none() {
            match pa_playback_session_open(inner, &spec, device, &attr) {
                Ok(s) => {
                    session = Some(s);
                    tries = 0;
                    backoff_ms = 250;
                    if !ever_connected {
                        ever_connected = true;
                        inner.started_ok.store(true, Ordering::Release);
                        inner.start_state.store(ST_RUNNING, Ordering::Release);
                        elog!(
                            "[pcmflux] Playback loop started. Device: {}, Rate: {}, Channels: {}, Latency: {}ms",
                            device.unwrap_or("system_default"),
                            settings.sample_rate,
                            settings.channels,
                            settings.latency_ms
                        );
                    } else {
                        // Mic audio queued during the outage is stale; playing it out
                        // would only push that much extra latency into the uplink.
                        queue.clear();
                        standing.reset();
                        elog!("[pcmflux] audio playback reconnected; resuming.");
                    }
                }
                Err(SessionOpenError::Aborted) => break,
                Err(SessionOpenError::DeviceNotFound(e)) | Err(SessionOpenError::Transient(e)) => {
                    tries += 1;
                    let cap = if ever_connected {
                        RECONNECT_TRIES
                    } else {
                        START_TRIES
                    };
                    if tries >= cap {
                        terminal_error = Some(e);
                        break;
                    }
                    elog!(
                        "[pcmflux] audio playback open failed ({e}); retry {tries}/{cap} in {backoff_ms}ms"
                    );
                    let mut slept = 0u64;
                    while slept < backoff_ms && !inner.stop_pending() {
                        std::thread::sleep(Duration::from_millis(50));
                        slept += 50;
                    }
                    backoff_ms = (backoff_ms * 2).min(5000);
                    continue;
                }
            }
        }
        let s = session.as_mut().expect("session checked above");
        if !pump(&mut s.mainloop, PUMP_TIMEOUT_US) {
            elog!("[pcmflux] ERROR: mainloop iterate failed; reopening the playback session.");
            session = None;
            continue;
        }
        if s.stream.get_state() != pulse::stream::State::Ready {
            elog!("[pcmflux] playback stream lost; reopening the session.");
            session = None;
            continue;
        }
        if let Some(can) = s.stream.writable_size()
            && can > 0
        {
            writable_hits += 1;
            let left = queue.drain_upto(can, &mut scratch);
            if !scratch.is_empty() {
                if let Err(e) = s
                    .stream
                    .write(&scratch, None, 0, pulse::stream::SeekMode::Relative)
                {
                    elog!("[pcmflux] ERROR: pa_stream_write() failed: {e:?}");
                } else {
                    bytes_written += scratch.len() as u64;
                }
            }
            if let Some(cut) = standing.after_drain(scratch.len(), left) {
                queue.splice_head(cut, standing.keep);
                bytes_cut += cut as u64;
            }
        }
        if inner.debug_logging.load(Ordering::Relaxed) && last_pb_log.elapsed().as_secs() >= 1 {
            elog!(
                "[pcmflux] Playback | writable_hits: {writable_hits}, bytes_written: {bytes_written}, queued: {}, standing depth cut: {bytes_cut}",
                queue.buf.lock().map(|q| q.len()).unwrap_or(0)
            );
            last_pb_log = Instant::now();
        }
    }

    if let Some(e) = terminal_error {
        inner.fail(format!(
            "audio playback could not {} (last error: {e}); stopping.",
            if ever_connected {
                "stay connected"
            } else {
                "connect"
            }
        ));
    } else {
        elog!("[pcmflux] Stop requested. Cleaning up playback loop...");
        inner.started_ok.store(false, Ordering::Release);
        // A stop before the first session came up must also resolve the startup
        // handshake, so `worker_alive` stops reporting a STARTING run that will never run.
        inner.start_state.store(ST_IDLE, Ordering::Release);
    }
    if let Some(s) = session.as_mut() {
        let _ = s.stream.disconnect();
    }
    drop(session);
    elog!("[pcmflux] Audio playback loop finished. Resources released.");
}

#[cfg(test)]
mod tests {
    use pulse::channelmap::Position;

    use super::*;

    /// Every surround layout the encoder takes has a channel map libpulse parses, with one
    /// position per channel and the front pair, center, and LFE where the encoder reads them.
    #[test]
    fn surround_channel_maps_parse() {
        for channels in [6, 8] {
            let map = ChannelMap::new_from_string(surround_channel_map(channels).unwrap())
                .expect("parses");
            assert_eq!(i32::from(map.len()), channels);
            let pos = map.get();
            assert_eq!(
                &pos[..4],
                &[
                    Position::FrontLeft,
                    Position::FrontRight,
                    Position::FrontCenter,
                    Position::Lfe
                ]
            );
        }
        assert!(surround_channel_map(2).is_none() && surround_channel_map(1).is_none());
    }
}
