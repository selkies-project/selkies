/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Windows clipboard: the same backend contract the X11 monitor serves, on the Win32
//! clipboard. A thread owns the window the clipboard is opened with, whose messages tell of each
//! change; reads and writes open the clipboard for the duration of one transfer. What a copy is
//! made of, and what is offered for one, is [`super::windows_formats`]'s.
//!
//! What this server wrote is known by the clipboard's owner, which is that window until another
//! program copies, so a client's copy never comes back to it as one of the session's.
//!
//! The lock screen holds the clipboard shut, and so may any program for a moment. What a transfer
//! missed for that, the thread makes up once the clipboard opens.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats,
    GetClipboardData, GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, KillTimer, MSG,
    PostMessageW, SetTimer, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_CLOSE,
    WM_TIMER,
};
use windows::core::{HSTRING, w};

use super::windows_formats::{self, Copied, Registered, Target};
use super::{Entry, Payload};

/// How long a contender is given to release the clipboard before the transfer gives up.
const OPEN_TRIES: usize = 20;
/// How long an offer the clipboard could not take is kept for it: enough to sign in at the lock
/// screen.
const HOLD: Duration = Duration::from_secs(300);
/// How often a clipboard that was shut is tried again, in milliseconds.
const RETRY_MS: u32 = 250;
/// Tells the watching thread that a transfer was missed.
const WM_MISSED: u32 = WM_APP;
/// Largest PNG read off the clipboard.
const MAX_PNG: usize = 64 << 20;

/// The number of a format, registered once for the process.
fn format_number(target: Target) -> u32 {
    static NUMBERS: OnceLock<[u32; Registered::ALL.len()]> = OnceLock::new();
    match target {
        Target::Text => u32::from(CF_UNICODETEXT.0),
        Target::Bitmap => u32::from(CF_DIBV5.0),
        Target::Registered(format) => {
            // SAFETY: the name is a NUL-terminated string for the length of the call.
            let numbers = NUMBERS.get_or_init(|| {
                Registered::ALL
                    .map(|f| unsafe { RegisterClipboardFormatW(&HSTRING::from(f.name())) })
            });
            let at = Registered::ALL.iter().position(|f| *f == format);
            at.map_or(0, |at| numbers[at])
        }
    }
}

/// A change edge: a watcher raises it, a consumer waits without consuming it and then takes it.
pub struct ChangeEdge {
    set: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Default for ChangeEdge {
    fn default() -> Self {
        ChangeEdge {
            set: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }
}

impl ChangeEdge {
    fn raise(&self) {
        self.set.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Whether the edge is raised within `timeout`; it stays raised until [`Self::take`].
    pub async fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.set.load(Ordering::Acquire) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.set.load(Ordering::Acquire) {
                return true;
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return self.set.load(Ordering::Acquire);
            }
        }
    }

    /// Consume the edge; whether it was raised.
    pub fn take(&self) -> bool {
        self.set.swap(false, Ordering::AcqRel)
    }
}

/// State shared by the monitor handle and the watching thread.
struct Shared {
    changed: ChangeEdge,
    alive: AtomicBool,
    /// Held for the length of each transfer, so one never opens the clipboard under another.
    transfers: Mutex<Transfers>,
}

#[derive(Default)]
struct Transfers {
    /// What this server offered last, which is the clipboard's while its window is the owner.
    offered: Vec<Entry>,
    /// The offer that found the clipboard shut.
    held: Option<Held>,
    /// Whether a read found it shut.
    unread: bool,
}

/// What is offered.
enum Offer {
    Copy(Vec<Entry>),
    /// The paths of files.
    Files(Vec<String>),
}

/// An offer kept for the clipboard, and the sequence number of what it was to replace.
struct Held {
    offer: Offer,
    since: Instant,
    sequence: u32,
}

impl Transfers {
    /// Replace what the open clipboard holds with `offer`. An error leaves it empty rather than
    /// holding a part of it.
    fn place(&mut self, open: &Open, offer: Offer) -> Result<(), String> {
        open.empty()?;
        self.offered.clear();
        let put = match &offer {
            Offer::Copy(entries) => windows_formats::offers(entries)
                .iter()
                .try_for_each(|(target, bytes)| open.put(format_number(*target), bytes)),
            Offer::Files(paths) => {
                let effect = format_number(Target::Registered(Registered::DropEffect));
                open.put(
                    u32::from(CF_HDROP.0),
                    &windows_formats::files_to_windows(paths),
                )
                .and_then(|()| open.put(effect, &windows_formats::COPY_FILES))
            }
        };
        put.inspect_err(|_| {
            let _ = open.empty();
        })?;
        if let Offer::Copy(entries) = offer {
            self.offered = entries;
        }
        Ok(())
    }
}

impl Shared {
    fn transfer(&self) -> MutexGuard<'_, Transfers> {
        self.transfers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make up what was missed if the clipboard opens now; whether nothing is left to. An offer
    /// gives way to a copy made since, and is dropped after `HOLD`.
    ///
    /// A transfer under way is not waited for: as it empties the clipboard, Windows tells the
    /// window that owned it, which may be this thread's, and waits for the answer.
    fn catch_up(&self, window: Window) -> bool {
        let mut transfers = match self.transfers.try_lock() {
            Ok(transfers) => transfers,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if transfers
            .held
            .as_ref()
            .is_some_and(|held| held.since.elapsed() > HOLD || held.sequence != sequence())
        {
            transfers.held = None;
        }
        if transfers.held.is_none() && !transfers.unread {
            return true;
        }
        let Some(open) = Open::once(window) else {
            return false;
        };
        let unread = std::mem::take(&mut transfers.unread);
        match transfers.held.take() {
            Some(held) => {
                if let Err(e) = transfers.place(&open, held.offer) {
                    log::warn!(target: "input", "a held clipboard offer failed: {e}");
                }
            }
            None if unread => self.changed.raise(),
            None => {}
        }
        true
    }
}

/// The window the clipboard is opened with. A handle is good on every thread of the process.
#[derive(Clone, Copy)]
struct Window(isize);

impl Window {
    fn handle(self) -> HWND {
        HWND(self.0 as *mut std::ffi::c_void)
    }

    /// Whether what the clipboard holds was put there with this window.
    fn owns_clipboard(self) -> bool {
        // SAFETY: the call only reads the clipboard's owner.
        unsafe { GetClipboardOwner() }.is_ok_and(|owner| owner == self.handle())
    }
}

/// The number Windows gives what the clipboard holds, another for each change.
fn sequence() -> u32 {
    // SAFETY: the call only reads the number.
    unsafe { GetClipboardSequenceNumber() }
}

/// An open clipboard, closed when the transfer ends.
struct Open;

impl Open {
    fn once(window: Window) -> Option<Self> {
        // SAFETY: the window is this process's; a destroyed one fails the call.
        unsafe { OpenClipboard(Some(window.handle())) }
            .is_ok()
            .then_some(Open)
    }

    fn acquire(window: Window) -> Result<Self, String> {
        for _ in 0..OPEN_TRIES {
            if let Some(open) = Self::once(window) {
                return Ok(open);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("the Windows clipboard stayed busy".to_string())
    }

    /// Whether the clipboard has `format`, one Windows makes from another included.
    fn has(&self, format: u32) -> bool {
        // SAFETY: the call only looks the format up.
        format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
    }

    /// Hand the bytes of `format` to `read`; `None` where the clipboard has none. They are the
    /// whole allocation, which may be larger than what its owner put there.
    fn with<T>(&self, format: u32, read: impl FnOnce(&[u8]) -> T) -> Option<T> {
        if !self.has(format) {
            return None;
        }
        // SAFETY: the clipboard is open, so the handle it gives stays valid until it closes, after
        // `read`; every format asked for here is one held in global memory. The lock keeps the
        // memory where it is while the slice over all of it is read, and is undone after.
        unsafe {
            let memory = HGLOBAL(GetClipboardData(format).ok()?.0);
            let at = GlobalLock(memory);
            if at.is_null() {
                return None;
            }
            let result = read(std::slice::from_raw_parts(at.cast(), GlobalSize(memory)));
            let _ = GlobalUnlock(memory);
            Some(result)
        }
    }

    /// Put bytes on the clipboard under `format`. The clipboard owns the allocation only after
    /// `SetClipboardData` succeeds; every failure path frees it here.
    fn put(&self, format: u32, bytes: &[u8]) -> Result<(), String> {
        // SAFETY: the allocation is as long as the bytes copied into it while it is locked, and is
        // freed unless the clipboard took it.
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))
                .map_err(|e| format!("GlobalAlloc: {e}"))?;
            let at = GlobalLock(memory);
            let put = if at.is_null() {
                Err("GlobalLock failed".to_string())
            } else {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), at.cast(), bytes.len());
                let _ = GlobalUnlock(memory);
                SetClipboardData(format, Some(HANDLE(memory.0)))
                    .map(|_| ())
                    .map_err(|e| format!("SetClipboardData: {e}"))
            };
            if put.is_err() {
                let _ = GlobalFree(Some(memory));
            }
            put
        }
    }

    fn empty(&self) -> Result<(), String> {
        // SAFETY: the clipboard is open.
        unsafe { EmptyClipboard() }.map_err(|e| format!("EmptyClipboard: {e}"))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard.
        unsafe {
            let _ = CloseClipboard();
        };
    }
}

/// Another program's copy.
impl Copied for Open {
    fn secret(&self) -> bool {
        windows_formats::SECRET_MARKS.iter().any(|(mark, _)| {
            self.with(format_number(Target::Registered(*mark)), |data| {
                windows_formats::marks_secret(*mark, data)
            })
            .unwrap_or(false)
        })
    }

    fn text(&self) -> Option<String> {
        self.with(format_number(Target::Text), |bytes| {
            let range = windows_formats::text_range(bytes);
            if range.is_none() {
                log::debug!(target: "input", "a copied text is too long for the clients");
            }
            Some(windows_formats::text_from_windows(&bytes[range?]))
        })
        .flatten()
    }

    fn html(&self) -> Option<String> {
        self.with(
            format_number(Target::Registered(Registered::Html)),
            windows_formats::html_from_windows,
        )
        .flatten()
    }

    /// The PNG where the copy has one, else the bitmap its owner put there: Windows lists that one
    /// before the one it would make from it.
    fn picture(&self) -> Option<(String, Vec<u8>)> {
        let png = self
            .with(
                format_number(Target::Registered(Registered::Png)),
                |bytes| {
                    (bytes.starts_with(b"\x89PNG") && bytes.len() <= MAX_PNG)
                        .then(|| bytes.to_vec())
                },
            )
            .flatten();
        let bitmap = || {
            let bitmaps = [u32::from(CF_DIB.0), u32::from(CF_DIBV5.0)];
            let mut format = 0;
            loop {
                // SAFETY: the clipboard is open, and `format` is 0 or the last one it gave.
                format = unsafe { EnumClipboardFormats(format) };
                if format == 0 {
                    return None;
                }
                if bitmaps.contains(&format) {
                    return self.with(format, windows_formats::dib_to_png).flatten();
                }
            }
        };
        png.or_else(bitmap)
            .map(|picture| ("image/png".to_string(), picture))
    }
}

/// The Win32 selection monitor behind the `x11` backend name.
pub struct X11Monitor {
    shared: Arc<Shared>,
    window: Window,
}

impl X11Monitor {
    /// Start watching the Windows clipboard; `display` is ignored, as on the Linux backend
    /// where the default display is used.
    pub fn new(_display: Option<&str>) -> Result<X11Monitor, String> {
        let shared = Arc::new(Shared {
            changed: ChangeEdge::default(),
            alive: AtomicBool::new(true),
            transfers: Mutex::default(),
        });
        let watcher = Arc::clone(&shared);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("WinClipboardMonitor".into())
            .spawn(move || {
                watch(&watcher, &tx);
                watcher.alive.store(false, Ordering::Release);
            })
            .map_err(|e| format!("clipboard watcher: {e}"))?;
        let window = rx
            .recv()
            .unwrap_or_else(|_| Err("clipboard watcher: it ended".to_string()))?;
        Ok(X11Monitor { shared, window })
    }

    /// The change edge the monitor loop waits on.
    pub fn changed(&self) -> &ChangeEdge {
        &self.shared.changed
    }

    /// Whether the watching thread is running.
    pub fn alive(&self) -> bool {
        self.shared.alive.load(Ordering::Acquire)
    }

    /// Whether the clipboard still holds our last write.
    pub fn owns_selection(&self) -> bool {
        self.window.owns_clipboard()
    }

    /// Whether our last offer is what a paste gets: the clipboard holds it, or will once it opens.
    pub fn is_offering(&self) -> bool {
        self.owns_selection() || self.shared.transfer().held.is_some()
    }

    /// Stop the watching thread.
    pub fn close(&self) {
        // SAFETY: a window that is gone already fails the call.
        unsafe {
            let _ = PostMessageW(Some(self.window.handle()), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    /// Have the watching thread make up what was missed.
    fn missed(&self) {
        // SAFETY: a window that is gone already fails the call.
        unsafe {
            let _ = PostMessageW(Some(self.window.handle()), WM_MISSED, WPARAM(0), LPARAM(0));
        }
    }

    /// Read the clipboard as one payload, by the rule the X11 backend has. What this server
    /// offered itself reads back as it was offered. The edge is raised for one that was shut once
    /// it opens.
    pub fn read(&self, use_binary: bool) -> Result<Option<Payload>, String> {
        let mut transfers = self.shared.transfer();
        let open = Open::acquire(self.window).inspect_err(|_| {
            transfers.unread = true;
            self.missed();
        })?;
        if self.window.owns_clipboard() {
            return Ok(windows_formats::payload(&transfers.offered[..], use_binary));
        }
        Ok(windows_formats::payload(&open, use_binary))
    }

    /// The paths of the files another program copied, as it wrote them; none where the copy is
    /// not of files or is this monitor's own. The edge is raised for one that was shut once it opens.
    pub fn files(&self) -> Result<Vec<String>, String> {
        let mut transfers = self.shared.transfer();
        let open = Open::acquire(self.window).inspect_err(|_| {
            transfers.unread = true;
            self.missed();
        })?;
        if self.window.owns_clipboard() {
            return Ok(Vec::new());
        }
        let files = open.with(u32::from(CF_HDROP.0), windows_formats::files_from_windows);
        Ok(files.unwrap_or_default())
    }

    /// Take the clipboard and serve the files `paths` until another program writes: a paste copies
    /// them. Where it is shut that is an error, and they are placed once it opens.
    pub fn offer_files(&self, paths: &[String]) -> Result<(), String> {
        self.place(Offer::Files(paths.to_vec()))
    }

    /// Empty the clipboard if this server still owns its contents; false when another
    /// application wrote to it since.
    pub fn clear(&self) -> Result<bool, String> {
        let mut transfers = self.shared.transfer();
        transfers.held = None;
        let open = Open::acquire(self.window)?;
        if !self.window.owns_clipboard() {
            return Ok(false);
        }
        open.empty()?;
        transfers.offered.clear();
        Ok(true)
    }

    /// Take the clipboard and serve `entries` until another application writes. Where it is shut
    /// that is an error, and they are placed once it opens.
    pub fn offer(&self, entries: Vec<Entry>) -> Result<bool, String> {
        self.place(Offer::Copy(entries)).map(|()| true)
    }

    fn place(&self, offer: Offer) -> Result<(), String> {
        let mut transfers = self.shared.transfer();
        transfers.held = None;
        match Open::acquire(self.window) {
            Ok(open) => {
                transfers.unread = false;
                transfers.place(&open, offer)
            }
            Err(e) => {
                transfers.held = Some(Held {
                    offer,
                    since: Instant::now(),
                    sequence: sequence(),
                });
                self.missed();
                Err(e)
            }
        }
    }
}

impl Drop for X11Monitor {
    fn drop(&mut self) {
        self.close();
    }
}

/// The watching thread: make the window, say which through `made`, and raise the edge for each
/// change another program made until the window is told to close.
fn watch(shared: &Shared, made: &mpsc::Sender<Result<Window, String>>) {
    // SAFETY: the window is of a class Windows has, made, listened with, and destroyed on this
    // thread, whose loop also delivers what is sent to it.
    unsafe {
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
        .and_then(|window| AddClipboardFormatListener(window).map(|()| window));
        let window = match window {
            Ok(window) => window,
            Err(e) => {
                let _ = made.send(Err(format!("clipboard watcher: {e}")));
                return;
            }
        };
        let own = Window(window.0 as isize);
        let _ = made.send(Ok(own));
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            match message.message {
                WM_CLIPBOARDUPDATE if !own.owns_clipboard() => shared.changed.raise(),
                WM_CLIPBOARDUPDATE => {}
                WM_MISSED => {
                    SetTimer(Some(window), 1, RETRY_MS, None);
                }
                WM_TIMER if shared.catch_up(own) => {
                    let _ = KillTimer(Some(window), 1);
                }
                WM_TIMER => {}
                WM_CLOSE => break,
                _ => {
                    DispatchMessageW(&message);
                }
            }
        }
        let _ = RemoveClipboardFormatListener(window);
        let _ = DestroyWindow(window);
    }
}

/// No X display on Windows: the probes answer the way a Linux build answers a dead display.
pub fn display_socket(_name: &str) -> Option<String> {
    None
}

pub fn display_live(_name: &str) -> bool {
    false
}

pub fn socket_live(_path: &std::path::Path) -> bool {
    false
}

pub fn display_is_xwayland(_display: &str) -> bool {
    false
}

/// There are no X11 URI lists on Windows.
pub fn resolve_uri_list_image(_data: &[u8]) -> Option<(Vec<u8>, &'static str)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::SECRET_HINTS;

    fn text(text: &str) -> Vec<Entry> {
        vec![("text/plain".to_string(), text.as_bytes().to_vec())]
    }

    /// Whether the edge is raised within a second, consumed.
    fn raised(monitor: &X11Monitor) -> bool {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(monitor.changed().wait(Duration::from_secs(1)));
        monitor.changed().take()
    }

    /// Two monitors are two programs to the clipboard, which tells them apart by their windows.
    #[test]
    #[ignore = "takes the clipboard of the desktop it runs on"]
    fn a_copy_reaches_the_other_program_and_does_not_come_back() {
        let ours = X11Monitor::new(None).expect("a monitor");
        let theirs = X11Monitor::new(None).expect("another");
        raised(&ours);
        ours.offer(text("one\ntwo")).expect("the clipboard");
        assert!(raised(&theirs) && !raised(&ours), "only the other is told");
        assert!(ours.owns_selection() && !theirs.owns_selection());
        for monitor in [&ours, &theirs] {
            let read = monitor.read(true).unwrap().expect("a copy");
            assert_eq!(
                (read.text_lossy().as_str(), read.secret),
                ("one\ntwo", false)
            );
        }
        assert_eq!(theirs.clear(), Ok(false), "not theirs to empty");

        let html = [
            vec![("text/html".to_string(), b"<b>x</b> y".to_vec())],
            text("x y"),
        ]
        .concat();
        theirs.offer(html).unwrap();
        assert!(raised(&ours));
        let read = ours.read(true).unwrap().expect("a copy");
        let flavors = crate::clipboard::flavors::flavors(&read.bytes).expect("an envelope");
        assert!(String::from_utf8_lossy(&flavors[0].1).contains("<b>x</b> y"));
        assert_eq!(flavors[1].1, b"x y");

        assert_eq!(theirs.clear(), Ok(true));
        assert_eq!(ours.read(true).unwrap(), None);
    }

    #[test]
    #[ignore = "takes the clipboard of the desktop it runs on"]
    fn what_a_shut_clipboard_missed_is_made_up_once_it_opens() {
        let ours = X11Monitor::new(None).expect("a monitor");
        let theirs = X11Monitor::new(None).expect("another");
        // Held on a thread of its own, since Windows lets the one that has it open open it again.
        let holding = |during: &dyn Fn()| {
            let (window, (is_shut, shut), (open, opens)) =
                (theirs.window, mpsc::channel(), mpsc::channel::<()>());
            let holder = std::thread::spawn(move || {
                let _open = Open::acquire(window).expect("the clipboard");
                is_shut.send(()).unwrap();
                let _ = opens.recv();
            });
            shut.recv().unwrap();
            during();
            drop(open);
            holder.join().unwrap();
        };
        let settle = || std::thread::sleep(Duration::from_millis(u64::from(RETRY_MS) * 4));
        let now = || theirs.read(true).unwrap().expect("a copy").bytes;
        theirs.offer(text("before")).unwrap();
        holding(&|| assert!(ours.offer(text("held")).is_err()));
        settle();
        assert_eq!(now(), "held");
        assert!(ours.owns_selection());

        theirs.offer(text("unread")).unwrap();
        raised(&ours);
        holding(&|| assert!(ours.read(true).is_err()));
        assert!(raised(&ours), "a missed read is read again");

        let paths = [r"C:\Files\a.txt".to_string()];
        holding(&|| {
            ours.offer_files(&paths).unwrap_err();
            assert!(ours.is_offering());
        });
        settle();
        assert_eq!(
            theirs.files().unwrap(),
            paths,
            "an upload is there to paste"
        );
        theirs.offer_files(&paths).unwrap();
        raised(&ours);
        holding(&|| drop(ours.files().unwrap_err()));
        assert!(raised(&ours), "copied files are looked at again");
        assert_eq!(ours.files().unwrap(), paths);

        holding(&|| assert!(ours.offer(text("stale")).is_err()));
        theirs.offer(text("newer")).unwrap();
        settle();
        assert_eq!(now(), "newer", "a copy made since stays");
    }

    #[test]
    #[ignore = "takes the clipboard of the desktop it runs on"]
    fn copied_files_reach_the_other_program_alone() {
        let ours = X11Monitor::new(None).expect("a monitor");
        let theirs = X11Monitor::new(None).expect("another");
        raised(&theirs);
        let paths = [r"C:\Files\a.txt", "C:\\Files\\\u{d55c}.png"].map(str::to_string);
        ours.offer_files(&paths).expect("the clipboard");
        assert!(raised(&theirs));
        assert_eq!(theirs.files().unwrap(), paths);
        assert_eq!(ours.files().unwrap(), [""; 0], "a copy of one's own");
        assert_eq!(theirs.read(true).unwrap(), None, "files are no text");
        theirs.offer(text("x")).unwrap();
        assert_eq!(ours.files().unwrap(), [""; 0]);
    }

    #[test]
    #[ignore = "takes the clipboard of the desktop it runs on"]
    fn a_secret_carries_the_marks_and_never_the_hint() {
        let ours = X11Monitor::new(None).expect("a monitor");
        let theirs = X11Monitor::new(None).expect("another");
        let mut secret = text("hunter2");
        secret.extend(SECRET_HINTS.map(|h| (h.to_string(), b"secret".to_vec())));
        ours.offer(secret).unwrap();
        let read = theirs.read(true).unwrap().expect("a copy");
        assert!(read.secret && read.bytes == "hunter2");
        for (mark, _) in windows_formats::SECRET_MARKS {
            let open = Open::acquire(theirs.window).unwrap();
            assert!(
                open.has(format_number(Target::Registered(mark))),
                "{mark:?}"
            );
        }
    }

    #[test]
    #[ignore = "takes the clipboard of the desktop it runs on"]
    fn a_picture_is_offered_as_every_kind_a_program_asks_for() {
        let ours = X11Monitor::new(None).expect("a monitor");
        let theirs = X11Monitor::new(None).expect("another");
        let mut png = std::io::Cursor::new(Vec::new());
        let picture = image::RgbImage::from_fn(5, 3, |x, y| image::Rgb([x as u8 * 50, y as u8, 9]));
        picture.write_to(&mut png, image::ImageFormat::Png).unwrap();
        ours.offer(vec![("image/png".to_string(), png.get_ref().clone())])
            .unwrap();
        let read = theirs.read(true).unwrap().expect("a copy");
        assert_eq!(
            read.bytes,
            png.get_ref().as_slice(),
            "the PNG as it was given"
        );
        assert_eq!(theirs.read(false).unwrap(), None, "pictures are off");
        let open = Open::acquire(theirs.window).unwrap();
        for format in [CF_DIB, CF_DIBV5] {
            let png = open
                .with(u32::from(format.0), windows_formats::dib_to_png)
                .flatten()
                .unwrap_or_else(|| panic!("format {}", format.0));
            let back = image::load_from_memory(&png).unwrap().into_rgb8();
            assert_eq!(back, picture, "format {}", format.0);
        }
    }
}
