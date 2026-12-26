/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Built-in MP4 recorder: an independent pipeline that captures the desktop to a
//! ready-to-play fragmented MP4 without needing any connected client.
//!
//! One implementation serves three control surfaces — the Python module functions
//! (`start_recording` / `stop_recording` / `recording_status`), the `PIXELFLUX_RECORD*`
//! environment variables (record from process start), and the `record_start` /
//! `record_stop` / `record_status` commands of [`crate::computer_use`] — so their
//! behavior cannot drift.
//!
//! The recorder is a consumer of the existing capture machinery, never a hook inside an
//! encoder:
//!
//! * **X11**: it always runs its own [`crate::x11::run_capture`] instance against the root
//!   window (a second capture of the same root is independent of any streaming session), with
//!   the encoded frames delivered straight into the recorder's queue.
//! * **Wayland**: the compositor lives in this process and allows one capture per output, so
//!   the recorder attaches at the delivery layer. When the output is already being captured
//!   for a streaming client it taps that stream (and paces recovery keyframes through the
//!   standard `RequestIdr` command); when the output is idle it starts its own capture with no
//!   Python callback and taps the identical delivery point.
//! * **Windows**: every recorded monitor gets a capture of its own, independent of any streaming
//!   session's.
//!
//! Frames cross into the recorder through one bounded queue, mirroring the Unix-socket sink's
//! isolation contract: the delivery thread only clones an `Arc` and `try_send`s, an overflowing
//! queue drops frames (never blocks the pipeline), and all muxing happens on the recorder's own
//! writer thread. Timestamps are wall-clock, so the damage-driven, variable-rate frame flow
//! lands at its true times in the MP4.
//!
//! Sound comes from an Ogg Opus stream on a Unix socket, the shape pcmflux serves, read by a
//! thread of its own: the `OpusHead` declares the track, and each packet's decode time is
//! its place under its page's granule position, laid onto the recording clock from the first
//! packet's arrival. On Windows the host hands its Opus packets over itself.
//!
//! An MP4 holds one picture size, so a recording is a set of files. Each recorded screen has a
//! writer of its own, and a writer opens its next file when its screen's picture changes size
//! (once the new size has held for [`SETTLE`]) or when the screen is destroyed, the next file
//! starting at the keyframe after. The named path is the first file; the next take
//! `-2`, `-3` before the extension. On Wayland a recording of every screen
//! ([`RecordOptions::all_screens`]) adds a writer for each other screen that delivers frames,
//! named `-display<id>` (`take-display2.mp4`, `take-display2-2.mp4`); views are left out,
//! the screen they show being recorded already. The first screen's files carry the audio.
//! A caller that checked the named path hands over its directory as it opened it
//! ([`RecordDir::Held`]), and every file is created there by name, `O_NOFOLLOW`, never by a
//! path looked up again. The named file replaces a file of this user's alone already there, or,
//! where the caller keeps what is there ([`Existing::Keep`]), is created new at the first free
//! name of `-2`, `-3` before the extension, which the recording then goes by; every later file
//! is created new, skipping names already taken.

pub mod mp4;
pub mod ogg;
/// What feeds a recording, and how its files are created.
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(windows, path = "windows.rs")]
mod system;

pub use system::*;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::CaptureSettings;
use crate::encoders::software::EncodedStripe;

/// Recorder queue bound, matching the socket sink's stalled-consumer policy: a writer that
/// falls this far behind loses frames instead of growing memory or blocking the encoder.
const QUEUE_CAP: usize = 256;

/// What crosses into the writer: a video frame as its `Arc`-shared encoded payload, the byte
/// offset where the Annex-B stream starts (past the wire header when present), the
/// wall-clock capture time, and its screen's lifetime count ([`TapEntry::epoch`]); or an
/// audio packet with its decode time on the 48 kHz clock.
enum Tap {
    #[expect(
        clippy::rc_buffer,
        reason = "the encoder's buffer as it hands it over; an `Arc<[u8]>` would copy every frame"
    )]
    Video(Arc<Vec<u8>>, usize, u64, u64),
    Audio(Vec<u8>, u64),
}

/// How long a new picture size has to hold before its screen's file is closed and the next
/// opened at that size: a window dragged to a new size passes through many, and only the one
/// it comes to rest at gets a file.
pub const SETTLE: Duration = Duration::from_secs(1);

/// Frames held at a new size while it settles; past this the size counts as settled.
const HELD_CAP: usize = 240;

/// Audio packets held before the video's first IDR opens the file: ten seconds of 20 ms
/// packets, the oldest dropped past that.
const EARLY_AUDIO_CAP: usize = 500;

/// Which capture system feeds the recording.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PreferredBackend {
    X11,
    Wayland,
}

/// Resolved recording parameters. Environment variables provide the defaults; explicit
/// Python/REST arguments override them.
#[derive(Clone)]
pub struct RecordOptions {
    pub path: String,
    pub display_id: u32,
    /// Capture fps cap for a recorder-owned capture (`<= 0` = default 30). An attached
    /// recording follows the live session's rate.
    pub fps: f64,
    /// Bitrate override in kbps for a recorder-owned capture (`<= 0` = settings default).
    pub bitrate_kbps: i32,
    /// Recovery-keyframe cadence in seconds (`<= 0` = default 2.0). Recorder-owned captures
    /// carry it in their settings (scheduled IDRs); attached recordings pace standard
    /// request-IDR commands at this interval.
    pub keyframe_interval_s: f64,
    pub backend: Option<PreferredBackend>,
    /// Full capture settings for a recorder-owned capture; `None` derives them (full root /
    /// current output geometry, H.264 full-frame).
    pub capture: Option<CaptureSettings>,
    /// Unix socket serving an Ogg Opus stream to record as the audio track; empty for none.
    pub audio_socket: String,
    /// What the raw Opus packets are that the host hands over itself (`write_audio_frame`, on
    /// Windows), which has no such socket; `None` for none.
    pub audio: Option<ogg::OpusHead>,
    /// Also record every other monitor on Windows, and on Wayland every other screen that
    /// delivers frames while the recording runs, each into files of its own; views are left out.
    /// X11 records the root, which holds every screen already.
    pub all_screens: bool,
    /// Where the files are created: by `path`, or in a directory the caller holds.
    pub dir: RecordDir,
    /// What the named file does to a file already at `path`.
    pub existing: Existing,
}

/// What a recording's named file does to a file already at its path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Existing {
    /// Writes over it, when it is this user's file alone.
    #[default]
    Replace,
    /// Leaves it as it is: the named file is created new at the first free name of `-2`, `-3`
    /// before the extension, which the status reports as the recording's path and its next
    /// files are named after.
    Keep,
}

/// Where a recording's files are created.
#[derive(Clone, Debug, Default)]
pub enum RecordDir {
    /// By the named path, its directories looked up again for every file.
    #[default]
    Path,
    /// In this directory, each file by the last component of its path: the caller resolved
    /// the named path's directory and opened it, so a link swapped into that path since moves
    /// no file out of it. The paths stay what the status reports.
    Held(Arc<DirHandle>),
    /// The named path's directory, which the caller could not open: the failure creating the
    /// named file reports, after the refusals that come before it.
    Unopened(Arc<std::io::Error>),
}

impl RecordOptions {
    /// Options seeded entirely from `PIXELFLUX_RECORD_*` environment variables.
    pub fn from_env(path: String) -> Self {
        let f = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<f64>().ok());
        let backend = match std::env::var("PIXELFLUX_RECORD_BACKEND").ok().as_deref() {
            Some("x11") => Some(PreferredBackend::X11),
            Some("wayland") => Some(PreferredBackend::Wayland),
            _ => None,
        };
        Self {
            path,
            display_id: f("PIXELFLUX_RECORD_DISPLAY").map(|v| v as u32).unwrap_or(0),
            fps: f("PIXELFLUX_RECORD_FPS").unwrap_or(0.0),
            bitrate_kbps: f("PIXELFLUX_RECORD_BITRATE").map(|v| v as i32).unwrap_or(0),
            keyframe_interval_s: f("PIXELFLUX_RECORD_KEYFRAME_S").unwrap_or(0.0),
            backend,
            capture: None,
            audio_socket: std::env::var("PIXELFLUX_RECORD_AUDIO").unwrap_or_default(),
            audio: None,
            all_screens: false,
            dir: RecordDir::Path,
            existing: Existing::Replace,
        }
    }

    fn effective_fps(&self) -> f64 {
        if self.fps > 0.0 { self.fps } else { 30.0 }
    }

    fn effective_keyframe_s(&self) -> f64 {
        if self.keyframe_interval_s > 0.0 {
            self.keyframe_interval_s
        } else {
            2.0
        }
    }
}

/// Live counters shared between the feeding side (delivery threads), the writer threads, and
/// the status surfaces.
struct RecShared {
    start: Instant,
    enqueued: AtomicU64,
    dropped: AtomicU64,
    skipped_non_h264: AtomicU64,
    /// Every recorded screen, the first screen first, each with the files it wrote.
    screens: Mutex<Vec<Arc<ScreenShared>>>,
    error: Mutex<Option<String>>,
}

impl RecShared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            enqueued: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            skipped_non_h264: AtomicU64::new(0),
            screens: Mutex::new(Vec::new()),
            error: Mutex::new(None),
        })
    }

    fn set_error(&self, msg: String) {
        let mut g = self.error.lock().unwrap();
        if g.is_none() {
            eprintln!("[recorder] {msg}");
            *g = Some(msg);
        }
    }

    /// Every file written so far, the first screen's first, each screen's in order.
    fn files(&self) -> Vec<RecordedFile> {
        self.screens
            .lock()
            .unwrap()
            .iter()
            .flat_map(|s| s.files.lock().unwrap().clone())
            .collect()
    }
}

/// One recorded screen: the files its writer has opened, the last the one being written.
struct ScreenShared {
    display_id: u32,
    files: Mutex<Vec<RecordedFile>>,
}

/// One file of a recording.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecordedFile {
    pub path: String,
    /// The display id of the screen it holds.
    pub display_id: u32,
    /// Where it starts on the recording's clock; its own timeline starts at zero, except the
    /// first screen's first file, which keeps the recording's.
    pub start_s: f64,
    pub frames: u64,
    pub sync_frames: u64,
    pub audio_frames: u64,
    pub bytes: u64,
    pub duration_s: f64,
    pub width: u32,
    pub height: u32,
}

/// Point-in-time view of the recorder, identical across the Python, env, and REST surfaces.
#[derive(Clone, Debug)]
pub struct RecordingStatus {
    pub active: bool,
    pub path: String,
    pub backend: &'static str,
    pub mode: &'static str,
    pub frames: u64,
    pub sync_frames: u64,
    pub audio_frames: u64,
    pub dropped: u64,
    pub skipped_non_h264: u64,
    pub bytes: u64,
    pub duration_s: f64,
    pub width: u32,
    pub height: u32,
    pub error: Option<String>,
    /// The display id of the first screen, whose files carry the audio.
    pub display_id: u32,
    /// Every file written, the first screen's first. `path` is the first of them, the counters
    /// above their sums, and `width`/`height` the first screen's latest picture.
    pub files: Vec<RecordedFile>,
}

/// Enqueue one delivered frame for muxing. Only H.264 is recordable; JPEG or another codec is
/// counted and skipped so the surfaces can report a
/// clear "nothing recordable" error instead of writing a corrupt file.
fn offer_frame(shared: &RecShared, tx: &SyncSender<Tap>, epoch: u64, stripes: &[EncodedStripe]) {
    if stripes.is_empty() {
        return;
    }
    if stripes.len() != 1
        || stripes[0].codec != crate::encoders::Codec::H264
        || stripes[0].stripe_y_start != 0
    {
        shared.skipped_non_h264.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let s = &stripes[0];
    if s.data.is_empty() {
        return;
    }
    let offset = if s.data.len() >= 10 && s.data[0] == 0x04 {
        10
    } else {
        0
    };
    if s.data.len() == offset {
        return;
    }
    let pts_us = shared.start.elapsed().as_micros() as u64;
    match tx.try_send(Tap::Video(s.data.clone(), offset, pts_us, epoch)) {
        Ok(()) => {
            shared.enqueued.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Full(_)) => {
            shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Where one screen's writer puts its files.
struct ScreenOut {
    /// The recording's named path, which the file names derive from.
    base: String,
    /// Where the files are created.
    dir: RecordDir,
    /// The screen's display id in its file names; `None` for the first screen.
    display: Option<u32>,
    /// The named file, opened at start: the first screen's first file.
    first: Option<std::fs::File>,
    audio: Option<mp4::AudioTrackConfig>,
    settle: Duration,
}

/// The `index`th file of a screen: the named path itself for the first screen's first, then
/// `-<index>` and, for another screen, `-display<id>` before the extension.
fn file_name(base: &str, display: Option<u32>, index: u32) -> String {
    let dir_end = base.rfind(std::path::is_separator).map_or(0, |i| i + 1);
    let (stem, ext) = match base[dir_end..].rfind('.') {
        Some(dot) if dot > 0 => base.split_at(dir_end + dot),
        _ => (base, ""),
    };
    let mut name = stem.to_string();
    if let Some(d) = display {
        name.push_str(&format!("-display{d}"));
    }
    if index > 1 {
        name.push_str(&format!("-{index}"));
    }
    name + ext
}

/// A file being written: its writer, its entry in the screen's list, the picture size its
/// header states, where it starts on the recording clock, and the screen lifetime it holds.
struct OpenFile {
    writer: mp4::FragmentWriter<std::io::BufWriter<std::fs::File>>,
    entry: usize,
    width: u32,
    height: u32,
    base_us: u64,
    epoch: u64,
}

/// Frames at a new picture size, held while the size settles.
struct Held {
    cfg: mp4::TrackConfig,
    samples: Vec<(Vec<u8>, bool, u64)>,
    since: Instant,
}

/// One screen's writer: its files, and the next one's number.
struct ScreenFiles {
    out: ScreenOut,
    screen: Arc<ScreenShared>,
    next: u32,
    cur: Option<OpenFile>,
    early_audio: VecDeque<(Vec<u8>, u64)>,
}

impl ScreenFiles {
    /// Open the next file at `cfg`'s picture, its timeline from `pts_us` (from zero for the
    /// named file), with the audio held for it.
    fn open(&mut self, cfg: &mp4::TrackConfig, pts_us: u64, epoch: u64) -> Result<(), String> {
        let (file, path, base_us) = match self.out.first.take() {
            Some(file) => (file, self.out.base.clone(), 0),
            None => {
                let (file, path) = create_free(
                    &self.out.dir,
                    &self.out.base,
                    self.out.display,
                    &mut self.next,
                )?;
                (file, path, pts_us)
            }
        };
        self.next = self.next.max(2);
        let mut writer = mp4::FragmentWriter::new(std::io::BufWriter::new(file));
        if let Some(audio) = &self.out.audio {
            writer = writer.with_audio(audio.clone());
        }
        writer
            .write_init(cfg)
            .map_err(|e| format!("MP4 init write failed: {e}"))?;
        let audio_base = audio_ticks(base_us);
        for (packet, dts) in self.early_audio.drain(..) {
            if dts >= audio_base {
                writer
                    .push_audio(packet, dts - audio_base)
                    .map_err(|e| format!("MP4 write failed: {e}"))?;
            }
        }
        let mut files = self.screen.files.lock().unwrap();
        files.push(RecordedFile {
            path: path.clone(),
            display_id: self.screen.display_id,
            start_s: base_us as f64 / 1e6,
            width: cfg.width,
            height: cfg.height,
            ..Default::default()
        });
        println!("[recorder] writing {path} ({}x{})", cfg.width, cfg.height);
        self.cur = Some(OpenFile {
            writer,
            entry: files.len() - 1,
            width: cfg.width,
            height: cfg.height,
            base_us,
            epoch,
        });
        Ok(())
    }

    fn push_video(&mut self, data: Vec<u8>, sync: bool, pts_us: u64) -> Result<(), String> {
        let Some(f) = self.cur.as_mut() else {
            return Ok(());
        };
        f.writer
            .push_sample(data, sync, pts_us.saturating_sub(f.base_us))
            .map_err(|e| format!("MP4 write failed: {e}"))?;
        self.publish(false);
        Ok(())
    }

    fn push_audio(&mut self, packet: Vec<u8>, dts: u64) -> Result<(), String> {
        let Some(f) = self.cur.as_mut() else {
            if self.early_audio.len() >= EARLY_AUDIO_CAP {
                self.early_audio.pop_front();
            }
            self.early_audio.push_back((packet, dts));
            return Ok(());
        };
        let audio_base = audio_ticks(f.base_us);
        if dts < audio_base {
            return Ok(());
        }
        f.writer
            .push_audio(packet, dts - audio_base)
            .map_err(|e| format!("MP4 write failed: {e}"))?;
        self.publish(false);
        Ok(())
    }

    /// Copy the open file's counters into its entry. The writer holds one sample back to learn
    /// its duration, so while the file is open that sample counts as written.
    fn publish(&self, finished: bool) {
        let Some(f) = self.cur.as_ref() else {
            return;
        };
        let st = f.writer.stats();
        let mut files = self.screen.files.lock().unwrap();
        let e = &mut files[f.entry];
        e.frames = st.samples + u64::from(!finished);
        e.sync_frames = st.sync_samples;
        e.audio_frames = st.audio_samples;
        e.bytes = st.bytes;
        e.duration_s = st.duration_us as f64 / 1e6;
    }

    /// Finish the open file, if any.
    fn close(&mut self) -> Result<(), String> {
        let Some(f) = self.cur.take() else {
            return Ok(());
        };
        let entry = f.entry;
        let st = f
            .writer
            .finish()
            .map_err(|e| format!("MP4 finalize failed: {e}"))?;
        let mut files = self.screen.files.lock().unwrap();
        let e = &mut files[entry];
        e.frames = st.samples;
        e.sync_frames = st.sync_samples;
        e.audio_frames = st.audio_samples;
        e.bytes = st.bytes;
        e.duration_s = st.duration_us as f64 / 1e6;
        println!(
            "[recorder] finished {}: {} frames ({} sync), {} audio packets, {:.2}s, {} bytes",
            e.path, e.frames, e.sync_frames, e.audio_frames, e.duration_s, e.bytes
        );
        Ok(())
    }

    /// Close the open file and open the next at the held size, its frames first.
    fn commit(&mut self, held: Held, epoch: u64) -> Result<(), String> {
        self.close()?;
        let Some(&(_, _, first_pts)) = held.samples.first() else {
            return Ok(());
        };
        self.open(&held.cfg, first_pts, epoch)?;
        for (data, sync, pts_us) in held.samples {
            self.push_video(data, sync, pts_us)?;
        }
        Ok(())
    }
}

/// A recording-clock time in microseconds on the audio track's 48 kHz clock.
fn audio_ticks(us: u64) -> u64 {
    us * u64::from(mp4::OPUS_TIMESCALE) / 1_000_000
}

/// Start a screen's writer thread and list the screen; `None` when the thread does not start.
fn spawn_writer(
    rx: Receiver<Tap>,
    out: ScreenOut,
    shared: Arc<RecShared>,
    display_id: u32,
) -> Option<thread::JoinHandle<()>> {
    let screen = Arc::new(ScreenShared {
        display_id,
        files: Mutex::new(Vec::new()),
    });
    let first = out.display.is_none();
    let join = thread::Builder::new()
        .name(format!("pf-recorder-{display_id}"))
        .spawn({
            let (shared, screen) = (shared.clone(), screen.clone());
            move || writer_thread(rx, out, shared, screen)
        })
        .map_err(|e| eprintln!("[recorder] failed to spawn a writer for display {display_id}: {e}"))
        .ok()?;
    let mut screens = shared.screens.lock().unwrap();
    // The first screen leads the list, however late its writer starts.
    if first {
        screens.insert(0, screen);
    } else {
        screens.push(screen);
    }
    Some(join)
}

/// Writer-thread body for one screen: drain the queue, convert Annex-B to AVCC, and mux.
/// A file starts at an IDR with parameter sets; earlier frames are discarded and audio packets
/// held. A keyframe at another picture size holds its frames until the size has settled, then
/// the file is closed and the next opened with them; a frame from a newer lifetime of the
/// screen closes the file, and the next keyframe opens another. Runs until every sender is
/// dropped (stop) or a write error occurs, then finishes the open file.
fn writer_thread(
    rx: Receiver<Tap>,
    out: ScreenOut,
    shared: Arc<RecShared>,
    screen: Arc<ScreenShared>,
) {
    let settle = out.settle;
    let mut files = ScreenFiles {
        out,
        screen,
        next: 1,
        cur: None,
        early_audio: VecDeque::new(),
    };
    let mut builder = mp4::H264SampleBuilder::new();
    let mut held: Option<Held> = None;
    let mut epoch = 0u64;
    let result: Result<(), String> = (|| {
        loop {
            let item = match held.as_ref() {
                Some(h) => match rx.recv_timeout(settle.saturating_sub(h.since.elapsed())) {
                    Ok(item) => Some(item),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(item) => Some(item),
                    Err(_) => break,
                },
            };
            if held.as_ref().is_some_and(|h| h.since.elapsed() >= settle) {
                files.commit(held.take().unwrap(), epoch)?;
            }
            let (buf, offset, pts_us, frame_epoch) = match item {
                None => continue,
                Some(Tap::Audio(packet, dts)) => {
                    files.push_audio(packet, dts)?;
                    continue;
                }
                Some(Tap::Video(buf, offset, pts_us, frame_epoch)) => {
                    (buf, offset, pts_us, frame_epoch)
                }
            };
            if frame_epoch != epoch {
                // The screen was destroyed since: what it shows next goes in the next file.
                epoch = frame_epoch;
                held = None;
                files.close()?;
            }
            let Some(sample) = builder.build_sample(&buf[offset..]) else {
                continue;
            };
            if sample.sync && builder.have_parameter_sets() {
                let Some(cfg) = builder.track_config() else {
                    return Err("failed to parse H.264 SPS for MP4 init".to_string());
                };
                let size = (cfg.width, cfg.height);
                match files.cur.as_ref() {
                    None => {
                        held = None;
                        files.open(&cfg, pts_us, epoch)?;
                    }
                    Some(f) if (f.width, f.height) == size => held = None,
                    Some(_) => {
                        if held
                            .as_ref()
                            .is_none_or(|h| (h.cfg.width, h.cfg.height) != size)
                        {
                            held = Some(Held {
                                cfg,
                                samples: Vec::new(),
                                since: Instant::now(),
                            });
                        }
                    }
                }
            }
            if let Some(h) = held.as_mut() {
                h.samples.push((sample.data, sample.sync, pts_us));
                if h.samples.len() >= HELD_CAP || h.since.elapsed() >= settle {
                    files.commit(held.take().unwrap(), epoch)?;
                }
                continue;
            }
            files.push_video(sample.data, sample.sync, pts_us)?;
        }
        if let Some(h) = held.take() {
            files.commit(h, epoch)?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        shared.set_error(e);
    }
    if let Err(e) = files.close() {
        shared.set_error(e);
    }
    if let Some(empty) = files.out.first.take() {
        shared.set_error(
            "no recordable H.264 frames received (the session must produce a single \
             full-frame H.264 stream; JPEG and the other codecs cannot be recorded)"
                .to_string(),
        );
        files.out.dir.remove(&files.out.base, &empty);
    }
}

/// Capture settings for a recorder-owned capture: explicit settings when given (validated
/// H.264), otherwise derived defaults, always forced to the one recordable shape (full-frame
/// H.264, no socket rebind, scheduled recovery keyframes).
fn own_capture_settings(opts: &RecordOptions) -> Result<CaptureSettings, String> {
    let mut s = match &opts.capture {
        Some(explicit) => {
            if explicit.codec != crate::encoders::Codec::H264 {
                return Err("recording requires H.264 capture settings (codec='h264')".to_string());
            }
            explicit.clone()
        }
        None => CaptureSettings {
            width: 0,
            height: 0,
            codec: crate::encoders::Codec::H264,
            capture_cursor: true,
            target_fps: opts.effective_fps(),
            ..Default::default()
        },
    };
    s.recording_socket = String::new();
    if opts.fps > 0.0 {
        s.target_fps = opts.fps;
    }
    if opts.bitrate_kbps > 0 {
        s.video_bitrate_kbps = opts.bitrate_kbps;
    }
    if s.keyframe_interval_s <= 0.0 {
        s.keyframe_interval_s = opts.effective_keyframe_s();
    }
    Ok(s)
}

/// A recording's status from its screens' files: live (`active`), or final once every writer
/// has finished.
fn assemble_status(
    path: &str,
    backend: &'static str,
    mode: &'static str,
    display_id: u32,
    shared: &RecShared,
    active: bool,
) -> RecordingStatus {
    let files = shared.files();
    let sum = |f: fn(&RecordedFile) -> u64| files.iter().map(f).sum::<u64>();
    let latest = files.iter().rev().find(|f| f.display_id == display_id);
    RecordingStatus {
        active,
        path: path.to_string(),
        backend,
        mode,
        frames: sum(|f| f.frames),
        sync_frames: sum(|f| f.sync_frames),
        audio_frames: sum(|f| f.audio_frames),
        dropped: shared.dropped.load(Ordering::Relaxed),
        skipped_non_h264: shared.skipped_non_h264.load(Ordering::Relaxed),
        bytes: sum(|f| f.bytes),
        duration_s: if active {
            shared.start.elapsed().as_secs_f64()
        } else {
            files
                .iter()
                .map(|f| f.start_s + f.duration_s)
                .fold(0.0, f64::max)
        },
        width: latest.map_or(0, |f| f.width),
        height: latest.map_or(0, |f| f.height),
        error: shared.error.lock().unwrap().clone(),
        display_id,
        files,
    }
}

/// Serialize a status into the JSON shape shared by the REST endpoints.
pub fn status_to_json(s: &RecordingStatus) -> serde_json::Value {
    serde_json::json!({
        "active": s.active,
        "path": s.path,
        "backend": s.backend,
        "mode": s.mode,
        "frames": s.frames,
        "sync_frames": s.sync_frames,
        "audio_frames": s.audio_frames,
        "dropped": s.dropped,
        "skipped_non_h264": s.skipped_non_h264,
        "bytes": s.bytes,
        "duration_s": s.duration_s,
        "width": s.width,
        "height": s.height,
        "error": s.error,
        "display": s.display_id,
        "files": s.files.iter().map(file_to_json).collect::<Vec<_>>(),
    })
}

/// One file of a status in the JSON shape the REST endpoints share; `display` is its screen's
/// display id.
pub fn file_to_json(f: &RecordedFile) -> serde_json::Value {
    serde_json::json!({
        "path": f.path,
        "display": f.display_id,
        "start_s": f.start_s,
        "frames": f.frames,
        "sync_frames": f.sync_frames,
        "audio_frames": f.audio_frames,
        "bytes": f.bytes,
        "duration_s": f.duration_s,
        "width": f.width,
        "height": f.height,
    })
}

/// Open the recording's file. The recording is the desktop: readable by its owner alone,
/// never written through a link someone else may have planted at a predictable name in a
/// shared directory, nor into a file there that is another's, or has another name too.
fn open_recording(dir: &RecordDir, path: &str) -> Result<std::fs::File, String> {
    let file = dir
        .create(path, false)
        .map_err(|e| format!("cannot create {path}: {e}"))?;
    this_users_alone(file, path)
}

/// The named file as `existing` says ([`open_recording`] where it replaces), and the path it
/// took: the named one, or where it keeps a file already there, the first free name after it.
fn open_named(
    dir: &RecordDir,
    path: &str,
    existing: Existing,
) -> Result<(std::fs::File, String), String> {
    match existing {
        Existing::Replace => Ok((open_recording(dir, path)?, path.to_string())),
        Existing::Keep => {
            let (file, path) = create_free(dir, path, None, &mut 1)?;
            Ok((this_users_alone(file, &path)?, path))
        }
    }
}

/// Create a file the caller did not name, next to the one it did: a new file only, never one
/// already there nor through a link, readable by its owner alone.
fn open_new_recording(dir: &RecordDir, path: &str) -> std::io::Result<std::fs::File> {
    dir.create(path, true)
}

/// Create the first of a screen's file names ([`file_name`]) from the `next`th on that is
/// free, by [`open_new_recording`], a name already taken skipped: the file and its path, `next`
/// moved past it.
fn create_free(
    dir: &RecordDir,
    base: &str,
    display: Option<u32>,
    next: &mut u32,
) -> Result<(std::fs::File, String), String> {
    let mut tries = 0;
    loop {
        let path = file_name(base, display, *next);
        *next += 1;
        match open_new_recording(dir, &path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 1000 => tries += 1,
            Err(e) => return Err(format!("cannot create {path}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::mpsc::sync_channel;

    // x264 SPS NALs, as in the mp4 tests: 640x360, 1284x722, 1920x1080.
    pub(super) const SPS_640X360: &str = "6742c01ed900a02ff970110000030001000003003c0f162e48";
    pub(super) const SPS_1284X722: &str = "67640020acd9405105de788c0440000003004000000f03c60c6580";
    const SPS_1920X1080: &str = "67f40028919b280f0044fc4e0220000003002000000781e30632c0";

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// An Annex-B access unit: a keyframe with its parameter sets, or a predicted frame.
    fn access_unit(sps: Option<&str>) -> Vec<u8> {
        let mut v = Vec::new();
        if let Some(sps) = sps {
            v.extend_from_slice(&[0, 0, 0, 1]);
            v.extend(hex(sps));
            v.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80]);
            v.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00]);
        } else {
            v.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a, 0x02, 0x00]);
        }
        v
    }

    /// A new directory of this test's own, removed with what it holds when dropped.
    pub(super) fn scratch(name: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("pf-record-{name}-"))
            .tempdir()
            .unwrap()
    }

    /// A keyframe at `sps` and `frames - 1` predicted frames, 10 ms apart from `*pts`.
    pub(super) fn feed(tx: &SyncSender<Tap>, sps: &str, frames: usize, pts: &mut u64, epoch: u64) {
        for i in 0..frames {
            let au = access_unit((i == 0).then_some(sps));
            tx.send(Tap::Video(Arc::new(au), 0, *pts, epoch)).unwrap();
            *pts += 10_000;
        }
    }

    /// One screen's writer fed by `body`; its files once it has finished.
    fn record(
        base: &std::path::Path,
        display: Option<u32>,
        settle: Duration,
        body: impl FnOnce(&SyncSender<Tap>),
    ) -> (Arc<RecShared>, Vec<RecordedFile>) {
        record_in(RecordDir::Path, base, display, settle, body)
    }

    /// `record`, its files created as `dir` says.
    pub(super) fn record_in(
        dir: RecordDir,
        base: &std::path::Path,
        display: Option<u32>,
        settle: Duration,
        body: impl FnOnce(&SyncSender<Tap>),
    ) -> (Arc<RecShared>, Vec<RecordedFile>) {
        let path = base.to_string_lossy().into_owned();
        let out = ScreenOut {
            first: display
                .is_none()
                .then(|| open_recording(&dir, &path).unwrap()),
            base: path,
            dir,
            display,
            audio: Some(mp4::AudioTrackConfig {
                sample_entry: Vec::new(),
            }),
            settle,
        };
        let shared = RecShared::new();
        let (tx, rx) = sync_channel::<Tap>(QUEUE_CAP);
        let join = spawn_writer(rx, out, shared.clone(), display.unwrap_or(0)).unwrap();
        body(&tx);
        drop(tx);
        join.join().unwrap();
        let files = shared.files();
        (shared, files)
    }

    /// The named path is the first file, the next number `-2`, `-3`, and another screen's
    /// files carry its display id, each before the extension.
    #[test]
    fn file_names_follow_the_named_path() {
        assert_eq!(file_name("/r/take.mp4", None, 1), "/r/take.mp4");
        assert_eq!(file_name("/r/take.mp4", None, 2), "/r/take-2.mp4");
        assert_eq!(file_name("/r/take.mp4", Some(2), 1), "/r/take-display2.mp4");
        assert_eq!(
            file_name("/r/take.mp4", Some(2), 3),
            "/r/take-display2-3.mp4"
        );
        assert_eq!(file_name("/r.d/take", None, 2), "/r.d/take-2");
        assert_eq!(file_name("/r/.take", None, 2), "/r/.take-2");
    }

    /// A keyframe at a new picture size closes the file and opens the next at that size once
    /// it settles; the next file skips a name already taken and leaves that file alone, starts
    /// its own timeline at its first frame, and takes the audio from there on.
    #[test]
    fn a_new_picture_size_opens_the_next_file() {
        let tmp = scratch("resize");
        let dir = tmp.path();
        std::fs::write(dir.join("take-2.mp4"), b"keep").unwrap();
        let (shared, files) = record(&dir.join("take.mp4"), None, Duration::ZERO, |tx| {
            let mut pts = 0;
            feed(tx, SPS_640X360, 5, &mut pts, 0);
            // A keyframe at the same size stays in the file.
            feed(tx, SPS_640X360, 5, &mut pts, 0);
            feed(tx, SPS_1284X722, 4, &mut pts, 0);
            for i in 0..3u64 {
                tx.send(Tap::Audio(vec![0xf8, 0, 0], audio_ticks(pts) + i * 960))
                    .unwrap();
            }
            feed(tx, SPS_1284X722, 2, &mut pts, 0);
        });
        assert_eq!(shared.error.lock().unwrap().clone(), None);
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let summary: Vec<_> = files
            .iter()
            .map(|f| (f.path.clone(), f.width, f.height, f.frames, f.audio_frames))
            .collect();
        assert_eq!(
            summary,
            [
                (p("take.mp4"), 640, 360, 10, 0),
                (p("take-3.mp4"), 1284, 722, 6, 3),
            ]
        );
        assert_eq!(files[0].start_s, 0.0);
        assert!(
            (files[1].start_s - 0.1).abs() < 1e-9,
            "{}",
            files[1].start_s
        );
        // Its own timeline: video to 60 ms, the audio from 40 ms to 100 ms.
        assert!(
            (files[1].duration_s - 0.1).abs() < 1e-6,
            "{}",
            files[1].duration_s
        );
        assert_eq!(std::fs::read(dir.join("take-2.mp4")).unwrap(), b"keep");
        for f in &files {
            let head = std::fs::read(&f.path).unwrap();
            assert_eq!(&head[4..8], b"ftyp", "{}", f.path);
            assert_eq!(head.len() as u64, f.bytes, "{}", f.path);
        }
    }

    /// Sizes a drag passes through get no file: only the one it rests at does, and a size that
    /// comes back to the file's own before settling opens none.
    #[test]
    fn a_drag_through_sizes_settles_into_one_file() {
        let tmp = scratch("drag");
        let dir = tmp.path();
        let settle = Duration::from_millis(300);
        let (_, files) = record(&dir.join("take.mp4"), None, settle, |tx| {
            let mut pts = 0;
            feed(tx, SPS_640X360, 3, &mut pts, 0);
            feed(tx, SPS_1284X722, 3, &mut pts, 0);
            feed(tx, SPS_640X360, 3, &mut pts, 0);
            std::thread::sleep(settle * 2);
            feed(tx, SPS_1284X722, 3, &mut pts, 0);
            feed(tx, SPS_1920X1080, 3, &mut pts, 0);
            // A still screen sends nothing more: the size settles on the clock.
            std::thread::sleep(settle * 2);
            feed(tx, SPS_1920X1080, 2, &mut pts, 0);
        });
        let sizes: Vec<_> = files
            .iter()
            .map(|f| (f.width, f.height, f.frames))
            .collect();
        assert_eq!(sizes, [(640, 360, 6), (1920, 1080, 5)]);
    }

    /// A screen destroyed and created again at the same size goes on in a new file.
    #[test]
    fn a_screen_created_again_gets_a_new_file() {
        let tmp = scratch("recreate");
        let dir = tmp.path();
        let (shared, files) = record(&dir.join("take.mp4"), Some(2), Duration::ZERO, |tx| {
            let mut pts = 0;
            feed(tx, SPS_640X360, 3, &mut pts, 0);
            // Frames of the old lifetime still queued keep their file.
            feed(tx, SPS_640X360, 2, &mut pts, 0);
            tx.send(Tap::Video(Arc::new(access_unit(None)), 0, pts, 1))
                .unwrap();
            pts += 10_000;
            feed(tx, SPS_640X360, 3, &mut pts, 1);
        });
        assert_eq!(shared.error.lock().unwrap().clone(), None);
        let names: Vec<_> = files
            .iter()
            .map(|f| (Path::new(&f.path).file_name().unwrap().to_owned(), f.frames))
            .collect();
        assert_eq!(
            names,
            [
                ("take-display2.mp4".into(), 5),
                ("take-display2-2.mp4".into(), 3)
            ]
        );
    }

    /// A screen that sends nothing recordable leaves no file and no error; the first screen
    /// that does is the recording's error, its named file removed.
    #[test]
    fn only_the_first_screen_must_record_something() {
        let tmp = scratch("empty");
        let dir = tmp.path();
        let (shared, files) = record(&dir.join("take.mp4"), Some(2), Duration::ZERO, |_| {});
        assert!(files.is_empty() && shared.error.lock().unwrap().is_none());
        let (shared, files) = record(&dir.join("take.mp4"), None, Duration::ZERO, |_| {});
        assert!(files.is_empty() && shared.error.lock().unwrap().is_some());
        assert!(!dir.join("take.mp4").exists());
    }
}
