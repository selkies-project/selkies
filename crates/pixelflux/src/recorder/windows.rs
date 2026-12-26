/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The recorder on Windows: a capture of its own for each recorded monitor, the sound the host hands
//! over, and the files it creates.
//!
//! Captures of one monitor are independent of each other, so there is no streaming session to
//! tap. Each feeds the bounded queue every backend's does, so a slow disk drops frames of the
//! recording and delays nothing. The first monitor's file carries the sound; every other
//! monitor gets a file of its own.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use super::{
    QUEUE_CAP, RecShared, RecordDir, RecordOptions, RecordingStatus, SETTLE, ScreenOut, Tap,
    assemble_status, audio_ticks, mp4, offer_frame, ogg, open_named, own_capture_settings,
    spawn_writer,
};

/// A directory the caller opened.
pub type DirHandle = std::fs::File;

/// Serialize start/stop without holding the status slot while a capture comes up.
static LIFECYCLE: Mutex<()> = Mutex::new(());
/// The one recording the process allows, and the last one's finalized status.
static ACTIVE: Mutex<Option<ActiveRecording>> = Mutex::new(None);
static LAST_FINISHED: Mutex<Option<RecordingStatus>> = Mutex::new(None);

/// The host's current audio producer, installed only for the first recorded screen's life.
/// Packets sent before recording starts or after it stops are deliberately not retained.
static AUDIO_FEED: Mutex<Option<Arc<AudioFeed>>> = Mutex::new(None);

struct AudioFeed {
    tx: SyncSender<Tap>,
    shared: Arc<RecShared>,
    channels: u8,
    sample_rate: u64,
    anchor: Mutex<Option<(u64, u64)>>,
}

/// Dropping the first screen's registration withdraws only its own feed, never a new one's.
struct AudioRegistration(Arc<AudioFeed>);

impl Drop for AudioRegistration {
    fn drop(&mut self) {
        let mut feed = AUDIO_FEED.lock().unwrap_or_else(|e| e.into_inner());
        if feed
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.0))
        {
            feed.take();
        }
    }
}

/// One capture, its writer, and the audio-feed registration only the first screen carries.
struct RecordedScreen {
    display_id: u32,
    capture: crate::ScreenCapture,
    tx: Option<SyncSender<Tap>>,
    writer: thread::JoinHandle<()>,
    audio: Option<AudioRegistration>,
}

/// One active recording's identity, shared counters, and every monitor's owned pipeline.
struct ActiveRecording {
    path: String,
    display_id: u32,
    shared: Arc<RecShared>,
    screens: Vec<RecordedScreen>,
}

impl ActiveRecording {
    /// Release the queue of a screen whose capture ended, so its writer closes its file rather
    /// than wait for another frame. One that lost its monitor or its device opens it again, and
    /// goes on in the same file, or in the next where the picture's size changed.
    fn refresh_capture_health(&mut self) {
        for screen in &mut self.screens {
            if let Some(why) = screen.capture.ended() {
                self.shared.set_error(why);
                drop(screen.audio.take());
                screen.tx.take();
            }
        }
    }

    fn status(&mut self, active: bool) -> RecordingStatus {
        self.refresh_capture_health();
        assemble_status(
            &self.path,
            "windows",
            "own-capture",
            self.display_id,
            &self.shared,
            active,
        )
    }

    /// Stop producers before closing their queues, then join every writer after its final
    /// packet. Audio stops first because its sink holds a sender independent of this object.
    fn teardown(&mut self) {
        for screen in &mut self.screens {
            drop(screen.audio.take());
            let _ = screen.capture.stop_capture();
            screen.tx.take();
        }
        for screen in self.screens.drain(..) {
            let _ = screen.writer.join();
        }
    }

    fn finish(mut self) -> Result<RecordingStatus, String> {
        self.refresh_capture_health();
        self.teardown();
        let finished = self.status(false);
        *LAST_FINISHED.lock().unwrap() = Some(finished.clone());
        match finished.error {
            Some(error) => Err(error),
            None => Ok(finished),
        }
    }
}

/// Install the first file's Opus feed and declare its track. The host owns the audio device;
/// this guard owns only the queue registration that routes its packets.
fn start_audio(
    head: Option<&ogg::OpusHead>,
    tx: &SyncSender<Tap>,
    shared: &Arc<RecShared>,
) -> (Option<AudioRegistration>, Option<mp4::AudioTrackConfig>) {
    let Some(head) = head else {
        return (None, None);
    };
    let config = mp4::AudioTrackConfig {
        sample_entry: mp4::opus_sample_entry(head),
    };
    let feed = Arc::new(AudioFeed {
        tx: tx.clone(),
        shared: shared.clone(),
        channels: head.channels,
        sample_rate: u64::from(head.input_sample_rate),
        anchor: Mutex::new(None),
    });
    *AUDIO_FEED.lock().unwrap_or_else(|e| e.into_inner()) = Some(feed.clone());
    (Some(AudioRegistration(feed)), Some(config))
}

/// Offer one raw Opus packet from the host's audio capture to the active recording. `pts` is
/// in input samples on the track's declared input rate, and `channels` distinguishes a surround
/// capture's stereo companion, which this track does not carry. This is non-blocking: a full
/// queue drops the packet rather than stalling the audio capture's delivery thread.
pub fn write_audio_frame(packet: &[u8], pts: u64, channels: u8) {
    let feed = AUDIO_FEED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(feed) = feed else {
        return;
    };
    if packet.is_empty() || channels != feed.channels {
        return;
    }
    let arrival_us = feed.shared.start.elapsed().as_micros() as u64;
    let mut anchor = feed.anchor.lock().unwrap_or_else(|e| e.into_inner());
    let (base_us, base_samples) = *anchor.get_or_insert((arrival_us, pts));
    let elapsed_samples = pts.saturating_sub(base_samples);
    let dts = audio_ticks(base_us).saturating_add(
        elapsed_samples.saturating_mul(u64::from(mp4::OPUS_TIMESCALE)) / feed.sample_rate.max(1),
    );
    match feed.tx.try_send(Tap::Audio(packet.to_vec(), dts)) {
        Ok(()) => {
            feed.shared.enqueued.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Full(_)) => {
            feed.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Report a host audio-capture failure through the active recording. The host retains device
/// ownership and stops its capture when it observes the error or the recording is stopped.
pub fn write_audio_error(error: &str) {
    let feed = AUDIO_FEED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(feed) = feed {
        feed.shared.set_error(error.to_string());
    }
}

/// Start one monitor's writer and capture, the first monitor's writer taking the
/// recording's already-opened named file. The writer removes that file where no recordable
/// frame reaches it; already-started siblings are stopped by the caller.
fn start_screen(
    opts: &RecordOptions,
    display_id: u32,
    shared: &Arc<RecShared>,
    named_file: Option<std::fs::File>,
) -> Result<RecordedScreen, String> {
    let first = named_file.is_some();
    let mut settings = own_capture_settings(opts)?;
    settings.display_id = display_id;
    let (tx, rx) = sync_channel::<Tap>(QUEUE_CAP);
    let (audio, audio_config) = if first {
        start_audio(opts.audio.as_ref(), &tx, shared)
    } else {
        (None, None)
    };
    let out = ScreenOut {
        base: opts.path.clone(),
        dir: opts.dir.clone(),
        display: (!first).then_some(display_id),
        first: named_file,
        audio: audio_config,
        settle: SETTLE,
    };
    let writer = spawn_writer(rx, out, shared.clone(), display_id)
        .ok_or_else(|| format!("failed to spawn recorder writer for display {display_id}"))?;
    let capture = crate::ScreenCapture::new();
    let feed_tx = tx.clone();
    let feed_shared = shared.clone();
    let sink: Arc<dyn crate::sink::FrameSink> = Arc::new(
        move |frames: Vec<crate::encoders::software::EncodedStripe>| {
            offer_frame(&feed_shared, &feed_tx, 0, &frames);
        },
    );
    if let Err(error) = capture.start_capture(sink, settings) {
        drop(audio);
        let _ = capture.stop_capture();
        drop(tx);
        let _ = writer.join();
        return Err(error.to_string());
    }
    Ok(RecordedScreen {
        display_id,
        capture,
        tx: Some(tx),
        writer,
        audio,
    })
}

/// Start a recording of the selected Windows monitor, or of every monitor with the selected
/// one first. Every output must exist before the named file or any capture is created.
pub fn start(opts: RecordOptions) -> Result<RecordingStatus, String> {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    if crate::SHUTDOWN.load(Ordering::Relaxed) {
        return Err("recording cannot start while pixelflux is shutting down".to_string());
    }
    if ACTIVE.lock().unwrap().is_some() {
        return Err("a recording is already active".to_string());
    }
    if opts.backend.is_some() {
        return Err("there is no X11 or Wayland to record on Windows".into());
    }
    if opts.path.is_empty() {
        return Err("recording path is empty".to_string());
    }
    if opts
        .capture
        .as_ref()
        .is_some_and(|capture| capture.codec != crate::encoders::Codec::H264)
    {
        return Err("recording requires H.264 capture settings (codec='h264')".to_string());
    }
    let outputs = crate::windows::monitors::outputs();
    if outputs.is_empty() {
        return Err("no Windows desktop monitor is available to record".to_string());
    }
    let requested = outputs.iter().find(|output| output.0 == opts.display_id);
    if requested.is_none() {
        return Err(format!(
            "no Windows display with display id {}",
            opts.display_id
        ));
    }
    let mut display_ids: Vec<u32> = if opts.all_screens {
        outputs.iter().map(|output| output.0).collect()
    } else {
        vec![opts.display_id]
    };
    display_ids.sort_by_key(|id| *id != opts.display_id);
    let first_display = display_ids[0];
    let (named_file, path) = open_named(&opts.dir, &opts.path, opts.existing)?;
    // From here on the recording goes by the name its file took.
    let opts = RecordOptions { path, ..opts };
    let mut named_file = Some(named_file);
    let shared = RecShared::new();
    let mut active = ActiveRecording {
        path: opts.path.clone(),
        display_id: first_display,
        shared: shared.clone(),
        screens: Vec::new(),
    };
    for display_id in display_ids {
        let named_file = named_file.take();
        match start_screen(&opts, display_id, &shared, named_file) {
            Ok(screen) => active.screens.push(screen),
            Err(error) => {
                active.teardown();
                return Err(error);
            }
        }
    }
    println!(
        "[recorder] recording to {} (windows own-capture, {} display{})",
        active.path,
        active.screens.len(),
        if active.screens.len() == 1 { "" } else { "s" }
    );
    let status = active.status(true);
    *ACTIVE.lock().unwrap() = Some(active);
    Ok(status)
}

/// Stop the current recording and return its finalized files and counters.
pub fn stop() -> Result<RecordingStatus, String> {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let active = ACTIVE
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| "no recording is active".to_string())?;
    active.finish()
}

/// The live recording, or the last finalized one.
pub fn status() -> Option<RecordingStatus> {
    let mut guard = ACTIVE.lock().unwrap();
    if let Some(active) = guard.as_mut() {
        return Some(active.status(true));
    }
    drop(guard);
    LAST_FINISHED.lock().unwrap().clone()
}

pub fn finalize_on_exit() {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let active = ACTIVE.lock().unwrap().take();
    if let Some(active) = active {
        let _ = active.finish();
    }
}

/// `PIXELFLUX_RECORD=<path>`: record from process start, without sound, as soon as the desktop has
/// a monitor. Tries again for as long as the Linux recorder does.
pub fn autostart_from_env() {
    static STARTED: OnceLock<()> = OnceLock::new();
    let path = std::env::var("PIXELFLUX_RECORD").unwrap_or_default();
    if path.is_empty() || STARTED.set(()).is_err() {
        return;
    }
    thread::spawn(move || {
        let options = RecordOptions::from_env(path);
        let until = Instant::now() + Duration::from_secs(300);
        while let Err(error) = start(options.clone()) {
            if Instant::now() >= until || crate::SHUTDOWN.load(Ordering::Relaxed) {
                eprintln!("[recorder] PIXELFLUX_RECORD autostart gave up: {error}");
                return;
            }
            thread::sleep(Duration::from_millis(250));
        }
    });
}

impl RecordDir {
    /// Create the file `path` names for writing, readable by its owner alone and never through
    /// a link: truncating one already there, or with `exclusive` a new one only. Truncation
    /// happens only after the opened handle passed those checks, and a file this call created
    /// is rolled back where one does not.
    pub(super) fn create(&self, path: &str, exclusive: bool) -> std::io::Result<std::fs::File> {
        let (file, created) = match self {
            RecordDir::Path => create_by_path(path, exclusive),
            RecordDir::Held(dir) => create_in_dir(dir, &leaf_name(path)?, exclusive),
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

    /// Remove the file `path` names, which `file` is.
    pub(super) fn remove(&self, _path: &str, file: &std::fs::File) {
        discard_new_recording(file);
    }
}

/// The last component of `path`, as the handle-relative creation names it.
fn leaf_name(path: &str) -> std::io::Result<std::ffi::OsString> {
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_os_string())
        .ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
}

/// The Windows creation inspected the handle it returned — no reparse point, no file with
/// another name — and restricted it to the session account, so the file it hands back already
/// is this user's alone.
pub(super) fn this_users_alone(file: std::fs::File, _path: &str) -> Result<std::fs::File, String> {
    Ok(file)
}

/// Mark the file this handle names for deletion when the handle closes: the rollback of the
/// empty object the recorder itself created where a check failed after it, and of a
/// recording's first file no recordable frame reached, the one case that removes a file the
/// recorder opened to replace, as every backend's writer does. A file that was there before
/// is never deleted by a check's failure.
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
        .map_err(io)?;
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
    restrict_file_access(file)
}

/// Open the named file by its path, without following a reparse point, so the object the
/// handle names is what is written; a name already there is opened only where it is being
/// replaced, never truncated before its handle passed the checks. The file, and whether this
/// call created it.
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

/// A Win32 failure as the error the standard library would have made of it, whose kind says that a
/// name is taken or a file denied. The bindings wrap its code in an `HRESULT`.
fn io(e: ::windows::core::Error) -> std::io::Error {
    let code = e.code().0;
    std::io::Error::from_raw_os_error(if code as u32 >> 16 == 0x8007 {
        code & 0xffff
    } else {
        code
    })
}

/// Owned Windows process-token handle, closed after the recording DACL is applied.
struct ProcessToken(::windows::Win32::Foundation::HANDLE);

impl Drop for ProcessToken {
    fn drop(&mut self) {
        // SAFETY: this guard owns the process-token handle returned by OpenProcessToken.
        let _ = unsafe { ::windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// Make a recording readable and writable by the current session account alone. The protected
/// DACL replaces inherited grants and mirrors Linux's owner-only recording mode.
fn restrict_file_access(file: &std::fs::File) -> std::io::Result<()> {
    use ::windows::Win32::Foundation::{GENERIC_ALL, HANDLE};
    use ::windows::Win32::Security::Authorization::{SE_FILE_OBJECT, SetSecurityInfo};
    use ::windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, DACL_SECURITY_INFORMATION, GetLengthSid,
        GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use ::windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;

    let mut raw_token = HANDLE::default();
    // SAFETY: GetCurrentProcess is a borrowed pseudo-handle, and raw_token is writable output.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }.map_err(io)?;
    let token = ProcessToken(raw_token);
    let mut needed = 0u32;
    // SAFETY: the first call sizes the token buffer; its expected insufficient-buffer result
    // is checked through the reported size, and the second call writes only that many bytes.
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut needed);
    }
    if needed == 0 {
        return Err(std::io::Error::other("no token-user size was returned"));
    }
    let mut token_info = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
    // SAFETY: token_info is aligned and at least `needed` bytes long; needed remains the output size.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(token_info.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .map_err(io)?;
    // SAFETY: the successful token query produced exactly a TOKEN_USER in token_info.
    let sid = unsafe { (*token_info.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    // SAFETY: Sid points into the live token_info buffer from a successful token query.
    let sid_size = unsafe { GetLengthSid(sid) };
    if sid_size == 0 {
        return Err(std::io::Error::other("the token-user SID is empty"));
    }
    let acl_size = size_of::<ACL>()
        .checked_add(size_of::<ACCESS_ALLOWED_ACE>())
        .and_then(|size| size.checked_add(sid_size as usize))
        .and_then(|size| size.checked_sub(size_of::<u32>()))
        .ok_or_else(|| std::io::Error::other("the recording DACL is too large"))?;
    let acl_size_u32 = u32::try_from(acl_size)
        .map_err(|_| std::io::Error::other("the recording DACL exceeds the Win32 size"))?;
    let mut acl = vec![0u64; acl_size.div_ceil(size_of::<u64>())];
    // SAFETY: acl and sid are live for both calls. ACL space includes one SID-bearing allowed ACE.
    unsafe {
        ::windows::Win32::Security::InitializeAcl(
            acl.as_mut_ptr().cast(),
            acl_size_u32,
            ACL_REVISION,
        )
        .and_then(|_| {
            ::windows::Win32::Security::AddAccessAllowedAce(
                acl.as_mut_ptr().cast(),
                ACL_REVISION,
                GENERIC_ALL.0,
                sid,
            )
        })
    }
    .map_err(io)?;
    // SAFETY: the open file owns this borrowed handle for the call, and all pointer inputs
    // remain live. Only its DACL is changed; owner, group, and SACL are untouched.
    let status = unsafe {
        SetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(acl.as_ptr().cast()),
            None,
        )
    };
    if status.0 == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(status.0 as i32))
    }
}

/// Create `name` in the directory `dir` holds open, through the native interface that
/// resolves a child against its parent's own handle rather than a path another local account
/// can swap between the caller's check and this act, and without following a reparse point
/// at the leaf. `exclusive` takes a name not already there; otherwise a file already at the
/// name is opened without being truncated, the truncation the caller applies once the handle
/// passed its checks. A name taken in the meantime is an `AlreadyExists`, the refusal the
/// first-free-name walk skips. The file, and whether this call created it.
fn create_in_dir(
    dir: &std::fs::File,
    name: &std::ffi::OsStr,
    exclusive: bool,
) -> std::io::Result<(std::fs::File, bool)> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};

    use ::windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use ::windows::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT,
        FILE_SYNCHRONOUS_IO_NONALERT, NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
    };
    use ::windows::Win32::Foundation::{HANDLE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError};
    use ::windows::Win32::Storage::FileSystem::{
        DELETE, FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, WRITE_DAC,
    };
    use ::windows::Win32::System::IO::IO_STATUS_BLOCK;
    use ::windows::Win32::System::WindowsProgramming::RtlInitUnicodeString;
    use ::windows::core::PCWSTR;

    let wide: Vec<u16> = name.encode_wide().chain(Some(0)).collect();
    let leaf = &wide[..wide.len() - 1];
    if leaf.is_empty()
        || leaf.iter().any(|&c| {
            c == 0 || c == u16::from(b'/') || c == u16::from(b'\\') || c == u16::from(b':')
        })
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a native file name component",
        ));
    }
    let mut wide_name = Default::default();
    let mut attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: HANDLE(dir.as_raw_handle()),
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    attributes.ObjectName = &mut wide_name;
    let mut io_status = IO_STATUS_BLOCK::default();
    let mut handle = HANDLE::default();
    // SAFETY: `wide`, `wide_name`, `attributes`, and `io_status` outlive the call. The parent
    // handle is borrowed for the open; only the new handle transfers into `File` on success.
    let status = unsafe {
        RtlInitUnicodeString(&mut wide_name, PCWSTR(wide.as_ptr()));
        NtCreateFile(
            &mut handle,
            FILE_ACCESS_RIGHTS((FILE_GENERIC_READ | FILE_GENERIC_WRITE | WRITE_DAC | DELETE).0),
            &attributes,
            &mut io_status,
            None,
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0),
            if exclusive { FILE_CREATE } else { FILE_OPEN_IF },
            NTCREATEFILE_CREATE_OPTIONS(
                FILE_OPEN_REPARSE_POINT.0
                    | FILE_NON_DIRECTORY_FILE.0
                    | FILE_SYNCHRONOUS_IO_NONALERT.0,
            ),
            None,
            0,
        )
    };
    if status.0 < 0 {
        // SAFETY: the failing status is the only input to the error-number mapping.
        return Err(std::io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    // `Information` carries the disposition the open took: `FILE_CREATE` when this call made
    // the file, `FILE_OPENED` when one was already there.
    let created = usize::try_from(FILE_CREATE.0)
        .is_ok_and(|disposition| io_status.Information == disposition);
    Ok((
        // SAFETY: `NtCreateFile` returned a handle nothing else owns.
        unsafe { std::fs::File::from_raw_handle(handle.0) },
        created,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::tests::scratch;
    use super::super::{Existing, PreferredBackend, file_name};
    use super::*;
    use std::path::Path;

    /// A caller that asks for a non-Windows backend is refused before any capture or file opens.
    #[test]
    fn windows_recording_refuses_foreign_backend_names() {
        let mut options = RecordOptions::from_env("unused-foreign-backend.mp4".to_string());
        options.backend = Some(PreferredBackend::X11);
        let error = start(options).expect_err("X11 is not Windows capture");
        assert!(error.contains("no X11 or Wayland"));
    }

    /// A direct Opus producer is dated by its sample clock and accepted only while its
    /// recording's registration is live, without opening an audio device.
    #[test]
    fn direct_audio_packets_follow_the_track_clock_and_registration() {
        let shared = RecShared::new();
        let (tx, rx) = sync_channel::<Tap>(8);
        let head = ogg::OpusHead {
            channels: 2,
            pre_skip: 312,
            input_sample_rate: 48_000,
            output_gain: 0,
            mapping_family: 0,
            mapping: Vec::new(),
        };
        let (registration, config) = start_audio(Some(&head), &tx, &shared);
        assert!(registration.is_some() && config.is_some());
        write_audio_frame(&[0xf8, 0xff, 0xfe], 0, 2);
        write_audio_frame(&[0xf8, 0xff, 0xfe], 960, 2);
        drop(registration);
        write_audio_frame(&[0xf8, 0xff, 0xfe], 1_920, 2);
        drop(tx);
        let ticks: Vec<u64> = rx
            .into_iter()
            .map(|item| match item {
                Tap::Audio(_, dts) => dts,
                Tap::Video(..) => unreachable!(),
            })
            .collect();
        assert_eq!(ticks.len(), 2);
        assert_eq!(ticks[1] - ticks[0], 960);
        assert_eq!(shared.enqueued.load(Ordering::Relaxed), 2);
    }

    /// Every monitor of the desktop is recorded into a file of its own, from its start to its
    /// stop.
    #[test]
    #[ignore = "requires an interactive Windows desktop; records every monitor"]
    fn desktop_recording_writes_fragmented_mp4() {
        let path =
            std::env::temp_dir().join(format!("selkies-recorder-{}.mp4", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let path_string = path.to_string_lossy().into_owned();
        let options = RecordOptions {
            path: path_string,
            dir: RecordDir::Path,
            existing: Existing::Replace,
            display_id: 0,
            fps: 5.0,
            bitrate_kbps: 4_000,
            keyframe_interval_s: 2.0,
            backend: None,
            capture: Some(crate::CaptureSettings {
                codec: crate::encoders::Codec::H264,
                use_cpu: true,
                target_fps: 5.0,
                width: 0,
                height: 0,
                ..Default::default()
            }),
            audio: None,
            audio_socket: String::new(),
            all_screens: true,
        };
        let monitor_count = crate::windows::monitors::outputs().len();
        assert!(monitor_count > 0);
        start(options).expect("start desktop recording");
        let deadline = Instant::now() + Duration::from_secs(15);
        while status().is_none_or(|recording| {
            recording.files.len() != monitor_count
                || recording.files.iter().any(|file| file.frames == 0)
        }) {
            assert!(
                Instant::now() < deadline,
                "every monitor must deliver its first key frame"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let recording = stop().expect("finalize desktop recording");
        assert!(recording.bytes > 0);
        assert_eq!(recording.files.len(), monitor_count);
        assert!(recording.files.iter().all(|file| file.sync_frames > 0));
        let bytes = std::fs::read(&path).expect("read recorded MP4");
        assert_eq!(&bytes[4..8], b"ftyp");
        for file in recording.files {
            let _ = std::fs::remove_file(file.path);
        }
    }

    /// A directory held as a native object, as the caller opened it: the backup-semantics
    /// flag is what makes a directory openable as a file.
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

    /// A file with another name, or a taken one where a new one is asked for, is refused and left
    /// as it is, and the refusal says which it was.
    #[test]
    fn a_file_that_is_not_the_recordings_own_is_left_alone() {
        let tmp = scratch("alone");
        let p = |name: &str| tmp.path().join(name).to_string_lossy().into_owned();
        std::fs::write(p("own.mp4"), b"kept").unwrap();
        std::fs::hard_link(p("own.mp4"), p("second.mp4")).unwrap();
        for dir in [RecordDir::Path, held(tmp.path())] {
            assert!(dir.create(&p("second.mp4"), false).is_err());
            let taken = dir.create(&p("own.mp4"), true).unwrap_err();
            assert_eq!(taken.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(p("own.mp4")).unwrap(), b"kept");
        }
        let denied = io(::windows::Win32::Foundation::E_ACCESSDENIED.into());
        assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
    }

    /// A recording that keeps the files already there creates its named file new at the first
    /// free name, never over a file already there, by the path and in a held directory alike;
    /// the next files of a recording that took `take-2.mp4` are named after it. A recording
    /// that replaces takes the named path and truncates it.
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
}
