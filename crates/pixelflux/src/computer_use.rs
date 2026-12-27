/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The [Anthropic Computer Use](https://github.com/anthropics/claude-quickstarts/tree/main/computer-use-demo)
//! actions on the captured desktop, and the recorder's commands beside them, for whatever
//! transport a host serves them over.
//!
//! [`action`] runs one request body (screenshots, mouse/keyboard injection, scrolling, cursor
//! position queries) against a [`CuBackend`], resolved per call: the Wayland compositor owned by
//! this process when one is registered, otherwise the X server named by `DISPLAY` (XTEST
//! injection on a private connection, no active capture required), and on Windows the desktop. [`record_start`],
//! [`record_stop`], and [`record_status`] drive the built-in MP4 recorder; a recording the
//! caller names is a file name inside `PIXELFLUX_RECORD_DIR`, the directory the operator gives
//! callers, and nowhere else.
//!
//! Nothing here listens, reads a credential, or knows who called: a caller drives the session
//! with its owner's full authority, so what serves these entry points answers for who may. The
//! host's own server does; `server`, behind the `computer-use-server` feature, is the Python
//! package's.

#[cfg(all(target_os = "linux", feature = "computer-use-server"))]
pub mod server;
/// The desktop the actions reach, and what a keysym is named there.
#[cfg_attr(target_os = "linux", path = "computer_use/linux.rs")]
#[cfg_attr(windows, path = "windows/computer_use.rs")]
mod system;

pub use system::*;

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::{ImageBuffer, ImageFormat, Rgba};
use serde::Deserialize;

fn clamp<T: PartialOrd>(v: T, lo: T, hi: T) -> T {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// Turn a raw framebuffer into a PNG the Computer Use agent can actually look at.
///
/// The `screenshot` and `zoom` crop paths have to hand the agent an image, and the API carries it
/// as base64 PNG, so this encodes a flat RGBA buffer (with its dimensions) through the `image`
/// crate and returns the PNG bytes for that response payload.
pub fn encode_png_rgba(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let img = ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, data)
        .ok_or("Failed to create image buffer")?;
    let mut png = Vec::new();
    img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|e| format!("PNG encode error: {}", e))?;
    Ok(png)
}

pub(crate) const MAX_SCREENSHOT_REQUESTS: usize = 4;
const MAX_SCREENSHOT_REQUESTS_PER_DISPLAY: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenshotPixelFormat {
    Rgba,
    Bgra,
    Rgbx,
    Bgrx,
}

/// The pixel buffers screenshots hand to their callers, kept when a caller is done with one so
/// the next screenshot neither allocates nor faults in a whole frame (33 MB at 4K) on the
/// compositor. Two are kept, as many as one display admits at once.
pub(crate) struct ScreenshotBuffers {
    kept: Mutex<Vec<Vec<u8>>>,
}

const SCREENSHOT_BUFFERS_KEPT: usize = MAX_SCREENSHOT_REQUESTS_PER_DISPLAY;

static SCREENSHOT_BUFFERS: ScreenshotBuffers = ScreenshotBuffers::new();

impl ScreenshotBuffers {
    const fn new() -> Self {
        Self {
            kept: Mutex::new(Vec::new()),
        }
    }

    fn take(&'static self, len: usize) -> ScreenshotBuffer {
        let mut pixels = self.kept.lock().unwrap().pop().unwrap_or_default();
        // Only bytes past a kept buffer's length are written: every caller fills it whole.
        if pixels.len() > len {
            pixels.truncate(len);
        } else {
            pixels.resize(len, 0);
        }
        ScreenshotBuffer { pixels, home: self }
    }

    fn keep(&self, pixels: Vec<u8>) {
        let mut kept = self.kept.lock().unwrap();
        if kept.len() < SCREENSHOT_BUFFERS_KEPT && pixels.capacity() > 0 {
            kept.push(pixels);
        }
    }
}

/// One screenshot's pixels, returned to the kept buffers when dropped.
pub struct ScreenshotBuffer {
    pixels: Vec<u8>,
    home: &'static ScreenshotBuffers,
}

impl ScreenshotBuffer {
    /// A buffer of `len` bytes for the caller to fill whole.
    pub(crate) fn with_len(len: usize) -> Self {
        SCREENSHOT_BUFFERS.take(len)
    }

    /// A buffer holding a copy of `pixels`.
    pub(crate) fn copy_of(pixels: &[u8]) -> Self {
        let mut buffer = Self::with_len(pixels.len());
        buffer.copy_from_slice(pixels);
        buffer
    }
}

impl From<Vec<u8>> for ScreenshotBuffer {
    fn from(pixels: Vec<u8>) -> Self {
        Self {
            pixels,
            home: &SCREENSHOT_BUFFERS,
        }
    }
}

impl std::ops::Deref for ScreenshotBuffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.pixels
    }
}

impl std::ops::DerefMut for ScreenshotBuffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.pixels
    }
}

impl Drop for ScreenshotBuffer {
    fn drop(&mut self) {
        self.home.keep(std::mem::take(&mut self.pixels));
    }
}

/// A pixel-pack buffer the compositor's GL readback lands in, mapped persistently so the
/// screenshot's caller copies the pixels out on its own thread. The mapping is valid while
/// `mapped` is set; the compositor clears it, under the lock a copy holds, before it deletes the
/// buffer or its GL context goes away.
pub(crate) struct ReadbackSlot {
    pub(crate) id: u32,
    pub(crate) size: usize,
    ptr: usize,
    mapped: Mutex<bool>,
}

impl ReadbackSlot {
    /// # Safety
    /// `ptr` must address `size` readable bytes until [`ReadbackSlot::unmap`] returns.
    pub(crate) unsafe fn new(id: u32, ptr: *const u8, size: usize) -> Self {
        Self {
            id,
            size,
            ptr: ptr as usize,
            mapped: Mutex::new(true),
        }
    }

    /// Whether a screenshot still holds the slot, which the compositor then neither reuses nor
    /// deletes.
    pub(crate) fn in_use(self: &Arc<Self>) -> bool {
        Arc::strong_count(self) > 1
    }

    /// Forget the mapping, waiting out a copy under way.
    pub(crate) fn unmap(&self) {
        *self.mapped.lock().unwrap() = false;
    }

    pub(crate) fn copy_out(&self, len: usize) -> Result<ScreenshotBuffer, String> {
        self.read(len, ScreenshotBuffer::copy_of)
    }

    /// `f` of the first `len` bytes, under the lock that keeps them mapped.
    fn read<R>(&self, len: usize, f: impl FnOnce(&[u8]) -> R) -> Result<R, String> {
        let mapped = self.mapped.lock().unwrap();
        if !*mapped {
            return Err("Screenshot compositor stopped".to_string());
        }
        if len > self.size {
            return Err("Screenshot readback produced incomplete pixels".to_string());
        }
        // SAFETY: the mapping stays readable while `mapped` is held set (see `new`).
        Ok(f(unsafe {
            std::slice::from_raw_parts(self.ptr as *const u8, len)
        }))
    }
}

/// A screenshot's pixels: in the caller's buffer, or still on their way from the GPU.
pub enum ScreenshotPixels {
    Ready(ScreenshotBuffer),
    Gpu(GpuReadback),
}

impl From<Vec<u8>> for ScreenshotPixels {
    fn from(pixels: Vec<u8>) -> Self {
        Self::Ready(pixels.into())
    }
}

/// An owned copy of one rendered output, independent of the streaming buffer pool.
/// Channel conversion and PNG compression run in the requesting thread.
pub struct ScreenshotFrame {
    pub pixels: ScreenshotPixels,
    pub width: u32,
    pub height: u32,
    pub format: ScreenshotPixelFormat,
}

impl ScreenshotFrame {
    /// The frame with its pixels in the caller's buffer, a GPU readback waited for until
    /// `deadline` and copied out.
    fn resolve(self, deadline: Instant) -> Result<Self, String> {
        let pixels = match self.pixels {
            ScreenshotPixels::Ready(pixels) => pixels,
            ScreenshotPixels::Gpu(readback) => readback.resolve(deadline)?,
        };
        Ok(Self {
            pixels: ScreenshotPixels::Ready(pixels),
            ..self
        })
    }

    fn encode_png(self) -> Result<Vec<u8>, String> {
        let ScreenshotPixels::Ready(mut pixels) = self.pixels else {
            return Err("Screenshot pixels are still being read back".to_string());
        };
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|n| n.checked_mul(4));
        if self.width == 0 || self.height == 0 || expected != Some(pixels.len()) {
            return Err("Screenshot render produced an invalid framebuffer".to_string());
        }
        let swap = matches!(
            self.format,
            ScreenshotPixelFormat::Bgra | ScreenshotPixelFormat::Bgrx
        );
        let opaque = matches!(
            self.format,
            ScreenshotPixelFormat::Rgbx | ScreenshotPixelFormat::Bgrx
        );
        if swap || opaque {
            for px in pixels.as_chunks_mut::<4>().0 {
                if swap {
                    px.swap(0, 2);
                }
                if opaque {
                    px[3] = 255;
                }
            }
        }
        encode_png_rgba(&pixels, self.width, self.height)
    }
}

/// Bound raw snapshots and PNG work together, including callers still compressing a reply.
/// Two requests per output allow a readback while its previous response is compressed;
/// four across all outputs bound concurrent frame copies without allocating worker threads.
#[derive(Default)]
struct ScreenshotAdmission {
    counts: Mutex<HashMap<u32, usize>>,
}

impl ScreenshotAdmission {
    fn acquire(&self, display: u32) -> Result<ScreenshotPermit<'_>, String> {
        let mut counts = self.counts.lock().unwrap();
        if counts.values().sum::<usize>() >= MAX_SCREENSHOT_REQUESTS
            || counts.get(&display).copied().unwrap_or(0) >= MAX_SCREENSHOT_REQUESTS_PER_DISPLAY
        {
            return Err("Screenshot busy".to_string());
        }
        *counts.entry(display).or_default() += 1;
        Ok(ScreenshotPermit {
            admission: self,
            display,
            canceled: Arc::new(AtomicBool::new(false)),
        })
    }
}

struct ScreenshotPermit<'a> {
    admission: &'a ScreenshotAdmission,
    display: u32,
    canceled: Arc<AtomicBool>,
}

impl Drop for ScreenshotPermit<'_> {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
        let mut counts = self.admission.counts.lock().unwrap();
        if let Some(count) = counts.get_mut(&self.display) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.display);
            }
        }
    }
}

static SCREENSHOT_ADMISSION: OnceLock<ScreenshotAdmission> = OnceLock::new();

fn scancode_for_keyname(name: &str) -> Option<u32> {
    Some(match name.to_lowercase().as_str() {
        "return" | "enter" => 36,
        "tab" => 23,
        "escape" | "esc" => 9,
        "backspace" => 22,
        "delete" => 119,
        "insert" => 118,
        "home" => 110,
        "end" => 115,
        "pageup" => 112,
        "pagedown" => 117,
        "up" => 111,
        "down" => 116,
        "left" => 113,
        "right" => 114,
        "space" => 65,
        "capslock" => 66,
        "numlock" => 77,
        "scrolllock" => 78,
        "printscreen" | "sysrq" | "print" => 107,
        "pause" | "break" => 127,
        "f1" => 67,
        "f2" => 68,
        "f3" => 69,
        "f4" => 70,
        "f5" => 71,
        "f6" => 72,
        "f7" => 73,
        "f8" => 74,
        "f9" => 75,
        "f10" => 76,
        "f11" => 95,
        "f12" => 96,
        "f13" => 191,
        "f14" => 192,
        "f15" => 193,
        "f16" => 194,
        "f17" => 195,
        "f18" => 196,
        "f19" => 197,
        "f20" => 198,
        "f21" => 199,
        "f22" => 200,
        "f23" => 201,
        "f24" => 202,
        "ctrl" | "lctrl" | "leftctrl" => 37,
        "rctrl" | "rightctrl" => 105,
        "shift" | "lshift" | "leftshift" => 50,
        "rshift" | "rightshift" => 62,
        "alt" | "lalt" | "leftalt" => 64,
        "ralt" | "rightalt" => 108,
        "super" | "meta" | "lsuper" | "leftmeta" | "leftsuper" | "windows" | "leftwindows" => 133,
        "rsuper" | "rightmeta" | "rightsuper" | "rightwindows" => 134,
        "menu" | "compose" => 135,
        "kp_0" | "kp0" => 90,
        "kp_1" | "kp1" => 87,
        "kp_2" | "kp2" => 88,
        "kp_3" | "kp3" => 89,
        "kp_4" | "kp4" => 83,
        "kp_5" | "kp5" => 84,
        "kp_6" | "kp6" => 85,
        "kp_7" | "kp7" => 79,
        "kp_8" | "kp8" => 80,
        "kp_9" | "kp9" => 81,
        "kp_decimal" | "kp_dot" => 91,
        "kp_divide" | "kp_slash" => 106,
        "kp_multiply" | "kp_asterisk" => 63,
        "kp_subtract" | "kp_minus" => 82,
        "kp_add" | "kp_plus" => 86,
        "kp_enter" => 104,
        _ => return None,
    })
}

/// Keysym for one component of an xdotool-style key spec that is not a named key: a single
/// literal character (`a`, `7`, `-`, `#`), or a keysym NAME (`minus`, `bracketleft`,
/// `udiaeresis`, …). Returns 0 when the spec names no keysym.
fn keysym_for_key_spec(name: &str) -> u32 {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return keysym_for_char(c);
    }
    keysym_named(name)
}

fn is_modifier(scancode: u32) -> bool {
    matches!(scancode, 37 | 105 | 50 | 62 | 64 | 108 | 133 | 134)
}

/// Semantic mouse-button vocabulary of the action layer; each backend maps it to its native
/// codes (evdev `BTN_` on Wayland, X core buttons 1/2/3 on X11).
#[derive(Clone, Copy)]
pub enum CuButton {
    Left,
    Right,
    Middle,
}

/// The desktop-side primitives one Computer Use action decomposes into. Keycodes are X/xkb
/// keycodes (evdev + 8) — the numbering both the smithay seat and XTEST consume — and
/// coordinates are framebuffer/root pixels, already clamped by the action layer.
pub trait CuBackend {
    fn name(&self) -> &'static str;
    fn fb_size(&self) -> Result<(i32, i32), String>;
    /// One display's framebuffer size; 0 = the primary. Unknown ids are an error. The
    /// X11 backend serves only the root (display 0); Wayland resolves any live output id.
    fn display_fb_size(&self, display: u32) -> Result<(i32, i32), String> {
        if display == 0 {
            self.fb_size()
        } else {
            Err(format!("Unknown display: {display}"))
        }
    }
    /// What the pointer reaches, as x, y, width, and height: the primary's framebuffer, unless the
    /// backend's coordinates go on over other monitors.
    fn reach(&self) -> Result<(i32, i32, i32, i32), String> {
        let (width, height) = self.fb_size()?;
        Ok((0, 0, width, height))
    }
    fn key(&self, scancode: u32, pressed: bool);
    fn mouse_move(&self, x: f64, y: f64);
    fn button(&self, btn: CuButton, pressed: bool);
    fn scroll(&self, dx: f64, dy: f64);
    /// PNG of one display's framebuffer; 0 = the primary. Unknown ids are an error.
    fn screenshot_png(&self, display: u32) -> Result<Vec<u8>, String>;
    fn cursor_pos(&self) -> Result<(f64, f64), String>;
    /// Run `seq` with every keysym in `keysyms` (which `resolve_keysyms` could not place)
    /// made temporarily typeable, when the backend can arrange that; `seq` receives
    /// keysym -> keycode for the transient bindings (empty when none could be arranged,
    /// in which case those keysyms simply stay untypeable). Wayland's `resolve_keysyms`
    /// already overlay-binds anything the base keymap lacks, so the default runs `seq`
    /// with no bindings; the X11 backend overrides this with a grab-atomic spare-keycode
    /// remap.
    fn with_transient_keysyms(&self, keysyms: &[u32], seq: &mut dyn FnMut(&HashMap<u32, u32>)) {
        let _ = keysyms;
        seq(&HashMap::new());
    }
    /// Resolve keysyms against the backend's ACTIVE keymap: one `(keycode, shift level)`
    /// per input keysym, `(0, 0)` where the keymap cannot produce it. Level bit 0 = Shift,
    /// bit 1 = AltGr — the order xkb two/four-level key types use. Wayland resolves through
    /// the compositor's keymap policy (overlay-binding what the base lacks); X11 through
    /// the server's own `GetKeyboardMapping`.
    fn resolve_keysyms(&self, keysyms: &[u32]) -> Vec<(u32, u32)>;
    /// Keycode synthesized around AltGr-level hits (level bit 1). The default is the
    /// pc105 right-Alt position the compositor's seat keymap binds to `ISO_Level3_Shift`;
    /// the X11 backend overrides it with the level-3 modifier key found in the server's
    /// keymap (0 = none, in which case `resolve_keysyms` reports no AltGr levels).
    fn altgr_keycode(&self) -> u32 {
        KC_ALTGR
    }
}

/// Distinct characters a `type` request binds and types at a time: each run's binds then fit
/// the seat's text spares (`keymap::TEXT_SPARE_KEYCODES`; 9 free on a Japanese layout, 11 on
/// most), on which every client types, where a bind past them lands above 255 and Chromium
/// drops it.
const TYPE_RUN_KEYSYMS: usize = 8;

/// `syms` cut into consecutive runs of at most `max` distinct keysyms.
fn distinct_runs(syms: &[u32], max: usize) -> Vec<&[u32]> {
    let mut runs = Vec::new();
    let (mut start, mut seen) = (0, std::collections::HashSet::new());
    for (i, sym) in syms.iter().enumerate() {
        if !seen.contains(sym) && seen.len() == max {
            runs.push(&syms[start..i]);
            start = i;
            seen.clear();
        }
        seen.insert(*sym);
    }
    if start < syms.len() {
        runs.push(&syms[start..]);
    }
    runs
}

/// Per-request literal-key resolver: batches keysym lookups against the backend's active
/// keymap and caches them for the request's burst of key events (a fresh backend — and thus
/// a fresh cache — is resolved per request, so a runtime layout switch is picked up by
/// the next request).
struct KeyResolver<'a> {
    backend: &'a dyn CuBackend,
    cache: HashMap<u32, (u32, u32)>,
}

impl<'a> KeyResolver<'a> {
    fn new(backend: &'a dyn CuBackend) -> Self {
        Self {
            backend,
            cache: HashMap::new(),
        }
    }

    /// Resolve a batch up front so a `type` action costs one backend round trip.
    fn prefetch(&mut self, keysyms: &[u32]) {
        let missing: Vec<u32> = {
            let mut seen = std::collections::HashSet::new();
            keysyms
                .iter()
                .copied()
                .filter(|&s| s != 0 && !self.cache.contains_key(&s) && seen.insert(s))
                .collect()
        };
        if missing.is_empty() {
            return;
        }
        let out = self.backend.resolve_keysyms(&missing);
        for (sym, hit) in missing.into_iter().zip(out) {
            self.cache.insert(sym, hit);
        }
    }

    /// `(keycode, shift level)` for `keysym`, or `None` when the active keymap cannot
    /// produce it.
    fn resolve(&mut self, keysym: u32) -> Option<(u32, u32)> {
        if keysym == 0 {
            return None;
        }
        self.prefetch(&[keysym]);
        let hit = self.cache.get(&keysym).copied().unwrap_or((0, 0));
        (hit.0 != 0).then_some(hit)
    }
}

/// Shift and default AltGr (pc105 right Alt / ISO_Level3_Shift) keycodes, held to reach a
/// resolved key's shift level: bit 0 = Shift, bit 1 = AltGr.
const KC_SHIFT: u32 = 50;
const KC_ALTGR: u32 = 108;

/// The level modifiers `level` requires beyond whatever is already held (`held_mask` uses
/// the same bit layout), in press order. `altgr` is the backend's AltGr keycode
/// ([`CuBackend::altgr_keycode`]).
fn level_modifiers(level: u32, held_mask: u32, altgr: u32) -> Vec<u32> {
    let mut out = Vec::new();
    if level & 1 != 0 && held_mask & 1 == 0 {
        out.push(KC_SHIFT);
    }
    if level & 2 != 0 && held_mask & 2 == 0 && altgr != 0 {
        out.push(altgr);
    }
    out
}

#[derive(Deserialize)]
struct CuActionRequest {
    action: String,
    coordinate: Option<[f64; 2]>,
    start_coordinate: Option<[f64; 2]>,
    text: Option<String>,
    key: Option<String>,
    scroll_direction: Option<String>,
    scroll_amount: Option<i32>,
    duration: Option<f64>,
    region: Option<[f64; 4]>,
    /// Display id for `screenshot` / `zoom` / `wait_for_change` (default 0, the primary;
    /// [`record_start`] uses its own `display` field with the same meaning). Unknown ids get an
    /// error reply.
    display: Option<u32>,
    /// Screen change counter from an earlier reply: skips encoding in `screenshot` when the
    /// screen has not changed since, and turns `wait` into a change-driven wait that returns at
    /// once if the screen already moved past `since`.
    since: Option<u64>,
    /// Opt-in flag on `wait` to wait until the screen changes and settles rather than sleeping
    /// unconditionally for `duration`.
    until_change: Option<bool>,
    /// Quiet period (milliseconds, 50..=5000, default 200) after the last significant change
    /// before a change-driven wait considers the screen settled.
    quiet_ms: Option<u64>,
}

fn ok_json(display: u32) -> String {
    let counter = crate::screen_change::global().counter(display);
    format!("{{\"result\":\"ok\",\"change_counter\":{counter}}}")
}

/// Formats a [`crate::screen_change::WaitResult`] as the JSON reply for a change-driven wait.
fn wait_result_json(res: crate::screen_change::WaitResult) -> String {
    let mut obj = serde_json::json!({
        "result": "ok",
        "status": res.outcome.as_str(),
        "change_counter": res.counter,
        "changes": res.changes,
        "elapsed_ms": u64::try_from(res.elapsed.as_millis()).unwrap_or(u64::MAX),
    });
    if let Some(rect) = res.region {
        let x1 = i64::from(rect.x) + i64::from(rect.width);
        let y1 = i64::from(rect.y) + i64::from(rect.height);
        obj["region"] = serde_json::json!([rect.x, rect.y, x1, y1]);
    }
    obj.to_string()
}

/// Clamps a Computer Use wait duration (seconds) to `[0.0, 100.0]`, replacing non-finite values
/// with `default`.
fn clamp_wait_seconds(duration: Option<f64>, default: f64) -> f64 {
    duration
        .filter(|d| d.is_finite())
        .unwrap_or(default)
        .clamp(0.0, 100.0)
}

/// Clamps the quiet settle window (milliseconds) to `[50, 5000]`, defaulting to
/// [`crate::screen_change::DEFAULT_QUIET_MS`].
fn clamp_quiet_duration(quiet_ms: Option<u64>) -> Duration {
    Duration::from_millis(
        quiet_ms
            .unwrap_or(crate::screen_change::DEFAULT_QUIET_MS)
            .clamp(50, 5000),
    )
}

/// The reply a request that could not run is answered with.
fn error_json(error: &str) -> String {
    serde_json::json!({ "error": error }).to_string()
}

fn handle_action(req: CuActionRequest, backend: &dyn CuBackend) -> String {
    let result = handle_action_inner(req, backend);
    match result {
        Ok(response) => response,
        Err(e) => error_json(&e),
    }
}

/// Turn one parsed Computer Use request into a real action on the captured desktop — the
/// bridge that lets an external AI agent see and drive the session.
///
/// Every action ultimately becomes a backend input primitive or a framebuffer read, so this is
/// where the API's vocabulary meets the running desktop. Coordinates are clamped to what the
/// pointer reaches so a mistaken agent click cannot address off-screen pixels; keyboard and pointer
/// actions translate into input events; and actions that must look at the screen (`screenshot`,
/// `zoom`) request a fresh capture first, so the agent reasons about the current frame rather than
/// a stale one. Returns the JSON response, or an error string explaining why the action could not
/// run.
fn handle_action_inner(req: CuActionRequest, b: &dyn CuBackend) -> Result<String, String> {
    let sleep_ms = |ms: u64| thread::sleep(Duration::from_millis(ms));

    let (left, top, width, height) = b.reach()?;

    let handle_coord = |coord: [f64; 2]| -> (f64, f64) {
        (
            clamp(coord[0], f64::from(left), f64::from(left + width - 1)),
            clamp(coord[1], f64::from(top), f64::from(top + height - 1)),
        )
    };

    let handle_modifier = |mod_name: &str| -> Option<u32> {
        let sc = scancode_for_keyname(mod_name)?;
        if is_modifier(sc) { Some(sc) } else { None }
    };

    match req.action.as_str() {
        "screenshot" => {
            let display = req.display.unwrap_or(0);
            if let Some(since) = req.since {
                let current = crate::screen_change::global().counter(display);
                if current == since {
                    return Ok(format!(
                        "{{\"unchanged\":true,\"change_counter\":{current}}}"
                    ));
                }
            }
            let counter = crate::screen_change::global().counter(display);
            let png = b.screenshot_png(display)?;
            let b64 = BASE64.encode(&png);
            Ok(format!(
                "{{\"data\":\"{}\",\"change_counter\":{counter}}}",
                b64
            ))
        }

        "mouse_move" => {
            let coord = req.coordinate.ok_or("Missing coordinate")?;
            let (fx, fy) = handle_coord(coord);
            b.mouse_move(fx, fy);
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "left_click" | "right_click" | "middle_click" => {
            let btn = match req.action.as_str() {
                "left_click" => CuButton::Left,
                "right_click" => CuButton::Right,
                _ => CuButton::Middle,
            };
            if let Some(coord) = req.coordinate {
                let (fx, fy) = handle_coord(coord);
                b.mouse_move(fx, fy);
                sleep_ms(30);
            }
            if let Some(ref mod_name) = req.text
                && let Some(sc) = handle_modifier(mod_name)
            {
                b.key(sc, true);
                sleep_ms(20);
            }
            b.button(btn, true);
            sleep_ms(20);
            b.button(btn, false);
            if let Some(ref mod_name) = req.text
                && let Some(sc) = handle_modifier(mod_name)
            {
                sleep_ms(10);
                b.key(sc, false);
            }
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "double_click" | "triple_click" => {
            let n = if req.action == "double_click" { 2 } else { 3 };
            if let Some(coord) = req.coordinate {
                let (fx, fy) = handle_coord(coord);
                b.mouse_move(fx, fy);
                sleep_ms(30);
            }
            if let Some(ref mod_name) = req.text
                && let Some(sc) = handle_modifier(mod_name)
            {
                b.key(sc, true);
                sleep_ms(20);
            }
            for _ in 0..n {
                b.button(CuButton::Left, true);
                sleep_ms(10);
                b.button(CuButton::Left, false);
                sleep_ms(10);
            }
            if let Some(ref mod_name) = req.text
                && let Some(sc) = handle_modifier(mod_name)
            {
                sleep_ms(10);
                b.key(sc, false);
            }
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "left_click_drag" => {
            let start = req.start_coordinate.ok_or("Missing start_coordinate")?;
            let end = req.coordinate.ok_or("Missing coordinate")?;
            let (sx, sy) = handle_coord(start);
            let (ex, ey) = handle_coord(end);
            b.mouse_move(sx, sy);
            sleep_ms(30);
            b.button(CuButton::Left, true);
            sleep_ms(30);
            b.mouse_move(ex, ey);
            sleep_ms(30);
            b.button(CuButton::Left, false);
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "left_mouse_down" => {
            b.button(CuButton::Left, true);
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "left_mouse_up" => {
            b.button(CuButton::Left, false);
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "type" => {
            let text = req.text.as_deref().ok_or("Missing text")?;
            if type_in_app(b, text) {
                return Ok(ok_json(req.display.unwrap_or(0)));
            }
            let all: Vec<u32> = text.chars().map(keysym_for_char).collect();
            for syms in distinct_runs(&all, TYPE_RUN_KEYSYMS) {
                let mut resolver = KeyResolver::new(b);
                resolver.prefetch(syms);
                // Base+AltGr resolution stays the preferred path; only what the active keymap
                // cannot reach at all goes through the backend's transient-bind fallback.
                let mut unresolved: Vec<u32> = Vec::new();
                for &sym in syms {
                    if sym != 0 && resolver.resolve(sym).is_none() && !unresolved.contains(&sym) {
                        unresolved.push(sym);
                    }
                }
                b.with_transient_keysyms(&unresolved, &mut |bound| {
                    for (i, &sym) in syms.iter().enumerate() {
                        if i > 0 && i % 50 == 0 {
                            sleep_ms(20);
                        }
                        if let Some((sc, level)) = resolver.resolve(sym) {
                            let level_mods = level_modifiers(level, 0, b.altgr_keycode());
                            for &m in &level_mods {
                                b.key(m, true);
                                sleep_ms(5);
                            }
                            b.key(sc, true);
                            sleep_ms(10);
                            b.key(sc, false);
                            for &m in level_mods.iter().rev() {
                                b.key(m, false);
                            }
                            sleep_ms(8);
                        } else if let Some(&kc) = bound.get(&sym) {
                            // Transient binds sit at the plain level: no modifiers needed.
                            b.key(kc, true);
                            sleep_ms(10);
                            b.key(kc, false);
                            sleep_ms(8);
                        }
                    }
                });
            }
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "key" => {
            let text = req.text.as_deref().ok_or("Missing text")?;
            let mut resolver = KeyResolver::new(b);
            let mut mods: Vec<u32> = Vec::new();
            let mut main_key: Option<(u32, u32)> = None;
            // Keysym of the last main-key spec the active keymap could not place (cleared
            // when a later part resolves): typed via the transient-bind fallback.
            let mut unresolved_sym: Option<u32> = None;
            for part in text.split('+') {
                let trimmed = part.trim();
                if let Some(sc) = scancode_for_keyname(trimmed) {
                    if is_modifier(sc) {
                        mods.push(sc);
                    } else {
                        main_key = Some((sc, 0));
                        unresolved_sym = None;
                    }
                } else {
                    let sym = keysym_for_key_spec(trimmed);
                    if let Some(hit) = resolver.resolve(sym) {
                        main_key = Some(hit);
                        unresolved_sym = None;
                    } else if sym != 0 {
                        main_key = None;
                        unresolved_sym = Some(sym);
                    }
                }
            }
            let unresolved: Vec<u32> = unresolved_sym.into_iter().collect();
            b.with_transient_keysyms(&unresolved, &mut |bound| {
                let main_key = main_key.or_else(|| {
                    // Transient binds sit at the plain level: no modifiers needed.
                    unresolved_sym
                        .and_then(|s| bound.get(&s))
                        .map(|&kc| (kc, 0))
                });
                for &sc in &mods {
                    b.key(sc, true);
                    sleep_ms(10);
                }
                if let Some((sc, level)) = main_key {
                    // Modifiers reaching the key's shift level are added unless the spec
                    // already asked for them (Shift as 50/62, AltGr as 108 or the backend's
                    // resolved level-3 keycode).
                    let altgr = b.altgr_keycode();
                    let held = mods.iter().fold(0u32, |m, &sc| match sc {
                        50 | 62 => m | 1,
                        sc if sc == KC_ALTGR || sc == altgr => m | 2,
                        _ => m,
                    });
                    let level_mods = level_modifiers(level, held, altgr);
                    for &m in &level_mods {
                        b.key(m, true);
                        sleep_ms(10);
                    }
                    b.key(sc, true);
                    sleep_ms(30);
                    b.key(sc, false);
                    for &m in level_mods.iter().rev() {
                        sleep_ms(10);
                        b.key(m, false);
                    }
                } else if let Some(&last_mod) = mods.last() {
                    b.key(last_mod, true);
                    sleep_ms(30);
                    b.key(last_mod, false);
                }
                for &sc in mods.iter().rev() {
                    sleep_ms(10);
                    b.key(sc, false);
                }
            });
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "hold_key" => {
            let text = req.text.as_deref().ok_or("Missing text")?;
            let duration = req.duration.ok_or("Missing duration")?;
            let duration = duration.min(100.0);
            let trimmed = text.trim();
            let mut resolver = KeyResolver::new(b);
            let hit = match scancode_for_keyname(trimmed) {
                Some(sc) => Some((sc, 0)),
                None => resolver.resolve(keysym_for_key_spec(trimmed)),
            };
            if let Some((sc, level)) = hit {
                let level_mods = level_modifiers(level, 0, b.altgr_keycode());
                for &m in &level_mods {
                    b.key(m, true);
                    sleep_ms(10);
                }
                b.key(sc, true);
                sleep_ms((duration * 1000.0) as u64);
                b.key(sc, false);
                for &m in level_mods.iter().rev() {
                    sleep_ms(10);
                    b.key(m, false);
                }
            }
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "scroll" => {
            let dir = req
                .scroll_direction
                .as_deref()
                .ok_or("Missing scroll_direction")?;
            let amount = f64::from(req.scroll_amount.unwrap_or(1).max(0));
            if let Some(coord) = req.coordinate {
                let (fx, fy) = handle_coord(coord);
                b.mouse_move(fx, fy);
                sleep_ms(30);
            }
            if let Some(ref mod_name) = req.text
                && let Some(sc) = handle_modifier(mod_name)
            {
                b.key(sc, true);
                sleep_ms(20);
            }
            let (dx, dy) = match dir {
                "up" => (0.0, -amount),
                "down" => (0.0, amount),
                "left" => (-amount, 0.0),
                "right" => (amount, 0.0),
                _ => return Err(format!("Invalid scroll_direction: {}", dir)),
            };
            b.scroll(dx, dy);
            sleep_ms(30);
            if let Some(ref mod_name) = req.text
                && let Some(sc) = handle_modifier(mod_name)
            {
                sleep_ms(10);
                b.key(sc, false);
            }
            Ok(ok_json(req.display.unwrap_or(0)))
        }

        "cursor_position" => {
            let (x, y) = b.cursor_pos()?;
            let counter = crate::screen_change::global().counter(0);
            Ok(format!(
                "{{\"text\":\"X={},Y={}\",\"change_counter\":{counter}}}",
                x.round() as i32,
                y.round() as i32
            ))
        }

        "wait" => {
            let duration = clamp_wait_seconds(req.duration, 1.0);
            if req.until_change.unwrap_or(false) || req.since.is_some() {
                let display = req.display.unwrap_or(0);
                let quiet = clamp_quiet_duration(req.quiet_ms);
                let res = crate::screen_change::global().wait(
                    display,
                    req.since,
                    Duration::from_secs_f64(duration),
                    quiet,
                );
                Ok(wait_result_json(res))
            } else {
                sleep_ms((duration * 1000.0) as u64);
                Ok(ok_json(req.display.unwrap_or(0)))
            }
        }

        "wait_for_change" => {
            let duration = clamp_wait_seconds(req.duration, 10.0);
            let display = req.display.unwrap_or(0);
            let quiet = clamp_quiet_duration(req.quiet_ms);
            let res = crate::screen_change::global().wait(
                display,
                req.since,
                Duration::from_secs_f64(duration),
                quiet,
            );
            Ok(wait_result_json(res))
        }

        "zoom" => {
            let region = req.region.ok_or("Missing region")?;
            let display = req.display.unwrap_or(0);
            // The region clamps against the TARGET display's own framebuffer, which need
            // not match the primary's.
            let (dw, dh) = b.display_fb_size(display)?;
            let (x0, y0, x1, y1) = (region[0], region[1], region[2], region[3]);
            let left = clamp(x0.round() as u32, 0, dw as u32 - 1);
            let top = clamp(y0.round() as u32, 0, dh as u32 - 1);
            let right = clamp(x1.round() as u32, left + 1, dw as u32);
            let bottom = clamp(y1.round() as u32, top + 1, dh as u32);
            let crop_w = right - left;
            let crop_h = bottom - top;
            let counter = crate::screen_change::global().counter(display);
            let png = b.screenshot_png(display)?;
            if crop_w > 0
                && crop_h > 0
                && let Ok(img) = image::load_from_memory(&png)
            {
                let cropped = img.crop_imm(left, top, crop_w, crop_h);
                let mut out = Vec::new();
                cropped
                    .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
                    .map_err(|e| format!("Crop/encode error: {}", e))?;
                let b64 = BASE64.encode(&out);
                return Ok(format!(
                    "{{\"data\":\"{}\",\"change_counter\":{counter}}}",
                    b64
                ));
            }
            let b64 = BASE64.encode(&png);
            Ok(format!(
                "{{\"data\":\"{}\",\"change_counter\":{counter}}}",
                b64
            ))
        }

        _ => Err(format!("Unknown action: {}", req.action)),
    }
}

/// Body of a [`record_start`] request. All fields are optional; unset ones fall back to the
/// `PIXELFLUX_RECORD_*` environment variables and built-in defaults.
#[derive(Deserialize, Default)]
struct RecordStartRequest {
    /// Output file name inside `PIXELFLUX_RECORD_DIR`, an MP4's ([`mp4_name`]) (default:
    /// `$PIXELFLUX_RECORD`, else `pixelflux-record-<unix_ts>.mp4` in that directory or
    /// [`crate::runtime_dir::path`]).
    path: Option<String>,
    /// Wayland output id to record (default 0; ignored on X11).
    display: Option<u32>,
    /// Capture fps cap for a recorder-owned capture.
    fps: Option<f64>,
    /// Bitrate override in kbps for a recorder-owned capture.
    bitrate_kbps: Option<i32>,
    /// Accepted in a body and never read: the audio track's socket comes from
    /// `PIXELFLUX_RECORD_AUDIO` alone, since a request naming one would have the recorder
    /// connect to any Unix socket this user reaches and mux what it serves.
    audio_socket: Option<serde::de::IgnoredAny>,
}

/// The path of a recording the caller names `name`: a plain file name inside `dir`, so a request
/// can neither leave the operator's directory nor name a file anywhere when none was given.
fn named_record_path(dir: Option<&str>, name: &str) -> Result<String, String> {
    let dir = dir.ok_or("a recording named by the caller needs PIXELFLUX_RECORD_DIR")?;
    let mut parts = std::path::Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(std::path::Component::Normal(file)), None) => Ok(std::path::Path::new(dir)
            .join(file)
            .to_string_lossy()
            .into_owned()),
        _ => Err(format!("'{name}' is not a file name")),
    }
}

/// Whether `name` is an MP4's: a name ending in `.mp4`, in any case of the letters.
pub fn mp4_name(name: &str) -> bool {
    std::path::Path::new(name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
}

/// Start a recording: `body` is the request's JSON
/// ([`RecordStartRequest`]; empty takes every default), the reply the recorder's status or
/// the error that kept it from starting. A name that is not an MP4's ([`mp4_name`]) is an
/// [`InvalidRequest`], refused before anything is made.
pub fn record_start(body: &str) -> Result<String, InvalidRequest> {
    let record_dir = std::env::var("PIXELFLUX_RECORD_DIR")
        .ok()
        .filter(|d| !d.is_empty());
    record_start_in(body, record_dir.as_deref())
}

/// [`record_start`] with `record_dir` as `PIXELFLUX_RECORD_DIR`.
fn record_start_in(body: &str, record_dir: Option<&str>) -> Result<String, InvalidRequest> {
    let req: RecordStartRequest = if body.trim().is_empty() {
        RecordStartRequest::default()
    } else {
        match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => return Ok(error_json(&format!("Invalid JSON: {e}"))),
        }
    };
    if req.path.as_deref().is_some_and(|name| !mp4_name(name)) {
        return Err(InvalidRequest(error_json(
            "a recording's name must end in .mp4",
        )));
    }
    let path = match req.path.as_deref() {
        Some(name) => match named_record_path(record_dir, name) {
            Ok(path) => path,
            Err(e) => return Ok(error_json(&e)),
        },
        None => match std::env::var("PIXELFLUX_RECORD")
            .ok()
            .filter(|p| !p.is_empty())
        {
            Some(path) => path,
            None => {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let dir = match record_dir {
                    Some(dir) => dir.to_string(),
                    None => {
                        let dir = crate::runtime_dir::path();
                        if let Err(e) = crate::runtime_dir::prepare(std::path::Path::new(&dir)) {
                            return Ok(error_json(&e.to_string()));
                        }
                        dir
                    }
                };
                format!("{dir}/pixelflux-record-{ts}.mp4")
            }
        },
    };
    Ok(match crate::recorder::start(record_options(&req, path)) {
        Ok(s) => crate::recorder::status_to_json(&s).to_string(),
        Err(e) => error_json(&e),
    })
}

/// The recorder's options for `req` at `path`: the `PIXELFLUX_RECORD_*` environment's, with
/// what the request sets. An `audio_socket` it carries is left out, with a debug line.
fn record_options(req: &RecordStartRequest, path: String) -> crate::recorder::RecordOptions {
    let mut opts = crate::recorder::RecordOptions::from_env(path);
    if let Some(d) = req.display {
        opts.display_id = d;
    }
    if let Some(f) = req.fps {
        opts.fps = f;
    }
    if let Some(b) = req.bitrate_kbps {
        opts.bitrate_kbps = b;
    }
    if req.audio_socket.is_some() {
        crate::log::debug!(
            "[recorder] record_start ignores the request's audio_socket: the audio comes from PIXELFLUX_RECORD_AUDIO"
        );
    }
    opts
}

/// Stop the recording: its final status with `stopped` set, or the
/// error where none runs.
pub fn record_stop() -> String {
    match crate::recorder::stop() {
        Ok(s) => {
            let mut v = crate::recorder::status_to_json(&s);
            v["stopped"] = serde_json::Value::Bool(true);
            v.to_string()
        }
        Err(e) => error_json(&e),
    }
}

/// The status of the recording under way or of the last one finished;
/// `{"active":false}` before any.
pub fn record_status() -> String {
    match crate::recorder::status() {
        Some(s) => crate::recorder::status_to_json(&s).to_string(),
        None => serde_json::json!({ "active": false }).to_string(),
    }
}

/// Ensures the active backend's screen-change feed is armed (Wayland feeds the tracker
/// directly from its compositor; X11 subscribes via `DAMAGE` on a background connection) and
/// returns the current screen change counter for `display`.
pub fn screen_change_counter(display: u32) -> u64 {
    watch_changes();
    crate::screen_change::global().counter(display)
}

/// Ensures the active backend's screen-change feed is armed and waits until `display` changes
/// and holds still for `quiet`, bounded by `timeout`.
pub fn wait_for_screen_change(
    display: u32,
    since: Option<u64>,
    timeout: Duration,
    quiet: Duration,
) -> crate::screen_change::WaitResult {
    watch_changes();
    crate::screen_change::global().wait(display, since, timeout, quiet)
}

/// As [`wait_for_screen_change`], for as long as it is `wanted`.
pub fn wait_for_screen_change_while(
    display: u32,
    since: Option<u64>,
    timeout: Duration,
    quiet: Duration,
    wanted: &dyn Fn() -> bool,
) -> crate::screen_change::WaitResult {
    watch_changes();
    crate::screen_change::global().wait_while(display, since, timeout, quiet, Some(wanted))
}

/// A request a transport answers as a bad request, with the JSON reply saying why: a body that
/// is no Computer Use action, or a recording [`record_start`] is asked to name other than an
/// MP4.
#[derive(Debug)]
pub struct InvalidRequest(pub String);

/// The backend the last action ran on, logged when it changes.
static LAST_BACKEND: Mutex<&'static str> = Mutex::new("");

/// Run one Computer Use action: `body` is the JSON naming it, the reply
/// the JSON it is answered with, an action that failed included. The backend and the
/// framebuffer dimensions are resolved on every call, since the compositor can start, the
/// stream can resize, or the X server can restart underneath the agent. It checks no token, so
/// what calls it answers for who may.
pub fn action(body: &str) -> Result<String, InvalidRequest> {
    let parsed: CuActionRequest = serde_json::from_str(body)
        .map_err(|e| InvalidRequest(error_json(&format!("Invalid JSON: {e}"))))?;
    Ok(match resolve_backend() {
        Ok(backend) => {
            let name = backend.name();
            if std::mem::replace(&mut *LAST_BACKEND.lock().unwrap(), name) != name {
                println!("[ComputerUse] Using {name} backend");
            }
            handle_action(parsed, backend.as_ref())
        }
        Err(e) => error_json(&e),
    })
}

/// [`action`] for a caller inside the process, which reads why a body was refused from the
/// reply as it reads any other error.
pub fn act(body: &str) -> String {
    action(body).unwrap_or_else(|invalid| invalid.0)
}

#[cfg(test)]
mod api_tests {
    use super::{
        InvalidRequest, RecordStartRequest, act, action, mp4_name, record_options, record_start,
        record_start_in, record_status,
    };

    /// A body that is no action is told apart from an action that failed, and its reply is
    /// JSON whatever the parser quotes in it.
    #[test]
    fn a_body_that_is_no_action_is_an_invalid_request() {
        for body in ["", "{", "[]", r#"{"action":7}"#, r#"{"coordinate":[1,2]}"#] {
            let InvalidRequest(reply) = action(body).expect_err(body);
            let reply: serde_json::Value = serde_json::from_str(&reply).expect(body);
            let error = reply["error"].as_str().expect(body);
            assert!(error.starts_with("Invalid JSON: "), "{error}");
            assert_eq!(act(body), reply.to_string());
        }
    }

    /// The recorder's endpoints answer without a recording: none is active, and a start that
    /// is not JSON is an error in the reply.
    #[test]
    fn the_recorder_answers_with_no_recording() {
        assert_eq!(record_status(), r#"{"active":false}"#);
        let reply: serde_json::Value = serde_json::from_str(&record_start("{").unwrap()).unwrap();
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("Invalid JSON: ")),
            "{reply}"
        );
    }

    /// A recording a request names is an MP4's, `.mp4` in any case of the letters: another name
    /// is a bad request, answered before its directory is looked at or anything is made, while
    /// an MP4's name the directory refuses is an error in a 200.
    #[test]
    fn a_recording_named_in_a_request_is_an_mp4() {
        assert!(mp4_name("take.mp4") && mp4_name("TAKE.MP4") && mp4_name("take.Mp4"));
        let dir = tempfile::tempdir().unwrap();
        let record_dir = dir.path().to_str();
        for name in ["take", "take.txt", "take.mp4.txt", ".mp4", "../take.txt"] {
            let body = serde_json::json!({ "path": name }).to_string();
            for record_dir in [record_dir, None] {
                let InvalidRequest(reply) = record_start_in(&body, record_dir).expect_err(name);
                assert_eq!(
                    reply, r#"{"error":"a recording's name must end in .mp4"}"#,
                    "{name}"
                );
            }
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let reply = record_start_in(r#"{"path":"take.mp4"}"#, None).unwrap();
        assert!(reply.contains("needs PIXELFLUX_RECORD_DIR"), "{reply}");
        let reply = record_start_in(r#"{"path":"../take.mp4"}"#, record_dir).unwrap();
        assert!(reply.contains("is not a file name"), "{reply}");
    }

    /// A request's `audio_socket`, of any shape, is taken and left out: the recording's audio
    /// comes from `PIXELFLUX_RECORD_AUDIO` alone.
    #[test]
    fn a_request_names_no_audio_socket() {
        let from_env = crate::recorder::RecordOptions::from_env("take.mp4".into()).audio_socket;
        for body in [
            r#"{"audio_socket":"/run/user/1000/pulse/native"}"#,
            r#"{"audio_socket":7,"fps":10}"#,
            r#"{"audio_socket":{"path":"/tmp/x.sock"}}"#,
            r#"{"audio_socket":null}"#,
        ] {
            let req: RecordStartRequest = serde_json::from_str(body).expect(body);
            let opts = record_options(&req, "take.mp4".into());
            assert_eq!(opts.audio_socket, from_env, "{body}");
        }
    }
}

#[cfg(test)]
mod run_tests {
    use super::distinct_runs;

    /// A text is cut where a run would name one distinct character too many, and a
    /// character repeated in a run does not count again.
    #[test]
    fn a_text_is_typed_in_runs_of_few_distinct_characters() {
        let syms = [1, 2, 1, 3, 4, 4, 5, 1, 6];
        assert_eq!(
            distinct_runs(&syms, 3),
            vec![&[1, 2, 1, 3][..], &[4, 4, 5, 1][..], &[6][..]]
        );
        assert_eq!(distinct_runs(&syms, 9), vec![&syms[..]]);
        assert!(distinct_runs(&[], 3).is_empty());
    }
}

#[cfg(test)]
mod record_path_tests {
    use super::named_record_path;

    #[test]
    fn a_named_recording_stays_in_the_operators_directory() {
        assert_eq!(
            named_record_path(Some("/rec"), "take.mp4").unwrap(),
            std::path::Path::new("/rec")
                .join("take.mp4")
                .to_string_lossy()
        );
        for name in ["/etc/passwd", "../x.mp4", "a/b.mp4", "..", ".", ""] {
            assert!(named_record_path(Some("/rec"), name).is_err(), "{name:?}");
        }
        assert!(
            named_record_path(None, "take.mp4").is_err(),
            "no directory, no named file"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ReadbackSlot, ScreenshotAdmission, ScreenshotBuffers, ScreenshotFrame,
        ScreenshotPixelFormat, encode_png_rgba,
    };
    use std::io::Cursor;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    #[test]
    fn screenshot_png_preserves_channels_alpha_and_encoding() {
        let mut rgba: Vec<u8> = (0..4 * 17 * 11).map(|n| (n * 37) as u8).collect();
        rgba[3] = 0;
        rgba[7] = 128;
        rgba[11] = 255;
        let mut previous_png = Vec::new();
        image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(17, 11, rgba.clone())
            .unwrap()
            .write_to(&mut Cursor::new(&mut previous_png), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(encode_png_rgba(&rgba, 17, 11).unwrap(), previous_png);
        for format in [ScreenshotPixelFormat::Rgba, ScreenshotPixelFormat::Bgra] {
            let mut pixels = rgba.clone();
            if matches!(format, ScreenshotPixelFormat::Bgra) {
                for px in pixels.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
            }
            let png = ScreenshotFrame {
                pixels: pixels.into(),
                width: 17,
                height: 11,
                format,
            }
            .encode_png()
            .unwrap();
            assert_eq!(png, previous_png);
            let decoded = image::load_from_memory(&png).unwrap().into_rgba8();
            assert_eq!(decoded.dimensions(), (17, 11));
            assert_eq!(decoded.into_raw(), rgba);
        }
    }

    #[test]
    fn screenshot_rejects_incomplete_oversized_and_overflowing_frames() {
        for (width, height, len) in [
            (0, 1, 0),
            (1, 0, 0),
            (2, 2, 15),
            (2, 2, 17),
            (u32::MAX, u32::MAX, 0),
        ] {
            assert!(
                ScreenshotFrame {
                    pixels: vec![0; len].into(),
                    width,
                    height,
                    format: ScreenshotPixelFormat::Rgba,
                }
                .encode_png()
                .is_err()
            );
        }
    }

    #[test]
    fn screenshot_opaque_formats_ignore_unused_alpha_bytes() {
        for format in [ScreenshotPixelFormat::Rgbx, ScreenshotPixelFormat::Bgrx] {
            let mut pixels = vec![11, 22, 33, 0, 44, 55, 66, 128, 77, 88, 99, 255];
            if format == ScreenshotPixelFormat::Bgrx {
                for px in pixels.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
            }
            let png = ScreenshotFrame {
                pixels: pixels.into(),
                width: 3,
                height: 1,
                format,
            }
            .encode_png()
            .unwrap();
            let decoded = image::load_from_memory(&png).unwrap().into_rgba8();
            assert_eq!(
                decoded.into_raw(),
                [11, 22, 33, 255, 44, 55, 66, 255, 77, 88, 99, 255]
            );
        }
    }

    #[test]
    fn screenshot_readback_slot_copies_while_mapped_and_refuses_after() {
        let mapping: Vec<u8> = (0..16).collect();
        // SAFETY: `mapping` outlives every copy below.
        let slot = Arc::new(unsafe { ReadbackSlot::new(7, mapping.as_ptr(), mapping.len()) });
        assert!(!slot.in_use());
        let held = Arc::clone(&slot);
        assert!(slot.in_use());
        assert_eq!(&*held.copy_out(8).unwrap(), &mapping[..8]);
        assert!(held.copy_out(17).is_err());
        slot.unmap();
        assert_eq!(
            held.copy_out(8).err().unwrap(),
            "Screenshot compositor stopped"
        );
        drop(held);
        assert!(!slot.in_use());
    }

    #[test]
    fn screenshot_buffers_are_kept_for_the_next_screenshot_and_bounded() {
        static BUFFERS: ScreenshotBuffers = ScreenshotBuffers::new();
        let first = BUFFERS.take(64);
        assert_eq!(first.len(), 64);
        let address = first.as_ptr();
        drop(first);
        // The kept buffer comes back, cut to a smaller frame or grown for a larger one.
        let again = BUFFERS.take(16);
        assert_eq!((again.len(), again.as_ptr()), (16, address));
        drop(again);
        let grown = BUFFERS.take(4096);
        assert_eq!(grown.len(), 4096);
        let held: Vec<_> = (0..4).map(|_| BUFFERS.take(8)).collect();
        drop((grown, held));
        assert_eq!(BUFFERS.kept.lock().unwrap().len(), 2);
    }

    #[test]
    fn screenshot_capacity_spans_readback_and_encoding_until_release() {
        let admission = ScreenshotAdmission::default();
        let first = admission.acquire(0).unwrap();
        let canceled = Arc::clone(&first.canceled);
        let second = admission.acquire(0).unwrap();
        assert!(admission.acquire(0).is_err());
        let third = admission.acquire(1).unwrap();
        let fourth = admission.acquire(2).unwrap();
        assert!(admission.acquire(3).is_err());
        assert!(!canceled.load(Ordering::Acquire));
        drop(first);
        assert!(canceled.load(Ordering::Acquire));
        let replacement = admission.acquire(3).unwrap();
        assert!(admission.acquire(0).is_err());
        drop((second, third, fourth, replacement));
        assert!(admission.counts.lock().unwrap().is_empty());
        assert!(admission.acquire(0).is_ok());
    }

    /// A primary monitor of 1280x720 between one of 1920x1080 and one of 1400x900.
    #[derive(Default)]
    struct StubBackend {
        screenshots: std::sync::atomic::AtomicUsize,
        pointer: std::sync::Mutex<(f64, f64)>,
    }

    impl super::CuBackend for StubBackend {
        fn name(&self) -> &'static str {
            "stub"
        }
        fn fb_size(&self) -> Result<(i32, i32), String> {
            Ok((1280, 720))
        }
        fn reach(&self) -> Result<(i32, i32, i32, i32), String> {
            Ok((-1920, 0, 4600, 1080))
        }
        fn key(&self, _scancode: u32, _pressed: bool) {}
        fn mouse_move(&self, x: f64, y: f64) {
            *self.pointer.lock().unwrap() = (x, y);
        }
        fn button(&self, _btn: super::CuButton, _pressed: bool) {}
        fn scroll(&self, _dx: f64, _dy: f64) {}
        fn screenshot_png(&self, _display: u32) -> Result<Vec<u8>, String> {
            self.screenshots.fetch_add(1, Ordering::Relaxed);
            Ok(vec![0x89, b'P', b'N', b'G'])
        }
        fn cursor_pos(&self) -> Result<(f64, f64), String> {
            Ok((10.0, 20.0))
        }
        fn resolve_keysyms(&self, keysyms: &[u32]) -> Vec<(u32, u32)> {
            vec![(0, 0); keysyms.len()]
        }
    }

    /// What each action holds down as it ends: the keys and buttons pressed and not let go.
    #[derive(Default)]
    struct Pressed(std::sync::Mutex<(usize, std::collections::BTreeSet<String>)>);

    impl Pressed {
        fn turn(&self, what: String, pressed: bool) {
            let (presses, held) = &mut *self.0.lock().unwrap();
            if pressed {
                *presses += 1;
                held.insert(what);
            } else {
                held.remove(&what);
            }
        }
    }

    impl super::CuBackend for Pressed {
        fn name(&self) -> &'static str {
            "pressed"
        }
        fn fb_size(&self) -> Result<(i32, i32), String> {
            Ok((1280, 720))
        }
        fn key(&self, scancode: u32, pressed: bool) {
            self.turn(format!("key {scancode}"), pressed);
        }
        fn mouse_move(&self, _x: f64, _y: f64) {}
        fn button(&self, btn: super::CuButton, pressed: bool) {
            self.turn(format!("button {}", btn as u32), pressed);
        }
        fn scroll(&self, _dx: f64, _dy: f64) {}
        fn screenshot_png(&self, _display: u32) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
        fn cursor_pos(&self) -> Result<(f64, f64), String> {
            Ok((0.0, 0.0))
        }
        fn resolve_keysyms(&self, keysyms: &[u32]) -> Vec<(u32, u32)> {
            // Every other one behind Shift and AltGr.
            keysyms.iter().map(|k| (k % 200 + 9, k % 4)).collect()
        }
    }

    /// An action that presses anything lets go of it before it ends, but for the one whose
    /// purpose is to hold a button. Whoever ends a run of them between two leaves nothing held.
    #[test]
    fn an_action_lets_go_of_what_it_presses() {
        for action in [
            serde_json::json!({"action": "left_click", "coordinate": [5, 5], "text": "ctrl"}),
            serde_json::json!({"action": "right_click", "coordinate": [5, 5]}),
            serde_json::json!({"action": "middle_click"}),
            serde_json::json!({"action": "double_click", "coordinate": [5, 5]}),
            serde_json::json!({"action": "triple_click", "text": "shift"}),
            serde_json::json!({"action": "left_click_drag", "start_coordinate": [1, 1], "coordinate": [9, 9]}),
            serde_json::json!({"action": "type", "text": "Aa1!\u{e9}\n"}),
            serde_json::json!({"action": "key", "text": "ctrl+shift+t"}),
            serde_json::json!({"action": "key", "text": "super"}),
            serde_json::json!({"action": "hold_key", "text": "a", "duration": 0.01}),
            serde_json::json!({"action": "scroll", "scroll_direction": "down", "text": "ctrl"}),
        ] {
            let backend = Pressed::default();
            super::handle_action(serde_json::from_value(action.clone()).unwrap(), &backend);
            let (presses, held) = &*backend.0.lock().unwrap();
            assert!(*presses > 0, "{action}");
            assert!(held.is_empty(), "{action}: {held:?}");
        }
    }

    /// A point on a monitor beside the primary is left as it is, and one beyond them all is held
    /// to the last pixel.
    #[test]
    fn a_point_is_held_to_what_the_pointer_reaches() {
        let backend = StubBackend::default();
        for (at, held) in [
            ([1838, 206], (1838.0, 206.0)),
            ([-1900, 1040], (-1900.0, 1040.0)),
            ([9000, -5], (2679.0, 0.0)),
        ] {
            let req = serde_json::from_value(serde_json::json!({
                "action": "mouse_move",
                "coordinate": at,
            }))
            .unwrap();
            super::handle_action(req, &backend);
            assert_eq!(*backend.pointer.lock().unwrap(), held);
        }
    }

    /// Plain `wait` keeps sleeping for compatibility; `wait_for_change` and `wait` with `since`
    /// return at once on prior changes, and `screenshot` with matching `since` skips encoding.
    #[test]
    fn change_wait_and_conditional_screenshot_use_the_change_counter() {
        use super::{CuActionRequest, clamp_wait_seconds, handle_action};
        let backend = StubBackend::default();
        let display = 77;
        let start = crate::screen_change::global().counter(display);

        // Matching `since` skips screenshot_png completely.
        let req: CuActionRequest = serde_json::from_str(&format!(
            r#"{{"action":"screenshot","display":{display},"since":{start}}}"#
        ))
        .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&handle_action(req, &backend)).unwrap();
        assert_eq!(reply["unchanged"], true);
        assert_eq!(reply["change_counter"], start);
        assert_eq!(backend.screenshots.load(Ordering::Relaxed), 0);

        // Plain `wait` stays a plain sleep and includes `change_counter`.
        let req: CuActionRequest =
            serde_json::from_str(r#"{"action":"wait","duration":0.01}"#).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&handle_action(req, &backend)).unwrap();
        assert_eq!(reply["result"], "ok");
        assert!(reply["change_counter"].as_u64().is_some());

        // A change landing before `wait_for_change` returns immediately.
        crate::screen_change::global().note_damage(
            display,
            &[crate::screen_change::ChangeRect {
                x: 10,
                y: 20,
                width: 200,
                height: 150,
            }],
        );
        let req: CuActionRequest = serde_json::from_str(&format!(
            r#"{{"action":"wait_for_change","display":{display},"since":{start},"duration":5.0}}"#
        ))
        .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&handle_action(req, &backend)).unwrap();
        assert_eq!(reply["status"], "changed");
        assert_eq!(reply["elapsed_ms"], 0);
        assert_eq!(reply["change_counter"], start + 1);
        assert_eq!(reply["region"], serde_json::json!([10, 20, 210, 170]));

        // Plain `wait` answers with the counter of the display it names.
        let req: CuActionRequest = serde_json::from_str(&format!(
            r#"{{"action":"wait","display":{display},"duration":0.01}}"#
        ))
        .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&handle_action(req, &backend)).unwrap();
        assert_eq!(reply["change_counter"], start + 1);

        // Non-finite durations clamp cleanly rather than panicking.
        assert_eq!(clamp_wait_seconds(Some(f64::NAN), 1.0), 1.0);
        assert_eq!(clamp_wait_seconds(Some(f64::INFINITY), 1.0), 1.0);
        assert_eq!(clamp_wait_seconds(Some(-5.0), 1.0), 0.0);
        assert_eq!(clamp_wait_seconds(Some(999.0), 1.0), 100.0);
    }
}
