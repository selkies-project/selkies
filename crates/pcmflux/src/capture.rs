/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One capture run, whatever sound system its sessions record from: the encoder, the delivery
//! thread, and the Ogg output they feed, and the state the run's end publishes.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::{
    AudioCaptureSettings, AudioFrame, AudioSink, BufferPool, DeliveryRing, DeliveryThread, Inner,
    MAX_OPUS_PACKET, PcmEncoder, PoolTaker, RED_PREFIX_MAX, RunState, ST_IDLE, coder, gettid,
    multiopus_layout, ogg_sink,
};

/// Tries for a start that finds the device it NAMES missing. The sink whose monitor is recorded may
/// still be materializing (container bring-up, or a capture start that raced a server restart), but
/// a misconfigured name must surface quickly, so this window is only a few seconds.
pub(crate) const DEVICE_WAIT_TRIES: u32 = 6;
/// Tries for any other failure to bring a first session up, of a capture or a playback.
pub(crate) const START_TRIES: u32 = 12;
/// Tries to bring a session back mid-run, which has to outlast a whole restart of the sound server
/// or audio never comes back.
pub(crate) const RECONNECT_TRIES: u32 = 40;

/// Drive one capture on the capture thread, the body handed to `spawn_worker`: `sessions` records
/// until a stop is pending, feeds the run it is given ([`RunState::feed`]), and hands back what
/// closes the session still open, or says why it could not go on. It has a thread of its own, since
/// sharing the caller's would tie the capture's cadence to it and let any stall starve the audio.
///
/// `sessions` publishes `ST_RUNNING` once its first session is up; the run ends in `ST_FAILED`
/// with its reason, or in `ST_IDLE`, also where a stop came before any session, which the waiting
/// start would otherwise poll out for. The state is published before the session closes.
///
/// The settings are copied into the per-frame atomics of `inner` first. The delivery thread pops
/// from the [`DeliveryRing`] and calls the sink there, so a stalled sink cannot back up the sound
/// system. The buffer pool is sized to the worst-case body: the RED prefix and a largest Opus packet
/// for every stream of the layout. A run without a sink has no delivery thread: its ring starts
/// closed, so every encoded frame goes back to the pool and only the output socket is served.
pub(crate) fn capture_run<C: FnOnce()>(
    inner: &Arc<Inner>,
    settings: &AudioCaptureSettings,
    sink: Option<Arc<dyn AudioSink>>,
    sessions: impl FnOnce(&mut RunState<'_>) -> Result<C, String>,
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
                    #[cfg(unix)]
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

    match sessions(&mut run) {
        Err(reason) => inner.fail(reason),
        Ok(close) => {
            elog!("[pcmflux] Stop requested. Cleaning up capture loop...");
            inner.started_ok.store(false, Ordering::Release);
            inner.start_state.store(ST_IDLE, Ordering::Release);
            close();
        }
    }
    drop(run);
    drop(delivery);
    let dropped = ring.dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        elog!("[pcmflux] Delivery ring dropped {dropped} stale frame(s) to a slow consumer.");
    }
    elog!("[pcmflux] Audio capture loop finished. Resources released.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ST_FAILED, ST_RUNNING};

    #[test]
    fn a_run_whose_sessions_give_up_fails_with_their_reason() {
        let inner = Arc::new(Inner::new());
        capture_run(&inner, &AudioCaptureSettings::default(), None, |_| {
            Err::<fn(), _>("no sound server".to_string())
        });
        assert_eq!(inner.start_state.load(Ordering::Acquire), ST_FAILED);
        let reason = inner.last_error.lock().unwrap().clone();
        assert_eq!(reason.as_deref(), Some("no sound server"));
    }

    #[test]
    fn a_run_that_stops_is_idle_before_its_session_closes() {
        let inner = Arc::new(Inner::new());
        inner.start_state.store(ST_RUNNING, Ordering::Release);
        let mut at_close = None;
        capture_run(&inner, &AudioCaptureSettings::default(), None, |_| {
            Ok(|| at_close = Some(inner.start_state.load(Ordering::Acquire)))
        });
        assert_eq!(at_close, Some(ST_IDLE));
    }
}
