/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The PulseAudio sessions: the capture and playback runs of [`AudioCapture`](crate::AudioCapture)
//! and [`AudioPlayback`](crate::AudioPlayback) against the sound server, each on the thread its
//! handle started. Everything the crate says to libpulse is said here.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::channelmap::Map as ChannelMap;
use pulse::context::{Context, FlagSet as CtxFlags};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::Mainloop;
use pulse::proplist::Proplist;
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlags, PeekResult, Stream};
use pulse::time::MicroSeconds;

use crate::capture::{DEVICE_WAIT_TRIES, RECONNECT_TRIES, START_TRIES};
use crate::{
    AudioCaptureSettings, AudioPlaybackSettings, Inner, PlayQueue, RunState, ST_IDLE, ST_RUNNING,
    StandingDepth,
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
    latency_ms: i32,
    device_was_present: bool,
) -> Result<PaCaptureSession, SessionOpenError> {
    let tr = |e: &str| SessionOpenError::Transient(e.to_string());
    let mut mainloop = match Mainloop::new() {
        Some(m) => m,
        None => return Err(tr("pa_mainloop_new() failed")),
    };
    let context = capture_proplist(spec, latency_ms)
        .and_then(|props| Context::new_with_proplist(&mainloop, "pcmflux", &props));
    let mut context = match context {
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
                inner.source_gone.store(true, Ordering::Release);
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
    let attr = record_buffer_attr(spec, latency_ms);
    let flags = if latency_ms > 0 {
        StreamFlags::ADJUST_LATENCY
    } else {
        StreamFlags::NOFLAGS
    };
    if stream.connect_record(device, Some(&attr), flags).is_err() {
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

/// The buffering a capture asks the sound server for: fragments of `latency_ms`, which the
/// oldest sample of each waits for before the capture can see it, or of 20 ms where no latency
/// is asked for, since PipeWire's own default is about two seconds. The rest is the server's.
fn record_buffer_attr(spec: &Spec, latency_ms: i32) -> BufferAttr {
    let ms = u64::try_from(latency_ms)
        .ok()
        .filter(|&ms| ms > 0)
        .unwrap_or(20);
    BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: spec.usec_to_bytes(MicroSeconds(ms * 1000)) as u32,
    }
}

/// The shortest pieces, in frames, PipeWire hands a PulseAudio client that does not ask for
/// less in its properties: 5.3 ms at 48 kHz.
const DEFAULT_MIN_PIECE_FRAMES: u64 = 256;

/// The shortest pieces, in frames, a capture asks PipeWire for: its usual block size for low
/// latency.
const MIN_PIECE_FRAMES: u64 = 128;

/// What the capture's connection tells the sound server about itself. Pieces longer than a
/// packet and out of step with it hold packets back, so a capture that asks for less than
/// `DEFAULT_MIN_PIECE_FRAMES`, as those of 2.5 and 5 ms packets do, lowers PipeWire's limit on
/// them. The limit on the latency it requests (`pulse.min.quantum`) stays: under it the whole
/// sound graph runs in blocks that short, which without realtime priority, as in a container,
/// breaks up the applications' own sound. An operator shortens the graph's blocks with
/// `PIPEWIRE_LATENCY`. PulseAudio has no such limits and does not read the property, and
/// `PULSE_PROP` in the environment overrides it.
fn capture_proplist(spec: &Spec, latency_ms: i32) -> Option<Proplist> {
    let mut props = Proplist::new()?;
    let asked = u64::try_from(latency_ms).unwrap_or(0) * u64::from(spec.rate) / 1000;
    if (1..DEFAULT_MIN_PIECE_FRAMES).contains(&asked) {
        let shortest = format!("{MIN_PIECE_FRAMES}/{}", spec.rate);
        props.set_str("pulse.min.frag", &shortest).ok()?;
    }
    Some(props)
}

/// Record from the sound server into `run` until a stop is pending, or say why it cannot go on.
///
/// The PulseAudio mainloop must be pumped continuously, so this holds the capture thread:
///
/// 1. **Buffer attr / latency**: a configured `latency_ms` uses `ADJUST_LATENCY` with
///    `fragsize` set to that latency; otherwise `fragsize` is floored at ~20 ms, which yields
///    a prompt first frame and avoids PipeWire's ~2 s default fragment.
/// 2. **Connect + probe**: drives the context to `Ready` on the bounded pump (re-checking
///    `stop_pending` each turn), and up-front validates a NAMED device via an introspect
///    probe — an async `connect_record` would not fail synchronously on a bad name. The probe
///    closure is called from C inside mainloop dispatch, so its body is `catch_unwind`-guarded
///    to keep a panic from unwinding across the FFI boundary. The record stream is then driven
///    to `Ready` the same way.
/// 3. **Hot loop**: `pump`s on the ~20 ms bound, then drains every buffered fragment via
///    peek/discard (a `Hole` is an xrun — the read index is just advanced), feeding each into
///    `run`. A stop is observed within the pump bound even when the source is wedged.
pub(crate) fn capture_sessions(
    run: &mut RunState<'_>,
    settings: &AudioCaptureSettings,
) -> Result<impl FnOnce() + use<>, String> {
    let inner = run.inner;
    // Sample rate, channel count, and frame duration were validated by `validate`.
    let spec = Spec {
        format: Format::F32le,
        rate: settings.sample_rate,
        channels: settings.channels as u8,
    };

    let device = settings.device_name.as_deref();

    let mut last_log = Instant::now();

    // Session loop: the record stream CAN die mid-run (PulseAudio/PipeWire restart,
    // source unplugged) and a plain `break` there leaves audio dead until some
    // unrelated settings change restarts the capture. Reopen with backoff instead.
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
            let opened =
                pa_capture_session_open(inner, &spec, device, settings.latency_ms, ever_connected);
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
                    inner.source_gone.store(false, Ordering::Release);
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

        run.log_status(&mut last_log);
    }

    if let Some(e) = terminal_error {
        return Err(format!(
            "audio capture could not {} (last error: {e}); stopping.",
            if ever_connected {
                "stay connected"
            } else {
                "connect"
            }
        ));
    }
    Ok(move || {
        if let Some(mut s) = session {
            let _ = s.stream.disconnect();
        }
    })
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

    /// The sound server hands the capture its sound in pieces of the latency asked for, so none
    /// waits there longer than that, and in 20 ms ones where none is asked for.
    #[test]
    fn the_sound_server_is_asked_for_fragments_of_the_latency() {
        let spec = Spec {
            format: Format::F32le,
            rate: 48000,
            channels: 2,
        };
        let bytes_per_ms = 48 * 2 * 4;
        for ms in [2, 5, 10] {
            let attr = record_buffer_attr(&spec, ms);
            assert_eq!(attr.fragsize, ms as u32 * bytes_per_ms);
            assert_eq!(attr.maxlength, u32::MAX);
        }
        for unasked in [0, -1] {
            assert_eq!(
                record_buffer_attr(&spec, unasked).fragsize,
                20 * bytes_per_ms
            );
        }
    }

    /// PipeWire's limit on the pieces is lowered for the packets shorter than it, 2.5 ms ones, which
    /// ask for 2 ms, and 5 ms ones, and the block size of the sound graph never.
    #[test]
    fn a_capture_lowers_the_limit_on_its_own_pieces_alone() {
        let spec = Spec {
            format: Format::F32le,
            rate: 48000,
            channels: 2,
        };
        let low = Some("128/48000");
        for (ms, frag) in [
            (-1, None),
            (0, None),
            (2, low),
            (5, low),
            (10, None),
            (20, None),
        ] {
            let props = capture_proplist(&spec, ms).unwrap();
            assert_eq!(props.get_str("pulse.min.frag").as_deref(), frag, "{ms} ms");
            assert_eq!(props.get_str("pulse.min.quantum"), None, "{ms} ms");
        }
    }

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
