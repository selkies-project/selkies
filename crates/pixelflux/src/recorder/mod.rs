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
//! * **Windows**: every selected real monitor gets an independent
//!   [`crate::ScreenCapture`] using WGC and H.264, and one writer of its own.
//!
//! Frames cross into the recorder through one bounded queue, mirroring the Unix-socket sink's
//! isolation contract: the delivery thread only clones an `Arc` and `try_send`s, an overflowing
//! queue drops frames (never blocks the pipeline), and all muxing happens on the recorder's own
//! writer thread. Timestamps are wall-clock, so the damage-driven, variable-rate frame flow
//! lands at its true times in the MP4.
//!
//! On Linux sound comes from an Ogg Opus stream on a Unix socket, the shape pcmflux serves,
//! read by a thread of its own: the `OpusHead` declares the track, and each packet's decode time
//! is its place under its page's granule position, laid onto the recording clock from the first
//! packet's arrival. A Windows host delivers raw Opus straight from its WASAPI capture through
//! [`write_audio_frame`], using the same arrival/sample-clock anchor without a socket hop or
//! an audio-library dependency in pixelflux.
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
//! ([`RecordDir::Held`]), and every file is created there by its last component alone —
//! `O_NOFOLLOW` on Linux, a reparse point never followed on Windows — never by a path looked
//! up again. The named file replaces a file of this user's alone already there, or,
//! where the caller keeps what is there ([`Existing::Keep`]), is created new at the first free
//! name of `-2`, `-3` before the extension, which the recording then goes by; every later file
//! is created new, skipping names already taken.

pub mod mp4;
pub mod ogg;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::{write_audio_error, write_audio_frame};

#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicBool;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc;
#[cfg(any(target_os = "linux", all(test, target_os = "windows")))]
use std::sync::mpsc::sync_channel;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::sync::{Arc, Mutex};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::thread;
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::time::Instant;

use crate::CaptureSettings;
#[cfg(target_os = "linux")]
use crate::ThreadCommand;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use crate::encoders::software::EncodedStripe;

/// Recorder queue bound, matching the socket sink's stalled-consumer policy: a writer that
/// falls this far behind loses frames instead of growing memory or blocking the encoder.
#[cfg(any(target_os = "linux", target_os = "windows"))]
const QUEUE_CAP: usize = 256;

/// What crosses into the writer: a video frame as its `Arc`-shared encoded payload, the byte
/// offset where the Annex-B stream starts (past the wire header when present), the
/// wall-clock capture time, and its screen's lifetime count ([`TapEntry::epoch`]); or an
/// audio packet with its decode time on the 48 kHz clock.
#[cfg(any(target_os = "linux", target_os = "windows"))]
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
const HELD_CAP: usize = 240;

/// Audio packets held before the video's first IDR opens the file: ten seconds of 20 ms
/// packets, the oldest dropped past that.
#[cfg(any(target_os = "linux", target_os = "windows"))]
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
    /// The track description for Opus packets the host sends through [`write_audio_frame`]
    /// on Windows. No socket or audio dependency crosses into pixelflux; `None` is video-only.
    #[cfg(target_os = "windows")]
    pub audio: Option<ogg::OpusHead>,
    /// Also record every other monitor or Wayland screen, each into files of its own. Wayland
    /// views are left out; X11 records the root, which holds every screen already.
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

/// The open directory a recording's files are created against: the POSIX descriptor the
/// caller opened on Linux, a native directory object on Windows, and the resolved path the
/// confinement hands back where no recorder runs.
#[cfg(not(target_os = "windows"))]
type HeldDir = std::os::fd::OwnedFd;
#[cfg(target_os = "windows")]
type HeldDir = std::fs::File;

/// Where a recording's files are created.
#[derive(Clone, Debug, Default)]
pub enum RecordDir {
    /// By the named path, its directories looked up again for every file.
    #[default]
    Path,
    /// In this directory, each file by the last component of its path: the caller resolved
    /// the named path's directory and opened it, so a link swapped into that path since moves
    /// no file out of it. The paths stay what the status reports.
    Held(Arc<HeldDir>),
    /// The named path's directory, which the caller could not open: the failure creating the
    /// named file reports, after the refusals that come before it.
    Unopened(Arc<std::io::Error>),
}

#[cfg(target_os = "linux")]
impl RecordDir {
    /// Create the file `path` names for writing, readable by its owner alone and never through
    /// a link: truncating one already there, or with `exclusive` a new one only.
    fn create(&self, path: &str, exclusive: bool) -> std::io::Result<std::fs::File> {
        match self {
            RecordDir::Path => {
                let mut options = std::fs::OpenOptions::new();
                options
                    .write(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW);
                if exclusive {
                    options.create_new(true);
                } else {
                    options.create(true).truncate(true);
                }
                options.open(path)
            }
            RecordDir::Held(dir) => {
                let name = leaf_name(path)?;
                let replace = if exclusive {
                    libc::O_EXCL
                } else {
                    libc::O_TRUNC
                };
                let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
                let mode: libc::c_uint = 0o600;
                // SAFETY: `name` is NUL-terminated and outlives the call, and `dir` is open.
                let fd =
                    unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | replace, mode) };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: `openat` returned a descriptor nothing else owns.
                Ok(unsafe { std::fs::File::from_raw_fd(fd) })
            }
            RecordDir::Unopened(e) => Err(match e.raw_os_error() {
                Some(code) => std::io::Error::from_raw_os_error(code),
                None => std::io::Error::new(e.kind(), e.to_string()),
            }),
        }
    }

    /// Remove the file `path` names.
    fn remove(&self, path: &str) {
        match self {
            RecordDir::Path => {
                let _ = std::fs::remove_file(path);
            }
            RecordDir::Held(dir) => {
                if let Ok(name) = leaf_name(path) {
                    // SAFETY: `name` is NUL-terminated and outlives the call, and `dir` is open.
                    unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
                }
            }
            RecordDir::Unopened(_) => {}
        }
    }
}

/// The last component of `path`, as `openat` takes it.
#[cfg(target_os = "linux")]
fn leaf_name(path: &str) -> std::io::Result<CString> {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| CString::new(name.as_bytes()).ok())
        .ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
}

#[cfg(target_os = "windows")]
impl RecordDir {
    /// Create the file `path` names for writing, readable by its owner alone and never through
    /// a link: truncating one already there, or with `exclusive` a new one only. Truncation
    /// happens only after the opened handle passed those checks, and a file this call created
    /// is rolled back where one does not.
    fn create(&self, path: &str, exclusive: bool) -> std::io::Result<std::fs::File> {
        let (file, created) = match self {
            RecordDir::Path => create_by_path(path, exclusive),
            RecordDir::Held(dir) => windows::create_in_dir(dir, &leaf_name(path)?, exclusive),
            RecordDir::Unopened(e) => {
                return Err(match e.raw_os_error() {
                    Some(code) => std::io::Error::from_raw_os_error(code),
                    None => std::io::Error::new(e.kind(), e.to_string()),
                });
            }
        }?;
        if let Err(error) = checked_windows_recording(&file) {
            if created {
                discard_new_recording(&file);
            }
            return Err(error);
        }
        if !exclusive && let Err(error) = file.set_len(0) {
            if created {
                discard_new_recording(&file);
            }
            return Err(error);
        }
        Ok(file)
    }
}

/// The last component of `path`, as the handle-relative creation names it.
#[cfg(target_os = "windows")]
fn leaf_name(path: &str) -> std::io::Result<std::ffi::OsString> {
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_os_string())
        .ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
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
            #[cfg(target_os = "windows")]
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
struct RecShared {
    start: Instant,
    enqueued: AtomicU64,
    dropped: AtomicU64,
    skipped_non_h264: AtomicU64,
    /// Every recorded screen, the first screen first, each with the files it wrote.
    screens: Mutex<Vec<Arc<ScreenShared>>>,
    error: Mutex<Option<String>>,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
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

/// One screen's feed in the Wayland tap; cloneable so the delivery thread can drop the
/// registry lock before doing any work.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct TapEntry {
    tx: SyncSender<Tap>,
    /// Standard request-IDR path for a screen whose capture someone else runs (`None` when
    /// the recorder owns the capture and scheduled keyframes ride in its settings).
    idr: Option<IdrRequester>,
    last_idr_req_us: Arc<AtomicU64>,
    /// Counts the screen's destructions: a frame that carries a newer count than the file
    /// being written belongs in the next file.
    epoch: Arc<AtomicU64>,
}

#[cfg(target_os = "linux")]
impl TapEntry {
    fn new(tx: SyncSender<Tap>, idr: Option<IdrRequester>) -> Self {
        Self {
            tx,
            idr,
            last_idr_req_us: Arc::new(AtomicU64::new(0)),
            epoch: Arc::new(AtomicU64::new(0)),
        }
    }
}

/// The Wayland recording's screens, consulted by [`wayland_tap`] and the compositor's output
/// notices.
#[cfg(target_os = "linux")]
struct WlRegistry {
    shared: Arc<RecShared>,
    keyframe_interval_us: u64,
    /// The first screen, whose files carry the audio.
    primary: u32,
    screens: HashMap<u32, TapEntry>,
    /// Record every other screen that delivers frames: what a new screen's writer needs.
    others: Option<OthersCtx>,
    /// Screens whose writer could not be started, not tried again.
    refused: HashSet<u32>,
    /// The recorder's own capture: its display and settings, restarted at a new size when
    /// the output is resized.
    own: Option<(u32, CaptureSettings)>,
    /// Writer threads started for the other screens, joined at stop.
    writers: Vec<thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
struct OthersCtx {
    base: String,
    dir: RecordDir,
    cmd_tx: smithay::reexports::calloop::channel::Sender<ThreadCommand>,
}

/// Sends `ThreadCommand::RequestIdr` for one display over the compositor's command channel.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct IdrRequester {
    tx: smithay::reexports::calloop::channel::Sender<ThreadCommand>,
    display_id: u32,
}

#[cfg(target_os = "linux")]
impl IdrRequester {
    fn request(&self) {
        let _ = self.tx.send(ThreadCommand::RequestIdr {
            display_id: self.display_id,
        });
    }
}

/// How the active recording is fed and what must be torn down on stop.
#[cfg(target_os = "linux")]
enum RecordingMode {
    /// Recorder-owned X11 capture: its controls and capture thread.
    X11Own {
        controls: Arc<crate::x11::Controls>,
        join: thread::JoinHandle<()>,
    },
    /// Recorder-owned Wayland capture on `display_id` (stopped unless a streaming client has
    /// since taken ownership of the display).
    WaylandOwn { display_id: u32 },
    /// Tap on a streaming client's live Wayland capture; nothing to stop.
    WaylandAttached,
}

#[cfg(target_os = "linux")]
struct ActiveRecording {
    path: String,
    backend: &'static str,
    mode_name: &'static str,
    display_id: u32,
    mode: RecordingMode,
    tx: SyncSender<Tap>,
    shared: Arc<RecShared>,
    writer: thread::JoinHandle<()>,
    audio_stop: Arc<AtomicBool>,
    audio: Option<thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
static ACTIVE: Mutex<Option<ActiveRecording>> = Mutex::new(None);
#[cfg(target_os = "linux")]
static LAST_FINISHED: Mutex<Option<RecordingStatus>> = Mutex::new(None);
/// Fast idle guard for [`wayland_tap`]: the delivery threads pay one relaxed atomic load
/// per frame while no recording is armed.
#[cfg(target_os = "linux")]
static WL_TAP_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "linux")]
static WL_TAP: Mutex<Option<WlRegistry>> = Mutex::new(None);
/// The compositor's views (outputs cut from another's screen), which a recording of every
/// screen leaves out.
#[cfg(target_os = "linux")]
static VIEWS: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

/// Delivery-layer feed from the Wayland pipelines (readback encode loop and zero-copy
/// tick). Near-zero cost when idle; while recording it clones an `Arc` into the bounded
/// queue and never blocks. A screen new to a recording of every screen gets its writer here.
#[cfg(target_os = "linux")]
pub(crate) fn wayland_tap(display_id: u32, stripes: &[EncodedStripe]) {
    if !WL_TAP_ARMED.load(Ordering::Relaxed) {
        return;
    }
    let (shared, entry, interval_us) = {
        let mut guard = WL_TAP.lock().unwrap();
        let Some(reg) = guard.as_mut() else {
            return;
        };
        let Some(entry) = reg.entry_for(display_id) else {
            return;
        };
        (reg.shared.clone(), entry, reg.keyframe_interval_us)
    };
    offer_frame(
        &shared,
        &entry.tx,
        entry.epoch.load(Ordering::Relaxed),
        stripes,
    );
    if let Some(ref idr) = entry.idr {
        pace_idr_requests(&shared, &entry.last_idr_req_us, idr, interval_us);
    }
}

#[cfg(target_os = "linux")]
impl WlRegistry {
    /// The feed for `display_id`, starting a writer for a screen new to a recording of every
    /// screen; `None` for a screen this recording leaves out.
    fn entry_for(&mut self, display_id: u32) -> Option<TapEntry> {
        if let Some(e) = self.screens.get(&display_id) {
            return Some(e.clone());
        }
        let others = self.others.as_ref()?;
        if display_id == self.primary
            || self.refused.contains(&display_id)
            || VIEWS
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|v| v.contains(&display_id))
        {
            return None;
        }
        let (tx, rx) = sync_channel::<Tap>(QUEUE_CAP);
        let idr = IdrRequester {
            tx: others.cmd_tx.clone(),
            display_id,
        };
        let out = ScreenOut {
            base: others.base.clone(),
            dir: others.dir.clone(),
            display: Some(display_id),
            first: None,
            audio: None,
            settle: SETTLE,
        };
        let Some(join) = spawn_writer(rx, out, self.shared.clone(), display_id) else {
            self.refused.insert(display_id);
            return None;
        };
        println!("[recorder] recording display {display_id} too");
        self.writers.push(join);
        let entry = TapEntry::new(tx, Some(idr.clone()));
        self.screens.insert(display_id, entry.clone());
        // Its stream is mid-GOP: a keyframe opens its file promptly.
        idr.request();
        Some(entry)
    }
}

/// The compositor added output `id`, a view of another's screen when `view`.
#[cfg(target_os = "linux")]
pub(crate) fn output_created(id: u32, view: bool) {
    let mut views = VIEWS.lock().unwrap();
    let views = views.get_or_insert_with(HashSet::new);
    if view {
        views.insert(id);
    } else {
        views.remove(&id);
    }
}

/// The compositor destroyed output `id`: the file its screen is being recorded into is
/// closed, and the screen's next keyframe, should it come back, opens another.
#[cfg(target_os = "linux")]
pub(crate) fn output_destroyed(id: u32) {
    if let Some(v) = VIEWS.lock().unwrap().as_mut() {
        v.remove(&id);
    }
    if !WL_TAP_ARMED.load(Ordering::Relaxed) {
        return;
    }
    if let Some(reg) = WL_TAP.lock().unwrap().as_ref()
        && let Some(e) = reg.screens.get(&id)
    {
        e.epoch.fetch_add(1, Ordering::Relaxed);
    }
}

/// The compositor resized output `id`: a capture the recorder runs on it restarts at the new
/// size, unless a streaming client has taken the display over. Runs on the compositor thread;
/// the restart is queued behind the resize.
#[cfg(target_os = "linux")]
pub(crate) fn output_resized(id: u32, width: i32, height: i32, scale: f64) {
    if !WL_TAP_ARMED.load(Ordering::Relaxed) {
        return;
    }
    // Sent under the lock, so a stop disarming the tap queues its StopCapture behind it.
    let mut guard = WL_TAP.lock().unwrap();
    let Some((own_id, settings)) = guard.as_mut().and_then(|r| r.own.as_mut()) else {
        return;
    };
    if *own_id != id || (settings.width, settings.height) == (width, height) {
        return;
    }
    settings.width = width;
    settings.height = height;
    settings.scale = scale;
    if crate::wayland_owners().lock().unwrap().contains_key(&id) {
        return;
    }
    if let Some(tx) = crate::computer_use::wayland_command_sender() {
        let _ = tx.send(ThreadCommand::StartCapture {
            display_id: id,
            callback: None,
            settings: Box::new(settings.clone()),
        });
    }
}

/// Issue a standard request-IDR when the cadence interval has elapsed. Compare-and-swap on
/// the last-request stamp so concurrent delivery threads emit one request per interval.
#[cfg(target_os = "linux")]
fn pace_idr_requests(shared: &RecShared, last: &AtomicU64, idr: &IdrRequester, interval_us: u64) {
    if interval_us == 0 {
        return;
    }
    let now = shared.start.elapsed().as_micros() as u64;
    let prev = last.load(Ordering::Relaxed);
    if now.saturating_sub(prev) >= interval_us
        && last
            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        idr.request();
    }
}

/// Enqueue one delivered frame for muxing. Only H.264 is recordable; JPEG or another codec is
/// counted and skipped so the surfaces can report a
/// clear "nothing recordable" error instead of writing a corrupt file.
#[cfg(any(target_os = "linux", target_os = "windows"))]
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn file_name(base: &str, display: Option<u32>, index: u32) -> String {
    #[cfg(target_os = "windows")]
    let dir_end = base.rfind(['/', '\\']).map_or(0, |i| i + 1);
    #[cfg(not(target_os = "windows"))]
    let dir_end = base.rfind('/').map_or(0, |i| i + 1);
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
struct OpenFile {
    writer: mp4::FragmentWriter<std::io::BufWriter<std::fs::File>>,
    entry: usize,
    width: u32,
    height: u32,
    base_us: u64,
    epoch: u64,
}

/// Frames at a new picture size, held while the size settles.
#[cfg(any(target_os = "linux", target_os = "windows"))]
struct Held {
    cfg: mp4::TrackConfig,
    samples: Vec<(Vec<u8>, bool, u64)>,
    since: Instant,
}

/// One screen's writer: its files, and the next one's number.
#[cfg(any(target_os = "linux", target_os = "windows"))]
struct ScreenFiles {
    out: ScreenOut,
    screen: Arc<ScreenShared>,
    next: u32,
    cur: Option<OpenFile>,
    early_audio: VecDeque<(Vec<u8>, u64)>,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn audio_ticks(us: u64) -> u64 {
    us * u64::from(mp4::OPUS_TIMESCALE) / 1_000_000
}

/// Start a screen's writer thread and list the screen; `None` when the thread does not start.
#[cfg(any(target_os = "linux", target_os = "windows"))]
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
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
    let never_written = files.out.first.take();
    if never_written.is_some() {
        shared.set_error(
            "no recordable H.264 frames received (the session must produce a single \
             full-frame H.264 stream; JPEG and the other codecs cannot be recorded)"
                .to_string(),
        );
    }
    #[cfg(target_os = "windows")]
    if let Some(never_written) = never_written {
        discard_new_recording(&never_written);
    }
    #[cfg(target_os = "linux")]
    if never_written.is_some() {
        files.out.dir.remove(&files.out.base);
    }
}

/// Connect to the audio sink within a moment and read its headers: the reader positioned
/// at the first audio packet, and the `OpusHead` the track is declared from.
#[cfg(target_os = "linux")]
fn open_audio(path: &str) -> Result<(ogg::PageReader<UnixStream>, ogg::OpusHead), String> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let stream = loop {
        match UnixStream::connect(path) {
            Ok(s) => break s,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("audio socket {path}: {e}")),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    let mut reader = ogg::PageReader::new(stream);
    let (first, _) = reader
        .next_packet()
        .map_err(|e| format!("audio socket {path}: {e}"))?
        .ok_or_else(|| format!("audio socket {path} closed before its headers"))?;
    let head = ogg::parse_opus_head(&first)
        .ok_or_else(|| format!("audio socket {path} does not start with OpusHead"))?;
    reader
        .next_packet()
        .map_err(|e| format!("audio socket {path}: {e}"))?;
    Ok((reader, head))
}

/// Where a page's first packet starts, in samples: its granule position counts to the end of
/// its last packet, so the page starts what its packets hold (`samples`) before that. A
/// producer that sends nothing through a silence (pcmflux's silence gate) leaves the gap
/// before the page, which then lands after it rather than against the page before; a final
/// page whose granule trims its end starts where the one before ended.
#[cfg(target_os = "linux")]
fn page_start(position: u64, granule: u64, samples: u64) -> u64 {
    granule.saturating_sub(samples).max(position)
}

/// Audio-thread body: dates each page's packets from `page_start`, laid onto the recording
/// clock from the first packet's arrival. Packets wait for their page's last, which carries
/// the granule; an unfinished page's packets at the stream's end follow the page before. Ends
/// with the stream, or on stop.
#[cfg(target_os = "linux")]
fn audio_thread(
    mut reader: ogg::PageReader<UnixStream>,
    tx: SyncSender<Tap>,
    shared: Arc<RecShared>,
    stop: Arc<AtomicBool>,
) {
    let _ = reader
        .inner_mut()
        .set_read_timeout(Some(Duration::from_millis(200)));
    let mut position: u64 = 0;
    let mut anchor: Option<(u64, u64)> = None;
    let mut page: Vec<(Vec<u8>, u64)> = Vec::new();
    let mut open = true;
    while open {
        let granule = if stop.load(Ordering::Relaxed) {
            None
        } else {
            match reader.next_packet() {
                Ok(Some((packet, granule))) => {
                    let samples = u64::from(mp4::opus_packet_samples(&packet));
                    page.push((packet, samples));
                    match granule {
                        Some(granule) => Some(granule),
                        None => continue,
                    }
                }
                Ok(None) => None,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    eprintln!("[recorder] audio stream ended: {e}");
                    None
                }
            }
        };
        open = granule.is_some();
        let samples: u64 = page.iter().map(|p| p.1).sum();
        position = granule.map_or(position, |g| page_start(position, g, samples));
        let (clock, base) = *anchor.get_or_insert_with(|| {
            (
                shared.start.elapsed().as_micros() as u64 * u64::from(mp4::OPUS_TIMESCALE)
                    / 1_000_000,
                position,
            )
        });
        for (packet, samples) in page.drain(..) {
            let dts = clock + position.saturating_sub(base);
            position += samples;
            match tx.try_send(Tap::Audio(packet, dts)) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    shared.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
    }
}

/// Capture settings for a recorder-owned capture: explicit settings when given (validated
/// H.264), otherwise derived defaults, always forced to the one recordable shape (full-frame
/// H.264, no socket rebind, scheduled recovery keyframes).
#[cfg(any(target_os = "linux", target_os = "windows"))]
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

/// Start a recording. Exactly one may be active per process; returns the initial status.
#[cfg(target_os = "linux")]
pub fn start(opts: RecordOptions) -> Result<RecordingStatus, String> {
    let mut guard = ACTIVE.lock().unwrap();
    if guard.is_some() {
        return Err("a recording is already active".to_string());
    }
    if opts.path.is_empty() {
        return Err("recording path is empty".to_string());
    }
    if let Some(cap) = &opts.capture
        && cap.codec != crate::encoders::Codec::H264
    {
        return Err("recording requires H.264 capture settings (codec='h264')".to_string());
    }

    let wl_tx = crate::computer_use::wayland_command_sender();
    let backend = match opts.backend {
        Some(PreferredBackend::X11) => PreferredBackend::X11,
        Some(PreferredBackend::Wayland) => {
            if wl_tx.is_none() {
                return Err("no Wayland compositor is running in this process".to_string());
            }
            PreferredBackend::Wayland
        }
        None => {
            if wl_tx.is_some() {
                PreferredBackend::Wayland
            } else if std::env::var("DISPLAY")
                .map(|v| !v.is_empty())
                .unwrap_or(false)
            {
                PreferredBackend::X11
            } else {
                return Err(
                    "no capture backend available: no in-process Wayland compositor and DISPLAY is unset"
                        .to_string(),
                );
            }
        }
    };

    // A Wayland capture of the recorder's own is sized before the file is created, so a
    // display the compositor does not have leaves none.
    let own = match (backend, &wl_tx) {
        (PreferredBackend::Wayland, Some(cmd_tx))
            if !crate::wayland_alive()
                .lock()
                .unwrap()
                .contains(&opts.display_id) =>
        {
            let display_id = opts.display_id;
            let mut settings = own_capture_settings(&opts)?;
            // A capture sized from its output follows the output's resizes.
            let follow = settings.width <= 0 || settings.height <= 0;
            if follow {
                let (reply_tx, reply_rx) = mpsc::channel();
                cmd_tx
                    .send(ThreadCommand::ListOutputs { reply: reply_tx })
                    .map_err(|_| "wayland compositor is not accepting commands".to_string())?;
                let outputs = reply_rx
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|_| "wayland compositor did not report its outputs".to_string())?;
                let out = outputs
                    .iter()
                    .find(|o| o.0 == display_id)
                    .ok_or_else(|| format!("no wayland output with display id {display_id}"))?;
                settings.width = out.3;
                settings.height = out.4;
                settings.scale = out.5;
            }
            Some((settings, follow))
        }
        _ => None,
    };
    let (file, path) = open_named(&opts.dir, &opts.path, opts.existing)?;
    // From here on the recording goes by the name its file took.
    let opts = RecordOptions { path, ..opts };
    let shared = RecShared::new();
    let (tx, rx) = sync_channel::<Tap>(QUEUE_CAP);
    let audio_source = if opts.audio_socket.is_empty() {
        None
    } else {
        match open_audio(&opts.audio_socket) {
            Ok(source) => Some(source),
            Err(e) => {
                eprintln!("[recorder] recording without sound: {e}");
                None
            }
        }
    };

    let (mode, mode_name, backend_name) = match backend {
        PreferredBackend::Wayland => {
            let cmd_tx = wl_tx.unwrap();
            let display_id = opts.display_id;
            let registry = |entry: TapEntry, own: Option<(u32, CaptureSettings)>| WlRegistry {
                shared: shared.clone(),
                keyframe_interval_us: (opts.effective_keyframe_s() * 1e6) as u64,
                primary: display_id,
                screens: HashMap::from([(display_id, entry)]),
                others: opts.all_screens.then(|| OthersCtx {
                    base: opts.path.clone(),
                    dir: opts.dir.clone(),
                    cmd_tx: cmd_tx.clone(),
                }),
                refused: HashSet::new(),
                own,
                writers: Vec::new(),
            };
            let mode = match own {
                None => {
                    let idr = IdrRequester {
                        tx: cmd_tx.clone(),
                        display_id,
                    };
                    arm_tap(registry(TapEntry::new(tx.clone(), Some(idr)), None));
                    // The stream is mid-GOP: a standard request-IDR gives the file its first
                    // decodable frame promptly.
                    let _ = cmd_tx.send(ThreadCommand::RequestIdr { display_id });
                    (RecordingMode::WaylandAttached, "attached", "wayland")
                }
                Some((settings, follow)) => {
                    arm_tap(registry(
                        TapEntry::new(tx.clone(), None),
                        follow.then(|| (display_id, settings.clone())),
                    ));
                    cmd_tx
                        .send(ThreadCommand::StartCapture {
                            display_id,
                            callback: None,
                            settings: Box::new(settings),
                        })
                        .map_err(|_| {
                            disarm_tap();
                            "wayland compositor is not accepting commands".to_string()
                        })?;
                    // StartCapture has no reply; liveness shows up in the alive set.
                    let deadline = Instant::now() + Duration::from_secs(3);
                    loop {
                        if crate::wayland_alive().lock().unwrap().contains(&display_id) {
                            break;
                        }
                        if Instant::now() >= deadline {
                            disarm_tap();
                            return Err(format!(
                                "wayland capture on display {display_id} failed to start"
                            ));
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    (
                        RecordingMode::WaylandOwn { display_id },
                        "own-capture",
                        "wayland",
                    )
                }
            };
            // The other screens streaming already: a still one sends nothing until asked for
            // the keyframe its file opens on.
            if opts.all_screens {
                let mut live: Vec<u32> = crate::wayland_alive()
                    .lock()
                    .unwrap()
                    .iter()
                    .copied()
                    .collect();
                live.sort_unstable();
                if let Some(reg) = WL_TAP.lock().unwrap().as_mut() {
                    for id in live {
                        let _ = reg.entry_for(id);
                    }
                }
            }
            mode
        }
        PreferredBackend::X11 => {
            let settings = own_capture_settings(&opts)?;
            let controls = Arc::new(crate::x11::Controls::new(&settings));
            crate::live_x11().lock().unwrap().push(controls.clone());
            let err_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let err_slot2 = err_slot.clone();
            let (etid_tx, etid_rx) = mpsc::channel();
            let cap_controls = controls.clone();
            let feed_tx = tx.clone();
            let feed_shared = shared.clone();
            let join = thread::spawn(move || {
                let on_frame = move |stripes: Vec<EncodedStripe>| {
                    offer_frame(&feed_shared, &feed_tx, 0, &stripes);
                };
                if let Err(e) = crate::x11::run_capture(settings, cap_controls, etid_tx, on_frame) {
                    eprintln!("[recorder] x11 capture error: {e}");
                    *err_slot2.lock().unwrap() = Some(e);
                }
            });
            match etid_rx.recv_timeout(Duration::from_secs(3)) {
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = join.join();
                    crate::live_x11()
                        .lock()
                        .unwrap()
                        .retain(|c| !Arc::ptr_eq(c, &controls));
                    let msg = err_slot
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| "X11 capture exited during start".to_string());
                    return Err(msg);
                }
                // Slow X server setup: the capture is still coming up; proceed.
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            (
                RecordingMode::X11Own { controls, join },
                "own-capture",
                "x11",
            )
        }
    };

    let audio_stop = Arc::new(AtomicBool::new(false));
    let (audio_cfg, audio) = match audio_source {
        Some((reader, head)) => {
            let cfg = mp4::AudioTrackConfig {
                sample_entry: mp4::opus_sample_entry(&head),
            };
            let (tx, shared, stop) = (tx.clone(), shared.clone(), audio_stop.clone());
            let join = thread::Builder::new()
                .name("pf-recorder-audio".to_string())
                .spawn(move || audio_thread(reader, tx, shared, stop))
                .map_err(|e| format!("failed to spawn recorder audio thread: {e}"))?;
            (Some(cfg), Some(join))
        }
        None => (None, None),
    };
    let out = ScreenOut {
        base: opts.path.clone(),
        dir: opts.dir.clone(),
        display: None,
        first: Some(file),
        audio: audio_cfg,
        settle: SETTLE,
    };
    let Some(writer) = spawn_writer(rx, out, shared.clone(), opts.display_id) else {
        disarm_tap();
        return Err("failed to spawn recorder writer thread".to_string());
    };

    println!(
        "[recorder] recording to {} ({} {})",
        opts.path, backend_name, mode_name
    );
    let active = ActiveRecording {
        path: opts.path,
        backend: backend_name,
        mode_name,
        display_id: opts.display_id,
        mode,
        tx,
        shared,
        writer,
        audio_stop,
        audio,
    };
    let status = active.status(true);
    *guard = Some(active);
    Ok(status)
}

#[cfg(target_os = "linux")]
impl ActiveRecording {
    fn status(&self, active: bool) -> RecordingStatus {
        assemble_status(
            &self.path,
            self.backend,
            self.mode_name,
            self.display_id,
            &self.shared,
            active,
        )
    }
}

/// A recording's status from its screens' files: live (`active`), or final once every writer
/// has finished.
#[cfg(any(target_os = "linux", target_os = "windows"))]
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

#[cfg(target_os = "linux")]
fn arm_tap(registry: WlRegistry) {
    *WL_TAP.lock().unwrap() = Some(registry);
    WL_TAP_ARMED.store(true, Ordering::Relaxed);
}

/// Start a native Windows recording of the selected monitor, or of every monitor when
/// `RecordOptions::all_screens` is set.
#[cfg(target_os = "windows")]
pub fn start(opts: RecordOptions) -> Result<RecordingStatus, String> {
    windows::start(opts)
}

#[cfg(target_os = "windows")]
pub fn stop() -> Result<RecordingStatus, String> {
    windows::stop()
}

#[cfg(target_os = "windows")]
pub fn status() -> Option<RecordingStatus> {
    windows::status()
}

#[cfg(target_os = "windows")]
pub fn finalize_on_exit() {
    windows::finalize_on_exit();
}

#[cfg(target_os = "windows")]
pub fn autostart_from_env() {
    windows::autostart_from_env();
}

/// Start a recording where no capture backend exists: the entry point reports the absence
/// rather than pretending a recording is running.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn start(_opts: RecordOptions) -> Result<RecordingStatus, String> {
    Err("recording is not wired for this OS yet".to_string())
}

/// Stop the active recording: none can be active here.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn stop() -> Result<RecordingStatus, String> {
    Err("no recording is active".to_string())
}

/// The current status: no recording can be active or finished here.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn status() -> Option<RecordingStatus> {
    None
}

/// Finalize any active recording at interpreter shutdown: none can be active here.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn finalize_on_exit() {}

/// `PIXELFLUX_RECORD=<path>`: recording does not exist on this OS, so the environment
/// variable names a feature this build reports absent.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn autostart_from_env() {}

#[cfg(target_os = "linux")]
fn disarm_tap() -> Option<WlRegistry> {
    WL_TAP_ARMED.store(false, Ordering::Relaxed);
    WL_TAP.lock().unwrap().take()
}

/// Stop the active recording, finalize the MP4, and return the final status. Errors when no
/// recording is active or when nothing recordable was ever received.
#[cfg(target_os = "linux")]
pub fn stop() -> Result<RecordingStatus, String> {
    let active = ACTIVE
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| "no recording is active".to_string())?;
    let registry = disarm_tap();
    let ActiveRecording {
        path,
        backend,
        mode_name,
        display_id: first_display,
        mode,
        tx,
        shared,
        writer,
        audio_stop,
        audio,
    } = active;
    match mode {
        RecordingMode::X11Own { controls, join } => {
            controls.stop.store(true, Ordering::Relaxed);
            let _ = join.join();
            crate::live_x11()
                .lock()
                .unwrap()
                .retain(|c| !Arc::ptr_eq(c, &controls));
        }
        RecordingMode::WaylandOwn { display_id } => {
            // A streaming client that reconfigured this display now owns it; the capture
            // must survive the recorder's exit.
            let client_owns = crate::wayland_owners()
                .lock()
                .unwrap()
                .contains_key(&display_id);
            if !client_owns && let Some(tx) = crate::computer_use::wayland_command_sender() {
                let _ = tx.send(ThreadCommand::StopCapture { display_id });
                // The next start classifies attached-vs-own against wayland_alive:
                // wait for the compositor to drain the stop, or an immediate restart
                // attaches to the dying capture and records nothing.
                let (ack_tx, ack_rx) = mpsc::channel();
                if tx.send(ThreadCommand::Barrier { reply: ack_tx }).is_ok() {
                    let _ = ack_rx.recv_timeout(Duration::from_secs(2));
                }
            }
        }
        RecordingMode::WaylandAttached => {}
    }
    // The audio thread holds a sender of its own: it goes first, so the writer's queue
    // closes once the last packet is in.
    audio_stop.store(true, Ordering::Relaxed);
    if let Some(join) = audio {
        let _ = join.join();
    }
    drop(tx);
    // The other screens' writers finish once the registry's senders are gone.
    let others = registry.map_or_else(Vec::new, |r| {
        drop(r.screens);
        r.writers
    });
    let _ = writer.join();
    for join in others {
        let _ = join.join();
    }
    let finished = assemble_status(&path, backend, mode_name, first_display, &shared, false);
    *LAST_FINISHED.lock().unwrap() = Some(finished.clone());
    match finished.error {
        Some(ref e) => Err(e.clone()),
        None => Ok(finished),
    }
}

/// The current status: the live recording when one is active, otherwise the last finished
/// one; `None` when the process has never recorded.
#[cfg(target_os = "linux")]
pub fn status() -> Option<RecordingStatus> {
    let guard = ACTIVE.lock().unwrap();
    if let Some(a) = guard.as_ref() {
        return Some(a.status(true));
    }
    drop(guard);
    LAST_FINISHED.lock().unwrap().clone()
}

/// Finalize any active recording at interpreter shutdown so the MP4's last buffered sample
/// is flushed. Best-effort; the fragmented layout keeps even an unflushed file playable.
#[cfg(target_os = "linux")]
pub fn finalize_on_exit() {
    if ACTIVE.lock().unwrap().is_some() {
        let _ = stop();
    }
}

/// `PIXELFLUX_RECORD=<path>`: record from process start. X11 (via `DISPLAY`) starts
/// immediately; otherwise a background thread waits for the in-process Wayland compositor to
/// come up and then starts. Retries transient failures until the deadline.
#[cfg(target_os = "linux")]
pub fn autostart_from_env() {
    use std::sync::OnceLock;
    static STARTED: OnceLock<()> = OnceLock::new();
    let Ok(path) = std::env::var("PIXELFLUX_RECORD") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let mut first = false;
    STARTED.get_or_init(|| first = true);
    if !first {
        return;
    }
    thread::spawn(move || {
        let opts = RecordOptions::from_env(path);
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut last_err = String::new();
        loop {
            let wayland_up = crate::computer_use::wayland_command_sender().is_some();
            let x11_up = std::env::var("DISPLAY")
                .map(|v| !v.is_empty())
                .unwrap_or(false);
            let ready = match opts.backend {
                Some(PreferredBackend::X11) => x11_up,
                Some(PreferredBackend::Wayland) => wayland_up,
                None => wayland_up || x11_up,
            };
            if ready {
                match start(opts.clone()) {
                    Ok(_) => return,
                    Err(e) => last_err = e,
                }
            }
            if Instant::now() >= deadline {
                eprintln!(
                    "[recorder] PIXELFLUX_RECORD autostart gave up: {}",
                    if last_err.is_empty() {
                        "no capture backend appeared"
                    } else {
                        &last_err
                    }
                );
                return;
            }
            thread::sleep(Duration::from_millis(250));
        }
    });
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
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn open_recording(dir: &RecordDir, path: &str) -> Result<std::fs::File, String> {
    let file = dir
        .create(path, false)
        .map_err(|e| format!("cannot create {path}: {e}"))?;
    this_users_alone(file, path)
}

/// The named file as `existing` says ([`open_recording`] where it replaces), and the path it
/// took: the named one, or where it keeps a file already there, the first free name after it.
#[cfg(any(target_os = "linux", target_os = "windows"))]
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

/// `file`, opened at `path`, made readable by its owner alone where it is this user's and has
/// no other name.
#[cfg(target_os = "linux")]
fn this_users_alone(file: std::fs::File, path: &str) -> Result<std::fs::File, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect {path}: {e}"))?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.nlink() != 1 {
        return Err(format!("{path} is not this user's file alone"));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot restrict {path}: {e}"))?;
    Ok(file)
}

/// The Windows creation inspected the handle it returned — no reparse point, no file with
/// another name — and restricted it to the session account, so the file it hands back already
/// is this user's alone.
#[cfg(target_os = "windows")]
fn this_users_alone(file: std::fs::File, _path: &str) -> Result<std::fs::File, String> {
    Ok(file)
}

/// Mark the file this handle names for deletion when the handle closes: the rollback of the
/// empty object the recorder itself created where a check failed after it, and of a
/// recording's first file no recordable frame reached, the one case that removes a file the
/// recorder opened to replace, as every backend's writer does. A file that was there before
/// is never deleted by a check's failure.
#[cfg(target_os = "windows")]
fn discard_new_recording(file: &std::fs::File) {
    use ::windows::Win32::Foundation::HANDLE;
    use ::windows::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    use std::os::windows::io::AsRawHandle;
    let information = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the file owns this borrowed handle for the call, and the information pointer and
    // supplied size describe the operation that marks only the object this handle names deleted.
    let _ = unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&information as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
}

/// Check the object behind a Windows recording handle, not a path that could be swapped: no
/// reparse point, no file with another name, and readable by its session account alone.
#[cfg(target_os = "windows")]
fn checked_windows_recording(file: &std::fs::File) -> std::io::Result<()> {
    use ::windows::Win32::Foundation::HANDLE;
    use ::windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    use std::os::windows::io::AsRawHandle;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the open file owns the borrowed handle for the call, and the information
    // structure is the output this API expects.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut information) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0))?;
    if information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the recording path is a reparse point",
        ));
    }
    if information.nNumberOfLinks != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the recording file has another name",
        ));
    }
    windows::restrict_file_access(file)
}

/// Open the named file by its path, without following a reparse point, so the object the
/// handle names is what is written; a name already there is opened only where it is being
/// replaced, never truncated before its handle passed the checks. The file, and whether this
/// call created it.
#[cfg(target_os = "windows")]
fn create_by_path(path: &str, exclusive: bool) -> std::io::Result<(std::fs::File, bool)> {
    use ::windows::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, WRITE_DAC,
    };
    use std::os::windows::fs::OpenOptionsExt;
    let options = || {
        let mut options = std::fs::OpenOptions::new();
        options
            .read(true)
            .write(true)
            .access_mode((FILE_GENERIC_READ | FILE_GENERIC_WRITE | WRITE_DAC | DELETE).0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
        options
    };
    match options().create_new(true).open(path) {
        Ok(file) => Ok((file, true)),
        Err(error) if !exclusive && error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok((options().open(path)?, false))
        }
        Err(error) => Err(error),
    }
}

/// Create a file the caller did not name, next to the one it did: a new file only, never one
/// already there nor through a link, readable by its owner alone.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn open_new_recording(dir: &RecordDir, path: &str) -> std::io::Result<std::fs::File> {
    dir.create(path, true)
}

/// Create the first of a screen's file names ([`file_name`]) from the `next`th on that is
/// free, by [`open_new_recording`], a name already taken skipped: the file and its path, `next`
/// moved past it.
#[cfg(any(target_os = "linux", target_os = "windows"))]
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

/// Shared writer cases stand on temporary native files; compositor and socket cases name
/// their platform beside the harness they need.
#[cfg(all(test, any(target_os = "linux", target_os = "windows")))]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::io::Write;
    use std::path::Path;

    /// A directory held by descriptor, as the caller opened it.
    #[cfg(target_os = "linux")]
    fn held(dir: &Path) -> RecordDir {
        RecordDir::Held(Arc::new(std::fs::File::open(dir).unwrap().into()))
    }

    /// A directory held as a native object, as the caller opened it: the backup-semantics
    /// flag is what makes a directory openable as a file.
    #[cfg(target_os = "windows")]
    fn held(dir: &Path) -> RecordDir {
        use std::os::windows::fs::OpenOptionsExt;
        RecordDir::Held(Arc::new(
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(::windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS.0)
                .open(dir)
                .unwrap(),
        ))
    }

    /// The recording opens only into a file of this user's alone: a new one, or one of its
    /// own made private, never through a link nor into a file that has another name too; a
    /// file it names next opens new only. By the path and in a held directory alike, and a
    /// directory the caller could not open is the failure the named file reports.
    /// Linux alone: the hardening it probes is POSIX's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_recording_opens_only_into_a_file_of_this_users_alone() {
        use std::os::unix::fs::PermissionsExt;
        for form in ["path", "held"] {
            let tmp = scratch(&format!("open-{form}"));
            let dir = tmp.path();
            let dir_form = if form == "held" {
                held(dir)
            } else {
                RecordDir::Path
            };
            let p = |name: &str| dir.join(name).to_string_lossy().into_owned();
            let mode = |name: &str| {
                std::fs::metadata(dir.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };

            assert!(open_recording(&dir_form, &p("new.mp4")).is_ok(), "{form}");
            assert_eq!(mode("new.mp4"), 0o600, "{form}");
            std::fs::write(dir.join("own.mp4"), b"old").unwrap();
            std::fs::set_permissions(dir.join("own.mp4"), std::fs::Permissions::from_mode(0o644))
                .unwrap();
            assert!(open_recording(&dir_form, &p("own.mp4")).is_ok(), "{form}");
            assert_eq!(mode("own.mp4"), 0o600, "{form}");
            assert_eq!(std::fs::metadata(dir.join("own.mp4")).unwrap().len(), 0);
            std::os::unix::fs::symlink(dir.join("own.mp4"), dir.join("link.mp4")).unwrap();
            assert!(open_recording(&dir_form, &p("link.mp4")).is_err(), "{form}");
            std::fs::hard_link(dir.join("own.mp4"), dir.join("second-name.mp4")).unwrap();
            assert!(
                open_recording(&dir_form, &p("second-name.mp4")).is_err(),
                "{form}"
            );
            let taken = open_new_recording(&dir_form, &p("own.mp4")).unwrap_err();
            assert_eq!(taken.kind(), std::io::ErrorKind::AlreadyExists, "{form}");
            assert!(
                open_new_recording(&dir_form, &p("link.mp4")).is_err(),
                "{form}"
            );
            assert!(
                open_new_recording(&dir_form, &p("next.mp4")).is_ok(),
                "{form}"
            );
            assert_eq!(mode("next.mp4"), 0o600, "{form}");
        }
        let missing = std::io::Error::from_raw_os_error(libc::ENOENT);
        let unopened = RecordDir::Unopened(Arc::new(missing));
        assert_eq!(
            open_recording(&unopened, "/gone/take.mp4").unwrap_err(),
            format!(
                "cannot create /gone/take.mp4: {}",
                std::io::Error::from_raw_os_error(libc::ENOENT)
            )
        );
    }

    /// A recording that keeps the files already there creates its named file new at the first
    /// free name, never through a link nor into a file already there, readable by its owner
    /// alone, by the path and in a held directory alike; the next files of a recording that
    /// took `take-3.mp4` are named after it. A recording that replaces takes the named path.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_recording_that_keeps_files_takes_the_first_free_name() {
        use std::os::unix::fs::PermissionsExt;
        for form in ["path", "held"] {
            let tmp = scratch(&format!("keep-{form}"));
            let dir = tmp.path();
            let dir_form = if form == "held" {
                held(dir)
            } else {
                RecordDir::Path
            };
            let p = |name: &str| dir.join(name).to_string_lossy().into_owned();
            std::fs::write(dir.join("take.mp4"), b"first").unwrap();
            std::os::unix::fs::symlink(dir.join("gone.mp4"), dir.join("take-2.mp4")).unwrap();
            let (_, path) = open_named(&dir_form, &p("take.mp4"), Existing::Keep).unwrap();
            assert_eq!(path, p("take-3.mp4"), "{form}");
            assert_eq!(std::fs::read(dir.join("take.mp4")).unwrap(), b"first");
            assert!(
                !dir.join("gone.mp4").exists(),
                "{form}: no file through the link"
            );
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{form}");
            assert_eq!(file_name(&path, None, 2), p("take-3-2.mp4"));
            assert_eq!(file_name(&path, Some(2), 1), p("take-3-display2.mp4"));
            let (_, path) = open_named(&dir_form, &p("new.mp4"), Existing::Keep).unwrap();
            assert_eq!(path, p("new.mp4"), "{form}: a free name is taken as it is");
            let (_, path) = open_named(&dir_form, &p("take.mp4"), Existing::Replace).unwrap();
            assert_eq!(path, p("take.mp4"), "{form}");
            assert_eq!(std::fs::metadata(dir.join("take.mp4")).unwrap().len(), 0);
        }
    }

    /// A recording that keeps the files already there creates its named file new at the first
    /// free name, never over a file already there, by the path and in a held directory alike;
    /// the next files of a recording that took `take-2.mp4` are named after it. A recording
    /// that replaces takes the named path and truncates it.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_recording_that_keeps_files_takes_the_first_free_name() {
        for form in ["path", "held"] {
            let tmp = scratch(&format!("keep-{form}"));
            let dir = tmp.path();
            let dir_form = if form == "held" {
                held(dir)
            } else {
                RecordDir::Path
            };
            let p = |name: &str| dir.join(name).to_string_lossy().into_owned();
            std::fs::write(dir.join("take.mp4"), b"first").unwrap();
            let (_, path) = open_named(&dir_form, &p("take.mp4"), Existing::Keep).unwrap();
            assert_eq!(path, p("take-2.mp4"), "{form}");
            assert_eq!(
                std::fs::read(dir.join("take.mp4")).unwrap(),
                b"first",
                "{form}"
            );
            assert_eq!(file_name(&path, None, 2), p("take-2-2.mp4"));
            assert_eq!(file_name(&path, Some(2), 1), p("take-2-display2.mp4"));
            let (_, path) = open_named(&dir_form, &p("new.mp4"), Existing::Keep).unwrap();
            assert_eq!(path, p("new.mp4"), "{form}: a free name is taken as it is");
            let (_, path) = open_named(&dir_form, &p("take.mp4"), Existing::Replace).unwrap();
            assert_eq!(path, p("take.mp4"), "{form}");
            assert_eq!(std::fs::metadata(dir.join("take.mp4")).unwrap().len(), 0);
        }
    }

    // x264 SPS NALs, as in the mp4 tests: 640x360, 1284x722, 1920x1080.
    const SPS_640X360: &str = "6742c01ed900a02ff970110000030001000003003c0f162e48";
    const SPS_1284X722: &str = "67640020acd9405105de788c0440000003004000000f03c60c6580";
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
    fn scratch(name: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("pf-record-{name}-"))
            .tempdir()
            .unwrap()
    }

    /// A keyframe at `sps` and `frames - 1` predicted frames, 10 ms apart from `*pts`.
    fn feed(tx: &SyncSender<Tap>, sps: &str, frames: usize, pts: &mut u64, epoch: u64) {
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
    fn record_in(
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
        #[cfg(target_os = "windows")]
        assert_eq!(
            file_name(r"C:\records\take.mp4", Some(1), 2),
            r"C:\records\take-display1-2.mp4"
        );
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

    /// Every file of a recording in a held directory is created there, and an empty first file
    /// removed from there, after the directory's name was swapped for a link elsewhere: the
    /// named file, the next one at a new size, and another screen's, each reported by its
    /// named path.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_held_directory_keeps_its_files_when_its_name_is_swapped() {
        let tmp = scratch("held");
        let (dir, outside) = (tmp.path().join("held"), tmp.path().join("outside"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("empty.mp4"), b"not the recorder's").unwrap();
        let form = held(&dir);
        let moved = dir.with_extension("moved");
        std::fs::rename(&dir, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &dir).unwrap();

        let (shared, files) = record_in(
            form.clone(),
            &dir.join("take.mp4"),
            None,
            Duration::ZERO,
            |tx| {
                let mut pts = 0;
                feed(tx, SPS_640X360, 3, &mut pts, 0);
                feed(tx, SPS_1284X722, 3, &mut pts, 0);
            },
        );
        assert_eq!(shared.error.lock().unwrap().clone(), None);
        let (_, other) = record_in(
            form.clone(),
            &dir.join("take.mp4"),
            Some(2),
            Duration::ZERO,
            |tx| feed(tx, SPS_640X360, 3, &mut 0, 0),
        );
        let (empty, _) = record_in(form, &dir.join("empty.mp4"), None, Duration::ZERO, |_| {});
        assert!(empty.error.lock().unwrap().is_some());

        let named: Vec<String> = files.iter().chain(&other).map(|f| f.path.clone()).collect();
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        assert_eq!(
            named,
            [p("take.mp4"), p("take-2.mp4"), p("take-display2.mp4")]
        );
        let listing = |d: &Path| {
            let mut names: Vec<String> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            listing(&moved),
            ["take-2.mp4", "take-display2.mp4", "take.mp4"]
        );
        assert_eq!(listing(&outside), ["empty.mp4"]);
        assert_eq!(
            std::fs::read(outside.join("empty.mp4")).unwrap(),
            b"not the recorder's"
        );
    }

    /// Recording every screen: the first screen's frames go to its own writer, another screen
    /// gets a writer of its own on its first frame, and a view of a screen gets none.
    #[cfg(target_os = "linux")]
    #[test]
    fn every_screen_routes_to_a_writer_of_its_own() {
        let tmp = scratch("route");
        let dir = tmp.path();
        let base = dir.join("take.mp4").to_string_lossy().into_owned();
        let shared = RecShared::new();
        let (tx, rx) = sync_channel::<Tap>(QUEUE_CAP);
        let out = ScreenOut {
            base: base.clone(),
            dir: RecordDir::Path,
            display: None,
            first: Some(open_recording(&RecordDir::Path, &base).unwrap()),
            audio: None,
            settle: SETTLE,
        };
        let first = spawn_writer(rx, out, shared.clone(), 0).unwrap();
        let (cmd_tx, cmd_rx) = smithay::reexports::calloop::channel::channel::<ThreadCommand>();
        let mut reg = WlRegistry {
            shared: shared.clone(),
            keyframe_interval_us: 0,
            primary: 0,
            screens: HashMap::from([(0, TapEntry::new(tx, None))]),
            others: Some(OthersCtx {
                base: base.clone(),
                dir: RecordDir::Path,
                cmd_tx,
            }),
            refused: HashSet::new(),
            own: None,
            writers: Vec::new(),
        };
        output_created(9_101, true);
        assert!(reg.entry_for(9_101).is_none(), "a view gets no writer");
        let mut pts = 0;
        for id in [0, 7] {
            let entry = reg.entry_for(id).unwrap();
            feed(&entry.tx, SPS_640X360, 4, &mut pts, 0);
        }
        let asked: Vec<u32> = std::iter::from_fn(|| match cmd_rx.try_recv() {
            Ok(ThreadCommand::RequestIdr { display_id }) => Some(display_id),
            _ => None,
        })
        .collect();
        assert_eq!(asked, [7], "the new screen is asked for a keyframe");
        let WlRegistry {
            screens, writers, ..
        } = reg;
        drop(screens);
        first.join().unwrap();
        writers.into_iter().for_each(|w| w.join().unwrap());
        let files: Vec<_> = shared
            .files()
            .iter()
            .map(|f| (f.display_id, f.path.clone(), f.frames))
            .collect();
        assert_eq!(
            files,
            [(0, base.clone(), 4), (7, file_name(&base, Some(7), 1), 4)]
        );
        output_destroyed(9_101);
    }

    fn ogg_page(granule: u64, packets: &[&[u8]]) -> Vec<u8> {
        let mut out = b"OggS\0\0".to_vec();
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&[0u8; 12]);
        out.push(packets.len() as u8);
        out.extend(packets.iter().map(|p| p.len() as u8));
        packets.iter().for_each(|p| out.extend_from_slice(p));
        out
    }

    /// Each packet keeps its place under its page's granule: contiguous pages follow each other,
    /// the page after a gap a gated producer left sits after that gap, the packets of one page
    /// follow one another, and a final page whose granule trims its end follows the one before.
    /// Linux alone: it feeds the reader over a Unix socket pair.
    #[cfg(target_os = "linux")]
    #[test]
    fn audio_packets_keep_their_place_across_a_gap() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        let packet: &[u8] = &[0xf8, 0, 0];
        for (granule, packets) in [(960, 1), (1_920, 1), (50_880, 1), (52_800, 2), (53_000, 1)] {
            writer
                .write_all(&ogg_page(granule, &vec![packet; packets]))
                .unwrap();
        }
        drop(writer);
        let (tx, rx) = sync_channel::<Tap>(16);
        audio_thread(
            ogg::PageReader::new(reader),
            tx,
            RecShared::new(),
            Arc::new(AtomicBool::new(false)),
        );
        let dts: Vec<u64> = rx
            .try_iter()
            .map(|t| match t {
                Tap::Audio(_, dts) => dts,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            dts.iter().map(|d| d - dts[0]).collect::<Vec<_>>(),
            [0, 960, 49_920, 50_880, 51_840, 52_800]
        );
    }
}
