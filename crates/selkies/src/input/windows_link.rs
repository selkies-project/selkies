/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Native Windows keyboard and pointer injection behind the [`XLink`] contract.
//!
//! The worker and keyboard shim used by X11 keep their ordering, shift synthesis, and Unicode
//! overlay bindings. This module translates those calls to `SendInput`, ordered in one queue until
//! `flush` ([`super::windows_queue`]), which follows the input from one desktop of the session to
//! another. The virtual-key map uses the foreground window's keyboard layout because layouts are
//! per thread, and the keys that carry no character are the ones [`windows_keys`] names. A
//! pseudo-keycode allocated for an overlay is injected as Unicode, so text that the layout does
//! not carry never requires a fictitious physical key; in a shortcut, which is made of keys, a
//! Latin letter or a digit is the key named for it. Every physical virtual-key event also carries
//! its scan code, and a key is released as it was pressed, whatever layout the window that has the
//! focus by then uses.
//!
//! Absolute motion is expressed in the virtual desktop's pixels, with DPI awareness enabled on the
//! injection thread. It is not scaled from the browser's requested video size; the capture's size
//! is a separate concern.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use windows::Win32::Foundation::{GetLastError, HANDLE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
    GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetCursorPos,
    GetForegroundWindow, GetIconInfo, GetSystemMetrics, GetWindowThreadProcessId, HCURSOR, HICON,
    ICONINFO, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    WHEEL_DELTA,
};

use super::windows_keys::{self, Physical};
use super::windows_queue::{Desktop, Event, Follow, Lost, Queue};

/// Where a keysym sits in the XKB map: keycode, group, and level.
pub type XkbPlacement = (u8, u8, u8);

/// An XFixes-shaped cursor image carried through the shared encoder.
#[derive(Clone, Debug)]
pub struct XCursorImage {
    pub width: u32,
    pub height: u32,
    pub xhot: i32,
    pub yhot: i32,
    pub serial: u32,
    pub pixels: Vec<u32>,
}

/// A keymap change the worker may consume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeymapEvent {
    Keyboard { first_keycode: u8, count: u8 },
    Modifier,
}

/// What the server reported on the input connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkEvent {
    Keymap(KeymapEvent),
    Devices { enabled: bool },
}

/// How far the server has taken the uinput tablet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelPenState {
    Unseen,
    Opened,
    Ready,
}

/// The connection to the input worker's display and injection machinery.
pub trait XLink: Send + Sync {
    fn keycode_range(&self) -> (u8, u8);
    fn keysym_to_keycode(&self, keysym: u32) -> u8;
    fn keycode_to_keysym(&self, keycode: u8, level: usize) -> u32;
    fn keyboard_mapping(&self, first: u8, count: u8) -> Result<Vec<Vec<u32>>, String>;
    fn modifier_mapping(&self) -> Result<Vec<u8>, String>;
    fn change_keyboard_mapping(&self, first: u8, rows: &[Vec<u32>]) -> Result<(), String>;
    fn refresh_keyboard_mapping(&self, first: u8, count: u8) -> Result<(), String>;
    fn fake_key(&self, keycode: u8, down: bool);
    fn fake_motion(&self, x: i16, y: i16, relative: bool);
    fn fake_button(&self, button: u8, down: bool);
    fn has_pen(&self) -> bool {
        false
    }
    fn root_size(&self) -> Option<(u16, u16)> {
        None
    }
    fn fake_pen(
        &self,
        _eraser: bool,
        _event: super::x11_pen::PenEvent,
        _axes: super::x11_pen::PenAxes,
    ) {
    }
    fn is_xvfb(&self) -> bool {
        true
    }
    fn kernel_pen(&self) -> KernelPenState {
        KernelPenState::Unseen
    }
    fn kernel_pen_screen(&self) -> Option<(u16, u16)> {
        None
    }
    fn watch_devices(&self) {}
    fn span_kernel_pen(&self) {}
    fn flush(&self);
    fn sync(&self) -> Result<(), String>;
    fn has_xkb(&self) -> bool;
    fn xkb_placement(&self) -> Result<HashMap<u32, XkbPlacement>, String>;
    fn xkb_locked_group(&self) -> Result<u8, String>;
    fn xkb_lock_group(&self, group: u8);
    fn query_pointer(&self) -> Result<(i16, i16, u16), String>;
    fn cursor_image(&self) -> Result<XCursorImage, String>;
    fn screen_dpi(&self) -> Option<f64>;
    fn autorepeat(&self) -> Option<(u16, u16)>;
    fn reads_kernel_input(&self) -> bool;
    fn wait_event(&self) -> Option<LinkEvent>;
    fn broken(&self) -> bool;
    fn close(&self) {}
}

/// Establish physical-pixel coordinates on the actual worker calling SendInput or
/// `GetCursorPos`. This is intentionally idempotent: the input thread can change its target
/// monitor, and a spawn-blocking connection is not the injection thread.
pub fn prepare_input_thread() {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Every right to a desktop, which a thread that injects into it and reads its pointer is asked for
/// piecemeal otherwise.
const GENERIC_ALL: u32 = 0x1000_0000;

/// How often the input was seen to move to another desktop, or back to one this process may use.
static INPUT_MOVES: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static ATTACHED: RefCell<AttachedDesktop> = const { RefCell::new(AttachedDesktop { opened: None, first: None }) };
}

/// The desktop the calling thread was attached to in place of the one it started on.
struct AttachedDesktop {
    /// The handle this thread opened and is attached to, closed once it is attached elsewhere.
    opened: Option<HDESK>,
    /// The desktop the thread started on, which is not this thread's to close.
    first: Option<HDESK>,
}

/// The name of a desktop, which tells the ones of a session apart.
fn desktop_name(desktop: HDESK) -> Option<Vec<u16>> {
    let mut name = [0u16; 256];
    let mut bytes = 0u32;
    // SAFETY: the buffer's own size goes with it, and `bytes` receives what was written.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            std::mem::size_of_val(&name) as u32,
            Some(&mut bytes),
        )
    }
    .ok()?;
    Some(name[..(bytes as usize / 2).min(name.len())].to_vec())
}

impl AttachedDesktop {
    /// Attach the thread to the desktop that has the input, closing the handle of the one it
    /// leaves.
    fn follow(&mut self) -> Follow {
        // SAFETY: the handle opened here is closed on every path that does not attach the thread to
        // it, and the one it replaces only once the thread has left it. `GetThreadDesktop` hands
        // out a handle that is not to be closed.
        unsafe {
            let access = DESKTOP_ACCESS_FLAGS(GENERIC_ALL);
            let Ok(input) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) else {
                return Follow::Closed;
            };
            let current = GetThreadDesktop(GetCurrentThreadId()).ok();
            let here = current.and_then(desktop_name);
            if here.is_some() && here == desktop_name(input) {
                let _ = CloseDesktop(input);
                return Follow::Same;
            }
            if SetThreadDesktop(input).is_err() {
                let _ = CloseDesktop(input);
                return Follow::Closed;
            }
            if let Some(left) = self.opened.replace(input) {
                let _ = CloseDesktop(left);
            } else {
                self.first = current;
            }
            Follow::Moved
        }
    }
}

impl Drop for AttachedDesktop {
    fn drop(&mut self) {
        if let (Some(opened), Some(first)) = (self.opened.take(), self.first) {
            // SAFETY: a desktop in use cannot be closed, so the thread goes back to its first one.
            unsafe {
                let _ = SetThreadDesktop(first);
                let _ = CloseDesktop(opened);
            }
        }
    }
}

/// Attach the calling thread to the desktop that has the input: `GetCursorInfo`, `GetCursorPos`,
/// and `SendInput` all act on the desktop of their thread, and Windows shows a sign-in, a locked
/// session, and an elevation prompt on one of their own.
pub fn follow_input_desktop() -> Follow {
    ATTACHED.with_borrow_mut(AttachedDesktop::follow)
}

/// Sees the input move from one desktop to another, for the thread that polls the pointer's image.
#[derive(Default)]
pub struct DesktopWatch {
    closed: bool,
}

impl DesktopWatch {
    /// Follow the input; true where it moved, or came back from a desktop this process may not use:
    /// the injecting thread then has keys to release there ([`XLink::flush`]).
    pub fn moved(&mut self) -> bool {
        let follow = follow_input_desktop();
        let back = std::mem::replace(&mut self.closed, follow == Follow::Closed);
        let moved = follow == Follow::Moved || (back && follow == Follow::Same);
        if moved {
            INPUT_MOVES.fetch_add(1, Ordering::Release);
        }
        moved
    }
}

/// Where the pointer is, on whichever desktop has the input.
fn pointer_position() -> windows::core::Result<(i16, i16)> {
    prepare_input_thread();
    let mut point = windows::Win32::Foundation::POINT::default();
    // SAFETY: `point` is writable for the length of each call.
    unsafe {
        if GetCursorPos(&mut point).is_err() {
            follow_input_desktop();
            GetCursorPos(&mut point)?;
        }
    }
    Ok((point.x as i16, point.y as i16))
}

/// Whether Caps Lock is on.
///
/// `GetKeyState` tells a thread what the messages it has read say, and none of this module's
/// threads reads any, so its answer there is as old as the thread. A thread's state starts as the
/// session's, so one made for the question answers it. It asks for the key's state now first, which
/// has Windows bring the thread's up to date where a new one is not.
fn caps_locked() -> bool {
    std::thread::spawn(|| {
        follow_input_desktop();
        let key = i32::from(VK_CAPITAL.0);
        // SAFETY: each call takes a virtual key and returns its state.
        unsafe {
            GetAsyncKeyState(key);
            GetKeyState(key) & 1 != 0
        }
    })
    .join()
    .unwrap_or(false)
}

/// One keyboard layout's character mapping and its pseudo-keycode records. The
/// native virtual-key set distinguishes physical keys from Unicode overlays. Keys are numbered as
/// [`windows_keys`] numbers them.
#[derive(Clone, Default)]
struct Layout {
    tag: usize,
    syms: HashMap<u8, Vec<u32>>,
    aliases: HashMap<u32, u8>,
    native: std::collections::HashSet<u8>,
}

fn foreground_layout() -> HKL {
    unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        if thread == 0 {
            GetKeyboardLayout(0)
        } else {
            GetKeyboardLayout(thread)
        }
    }
}

/// Register an alias separately from the level rows, so AltGr and Mode_switch can share a
/// virtual key without erasing one another.
fn register_named(layout: &mut Layout, keysym: u32, code: u8) {
    layout.aliases.insert(keysym, code);
    layout.native.insert(code);
    layout
        .syms
        .entry(code)
        .or_insert_with(|| vec![keysym, keysym]);
}

/// Read the current layout's keys without promising XKB behavior that Windows
/// does not share. Only the unshifted and Shifted columns are advertised, so
/// Ctrl+Alt combinations become Unicode input rather than accidental chords. The columns are the
/// ones without Caps Lock, which a keyboard reset turns off; a dead key has no character of its
/// own in its column.
fn read_layout(tag: usize) -> Layout {
    let hkl = HKL(tag as *mut std::ffi::c_void);
    let mut result = Layout {
        tag,
        ..Default::default()
    };
    for vk in (8u8..=255).filter(|vk| !windows_keys::on_keypad(*vk)) {
        let mut symbols = Vec::new();
        for shift in [false, true] {
            let mut state = [0u8; 256];
            if shift {
                state[VK_SHIFT.0 as usize] = 0x80;
            }
            let scan = unsafe { MapVirtualKeyExW(u32::from(vk), MAPVK_VK_TO_VSC, Some(hkl)) };
            let mut text = [0u16; 4];
            let count =
                unsafe { ToUnicodeEx(u32::from(vk), scan, &state, &mut text, 4, Some(hkl)) };
            symbols.push(if count == 1 { u32::from(text[0]) } else { 0 });
        }
        if symbols.iter().any(|symbol| *symbol != 0) {
            result.syms.insert(vk, symbols);
            result.native.insert(vk);
        }
    }
    for (keysym, code) in windows_keys::named() {
        register_named(&mut result, keysym, code);
    }
    result
}

/// A key as it was pressed.
struct Pressed {
    /// What releases it; `None` for a key injected whole as it was pressed.
    release: Option<Event>,
    /// The layout it was pressed under, and the keysyms it had there.
    tag: usize,
    symbols: Vec<u32>,
}

/// One queued SendInput connection.
pub struct X11Link {
    layout: Mutex<Layout>,
    queue: Mutex<Queue>,
    /// The keys down, by number.
    pressed: Mutex<HashMap<u8, Pressed>>,
    /// The [`INPUT_MOVES`] the injecting thread has followed.
    moves: AtomicU64,
    closed: AtomicBool,
}

/// The Control, Alt, and Windows keys, which make a shortcut of the key pressed with them.
const CHORD_KEYS: [u8; 6] = [0xa2, 0xa3, 0xa4, 0xa5, 0x5b, 0x5c];

impl X11Link {
    /// Start with the foreground window's layout and DPI-aware physical pixels.
    pub fn connect(_display: Option<&str>) -> Result<Self, String> {
        prepare_input_thread();
        Ok(Self {
            layout: Mutex::new(read_layout(foreground_layout().0 as usize)),
            queue: Mutex::new(Queue::default()),
            pressed: Mutex::new(HashMap::new()),
            moves: AtomicU64::new(INPUT_MOVES.load(Ordering::Acquire)),
            closed: AtomicBool::new(false),
        })
    }

    /// Refresh only where the foreground layout changed; pointer/keyboard
    /// ordering remains on the same thread and the overlay stays allocated.
    fn sync_layout(&self) {
        let tag = foreground_layout().0 as usize;
        let mut layout = self.layout.lock().unwrap_or_else(|e| e.into_inner());
        if layout.tag != tag {
            let overlay: HashMap<u8, Vec<u32>> = layout
                .syms
                .iter()
                .filter(|(kc, _)| !layout.native.contains(kc))
                .map(|(kc, symbols)| (*kc, symbols.clone()))
                .collect();
            let mut fresh = read_layout(tag);
            for keycode in overlay.keys() {
                fresh.native.remove(keycode);
            }
            fresh.syms.extend(overlay);
            *layout = fresh;
        }
    }

    fn symbols(&self, keycode: u8) -> Vec<u32> {
        self.layout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .syms
            .get(&keycode)
            .cloned()
            .unwrap_or_default()
    }

    fn enqueue(&self, event: Event) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event);
    }

    /// Whether a key that makes a shortcut is down.
    fn chording(&self) -> bool {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.holds_key(&CHORD_KEYS)
    }

    fn flush_inputs(&self) -> Result<(), String> {
        let moves = INPUT_MOVES.load(Ordering::Acquire);
        let moved = self.moves.swap(moves, Ordering::AcqRel) != moves;
        let mut injector = Injector { error: 0 };
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue
            .flush(&mut injector, moved)
            .map_err(|lost| refusal(lost, injector.error))
    }
}

/// Say why Windows took no input. An elevated window that refuses input from a program that is not
/// does so silently: `SendInput` counts those events as taken.
fn refusal(lost: Lost, error: u32) -> String {
    let events = lost.events;
    if lost.closed {
        format!(
            "{events} input events dropped: the input is on a desktop this process may not use, as \
             a locked session's, a sign-in's, or an elevation prompt's is to a program that does \
             not run as SYSTEM"
        )
    } else {
        format!("{events} input events dropped: Windows refused them (error {error})")
    }
}

/// `SendInput` on the desktop the calling thread is attached to.
struct Injector {
    /// The error of the last short write.
    error: u32,
}

impl Desktop for Injector {
    fn send(&mut self, events: &[Event]) -> usize {
        let inputs: Vec<INPUT> = events.iter().copied().map(native).collect();
        // SAFETY: the inputs and the size of one are the structures the call reads.
        let taken = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) } as usize;
        if taken < inputs.len() {
            // SAFETY: the call reads the thread's last error.
            self.error = unsafe { GetLastError() }.0;
        }
        taken
    }

    fn follow(&mut self) -> Follow {
        follow_input_desktop()
    }
}

/// An event as `SendInput` takes it.
fn native(event: Event) -> INPUT {
    match event {
        Event::Key {
            vk,
            scan,
            extended,
            down,
        } => {
            let mut flags = KEYBD_EVENT_FLAGS(0);
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            keyboard_input(VIRTUAL_KEY(u16::from(vk)), u16::from(scan), flags, down)
        }
        Event::Unicode { unit, down } => {
            keyboard_input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE, down)
        }
        Event::Button { button, down } => {
            let (flags, data) = match (button, down) {
                (1, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (1, false) => (MOUSEEVENTF_LEFTUP, 0),
                (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (3, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (3, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (button, true) => (MOUSEEVENTF_XDOWN, i32::from(button) - 7),
                (button, false) => (MOUSEEVENTF_XUP, i32::from(button) - 7),
            };
            mouse_input(0, 0, data, flags)
        }
        Event::Wheel { horizontal, delta } => {
            let flags = if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            };
            mouse_input(0, 0, delta, flags)
        }
        Event::Move { x, y, absolute } => {
            let flags = if absolute {
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
            } else {
                MOUSEEVENTF_MOVE
            };
            mouse_input(x, y, 0, flags)
        }
    }
}

/// The press of the key numbered `code`, with the scan code `layout` gives it for applications that
/// read one.
fn key_press(code: u8, layout: HKL) -> Event {
    let Physical {
        vk,
        extended,
        twin,
        scan,
    } = windows_keys::physical(code);
    // SAFETY: the call reads the layout it is given, or answers 0.
    let mapped =
        unsafe { MapVirtualKeyExW(u32::from(vk), MAPVK_VK_TO_VSC_EX, Some(layout)) } as u16;
    let [prefix, mapped] = mapped.to_be_bytes();
    Event::Key {
        vk,
        scan: if mapped == 0 { scan } else { mapped },
        extended: extended || (!twin && prefix == 0xe0),
        down: true,
    }
}

/// One keyboard event in SendInput's native representation.
fn keyboard_input(vk: VIRTUAL_KEY, scan: u16, mut flags: KEYBD_EVENT_FLAGS, down: bool) -> INPUT {
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// One pointer event in SendInput's native representation.
fn mouse_input(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// The owned GDI objects needed to read one cursor image.
#[derive(Default)]
struct CursorResources {
    icon: ICONINFO,
    dc: HDC,
    dib: HBITMAP,
    previous: HGDIOBJ,
}

impl Drop for CursorResources {
    fn drop(&mut self) {
        // SAFETY: these are the owned handles this renderer acquired. Restoring the DC's old
        // bitmap before deleting its DIB is required; predefined/shared cursor handles are not
        // owned here and are deliberately not destroyed. Null and deleted handles are silent.
        unsafe {
            if !self.dc.0.is_null() && !self.previous.0.is_null() {
                let _ = SelectObject(self.dc, self.previous);
            }
            for bitmap in [self.dib, self.icon.hbmColor, self.icon.hbmMask] {
                if !bitmap.0.is_null() {
                    let _ = DeleteObject(bitmap.into());
                }
            }
            if !self.dc.0.is_null() {
                let _ = DeleteDC(self.dc);
            }
        }
    }
}

/// Read the dimensions of a bitmap, dividing a monochrome icon's doubled AND/XOR mask.
///
/// # Safety
///
/// `bitmap` must identify a live GDI bitmap for the duration of the call.
unsafe fn bitmap_dimensions(bitmap: HBITMAP, monochrome: bool) -> Result<(u32, u32), String> {
    // SAFETY: the caller guarantees the live bitmap handle; `GetObjectW` writes exactly the
    // `BITMAP` allocation size passed to it, after which ordinary integer checks are safe.
    unsafe {
        let mut description = BITMAP::default();
        let read = GetObjectW(
            bitmap.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut description as *mut BITMAP).cast()),
        );
        if read != std::mem::size_of::<BITMAP>() as i32 {
            return Err("GetObjectW could not describe the cursor bitmap".into());
        }
        let width = u32::try_from(description.bmWidth).map_err(|_| "invalid cursor width")?;
        let full_height =
            u32::try_from(description.bmHeight).map_err(|_| "invalid cursor height")?;
        let height = if monochrome {
            full_height / 2
        } else {
            full_height
        };
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(format!("invalid cursor dimensions {width}x{height}"));
        }
        Ok((width, height))
    }
}

/// Recover alpha for classic cursors whose `DrawIconEx` output has no alpha channel.
///
/// The upper monochrome AND mask marks transparent pixels with one bits and opaque pixels with
/// zeros, including black outlines that color alone cannot distinguish from a transparent
/// background. A true monochrome cursor's AND=1/XOR=1 pixels invert the screen instead, so
/// they get an opaque inverted core with a contrasting outline. Other alpha values are preserved.
///
/// # Safety
///
/// `mask` must identify the icon's mask bitmap, and `pixels` must hold `width * height` output
/// pixels of exactly `width` columns. Buffer lengths and row strides are checked before reading.
unsafe fn restore_mask_alpha(
    mask: HBITMAP,
    width: u32,
    height: u32,
    monochrome: bool,
    pixels: &mut [u32],
) -> Result<(), String> {
    // SAFETY: the live mask is described by `info`. A negative height requests top-down BGRA
    // rows of the AND plane and, for monochrome cursors, the XOR plane beneath it. `bits` has
    // room for both planes. The screen DC is released on both success and failure.
    unsafe {
        if pixels.len() != (width * height) as usize {
            return Err("cursor output size does not match its mask".into());
        }
        let planes = if monochrome { 2usize } else { 1 };
        let rows = height as usize * planes;
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(rows as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = vec![0u8; width as usize * rows * 4];
        let dc = GetDC(None);
        let read = if dc.0.is_null() {
            0
        } else {
            GetDIBits(
                dc,
                mask,
                0,
                rows as u32,
                Some(bits.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            )
        };
        if !dc.0.is_null() {
            let _ = ReleaseDC(None, dc);
        }
        if read != rows as i32 {
            return Err("GetDIBits could not read the cursor mask".into());
        }
        if !monochrome {
            for (index, pixel) in pixels.iter_mut().enumerate() {
                let color = &bits[index * 4..index * 4 + 3];
                if color.iter().all(|channel| *channel == 0) {
                    *pixel |= 0xff00_0000;
                }
            }
            return Ok(());
        }

        let white = |index: usize| {
            bits[index * 4..index * 4 + 3]
                .iter()
                .any(|channel| *channel != 0)
        };
        let area = width as usize * height as usize;
        let mut inverted = vec![false; area];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let index = y * width as usize + x;
                match (white(index), white(area + index)) {
                    (false, false) => pixels[index] = 0xff00_0000,
                    (false, true) => pixels[index] = 0xffff_ffff,
                    (true, true) => {
                        pixels[index] = 0xff00_0000;
                        inverted[index] = true;
                    }
                    (true, false) => pixels[index] = 0,
                }
            }
        }
        for y in 0..height as usize {
            for x in 0..width as usize {
                let index = y * width as usize + x;
                if inverted[index] || pixels[index] >> 24 != 0 {
                    continue;
                }
                let near_inversion =
                    (y.saturating_sub(1)..=(y + 1).min(height as usize - 1)).any(|ny| {
                        (x.saturating_sub(1)..=(x + 1).min(width as usize - 1))
                            .any(|nx| inverted[ny * width as usize + nx])
                    });
                if near_inversion {
                    pixels[index] = 0xffff_ffff;
                }
            }
        }
        Ok(())
    }
}

/// Read a color cursor bitmap's bits straight, for cursors `DrawIconEx` renders nothing
/// for (hardware cursors on indirect displays): the bitmap's own BGRA words, whose colors are
/// not multiplied by their alpha.
///
/// # Safety
///
/// `bitmap` must identify a live GDI bitmap for the call.
unsafe fn color_bitmap_pixels(bitmap: HBITMAP, width: u32, height: u32) -> Option<Vec<u32>> {
    // SAFETY: the caller guarantees the live bitmap; `bits` holds exactly width*height
    // pixels and the screen DC is released on both paths.
    unsafe {
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = vec![0u32; (width * height) as usize];
        let dc = GetDC(None);
        let read = if dc.0.is_null() {
            0
        } else {
            GetDIBits(
                dc,
                bitmap,
                0,
                height,
                Some(bits.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            )
        };
        if !dc.0.is_null() {
            let _ = ReleaseDC(None, dc);
        }
        (read == height as i32).then_some(bits)
    }
}

/// One ARGB pixel with its colors multiplied by its alpha.
fn premultiplied(pixel: u32) -> u32 {
    let [alpha, colors @ ..] = pixel.to_be_bytes();
    let [red, green, blue] = colors.map(|c| ((u32::from(c) * u32::from(alpha) + 127) / 255) as u8);
    u32::from_be_bytes([alpha, red, green, blue])
}

/// Rasterize one borrowed cursor handle into premultiplied ARGB pixels.
///
/// `DrawIconEx` handles the current cursor's color, its alpha channel where one exists, and its
/// animated first frame. What it blends onto the empty bitmap is premultiplied as it lands. The monochrome mask supplies alpha only for legacy cursors where the
/// renderer produced none. A transparent result is an error rather than an invisible cursor.
///
/// # Safety
///
/// `cursor` must remain a valid `HCURSOR` for this call. The function never owns or destroys it.
unsafe fn render_cursor(cursor: HCURSOR) -> Result<XCursorImage, String> {
    // SAFETY: the caller keeps the cursor handle alive. Every GDI object this creates is owned by
    // `resources`, every bitmap read has validated dimensions and allocation size, and the DIB
    // remains alive while its pixels are copied.
    unsafe {
        let mut resources = CursorResources::default();
        GetIconInfo(HICON(cursor.0), &mut resources.icon)
            .map_err(|e| format!("GetIconInfo failed: {e}"))?;
        let monochrome = resources.icon.hbmColor.0.is_null();
        let source = if monochrome {
            resources.icon.hbmMask
        } else {
            resources.icon.hbmColor
        };
        let (width, height) = bitmap_dimensions(source, monochrome)?;
        resources.dc = CreateCompatibleDC(None);
        if resources.dc.0.is_null() {
            return Err("CreateCompatibleDC failed".into());
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        resources.dib = CreateDIBSection(
            Some(resources.dc),
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
        .map_err(|e| format!("CreateDIBSection failed: {e}"))?;
        if bits.is_null() {
            return Err("CreateDIBSection returned no pixels".into());
        }
        resources.previous = SelectObject(resources.dc, resources.dib.into());
        if resources.previous.0.is_null() {
            return Err("SelectObject could not bind the cursor bitmap".into());
        }
        DrawIconEx(
            resources.dc,
            0,
            0,
            HICON(cursor.0),
            width as i32,
            height as i32,
            0,
            None,
            DI_NORMAL,
        )
        .map_err(|e| format!("DrawIconEx failed: {e}"))?;

        // SAFETY: the top-down DIB is exactly width * height 32-bit pixels, and remains selected and
        // alive until this copy completes. Its little-endian BGRA words are the required ARGB words.
        let mut pixels =
            std::slice::from_raw_parts(bits.cast::<u32>(), (width * height) as usize).to_vec();
        if (monochrome || pixels.iter().all(|pixel| pixel >> 24 == 0))
            && !resources.icon.hbmMask.0.is_null()
            && let Err(error) = restore_mask_alpha(
                resources.icon.hbmMask,
                width,
                height,
                monochrome,
                &mut pixels,
            )
        {
            log::debug!(target: "input", "Windows cursor alpha-mask recovery failed: {error}");
        }
        if pixels.iter().all(|pixel| pixel >> 24 == 0)
            && !resources.icon.hbmColor.0.is_null()
            && let Some(direct) = color_bitmap_pixels(resources.icon.hbmColor, width, height)
            && direct.iter().any(|pixel| pixel >> 24 != 0)
        {
            pixels = direct;
            for pixel in &mut pixels {
                *pixel = premultiplied(*pixel);
            }
        }
        if pixels.iter().all(|pixel| pixel >> 24 == 0) {
            return Err("DrawIconEx returned no visible cursor pixels".into());
        }
        Ok(XCursorImage {
            width,
            height,
            xhot: resources.icon.xHotspot as i32,
            yhot: resources.icon.yHotspot as i32,
            serial: 1,
            pixels,
        })
    }
}

/// Read the shared Windows cursor state, including its visibility and borrowed handle.
fn cursor_information() -> Result<CURSORINFO, String> {
    prepare_input_thread();
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a writable `CURSORINFO` whose declared size matches its allocation.
    unsafe { GetCursorInfo(&mut info) }.map_err(|e| format!("GetCursorInfo failed: {e}"))?;
    Ok(info)
}

/// Rasterize the borrowed handle in one visible `CURSORINFO` and give it its native identity.
fn visible_cursor_image(info: &CURSORINFO) -> Result<XCursorImage, String> {
    if info.flags.0 & CURSOR_SHOWING.0 == 0 {
        return Err("Windows has no visible cursor".into());
    }
    // SAFETY: the cursor handle is borrowed from `CURSORINFO` only for this synchronous draw;
    // it is not deleted or retained, so no cursor lifetime is transferred to this call.
    let mut image = unsafe { render_cursor(info.hCursor) }?;
    image.serial = (info.hCursor.0 as usize as u32).max(1);
    Ok(image)
}

/// Return a changed Windows cursor for the live update channel, or `None` while its handle and
/// visibility are unchanged. A hidden cursor becomes an empty image, which the shared encoder
/// turns into the browser's hide message. Failures leave no latched identity, so the next poll
/// retries without adding a cursor-specific error task or worker.
pub fn poll_windows_cursor(last: &mut Option<(usize, bool)>) -> Option<XCursorImage> {
    let info = cursor_information().ok()?;
    let visible = info.flags.0 & CURSOR_SHOWING.0 != 0;
    let identity = (info.hCursor.0 as usize, visible);
    if *last == Some(identity) {
        return None;
    }
    let image = if visible {
        let Ok(image) = visible_cursor_image(&info) else {
            *last = None;
            return None;
        };
        image
    } else {
        XCursorImage {
            width: 0,
            height: 0,
            xhot: 0,
            yhot: 0,
            serial: 0,
            pixels: Vec::new(),
        }
    };
    *last = Some(identity);
    Some(image)
}

/// Map a native pixel to the center of its `MOUSEEVENTF_ABSOLUTE` interval. Windows converts
/// back with a floor of `normalized * extent / 65536`; rounding the left boundary instead can
/// land one pixel low when the truncation crosses that boundary.
fn normalized_absolute_coordinate(pixel: i32, extent: i32) -> i32 {
    let extent = i64::from(extent.max(1));
    ((i64::from(pixel) * 65_536 + 32_768) / extent).clamp(0, 65_535) as i32
}

/// Pixels of the virtual desktop to the `MOUSEEVENTF_ABSOLUTE` range.
fn absolute_motion(x: i16, y: i16) -> (i32, i32) {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    (
        normalized_absolute_coordinate(i32::from(x) - left, width),
        normalized_absolute_coordinate(i32::from(y) - top, height),
    )
}

/// An overlay keysym's Unicode scalar, not a physical keycode.
fn overlay_codepoint(keysym: u32) -> Option<char> {
    if super::keysyms::is_unicode_plane(keysym) {
        char::from_u32(keysym & 0x00ff_ffff)
    } else {
        super::keysyms::keysym_to_character(keysym)
    }
}

impl XLink for X11Link {
    fn keycode_range(&self) -> (u8, u8) {
        (8, 255)
    }

    fn keysym_to_keycode(&self, keysym: u32) -> u8 {
        self.sync_layout();
        let layout = self.layout.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(keycode) = layout.aliases.get(&keysym) {
            return *keycode;
        }
        // A key down since before the layout changed is the key it was then.
        let pressed = self.pressed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((keycode, _)) = pressed
            .iter()
            .find(|(_, key)| key.tag != layout.tag && key.symbols.contains(&keysym))
        {
            return *keycode;
        }
        (8u8..=255)
            .filter_map(|kc| {
                let column = layout.syms.get(&kc)?.iter().position(|s| *s == keysym)?;
                Some((column, kc))
            })
            .min()
            .map(|(_, kc)| kc)
            .unwrap_or(0)
    }

    fn keycode_to_keysym(&self, keycode: u8, level: usize) -> u32 {
        self.sync_layout();
        self.symbols(keycode).get(level).copied().unwrap_or(0)
    }

    fn keyboard_mapping(&self, first: u8, count: u8) -> Result<Vec<Vec<u32>>, String> {
        self.sync_layout();
        Ok((first..=first.saturating_add(count).saturating_sub(1))
            .map(|kc| self.symbols(kc))
            .collect())
    }

    fn modifier_mapping(&self) -> Result<Vec<u8>, String> {
        Ok(windows_keys::modifiers().collect())
    }

    fn change_keyboard_mapping(&self, first: u8, rows: &[Vec<u32>]) -> Result<(), String> {
        let mut layout = self.layout.lock().unwrap_or_else(|e| e.into_inner());
        for (offset, symbols) in rows.iter().enumerate() {
            layout
                .syms
                .insert(first.saturating_add(offset as u8), symbols.clone());
        }
        Ok(())
    }

    fn refresh_keyboard_mapping(&self, _first: u8, _count: u8) -> Result<(), String> {
        self.sync_layout();
        Ok(())
    }

    /// Press or release a key. One the layout lacks is typed whole as it is pressed, or in a
    /// shortcut is the key its Latin letter or digit names, held as any other.
    fn fake_key(&self, keycode: u8, down: bool) {
        let mut pressed = self.pressed.lock().unwrap_or_else(|e| e.into_inner());
        if !down && let Some(key) = pressed.remove(&keycode) {
            if let Some(release) = key.release {
                self.enqueue(release);
            }
            return;
        }
        drop(pressed);
        self.sync_layout();
        let layout = self.layout.lock().unwrap_or_else(|e| e.into_inner());
        let symbols = layout.syms.get(&keycode).cloned().unwrap_or_default();
        let keysym = symbols.first().copied().unwrap_or(0);
        let code = if layout.native.contains(&keycode) {
            Some(keycode)
        } else {
            overlay_codepoint(keysym)
                .and_then(|character| windows_keys::chord_key(u32::from(character)))
                .filter(|_| down && self.chording())
        };
        let press = code.map(|code| key_press(code, HKL(layout.tag as *mut std::ffi::c_void)));
        let release = press.and_then(Event::released);
        if !down {
            // Not a press of this connection's: one before it may have left the key down.
            if let Some(release) = release {
                self.enqueue(release);
            }
            return;
        }
        if let Some(press) = press {
            self.enqueue(press);
        } else if let Some(character) = overlay_codepoint(keysym) {
            for unit in character.encode_utf16(&mut [0u16; 2]) {
                self.enqueue(Event::Unicode {
                    unit: *unit,
                    down: true,
                });
                self.enqueue(Event::Unicode {
                    unit: *unit,
                    down: false,
                });
            }
        }
        let key = Pressed {
            release,
            tag: layout.tag,
            symbols,
        };
        self.pressed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(keycode, key);
    }

    fn fake_motion(&self, x: i16, y: i16, relative: bool) {
        let (x, y) = if relative {
            (i32::from(x), i32::from(y))
        } else {
            absolute_motion(x, y)
        };
        self.enqueue(Event::Move {
            x,
            y,
            absolute: !relative,
        });
    }

    /// Press or release an X button; the wheel's are 4 to 7, one notch at each press.
    fn fake_button(&self, button: u8, down: bool) {
        let notch = WHEEL_DELTA as i32;
        let (horizontal, delta) = match button {
            1..=3 | 8 | 9 => return self.enqueue(Event::Button { button, down }),
            4 => (false, notch),
            5 => (false, -notch),
            6 => (true, -notch),
            7 => (true, notch),
            _ => return,
        };
        if down {
            self.enqueue(Event::Wheel { horizontal, delta });
        }
    }

    fn flush(&self) {
        if let Err(error) = self.flush_inputs() {
            static LAST_WARNING: Mutex<Option<Instant>> = Mutex::new(None);
            let mut last = LAST_WARNING.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_none_or(|at| at.elapsed().as_secs() >= 5) {
                log::warn!(target: "input", "{error}");
                *last = Some(Instant::now());
            }
        }
    }

    fn sync(&self) -> Result<(), String> {
        self.flush_inputs()
    }

    fn has_xkb(&self) -> bool {
        false
    }

    fn xkb_placement(&self) -> Result<HashMap<u32, XkbPlacement>, String> {
        Err("Windows uses virtual keys and Unicode, not XKB".into())
    }

    fn xkb_locked_group(&self) -> Result<u8, String> {
        Err("XKB groups do not exist on Windows".into())
    }

    fn xkb_lock_group(&self, _group: u8) {}

    fn query_pointer(&self) -> Result<(i16, i16, u16), String> {
        let (x, y) = pointer_position().map_err(|e| format!("GetCursorPos failed: {e}"))?;
        let mut mask = 0u16;
        for (vk, bit) in [
            (VK_LBUTTON, 1 << 8),
            (VK_MBUTTON, 1 << 9),
            (VK_RBUTTON, 1 << 10),
        ] {
            if (unsafe { GetAsyncKeyState(i32::from(vk.0)) } as u16) & 0x8000 != 0 {
                mask |= bit;
            }
        }
        if caps_locked() {
            mask |= 0x2;
        }
        Ok((x, y, mask))
    }

    fn cursor_image(&self) -> Result<XCursorImage, String> {
        visible_cursor_image(&cursor_information()?)
    }

    fn screen_dpi(&self) -> Option<f64> {
        Some(f64::from(unsafe {
            windows::Win32::UI::HiDpi::GetDpiForSystem()
        }))
    }

    /// Windows has no tablet of X's to stand in for one, and takes a pen it is offered at once.
    fn is_xvfb(&self) -> bool {
        false
    }

    fn kernel_pen(&self) -> KernelPenState {
        KernelPenState::Ready
    }

    /// The virtual screen's size.
    fn kernel_pen_screen(&self) -> Option<(u16, u16)> {
        // SAFETY: the calls read two numbers of the system.
        let size = unsafe {
            [SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN].map(|metric| GetSystemMetrics(metric))
        };
        let [width, height] = size.map(|side| u16::try_from(side).unwrap_or(u16::MAX));
        Some((width, height))
    }

    fn autorepeat(&self) -> Option<(u16, u16)> {
        None
    }

    fn reads_kernel_input(&self) -> bool {
        false
    }

    fn wait_event(&self) -> Option<LinkEvent> {
        None
    }

    fn broken(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

/// The current Windows pointer in physical virtual-desktop coordinates.
pub struct XPointerReader;

impl XPointerReader {
    pub fn new(_display: Option<String>) -> Self {
        Self
    }

    /// Read the current pointer without depending on the input worker's queue.
    pub fn read(&self) -> Option<(i16, i16)> {
        pointer_position().ok()
    }

    pub fn close(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{IDC_ARROW, IDC_IBEAM, LoadCursorW};

    #[test]
    fn the_builtin_arrow_rasterizes_with_its_hotspot_and_visible_alpha() {
        // SAFETY: a predefined cursor is shared and remains valid for this test; it is never
        // deleted, while the renderer owns every temporary bitmap and DC it creates.
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.expect("built-in arrow cursor");
        let image = unsafe { render_cursor(arrow) }.expect("rasterized arrow cursor");
        assert!(image.width > 0 && image.height > 0);
        assert_eq!(image.pixels.len(), (image.width * image.height) as usize);
        assert!(image.xhot >= 0 && (image.xhot as u32) < image.width);
        assert!(image.yhot >= 0 && (image.yhot as u32) < image.height);
        assert!(image.pixels.iter().any(|pixel| pixel >> 24 == 255));
        assert_ne!(image.serial, 0, "zero tells the browser to hide the cursor");
    }

    #[test]
    fn the_builtin_text_cursor_rasterizes_without_losing_its_outline() {
        // SAFETY: predefined cursor resources are borrowed and never destroyed by this test.
        let ibeam = unsafe { LoadCursorW(None, IDC_IBEAM) }.expect("built-in text cursor");
        let image = unsafe { render_cursor(ibeam) }.expect("rasterized text cursor");
        assert!(image.width > 0 && image.height > 0);
        assert_eq!(image.pixels.len(), (image.width * image.height) as usize);
        assert!(image.pixels.iter().any(|pixel| pixel >> 24 == 255));
        assert!(image.pixels.iter().any(|pixel| pixel >> 24 < 255));
    }

    #[test]
    fn a_soft_edge_is_multiplied_by_its_alpha_once() {
        use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon};
        assert_eq!(premultiplied(0x80ff_4000), 0x8080_2000);
        const SIDE: i32 = 32;
        // SAFETY: the bitmaps and the icon are made, used, and destroyed here; the section's
        // pixels are SIDE by SIDE words.
        let image = unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: SIDE,
                    biHeight: -SIDE,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("a color bitmap");
            std::slice::from_raw_parts_mut(bits.cast::<u32>(), (SIDE * SIDE) as usize)
                .fill(0x80ff_0000);
            let mask = CreateBitmap(SIDE, SIDE, 1, 1, None);
            let icon = CreateIconIndirect(&ICONINFO {
                fIcon: false.into(),
                hbmColor: color,
                hbmMask: mask,
                ..Default::default()
            })
            .expect("a cursor");
            let image = render_cursor(HCURSOR(icon.0));
            let _ = DestroyIcon(icon);
            let _ = DeleteObject(color.into());
            let _ = DeleteObject(mask.into());
            image
        }
        .expect("a rasterized cursor");
        let [alpha, red, green, blue] = image.pixels[0].to_be_bytes();
        assert!((0x7e..=0x82).contains(&alpha), "alpha {alpha:#x}");
        assert!((0x7e..=0x82).contains(&red), "red {red:#x}");
        assert_eq!((green, blue), (0, 0));
    }

    #[test]
    fn absolute_motion_targets_every_native_pixel_without_a_one_pixel_bias() {
        for extent in [1, 2, 800, 1280, 1920] {
            for pixel in 0..extent {
                let normalized = normalized_absolute_coordinate(pixel, extent);
                assert!((0..=65_535).contains(&normalized));
                let decoded = (i64::from(normalized) * i64::from(extent) / 65_536) as i32;
                assert_eq!(decoded, pixel, "pixel {pixel} of extent {extent}");
            }
        }
        assert_eq!(normalized_absolute_coordinate(1280, 1280), 65_535);
        assert_eq!(normalized_absolute_coordinate(-1, 1280), 0);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; moves and restores the mouse pointer"]
    fn absolute_motion_injects_and_restores_the_native_pointer() {
        let link = X11Link::connect(None).expect("Windows input connection");
        let (before_x, before_y, _) = link.query_pointer().expect("read the original pointer");
        link.fake_motion(960, 540, false);
        link.flush();
        let (x, y, _) = link.query_pointer().expect("read the injected pointer");
        link.fake_motion(before_x, before_y, false);
        link.flush();
        assert_eq!(
            (x, y),
            (960, 540),
            "absolute physical-pixel motion must reach the same native pixel"
        );
    }

    /// What the queue holds, cleared.
    fn queued(link: &X11Link) -> Vec<Event> {
        std::mem::take(&mut *link.queue.lock().unwrap())
            .pending()
            .to_vec()
    }

    /// `(virtual key, extended, down)` of the one key event queued.
    fn queued_key(link: &X11Link) -> (u8, bool, bool) {
        match queued(link)[..] {
            [
                Event::Key {
                    vk, extended, down, ..
                },
            ] => (vk, extended, down),
            ref other => panic!("one key event, not {other:?}"),
        }
    }

    #[test]
    fn a_keypad_key_and_the_one_beside_it_are_told_apart() {
        let link = X11Link::connect(None).expect("Windows input connection");
        for (keysym, vk, extended) in [
            (0xff0d, 0x0d, false),
            (0xff8d, 0x0d, true),
            (0xff50, 0x24, true),
            (0xff95, 0x24, false),
            (0xffff, 0x2e, true),
            (0xff9f, 0x2e, false),
            (0xffb7, 0x67, false),
            (0xffaf, 0x6f, true),
            (0xff13, 0x13, false),
        ] {
            let code = link.keysym_to_keycode(keysym);
            for down in [true, false] {
                link.fake_key(code, down);
                assert_eq!(queued_key(&link), (vk, extended, down), "{keysym:#x}");
            }
        }
    }

    #[test]
    fn a_plain_character_is_never_the_keypads() {
        let link = X11Link::connect(None).expect("Windows input connection");
        for character in b"0123456789/*-+.," {
            let code = link.keysym_to_keycode(u32::from(*character));
            assert!(!windows_keys::on_keypad(code), "{}", *character as char);
        }
    }

    #[test]
    fn a_key_held_through_a_layout_change_is_released_as_it_was_pressed() {
        let link = X11Link::connect(None).expect("Windows input connection");
        let slash = u32::from(b'/');
        let code = link.keysym_to_keycode(slash);
        link.fake_key(code, true);
        let (vk, extended, _) = queued_key(&link);
        // The window that now has the focus uses a layout that has the character elsewhere.
        {
            let mut pressed = link.pressed.lock().unwrap();
            pressed.get_mut(&code).unwrap().tag = usize::MAX;
            let mut layout = link.layout.lock().unwrap();
            layout.syms.remove(&code);
            layout.native.remove(&code);
            layout.syms.insert(0x37, vec![u32::from(b'7'), slash]);
        }
        assert_eq!(link.keysym_to_keycode(slash), code);
        link.fake_key(code, false);
        assert_eq!(queued_key(&link), (vk, extended, false));
        assert_eq!(link.keysym_to_keycode(slash), 0x37, "the key is up");
    }

    #[test]
    fn a_shortcut_of_a_letter_the_layout_lacks_is_that_letters_key() {
        let link = X11Link::connect(None).expect("Windows input connection");
        let spare = 0x0a;
        let letter = 0x0100_0000 | u32::from(b'c');
        link.change_keyboard_mapping(spare, &[vec![letter, letter]])
            .unwrap();
        link.fake_key(spare, true);
        link.fake_key(spare, false);
        let unit = u16::from(b'c');
        assert_eq!(
            queued(&link),
            [true, false].map(|down| Event::Unicode { unit, down }),
            "a letter by itself is text"
        );
        let control = link.keysym_to_keycode(0xffe3);
        link.fake_key(control, true);
        link.fake_key(spare, true);
        link.fake_key(spare, false);
        let keys: Vec<(u8, bool)> = queued(&link)
            .into_iter()
            .filter_map(|event| match event {
                Event::Key { vk, down, .. } => Some((vk, down)),
                _ => None,
            })
            .collect();
        assert_eq!(keys, [(0xa2, true), (b'C', true), (b'C', false)]);
    }

    #[test]
    fn a_layout_is_read_without_caps_lock() {
        let link = X11Link::connect(None).expect("Windows input connection");
        let layout = link.layout.lock().unwrap();
        let row = layout.syms.get(&b'A').expect("the A key");
        assert_eq!(row[..], [u32::from(b'a'), u32::from(b'A')]);
    }

    #[test]
    #[ignore = "presses Caps Lock on the desktop it runs on"]
    fn caps_lock_is_read_as_it_is_now() {
        let link = X11Link::connect(None).expect("Windows input connection");
        let before = caps_locked();
        let caps = link.keysym_to_keycode(0xffe5);
        for expected in [!before, before] {
            link.fake_key(caps, true);
            link.fake_key(caps, false);
            link.flush_inputs().expect("the desktop takes input");
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(caps_locked(), expected);
        }
    }

    #[test]
    fn a_thread_on_the_input_desktop_stays_there() {
        let handles = || {
            let mut count = 0;
            // SAFETY: the pseudo handle of this process and a writable count.
            unsafe {
                windows::Win32::System::Threading::GetProcessHandleCount(
                    windows::Win32::System::Threading::GetCurrentProcess(),
                    &mut count,
                )
            }
            .expect("a handle count");
            count
        };
        follow_input_desktop();
        let before = handles();
        for _ in 0..200 {
            assert_eq!(follow_input_desktop(), Follow::Same);
        }
        assert!(handles() < before + 100, "a handle per call is left open");
        assert!(!DesktopWatch::default().moved());
    }

    #[test]
    fn a_thread_moves_to_the_desktop_it_is_not_on_and_back() {
        use windows::Win32::System::StationsAndDesktops::{CreateDesktopW, DESKTOP_CONTROL_FLAGS};
        use windows::core::w;
        std::thread::spawn(|| {
            // SAFETY: the desktop made here is the thread's until it follows the input, and closed
            // after.
            unsafe {
                let other = CreateDesktopW(
                    w!("selkies-test"),
                    None,
                    None,
                    DESKTOP_CONTROL_FLAGS(0),
                    GENERIC_ALL,
                    None,
                )
                .expect("a desktop");
                SetThreadDesktop(other).expect("the thread on it");
                assert_eq!(follow_input_desktop(), Follow::Moved);
                assert_eq!(follow_input_desktop(), Follow::Same);
                CloseDesktop(other).expect("no thread is left on it");
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn what_windows_refused_is_said_as_it_is_known() {
        let lost = |closed| Lost { events: 3, closed };
        assert!(refusal(lost(true), 5).contains("desktop this process may not use"));
        assert!(refusal(lost(false), 5).contains("error 5"));
    }

    #[test]
    fn physical_layout_has_native_characters_and_real_modifiers() {
        let link = X11Link::connect(None).expect("Windows input connection");
        assert_eq!(link.keycode_range(), (8, 255));
        assert!(link.keysym_to_keycode(u32::from(b'a')) != 0);
        assert!(
            link.modifier_mapping()
                .unwrap()
                .contains(&(VK_LSHIFT.0 as u8))
        );
    }

    #[test]
    fn unicode_overlay_uses_scalar_values_not_virtual_keys() {
        assert_eq!(overlay_codepoint(0x10000e9), Some('é'));
        assert_eq!(overlay_codepoint(0x100ac00), Some('가'));
        assert_eq!(overlay_codepoint(0xe9), Some('é'));
        assert_eq!(overlay_codepoint(0x0101f600), Some('😀'));
        let pair: Vec<u16> = '😀'.encode_utf16(&mut [0u16; 2]).to_vec();
        assert_eq!(pair.len(), 2);
    }

    #[test]
    fn wheel_is_one_signed_pulse_per_notch() {
        let link = X11Link::connect(None).expect("Windows input connection");
        for (button, expected) in [(4u8, 120i32), (5, -120), (6, -120), (7, 120)] {
            link.fake_button(button, true);
            link.fake_button(button, false);
            let queued = queued(&link);
            assert_eq!(queued.len(), 1, "button {button} doubles its wheel");
            // SAFETY: a wheel event is of the mouse.
            let mouse = unsafe { native(queued[0]).Anonymous.mi };
            assert_eq!(mouse.mouseData as i32, expected);
        }
    }

    #[test]
    fn legacy_characters_decode_to_the_browser_script_not_the_numeric_codepoint() {
        assert_eq!(overlay_codepoint(0x06c6), Some('ф'));
        assert_eq!(overlay_codepoint(0x07e1), Some('α'));
        assert_eq!(overlay_codepoint(0x07f4), Some('τ'));
        assert_eq!(overlay_codepoint(0x0ce0), Some('א'));
        assert_eq!(overlay_codepoint(0x0101f600), Some('😀'));
    }

    #[test]
    fn every_named_key_is_indexed_not_only_present_in_the_conversion_helper() {
        let link = X11Link::connect(None).expect("Windows input connection");
        for keysym in [
            0xffe9, 0xffea, 0xfe03, 0xff7e, 0xffeb, 0xffec, 0xffbe, 0xffd5, 0xff95, 0xffaf, 0xff8d,
            0xff31, 0xff34, 0xff27, 0xff23, 0xff22, 0xff30, 0xff2a, 0x1008ff13,
        ] {
            assert_ne!(
                link.keysym_to_keycode(keysym),
                0,
                "unimplemented {keysym:#x}"
            );
        }
    }

    #[test]
    fn flush_accepts_an_empty_input_queue() {
        let link = X11Link::connect(None).expect("Windows input connection");
        assert!(link.flush_inputs().is_ok());
    }
}
