/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The recorder on Linux: the X11 capture it runs or the Wayland output it taps, the socket its
//! sound comes from, and the files it creates.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::{
    PreferredBackend, QUEUE_CAP, RecShared, RecordDir, RecordOptions, RecordingStatus, SETTLE,
    ScreenOut, Tap, assemble_status, mp4, offer_frame, ogg, open_named, own_capture_settings,
    spawn_writer,
};
use crate::encoders::software::EncodedStripe;
use crate::{CaptureSettings, ThreadCommand};

/// A directory the caller opened.
pub type DirHandle = OwnedFd;

impl RecordDir {
    /// Create the file `path` names for writing, readable by its owner alone and never through
    /// a link: truncating one already there, or with `exclusive` a new one only.
    pub(super) fn create(&self, path: &str, exclusive: bool) -> std::io::Result<std::fs::File> {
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
    pub(super) fn remove(&self, path: &str, _file: &std::fs::File) {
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
fn leaf_name(path: &str) -> std::io::Result<CString> {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| CString::new(name.as_bytes()).ok())
        .ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
}

/// `file`, opened at `path`, made readable by its owner alone where it is this user's and has
/// no other name.
pub(super) fn this_users_alone(file: std::fs::File, path: &str) -> Result<std::fs::File, String> {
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

/// One screen's feed in the Wayland tap; cloneable so the delivery thread can drop the
/// registry lock before doing any work.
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

struct OthersCtx {
    base: String,
    dir: RecordDir,
    cmd_tx: smithay::reexports::calloop::channel::Sender<ThreadCommand>,
}

/// Sends `ThreadCommand::RequestIdr` for one display over the compositor's command channel.
#[derive(Clone)]
struct IdrRequester {
    tx: smithay::reexports::calloop::channel::Sender<ThreadCommand>,
    display_id: u32,
}

impl IdrRequester {
    fn request(&self) {
        let _ = self.tx.send(ThreadCommand::RequestIdr {
            display_id: self.display_id,
        });
    }
}

/// How the active recording is fed and what must be torn down on stop.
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

static ACTIVE: Mutex<Option<ActiveRecording>> = Mutex::new(None);
static LAST_FINISHED: Mutex<Option<RecordingStatus>> = Mutex::new(None);
/// Fast idle guard for [`wayland_tap`]: the delivery threads pay one relaxed atomic load
/// per frame while no recording is armed.
static WL_TAP_ARMED: AtomicBool = AtomicBool::new(false);
static WL_TAP: Mutex<Option<WlRegistry>> = Mutex::new(None);
/// The compositor's views (outputs cut from another's screen), which a recording of every
/// screen leaves out.
static VIEWS: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

/// Delivery-layer feed from the Wayland pipelines (readback encode loop and zero-copy
/// tick). Near-zero cost when idle; while recording it clones an `Arc` into the bounded
/// queue and never blocks. A screen new to a recording of every screen gets its writer here.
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
    if crate::wayland::compositor::wayland_owners()
        .lock()
        .unwrap()
        .contains_key(&id)
    {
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

/// Connect to the audio sink within a moment and read its headers: the reader positioned
/// at the first audio packet, and the `OpusHead` the track is declared from.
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
fn page_start(position: u64, granule: u64, samples: u64) -> u64 {
    granule.saturating_sub(samples).max(position)
}

/// Audio-thread body: dates each page's packets from `page_start`, laid onto the recording
/// clock from the first packet's arrival. Packets wait for their page's last, which carries
/// the granule; an unfinished page's packets at the stream's end follow the page before. Ends
/// with the stream, or on stop.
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

/// Start a recording. Exactly one may be active per process; returns the initial status.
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
            if !crate::wayland::compositor::wayland_alive()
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
            // A page may have started the display while the sound was waited for: its capture is
            // recorded then, and not replaced by one of the recorder's own.
            let own = own.filter(|_| {
                let alive = crate::wayland::compositor::wayland_alive().lock().unwrap();
                !alive.contains(&display_id)
            });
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
                        if crate::wayland::compositor::wayland_alive()
                            .lock()
                            .unwrap()
                            .contains(&display_id)
                        {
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
                let mut live: Vec<u32> = crate::wayland::compositor::wayland_alive()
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
            crate::capture::live_x11()
                .lock()
                .unwrap()
                .push(controls.clone());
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
                    crate::capture::live_x11()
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

fn arm_tap(registry: WlRegistry) {
    *WL_TAP.lock().unwrap() = Some(registry);
    WL_TAP_ARMED.store(true, Ordering::Relaxed);
}

fn disarm_tap() -> Option<WlRegistry> {
    WL_TAP_ARMED.store(false, Ordering::Relaxed);
    WL_TAP.lock().unwrap().take()
}

/// Stop the active recording, finalize the MP4, and return the final status. Errors when no
/// recording is active or when nothing recordable was ever received.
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
            crate::capture::live_x11()
                .lock()
                .unwrap()
                .retain(|c| !Arc::ptr_eq(c, &controls));
        }
        RecordingMode::WaylandOwn { display_id } => {
            // A streaming client that reconfigured this display now owns it; the capture
            // must survive the recorder's exit.
            let client_owns = crate::wayland::compositor::wayland_owners()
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
pub fn finalize_on_exit() {
    if ACTIVE.lock().unwrap().is_some() {
        let _ = stop();
    }
}

/// `PIXELFLUX_RECORD=<path>`: record from process start. X11 (via `DISPLAY`) starts
/// immediately; otherwise a background thread waits for the in-process Wayland compositor to
/// come up and then starts. Retries transient failures until the deadline.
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

#[cfg(test)]
mod tests {
    use super::super::tests::{SPS_640X360, SPS_1284X722, feed, record_in, scratch};
    use super::super::{Existing, file_name, open_new_recording, open_recording};
    use super::*;
    use std::io::Write;
    use std::path::Path;

    /// A directory held by descriptor, as the caller opened it.
    fn held(dir: &Path) -> RecordDir {
        RecordDir::Held(Arc::new(std::fs::File::open(dir).unwrap().into()))
    }

    /// The recording opens only into a file of this user's alone: a new one, or one of its
    /// own made private, never through a link nor into a file that has another name too; a
    /// file it names next opens new only. By the path and in a held directory alike, and a
    /// directory the caller could not open is the failure the named file reports.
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

    /// Every file of a recording in a held directory is created there, and an empty first file
    /// removed from there, after the directory's name was swapped for a link elsewhere: the
    /// named file, the next one at a new size, and another screen's, each reported by its
    /// named path.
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
