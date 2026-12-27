/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The shared Opus audio fan-out.
//!
//! The audio engine (`crate::audio::AudioEngine`) owns the capture, its Opus+RED gate, and its
//! health; its frames arrive on a broadcast channel, each one's bytes shared with pcmflux's
//! buffer. One task reads them and queues each, header and all and never copied, for every
//! client the stream serves: every socket but the secondary displays' owners and the pages
//! whose audio is off (`WsService::audio_targets`). Every socket's frame is queued before any
//! send is awaited, each send then waiting on its own, so a socket's frames leave in order and
//! a slow or dead socket holds neither the shared stream nor another client's audio; a socket
//! that stops draining is dropped by `Client::send_live`'s rule, and one that drains slowly holds
//! no more than `AUDIO_STALE_SECONDS` of audio, raw or not. A surround capture's stereo
//! companion frames are WebRTC's and never go on this wire. A subscriber that falls behind
//! loses the oldest frames: the channel's depth is the bound.
//!
//! The capture frames one RED depth for every socket, and a socket whose path cannot carry it
//! takes fewer redundant blocks: its own [`RedShed`] sets a lower depth from its display's
//! congestion steer (`WsService::backpressure_check`), and its frames go re-framed to that
//! depth ([`shed_red`]), the newest blocks kept. A frame of the shared stream stays as it is
//! for every other socket, and a socket at the capture's depth is handed the shared bytes.
//!
//! While the capture sends raw PCM, a socket whose page has not said it takes any
//! (`Client::takes_pcm`) is sent Opus made of it here ([`OpusCopy`]): one that joins hears the
//! stream from its first packet, whatever it speaks, and the capture restarts for nobody before
//! the engine's gate has heard the page out.

use std::sync::Arc;

use bytes::Bytes;
use log::debug;
use pcmflux::PushAudioEncoder;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::audio::{AudioPacket, FrameOwner, opus_capture_settings, red_step};
use crate::ws::client::{Client, ClientId, Frame};

/// The second byte's bit pcmflux sets where a sound ends, apart from the block count.
pub const AUDIO_QUIET: u8 = 0x80;
/// The second byte's bit pcmflux sets on raw PCM, which carries no redundant blocks.
const AUDIO_PCM: u8 = 0x40;

/// A frame of pcmflux's WebSocket framing carrying at most `depth` redundant blocks: `None` where
/// it carries no more already, or is not that framing, else the frame with its oldest blocks
/// dropped. `[0x01, n_red, pts32]`, a 4-byte header per redundant block, the primary's 1-byte
/// header, then the blocks oldest-first and the primary; at depth 0 the plain `[0x01, flags]`
/// and the primary, the `AUDIO_QUIET` bit kept either way.
pub fn shed_red(data: &[u8], depth: usize) -> Option<Bytes> {
    let (&[tag, flags], rest) = data.split_first_chunk::<2>()?;
    let n = usize::from(flags & !AUDIO_QUIET);
    if tag != 0x01 || flags & AUDIO_PCM != 0 || n <= depth {
        return None;
    }
    let pts = rest.get(..4)?;
    let headers = rest.get(4..4 + 4 * n)?;
    let mut lens = headers
        .as_chunks::<4>()
        .0
        .iter()
        .map(|h| usize::from(h[2] & 0x03) << 8 | usize::from(h[3]));
    let blocks = 6 + 4 * n + 1;
    let dropped: usize = lens.by_ref().take(n - depth).sum();
    let kept: usize = lens.sum();
    let tail = data.get(blocks + dropped..)?;
    if tail.len() < kept {
        return None;
    }
    let mut out = Vec::with_capacity(7 + 4 * depth + tail.len());
    out.push(tag);
    out.push(flags & AUDIO_QUIET | u8::try_from(depth).ok()?);
    if depth == 0 {
        out.extend_from_slice(tail);
    } else {
        out.extend_from_slice(pts);
        out.extend_from_slice(&headers[4 * (n - depth)..]);
        out.push(data[blocks - 1]);
        out.extend_from_slice(tail);
    }
    Some(Bytes::from(out))
}

/// How long a display's path shows no congestion before a target under its ceiling stops
/// counting as cut: a screen that sends little leaves the target where the narrow path cut it,
/// which the share rule would never read as room. The payload then restored is its own probe:
/// on a path still too narrow for it the steer reads a queue and it is shed again.
pub const RED_CALM_S: f64 = 5.0;

/// How long a shed depth holds without a tick: a socket that stopped owning its display, or whose
/// display went away, is no longer stepped and takes the capture's depth again.
pub const RED_TICKED_S: f64 = 2.0;

/// One socket's RED depth under its path: the depth its audio is re-framed to, if lower than
/// the capture's, the audio bytes its writer had written at the last tick, and the steer's
/// target then with when its path last showed congestion.
#[derive(Debug, Default)]
pub struct RedShed {
    depth: Option<usize>,
    sample: Option<(u64, f64)>,
    congested: Option<(f64, f64)>,
}

impl RedShed {
    /// The depth this socket's frames are re-framed to, `None` for the capture's own.
    pub fn depth(&self) -> Option<usize> {
        self.depth
    }

    /// `depth` at `now`: `None` once no tick has stepped it for `RED_TICKED_S`.
    pub fn depth_at(&self, now: f64) -> Option<usize> {
        self.depth
            .filter(|_| self.sample.is_some_and(|(_, at)| now - at < RED_TICKED_S))
    }

    /// One tick of the owner's congestion steer at `at`: `written` audio bytes so far, the
    /// capture framing `configured` blocks, and the steer's video target in kbit/s with whether
    /// the path shows congestion now: its last tick reading a queue, its gate shut, its relay
    /// leaving frames out or its writer pacing them (`None` where the display is not steered),
    /// under `ceiling_kbps`, and what the socket's writer reads its paced path delivering in
    /// all, in kbit/s (`None` while it does not pace). The budget the audio's share is read
    /// against is that target and the audio together, what the path carries by the steer's
    /// reading, whatever the screen sends under it, and no more than the paced path delivers:
    /// a steer that hears no round trip holds its target, which says nothing of the path then.
    /// The target counts as cut while under its ceiling and within `RED_CALM_S` of congestion
    /// or of a tick that lowered it, and the rule is WebRTC's ([`red_step`]). Returns the
    /// depth changed to, with the audio's bit/s and that budget.
    pub fn tick(
        &mut self,
        configured: usize,
        written: u64,
        link: Option<(f64, bool)>,
        paced_kbps: Option<f64>,
        ceiling_kbps: f64,
        at: f64,
    ) -> Option<(usize, f64, f64)> {
        let before = self.sample.replace((written, at));
        let Some((kbps, congested)) = link else {
            self.congested = None;
            return self.depth.take().map(|_| (configured, 0.0, 0.0));
        };
        let last = match self.congested {
            Some((last_kbps, last)) if !congested && kbps >= last_kbps => last,
            _ => at,
        };
        self.congested = Some((kbps, last));
        let audio_bps = match before {
            Some((bytes, then)) if at > then => {
                written.saturating_sub(bytes) as f64 * 8.0 / (at - then)
            }
            _ => return None,
        };
        let budget_bps = paced_kbps.map_or(kbps * 1000.0 + audio_bps, |paced| {
            (kbps * 1000.0 + audio_bps).min(paced * 1000.0)
        });
        let depth = self.depth.unwrap_or(configured).min(configured);
        let cut = kbps < ceiling_kbps.round() && at - last < RED_CALM_S;
        let shed = red_step(depth, configured, audio_bps, budget_bps, cut)?;
        self.depth = shed;
        Some((shed.unwrap_or(configured), audio_bps, budget_bps))
    }
}

/// Plain Opus made of the capture's raw PCM, packet for packet, for the sockets whose pages have
/// not said they take PCM. Coding a packet takes a fraction of a millisecond, so it runs where the
/// frames are fanned out, and only while such a socket listens: a second at the most, after which
/// the engine's gate has the capture itself send what every page takes.
#[derive(Default)]
struct OpusCopy {
    /// The encoder, with the channels and the samples of a packet it was opened for.
    encoder: Option<(PushAudioEncoder, u8, usize)>,
    samples: Vec<f32>,
}

impl OpusCopy {
    /// The messages that say in Opus at `bps` what `packet` says in PCM: one, two where a sound
    /// ends (its mark and its last frame), or none where the encoder cannot be opened.
    fn code(&mut self, packet: &AudioPacket, bps: i32) -> Vec<Bytes> {
        self.samples.clear();
        let pcm = packet.data.get(2..).unwrap_or_default();
        self.samples.extend(
            pcm.as_chunks::<4>()
                .0
                .iter()
                .map(|s| f32::from_le_bytes(*s)),
        );
        let shape = (packet.channels, self.samples.len());
        if self.encoder.as_ref().map(|(_, c, n)| (*c, *n)) != Some(shape) {
            let ms = shape.1 as f64 / f64::from(shape.0.max(1)) / 48.0;
            let settings = opus_capture_settings(None, i32::from(shape.0), bps, ms);
            self.encoder = PushAudioEncoder::new(settings)
                .inspect_err(|e| debug!(target: "ws", "No Opus copy of the PCM stream: {e}."))
                .ok()
                .map(|encoder| (encoder, shape.0, shape.1));
        }
        let mut coded = Vec::new();
        if let Some((encoder, ..)) = &mut self.encoder {
            encoder.push_f32(&self.samples, |frame| {
                if frame.channels() == packet.channels {
                    coded.push(Bytes::from_owner(FrameOwner(frame)));
                }
            });
        }
        coded
    }
}

/// Who a frame goes to, and who leaves the registry for a dead socket.
pub trait AudioTargets: Send + Sync + 'static {
    /// The sockets the stream serves right now.
    fn audio_targets(&self) -> Vec<Arc<Client>>;
    /// The bitrate the stream's Opus is coded at.
    fn audio_bitrate(&self) -> i32;
    /// A socket died under a send.
    fn audio_socket_died(&self, client: ClientId);
}

/// Fan `rx`'s frames out until the channel closes.
pub async fn run_fanout<T: AudioTargets>(host: Arc<T>, mut rx: broadcast::Receiver<AudioPacket>) {
    let mut copy = OpusCopy::default();
    loop {
        let packet = match rx.recv().await {
            Ok(packet) => packet,
            Err(RecvError::Lagged(missed)) => {
                debug!(target: "ws", "Audio fan-out fell {missed} frames behind.");
                continue;
            }
            Err(RecvError::Closed) => return,
        };
        if packet.companion || packet.data.is_empty() {
            continue;
        }
        let targets = host.audio_targets();
        let pcm = matches!(packet.data[..], [0x01, flags, ..] if flags & AUDIO_PCM != 0);
        let opus = if pcm && targets.iter().any(|c| !c.takes_pcm()) {
            copy.code(&packet, host.audio_bitrate())
        } else {
            if pcm {
                copy.encoder = None;
            }
            Vec::new()
        };
        for client in targets {
            if client.closed() {
                host.audio_socket_died(client.id);
                continue;
            }
            let own;
            let frames = if pcm && !client.takes_pcm() {
                &opus[..]
            } else {
                own = client
                    .red_depth()
                    .and_then(|depth| shed_red(&packet.data, depth))
                    .unwrap_or_else(|| packet.data.clone());
                std::slice::from_ref(&own)
            };
            for data in frames {
                let Ok(wait) = client.send_audio_later(Frame::Binary(data.clone())) else {
                    host.audio_socket_died(client.id);
                    break;
                };
                let (host, id) = (host.clone(), client.id);
                tokio::spawn(async move {
                    if wait.await.is_err() {
                        host.audio_socket_died(id);
                    }
                });
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::ws::client::Liveness;
    use crate::ws::client::testing::FakeSocket;
    use crate::ws::now;
    use bytes::Bytes;
    use parking_lot::Mutex;
    use std::time::Duration;

    struct Host {
        clients: Mutex<Vec<Arc<Client>>>,
    }

    impl AudioTargets for Host {
        fn audio_targets(&self) -> Vec<Arc<Client>> {
            self.clients.lock().clone()
        }
        fn audio_bitrate(&self) -> i32 {
            128_000
        }
        fn audio_socket_died(&self, client: ClientId) {
            self.clients.lock().retain(|c| c.id != client);
        }
    }

    struct Run {
        chunks: usize,
        fast_got: usize,
        fast_late_max: f64,
        slow_kept: bool,
        slow_got: usize,
        slow_in_order: bool,
    }

    /// Twenty-millisecond chunks to a fast client and `slow` through the shared fan-out, then up
    /// to `drain_s` for what the slow socket's writer holds in order.
    async fn audio_run(slow: FakeSocket, liveness: Liveness, seconds: f64, drain_s: f64) -> Run {
        let fast = FakeSocket::new(1000, 10.0 * 1024.0 * 1024.0, 0, liveness);
        let host = Arc::new(Host {
            clients: Mutex::new(vec![fast.client.clone(), slow.client.clone()]),
        });
        let (tx, rx) = broadcast::channel(256);
        let task = tokio::spawn(run_fanout(host.clone(), rx));
        let start = now();
        let mut enqueued = Vec::new();
        let mut n = 0u16;
        while now() - start < seconds {
            let mut data = vec![0x01, 0, (n >> 8) as u8, n as u8];
            data.resize(1004, 0);
            enqueued.push(now());
            let _ = tx.send(AudioPacket {
                data: Bytes::from(data),
                pts: 0,
                rtp_pts: 0,
                channels: 2,
                companion: false,
            });
            n += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let deadline = now() + drain_s;
        while now() < deadline && slow.writes.lock().len() < n as usize {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let seq = |head: &[u8]| ((head[2] as usize) << 8) | head[3] as usize;
        let lateness: Vec<f64> = fast
            .writes
            .lock()
            .iter()
            .map(|(t, head, _)| t - enqueued[seq(head)])
            .collect();
        let order: Vec<usize> = slow
            .writes
            .lock()
            .iter()
            .map(|(_, head, _)| seq(head))
            .collect();
        let run = Run {
            chunks: n as usize,
            fast_got: lateness.len(),
            fast_late_max: lateness.iter().copied().fold(0.0, f64::max),
            slow_kept: host.clients.lock().iter().any(|c| c.id == slow.client.id),
            slow_got: order.len(),
            slow_in_order: order.windows(2).all(|w| w[1] > w[0]),
        };
        task.abort();
        fast.stop();
        slow.stop();
        run
    }

    #[tokio::test]
    async fn a_slow_clients_audio_is_kept_in_order_and_holds_no_one_else() {
        let liveness = Liveness::default();
        let slow = FakeSocket::new(1, 150.0 * 1024.0, 600 * 1024, liveness);
        let a = audio_run(slow, liveness, 3.0, 3.0).await;
        assert!(
            a.slow_kept,
            "a slow client's audio is never dropped for its drain"
        );
        assert!(
            a.slow_in_order && a.slow_got >= a.chunks - 2,
            "{}/{}",
            a.slow_got,
            a.chunks
        );
        assert!(
            a.fast_got >= a.chunks - 2 && a.fast_late_max < 0.1,
            "latest {} s",
            a.fast_late_max
        );
    }

    #[tokio::test]
    async fn a_dead_client_is_dropped_while_the_other_keeps_its_cadence() {
        let liveness = Liveness {
            stall_s: 1.5,
            probe_s: 0.1,
        };
        let dead = FakeSocket::new(1, 0.0, 600 * 1024, liveness);
        let a = audio_run(dead, liveness, 3.5, 0.0).await;
        assert!(
            !a.slow_kept,
            "a dead client is dropped from the audio fan-out"
        );
        assert!(
            a.fast_got >= a.chunks - 2 && a.fast_late_max < 0.1,
            "latest {} s",
            a.fast_late_max
        );
    }

    /// A frame of the capture's framing at depth `n`: blocks of `len(i)` bytes each filled with
    /// its index, the primary filled with 0xEE, `quiet` on the second byte.
    fn red_frame(n: usize, quiet: bool) -> Vec<u8> {
        let len = |i: usize| 3 + i;
        let mut out = vec![0x01, n as u8 | if quiet { AUDIO_QUIET } else { 0 }];
        out.extend_from_slice(&0x0102_0304u32.to_be_bytes());
        for i in 0..n {
            let offset = ((n - i) * 480) as u32;
            let word = (offset << 10) | len(i) as u32;
            out.extend_from_slice(&[0x80, (word >> 16) as u8, (word >> 8) as u8, word as u8]);
        }
        out.push(0x00);
        for i in 0..n {
            out.extend(std::iter::repeat_n(i as u8, len(i)));
        }
        out.extend_from_slice(&[0xEE; 5]);
        out
    }

    #[test]
    fn a_shed_frame_keeps_the_newest_blocks_and_the_primary() {
        let shed = shed_red(&red_frame(3, false), 1).expect("shed");
        let mut want = vec![0x01, 1, 1, 2, 3, 4];
        let word = (480u32 << 10) | 5;
        want.extend_from_slice(&[
            0x80,
            (word >> 16) as u8,
            (word >> 8) as u8,
            word as u8,
            0x00,
        ]);
        want.extend_from_slice(&[2; 5]);
        want.extend_from_slice(&[0xEE; 5]);
        assert_eq!(&shed[..], &want[..]);
    }

    #[test]
    fn depth_zero_is_the_plain_framing_with_the_quiet_bit_kept() {
        assert_eq!(
            &shed_red(&red_frame(2, true), 0).expect("shed")[..],
            &[0x01, AUDIO_QUIET, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE]
        );
        assert_eq!(
            &shed_red(&red_frame(2, false), 0).expect("shed")[..],
            &[0x01, 0x00, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE]
        );
    }

    #[test]
    fn a_frame_at_or_under_the_depth_or_malformed_is_left_alone() {
        assert_eq!(shed_red(&red_frame(2, false), 2), None);
        assert_eq!(shed_red(&red_frame(0, false), 0), None);
        assert_eq!(shed_red(&[0x01, AUDIO_QUIET], 0), None);
        assert_eq!(
            shed_red(&[&[0x01, AUDIO_PCM][..], &[0; 3840]].concat(), 0),
            None,
            "raw PCM has nothing to shed"
        );
        let frame = red_frame(2, false);
        assert_eq!(shed_red(&frame[..12], 1), None, "headers cut short");
        assert_eq!(
            shed_red(&frame[..frame.len() - 8], 1),
            None,
            "blocks cut short"
        );
        let mut video = frame;
        video[0] = 0x04;
        assert_eq!(shed_red(&video, 0), None);
    }

    /// Ticks of `RedShed` half a second apart, the audio writing `audio_bps(depth)` and the
    /// steer at a target in kbit/s under a 16 Mbit/s ceiling, its path congested or not; the depths
    /// after each.
    fn shed_run(ticks: &[Option<(f64, bool)>], audio_bps: impl Fn(usize) -> f64) -> Vec<usize> {
        let mut shed = RedShed::default();
        let (mut written, mut at) = (0u64, 0.0);
        let mut depths = Vec::new();
        shed.tick(2, written, Some((16_000.0, false)), None, 16_000.0, at);
        for tick in ticks {
            let depth = shed.depth().unwrap_or(2);
            written += (audio_bps(depth) / 8.0 * 0.5) as u64;
            at += 0.5;
            shed.tick(2, written, *tick, None, 16_000.0, at);
            depths.push(shed.depth().unwrap_or(2));
        }
        depths
    }

    #[test]
    fn a_starved_path_sheds_redundancy_and_a_wide_one_brings_it_back() {
        // 128 kbit/s Opus in 10 ms frames: about 140 kbit/s plain, 270 at depth 1, 400 at 2.
        let audio = |depth: usize| 140_000.0 + 130_000.0 * depth as f64;
        let mut ticks = vec![Some((100.0, true)); 4];
        ticks.extend([Some((300.0, true)); 4]);
        ticks.extend([Some((4_500.0, false)); 4]);
        ticks.extend([None]);
        let depths = shed_run(&ticks, audio);
        assert_eq!(
            &depths[..4],
            &[1, 0, 0, 0],
            "a payload a tick, down to plain Opus"
        );
        assert_eq!(
            &depths[4..8],
            &[0, 0, 0, 0],
            "video at 300 kbit/s beside it holds plain Opus"
        );
        assert_eq!(
            &depths[8..12],
            &[1, 2, 2, 2],
            "a 5 Mbit/s path takes it back"
        );
        assert_eq!(depths[12], 2);
    }

    #[test]
    fn a_light_screen_on_a_returned_path_takes_the_payloads_back_once_calm() {
        let audio = |depth: usize| 140_000.0 + 130_000.0 * depth as f64;
        let mut ticks = vec![Some((100.0, true)); 2];
        // The target stays where the narrow path cut it: the screen asks for no more.
        ticks.extend([Some((300.0, false)); 14]);
        let depths = shed_run(&ticks, audio);
        assert_eq!(&depths[..2], &[1, 0]);
        // The last congested tick is the second; the target stops counting as cut RED_CALM_S on.
        let back = 1 + (RED_CALM_S / 0.5) as usize;
        assert!(
            depths[2..back].iter().all(|d| *d == 0),
            "not before the path read no queue for RED_CALM_S: {depths:?}"
        );
        assert_eq!(&depths[back..back + 2], &[1, 2], "then a payload a tick");
        let mut queued = vec![Some((100.0, true)); 2];
        queued.extend((0..24).map(|i| Some((300.0, i % 8 == 7))));
        assert!(
            shed_run(&queued, audio)[2..].iter().all(|d| *d == 0),
            "a path that keeps queueing keeps the audio plain"
        );
    }

    #[test]
    fn a_target_the_steer_cut_sheds_though_its_ticks_then_stop() {
        let audio = |depth: usize| 140_000.0 + 130_000.0 * depth as f64;
        // The step: the target comes down once, then the gate holds the stream (congested)
        // and the steer reads nothing more.
        let mut ticks = vec![Some((4_500.0, false)), Some((100.0, false))];
        ticks.extend([Some((100.0, true)); 4]);
        assert_eq!(&shed_run(&ticks, audio)[1..4], &[1, 0, 0]);
    }

    #[test]
    fn a_paced_path_sheds_redundancy_under_a_steer_that_holds_its_target() {
        // The steer heard no round trip past a cut to 1.9 Mbit/s and holds it; the writer
        // reads its paced path delivering 460 kbit/s in all, of which the audio at depth 2
        // takes 400.
        let mut shed = RedShed::default();
        let steer = Some((1_883.0, true));
        let mut written = 0u64;
        shed.tick(2, written, steer, Some(460.0), 16_000.0, 0.0);
        let mut depths = Vec::new();
        for k in 1..=4 {
            let depth = shed.depth().unwrap_or(2);
            written += ((140_000.0 + 130_000.0 * depth as f64) / 8.0 * 0.5) as u64;
            shed.tick(2, written, steer, Some(460.0), 16_000.0, f64::from(k) * 0.5);
            depths.push(shed.depth().unwrap_or(2));
        }
        assert_eq!(depths[1..], [0, 0, 0], "{depths:?}");
        let mut held = RedShed::default();
        held.tick(2, 0, steer, None, 16_000.0, 0.0);
        held.tick(2, 25_000, steer, None, 16_000.0, 0.5);
        assert_eq!(
            held.depth(),
            None,
            "the steer's target alone leaves room for depth 2"
        );
    }

    #[test]
    fn a_shed_depth_lapses_once_no_tick_steps_it() {
        let mut shed = RedShed::default();
        shed.tick(2, 0, Some((16_000.0, false)), None, 16_000.0, 0.0);
        shed.tick(2, 25_000, Some((100.0, true)), None, 16_000.0, 0.5);
        assert_eq!(shed.depth_at(1.0), Some(1));
        assert_eq!(
            shed.depth_at(0.5 + RED_TICKED_S),
            None,
            "a socket that stopped owning its display takes the capture's depth"
        );
    }

    #[test]
    fn a_path_that_carries_the_redundancy_keeps_it() {
        let audio = |depth: usize| 140_000.0 + 130_000.0 * depth as f64;
        // 1.5 Mbit/s and wider: the depth-2 stream's 400 kbit/s stays under a quarter.
        assert!(
            shed_run(&[Some((1_300.0, true)); 8], audio)
                .iter()
                .all(|d| *d == 2)
        );
        assert!(
            shed_run(&[None; 4], audio).iter().all(|d| *d == 2),
            "nor does a display the steer does not hold"
        );
    }

    #[tokio::test]
    async fn a_shed_socket_takes_fewer_blocks_and_the_others_the_shared_frame() {
        let (narrow, wide) = (
            crate::ws::client::testing::Page::new(1, "controller"),
            crate::ws::client::testing::Page::new(2, "viewer"),
        );
        {
            let mut red = narrow.client.red.lock();
            let at = now();
            red.tick(2, 0, Some((16_000.0, false)), None, 16_000.0, at - 0.5);
            red.tick(2, 25_000, Some((100.0, true)), None, 16_000.0, at);
            assert_eq!(red.depth(), Some(1), "400 kbit/s of a 500 kbit/s path");
        }
        let host = Arc::new(Host {
            clients: Mutex::new(vec![narrow.client.clone(), wide.client.clone()]),
        });
        let (tx, rx) = broadcast::channel(8);
        let task = tokio::spawn(run_fanout(host, rx));
        let frame = Bytes::from(red_frame(2, false));
        tx.send(AudioPacket {
            data: frame.clone(),
            pts: 0,
            rtp_pts: 0,
            channels: 2,
            companion: false,
        })
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let got = |page: &crate::ws::client::testing::Page| match page.sent.lock().first() {
            Some(Frame::Binary(data)) => data.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(got(&narrow)[1], 1);
        assert_eq!(got(&narrow).len(), frame.len() - 4 - 3);
        assert_eq!(
            got(&wide),
            frame,
            "the other socket's frame is the capture's"
        );
        task.abort();
    }

    #[tokio::test]
    async fn companion_frames_stay_off_this_wire() {
        let page = crate::ws::client::testing::Page::new(9, "controller");
        let host = Arc::new(Host {
            clients: Mutex::new(vec![page.client.clone()]),
        });
        let (tx, rx) = broadcast::channel(8);
        let task = tokio::spawn(run_fanout(host, rx));
        let frame = |companion| AudioPacket {
            data: Bytes::from_static(&[1, 0, 9]),
            pts: 0,
            rtp_pts: 0,
            channels: 2,
            companion,
        };
        tx.send(frame(true)).unwrap();
        tx.send(frame(false)).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(page.sent.lock().len(), 1);
        task.abort();
    }

    /// A page that has not said it takes PCM hears a PCM stream in Opus from the packet it joins
    /// at, the sound's end marked, and PCM once it has said so; the page beside it is sent the
    /// capture's own bytes throughout.
    #[tokio::test]
    async fn a_page_that_said_nothing_of_pcm_is_sent_opus_from_its_first_packet() {
        let pages = [9, 10].map(|id| crate::ws::client::testing::Page::new(id, "controller"));
        pages[0].client.set_takes_pcm(true);
        let host = Arc::new(Host {
            clients: Mutex::new(pages.iter().map(|p| p.client.clone()).collect()),
        });
        let (tx, rx) = broadcast::channel(8);
        let task = tokio::spawn(run_fanout(host, rx));
        let packet = |flags: u8, level: f32| {
            let mut data = vec![0x01, AUDIO_PCM | flags];
            for i in 0..960 {
                data.extend_from_slice(&((i as f32 * 0.07).sin() * level).to_le_bytes());
            }
            AudioPacket {
                data: Bytes::from(data),
                pts: 0,
                rtp_pts: 0,
                channels: 2,
                companion: false,
            }
        };
        let heard = |page: usize| -> Vec<(u8, usize)> {
            let sent = pages[page].sent.lock();
            sent.iter()
                .map(|f| match f {
                    Frame::Binary(b) => (b[1], b.len()),
                    _ => (0xff, 0),
                })
                .collect()
        };
        let settle = || tokio::time::sleep(Duration::from_millis(60));
        tx.send(packet(0, 0.5)).unwrap();
        tx.send(packet(0, 0.5)).unwrap();
        tx.send(packet(AUDIO_QUIET, 0.0)).unwrap();
        settle().await;
        let raw = 2 + 960 * 4;
        assert_eq!(
            heard(0),
            [
                (AUDIO_PCM, raw),
                (AUDIO_PCM, raw),
                (AUDIO_PCM | AUDIO_QUIET, raw)
            ]
        );
        let opus = heard(1);
        let flags: Vec<u8> = opus.iter().map(|(flags, _)| *flags).collect();
        assert_eq!(flags, [0, 0, AUDIO_QUIET, AUDIO_QUIET], "{opus:?}");
        assert!(opus.iter().all(|(_, len)| *len < 600), "{opus:?}");
        pages[1].client.set_takes_pcm(true);
        tx.send(packet(0, 0.5)).unwrap();
        settle().await;
        assert_eq!(heard(1).last(), Some(&(AUDIO_PCM, raw)));
        task.abort();
    }
}
