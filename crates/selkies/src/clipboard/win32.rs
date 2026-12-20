/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Windows clipboard: the same backend contract the X11 monitor serves, on the Win32
//! clipboard. A thread watches the clipboard sequence number for changes and raises an edge the
//! monitor loop waits on; reads and writes open the clipboard for the duration of one transfer.
//! Text goes through `CF_UNICODETEXT`, images through a registered PNG format and `CF_DIB`, so a
//! client's image survives an application that only understands one of the two.

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};

use super::{Entry, Payload};

/// How often the clipboard sequence number is read for a change.
const POLL: Duration = Duration::from_millis(250);
/// How long a contender is given to release the clipboard before the transfer gives up.
const OPEN_TRIES: usize = 20;
/// Largest image passed through the clipboard.
const MAX_IMAGE: usize = 64 << 20;

/// The registered PNG format, interned once for the process.
fn png_format() -> u32 {
    static FORMAT: OnceLock<u32> = OnceLock::new();
    *FORMAT.get_or_init(|| {
        let name: Vec<u16> = "PNG".encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { RegisterClipboardFormatW(windows::core::PCWSTR::from_raw(name.as_ptr())) }
    })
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
    stop: AtomicBool,
    alive: AtomicBool,
    /// The sequence number just after our own last write, so it is not re-broadcast.
    own_change: Mutex<Option<u32>>,
}

/// An open clipboard, closed when the transfer ends.
struct Open;

impl Open {
    fn acquire() -> Result<Self, String> {
        for _ in 0..OPEN_TRIES {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Open);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("the Windows clipboard stayed busy".to_string())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        };
    }
}

/// Read one clipboard format's bytes while the clipboard is open.
fn get(format: u32) -> Option<Vec<u8>> {
    let handle = unsafe { GetClipboardData(format) }.ok()?;
    let ptr = unsafe { GlobalLock(HGLOBAL(handle.0)) };
    if ptr.is_null() {
        return None;
    }
    let len = unsafe { GlobalSize(HGLOBAL(handle.0)) };
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }.to_vec();
    unsafe {
        let _ = GlobalUnlock(HGLOBAL(handle.0));
    };
    Some(bytes)
}

/// Put bytes on the clipboard under `format`. The clipboard owns the allocation only after
/// `SetClipboardData` succeeds; every failure path frees it here.
fn put(format: u32, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
        .map_err(|e| format!("GlobalAlloc: {e:?}"))?;
    let ptr = unsafe { GlobalLock(mem) };
    if ptr.is_null() {
        unsafe {
            let _ = GlobalFree(Some(mem));
        };
        return Err("GlobalLock failed".to_string());
    }
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len()) };
    unsafe {
        let _ = GlobalUnlock(mem);
    };
    let handle = HANDLE(mem.0);
    match unsafe { SetClipboardData(format, Some(handle)) } {
        Ok(_) => Ok(()),
        Err(e) => {
            unsafe {
                let _ = GlobalFree(Some(mem));
            };
            Err(format!("SetClipboardData: {e:?}"))
        }
    }
}

/// UTF-16LE text to a `Payload`, dropping the terminating NUL.
fn text_payload(bytes: &[u8]) -> Payload {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let text = String::from_utf16_lossy(&units);
    Payload::text(text.trim_end_matches('\0').to_string())
}

/// A top-down 32-bit BGRA DIB to PNG bytes.
fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let le = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?))
    };
    let width = le(4)?;
    let raw_height = le(8)? as i32;
    let bpp = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?) as usize;
    let compression = le(16)?;
    if width == 0 || width > 16384 || bpp != 32 || compression != 0 {
        return None;
    }
    let height = raw_height.unsigned_abs();
    // Compared in `u64` so a hostile height cannot overflow `usize` (32-bit) past the cap.
    if height == 0
        || u64::from(width) * u64::from(height) > u64::try_from(MAX_IMAGE).unwrap_or(u64::MAX)
    {
        return None;
    }
    let (width, height) = (width as usize, height as usize);
    let stride = ((width * bpp).div_ceil(32)) * 4;
    let pixels = dib.get(40..)?.get(..stride.checked_mul(height)?)?;
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = if raw_height > 0 {
            &pixels[(height - 1 - y) * stride..(height - y) * stride]
        } else {
            &pixels[y * stride..(y + 1) * stride]
        };
        for x in 0..width {
            let b = row[x * 4];
            let g = row[x * 4 + 1];
            let r = row[x * 4 + 2];
            let a = row[x * 4 + 3];
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    let image = image::RgbaImage::from_raw(width as u32, height as u32, rgba)?;
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// PNG bytes to a bottom-up 32-bit BGRA DIB with a `BITMAPINFOHEADER`.
fn png_to_dib(png: &[u8]) -> Option<Vec<u8>> {
    let decoded = image::load_from_memory(png).ok()?.to_rgba8();
    let (width, height) = (decoded.width(), decoded.height());
    // Compared in `u64` so the product cannot overflow `usize` (32-bit) past the cap.
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > u64::try_from(MAX_IMAGE).unwrap_or(u64::MAX)
    {
        return None;
    }
    let (width, height) = (width as usize, height as usize);
    let stride = width * 4;
    let mut dib = Vec::with_capacity(40 + stride * height);
    let header: [u8; 20] = [
        40,
        0,
        0,
        0, // biSize
        (width as u32).to_le_bytes()[0],
        (width as u32).to_le_bytes()[1],
        (width as u32).to_le_bytes()[2],
        (width as u32).to_le_bytes()[3],
        (height as u32).to_le_bytes()[0],
        (height as u32).to_le_bytes()[1],
        (height as u32).to_le_bytes()[2],
        (height as u32).to_le_bytes()[3],
        1,
        0, // biPlanes
        32,
        0, // biBitCount
        0,
        0,
        0,
        0, // biCompression BI_RGB
    ];
    dib.extend_from_slice(&header);
    dib.resize(40, 0);
    let size = (stride * height) as u32;
    dib[20..24].copy_from_slice(&size.to_le_bytes());
    for y in (0..height).rev() {
        for p in decoded.pixels().skip(y * width).take(width) {
            let [r, g, b, a] = p.0;
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    Some(dib)
}

/// The Win32 selection monitor behind the `x11` backend name.
pub struct X11Monitor {
    shared: Arc<Shared>,
}

impl X11Monitor {
    /// Start watching the Windows clipboard; `display` is ignored, as on the Linux backend
    /// where the default display is used.
    pub fn new(_display: Option<&str>) -> Result<X11Monitor, String> {
        let shared = Arc::new(Shared {
            changed: ChangeEdge::default(),
            stop: AtomicBool::new(false),
            alive: AtomicBool::new(false),
            own_change: Mutex::new(None),
        });
        let watcher = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("WinClipboardMonitor".into())
            .spawn(move || {
                watcher.alive.store(true, Ordering::Release);
                let mut last = unsafe { GetClipboardSequenceNumber() };
                while !watcher.stop.load(Ordering::Acquire) {
                    std::thread::sleep(POLL);
                    let now = unsafe { GetClipboardSequenceNumber() };
                    if now == last {
                        continue;
                    }
                    last = now;
                    let own = *watcher.own_change.lock().unwrap_or_else(|e| e.into_inner());
                    if own != Some(now) {
                        watcher.changed.raise();
                    }
                }
                watcher.alive.store(false, Ordering::Release);
            })
            .map_err(|e| format!("clipboard watcher: {e}"))?;
        Ok(X11Monitor { shared })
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
        let own = *self
            .shared
            .own_change
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        own.is_some_and(|n| n == unsafe { GetClipboardSequenceNumber() })
    }

    /// Stop the watching thread.
    pub fn close(&self) {
        self.shared.stop.store(true, Ordering::Release);
    }

    /// Read the clipboard as one payload, images before text as the X11 backend does.
    pub fn read(&self, _use_binary: bool) -> Result<Option<Payload>, String> {
        let _open = Open::acquire()?;
        let png = png_format();
        if unsafe { IsClipboardFormatAvailable(png) }.is_ok()
            && let Some(bytes) = get(png)
            && bytes.len() <= MAX_IMAGE
        {
            return Ok(Some(Payload::binary("image/png", Bytes::from(bytes))));
        }
        if unsafe { IsClipboardFormatAvailable(u32::from(CF_DIB.0)) }.is_ok()
            && let Some(bytes) = get(u32::from(CF_DIB.0))
            && let Some(png) = dib_to_png(&bytes)
        {
            return Ok(Some(Payload::binary("image/png", Bytes::from(png))));
        }
        if unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)) }.is_ok()
            && let Some(bytes) = get(u32::from(CF_UNICODETEXT.0))
        {
            return Ok(Some(text_payload(&bytes)));
        }
        Ok(None)
    }

    /// Empty the clipboard if this server still owns its contents; false when another
    /// application wrote to it since.
    pub fn clear(&self) -> Result<bool, String> {
        let own = *self
            .shared
            .own_change
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if own != Some(unsafe { GetClipboardSequenceNumber() }) {
            return Ok(false);
        }
        let _open = Open::acquire()?;
        unsafe { EmptyClipboard() }.map_err(|e| format!("EmptyClipboard: {e:?}"))?;
        let sequence = unsafe { GetClipboardSequenceNumber() };
        *self
            .shared
            .own_change
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sequence);
        Ok(true)
    }

    /// Take the clipboard and serve `entries` until another application writes.
    pub fn offer(&self, entries: Vec<Entry>) -> Result<bool, String> {
        let open = Open::acquire()?;
        unsafe { EmptyClipboard() }.map_err(|e| format!("EmptyClipboard: {e:?}"))?;
        let png = png_format();
        for (mime, bytes) in entries {
            if mime == "image/png" {
                if let Some(dib) = png_to_dib(&bytes) {
                    put(u32::from(CF_DIB.0), &dib)?;
                }
                put(png, &bytes)?;
            } else if mime.starts_with("text/") {
                let wide: Vec<u16> = String::from_utf8_lossy(&bytes)
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let mut le = Vec::with_capacity(wide.len() * 2);
                for unit in wide {
                    le.extend_from_slice(&unit.to_le_bytes());
                }
                put(u32::from(CF_UNICODETEXT.0), &le)?;
            } else {
                let name: Vec<u16> = mime.encode_utf16().chain(std::iter::once(0)).collect();
                let format = unsafe {
                    RegisterClipboardFormatW(windows::core::PCWSTR::from_raw(name.as_ptr()))
                };
                if format != 0 {
                    put(format, &bytes)?;
                }
            }
        }
        let sequence = unsafe { GetClipboardSequenceNumber() };
        *self
            .shared
            .own_change
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sequence);
        drop(open);
        Ok(true)
    }
}

impl Drop for X11Monitor {
    fn drop(&mut self) {
        self.close();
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
