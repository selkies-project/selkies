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
//! another. The one Windows keeps for itself this process may not use; where the service's helper
//! does (`secure_desktop`), it injects there what the queue holds. The virtual-key map uses the foreground window's keyboard layout because layouts are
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
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use super::pointer::WHEEL_NOTCH;
use super::windows_keys::{self, Physical};
use super::windows_queue::{Desktop, Event, Follow, Lost, Queue};
use crate::secure_desktop::client;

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
    /// Whether a digit or a sign is held as long as the page's key is, as a letter is, rather than
    /// typed whole as it goes down.
    fn holds_signs(&self) -> bool {
        false
    }
    /// Whether [`Self::turn_wheel`] turns it: a wheel that takes less than a notch.
    fn turns_wheel_in_fractions(&self) -> bool {
        false
    }
    /// Turn a wheel by `delta` 120ths of a notch, positive up or to the right.
    fn turn_wheel(&self, _horizontal: bool, _delta: i32) {}
    /// Whether only the pointer's and the keyboard's events reach the desktop that has the input, as
    /// where a helper injects them; a pen and the fingers are the pointer there.
    fn pointer_only(&self) -> bool {
        false
    }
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
    /// Whether a capital bound to a spare keycode wants Shift down for it, as where another
    /// machine binds the character once more, to a key of its own.
    fn shifts_bound_capitals(&self) -> bool {
        false
    }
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
    /// leaves, where `leaving` runs last.
    fn follow(&mut self, leaving: impl FnOnce()) -> Follow {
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
            leaving();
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

/// Attach the calling thread to the desktop that has the input: `GetCursorPos` and `SendInput` act
/// on the desktop of their thread, and Windows shows a sign-in, a locked
/// session, and an elevation prompt on one of their own.
pub fn follow_input_desktop() -> Follow {
    ATTACHED.with_borrow_mut(|desktop| desktop.follow(|| {}))
}

/// The name of the desktop Windows shows the sign-in, the locked session, and the prompt for
/// administrator rights on. A program cannot make another of that name where the input goes.
const SECURE: &str = "Winlogon";

/// Attach the calling thread to the desktop that has the input, and tell whether that is the one
/// Windows keeps for itself, which only a thread of SYSTEM's is let on.
pub fn follow_to_secure_desktop() -> bool {
    follow_to_secure_desktop_after(|| {})
}

/// [`follow_to_secure_desktop`], `leaving` running on the desktop the thread is attached to before it
/// is attached to another.
pub fn follow_to_secure_desktop_after(leaving: impl FnOnce()) -> bool {
    ATTACHED.with_borrow_mut(|desktop| desktop.follow(leaving)) != Follow::Closed
        // SAFETY: the call hands out the thread's desktop, which is not to be closed.
        && unsafe { GetThreadDesktop(GetCurrentThreadId()) }
            .ok()
            .and_then(desktop_name)
            .is_some_and(|name| {
                let name = String::from_utf16_lossy(&name);
                name.trim_end_matches('\0').eq_ignore_ascii_case(SECURE)
            })
}

/// Whether the input is on a desktop this process may not use, whatever desktop the calling thread
/// is on.
pub fn input_is_out_of_reach() -> bool {
    let access = DESKTOP_ACCESS_FLAGS(GENERIC_ALL);
    // SAFETY: the handle is closed at once.
    unsafe {
        OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access)
            .map(|desktop| CloseDesktop(desktop))
            .is_err()
    }
}

/// Sees the input move from one desktop to another, for the thread that looks for that.
#[derive(Default)]
pub struct DesktopWatch {
    closed: bool,
    /// The input was where the helper takes it (`secure_desktop`).
    helped: bool,
}

impl DesktopWatch {
    /// Follow the input; true where it moved, came back from a desktop this process may not use, or
    /// went to one where the helper takes it: the injecting thread then has keys to release there
    /// ([`XLink::flush`]).
    pub fn moved(&mut self) -> bool {
        let follow = follow_input_desktop();
        if follow == Follow::Closed {
            client::tell_unseen();
        }
        let back = std::mem::replace(&mut self.closed, follow == Follow::Closed);
        let helped = std::mem::replace(&mut self.helped, client::up()) != self.helped;
        let moved = follow == Follow::Moved || (back && follow == Follow::Same) || helped;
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
    /// It has AltGr: the right Alt key is a Control and an Alt, held for a character.
    altgr: bool,
    syms: HashMap<u8, Vec<u32>>,
    aliases: HashMap<u32, u8>,
    native: std::collections::HashSet<u8>,
}

/// The keyboard layout of the window in front; on the desktop Windows keeps for itself, whose
/// windows this process does not see, as the helper tells it.
pub fn foreground_layout() -> HKL {
    if let Some(layout) = client::layout() {
        return HKL(layout as *mut std::ffi::c_void);
    }
    // SAFETY: each call takes what the one before it gave, a missing window included.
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

/// What the key `vk` types under a layout, with the keys `held` and without Caps Lock, which a
/// keyboard reset turns off: `ToUnicodeEx`'s count and the first character. The call leaves the
/// keyboard's state as it is, a dead key's too.
fn typed(vk: u8, held: &[VIRTUAL_KEY], hkl: HKL) -> (i32, u16) {
    const KEEP_STATE: u32 = 4;
    let mut state = [0u8; 256];
    for key in held {
        state[key.0 as usize] = 0x80;
    }
    let mut text = [0u16; 4];
    // SAFETY: the state and the text are arrays of the sizes the calls are told.
    let count = unsafe {
        let scan = MapVirtualKeyExW(u32::from(vk), MAPVK_VK_TO_VSC, Some(hkl));
        ToUnicodeEx(
            u32::from(vk),
            scan,
            &state,
            &mut text,
            KEEP_STATE,
            Some(hkl),
        )
    };
    (count, text[0])
}

/// Read a layout's keys without promising XKB behavior that Windows does not share. What AltGr adds
/// is read only where the layout has it: Ctrl+Alt is a chord under any other.
fn read_layout(tag: usize) -> Layout {
    let hkl = HKL(tag as *mut std::ffi::c_void);
    let altgr = windows_keys::has_altgr(|vk| typed(vk, &[VK_CONTROL, VK_MENU], hkl));
    let mut result = Layout {
        tag,
        altgr,
        ..Default::default()
    };
    let characters = |vk, shift, altgr| {
        let held: &[VIRTUAL_KEY] = match (shift, altgr) {
            (false, false) => &[],
            (true, false) => &[VK_SHIFT],
            (false, true) => &[VK_CONTROL, VK_MENU],
            (true, true) => &[VK_CONTROL, VK_MENU, VK_SHIFT],
        };
        typed(vk, held, hkl)
    };
    for (vk, characters) in windows_keys::read_characters(altgr, characters) {
        result.syms.insert(vk, characters);
        result.native.insert(vk);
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
    /// Windows makes it a Control and an Alt, and lets go of the left Control key as it goes up.
    altgr: bool,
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
    /// The helper takes the input, as of the last flush.
    helped: AtomicBool,
    closed: AtomicBool,
    /// Nothing is injected: the queue keeps it.
    #[cfg(test)]
    keeps: AtomicBool,
}

/// The left Control key's number.
const LEFT_CONTROL: u8 = 0xa2;

/// The Control, Alt, and Windows keys, which make a shortcut of the key pressed with them.
const CHORD_KEYS: [u8; 6] = [LEFT_CONTROL, 0xa3, 0xa4, 0xa5, 0x5b, 0x5c];

impl X11Link {
    /// Start with the foreground window's layout and DPI-aware physical pixels.
    pub fn connect(_display: Option<&str>) -> Result<Self, String> {
        prepare_input_thread();
        Ok(Self {
            layout: Mutex::new(read_layout(foreground_layout().0 as usize)),
            queue: Mutex::new(Queue::default()),
            pressed: Mutex::new(HashMap::new()),
            moves: AtomicU64::new(INPUT_MOVES.load(Ordering::Acquire)),
            helped: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            #[cfg(test)]
            keeps: AtomicBool::new(false),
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
        #[cfg(test)]
        if self.keeps.load(Ordering::Relaxed) {
            return Ok(());
        }
        let moves = INPUT_MOVES.load(Ordering::Acquire);
        let moved = self.moves.swap(moves, Ordering::AcqRel) != moves
            || self.helped.load(Ordering::Relaxed) != client::up();
        let mut injector = Injector {
            error: 0,
            helped: &self.helped,
        };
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
             not run as SYSTEM, and no helper of the service's takes it there (--secure-desktop)"
        )
    } else {
        format!("{events} input events dropped: Windows refused them (error {error})")
    }
}

/// `SendInput` on the desktop the calling thread is attached to, or by the helper on the one Windows
/// keeps for itself.
struct Injector<'a> {
    /// The error of the last short write.
    error: u32,
    helped: &'a AtomicBool,
}

/// Inject `events` into the desktop the calling thread is attached to; how many were taken, and the
/// system's error, which means something where not all were.
pub fn send_input(events: &[Event]) -> (usize, u32) {
    let inputs: Vec<INPUT> = events.iter().copied().map(native).collect();
    // SAFETY: the inputs and the size of one are the structures the call reads.
    unsafe {
        let taken = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        (taken as usize, GetLastError().0)
    }
}

impl Desktop for Injector<'_> {
    fn send(&mut self, events: &[Event]) -> usize {
        if self.helped.load(Ordering::Relaxed) {
            return client::input(events);
        }
        let (taken, error) = send_input(events);
        if taken < events.len() {
            self.error = error;
        }
        taken
    }

    fn follow(&mut self) -> Follow {
        let own = follow_input_desktop();
        let helped = own == Follow::Closed && client::look();
        match (self.helped.swap(helped, Ordering::Relaxed), helped) {
            (true, true) => Follow::Same,
            (false, true) => Follow::Moved,
            (true, false) if own == Follow::Same => Follow::Moved,
            _ => own,
        }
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
        scan: if mapped == 0 || prefix == 0xe1 {
            scan
        } else {
            mapped
        },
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
        windows_keys::key_with(&layout.syms, keysym).unwrap_or(0)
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
    /// shortcut is the key its Latin letter or digit names, held as any other. AltGr is no key of a
    /// layout without it: it would be an Alt, which opens the window's menu as it is let go for the
    /// character, and the menu takes the character.
    fn fake_key(&self, keycode: u8, down: bool) {
        let mut pressed = self.pressed.lock().unwrap_or_else(|e| e.into_inner());
        if !down && let Some(key) = pressed.remove(&keycode) {
            if let Some(release) = key.release {
                self.enqueue(release);
            }
            // A Control the client holds goes on.
            if key.altgr && pressed.contains_key(&LEFT_CONTROL) {
                let layout = HKL(key.tag as *mut std::ffi::c_void);
                self.enqueue(key_press(LEFT_CONTROL, layout));
            }
            return;
        }
        drop(pressed);
        self.sync_layout();
        let layout = self.layout.lock().unwrap_or_else(|e| e.into_inner());
        let symbols = layout.syms.get(&keycode).cloned().unwrap_or_default();
        let keysym = symbols.first().copied().unwrap_or(0);
        let code = if keycode == windows_keys::ALTGR && !layout.altgr {
            None
        } else if layout.native.contains(&keycode) {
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
            altgr: layout.altgr
                && code.is_some_and(|code| [0xa5, windows_keys::ALTGR].contains(&code)),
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
        let notch = WHEEL_NOTCH;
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

    /// A game looks at which keys are down, and misses one that is up again at once.
    fn holds_signs(&self) -> bool {
        true
    }

    fn turns_wheel_in_fractions(&self) -> bool {
        true
    }

    fn turn_wheel(&self, horizontal: bool, delta: i32) {
        self.enqueue(Event::Wheel { horizontal, delta });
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

    /// The pointer's image comes with the capture, and from nowhere else.
    fn cursor_image(&self) -> Result<XCursorImage, String> {
        Err("a capture hands out the pointer's image on Windows".into())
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

    fn pointer_only(&self) -> bool {
        client::up()
    }

    /// The virtual screen's size; none where the helper takes the input, which carries no pen.
    fn kernel_pen_screen(&self) -> Option<(u16, u16)> {
        if self.pointer_only() {
            return None;
        }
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
    use crate::input::x11_keyboard::XTestKeyboard;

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

    /// `(virtual key, extended, down)` of the key events queued, which are all.
    fn queued_keys(link: &X11Link) -> Vec<(u8, bool, bool)> {
        queued(link)
            .into_iter()
            .map(|event| match event {
                Event::Key {
                    vk, extended, down, ..
                } => (vk, extended, down),
                other => panic!("a key event, not {other:?}"),
            })
            .collect()
    }

    /// The one of [`queued_keys`].
    fn queued_key(link: &X11Link) -> (u8, bool, bool) {
        match queued_keys(link)[..] {
            [key] => key,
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
    fn altgr_is_pressed_where_the_layout_has_it_and_alt_everywhere() {
        let link = X11Link::connect(None).expect("Windows input connection");
        for (keysym, altgr, presses) in [
            (0xfe03, true, true),
            (0xfe03, false, false),
            (0xff7e, true, true),
            (0xff7e, false, false),
            (0xffea, true, true),
            (0xffea, false, true),
        ] {
            link.layout.lock().unwrap().altgr = altgr;
            let code = link.keysym_to_keycode(keysym);
            link.fake_key(code, true);
            link.fake_key(code, false);
            let expected = [true, false].map(|down| (0xa5, true, down));
            let expected = if presses { &expected[..] } else { &[] };
            assert_eq!(queued_keys(&link), expected, "{keysym:#x}, AltGr {altgr}");
        }
    }

    /// The shim over a link that keeps what it is told, whose layout has `@` with Shift on the 2 key,
    /// or with AltGr on the Q.
    fn shim(altgr: bool) -> XTestKeyboard<X11Link> {
        let link = X11Link::connect(None).expect("Windows input connection");
        link.keeps.store(true, Ordering::Relaxed);
        let mut layout = link.layout.lock().unwrap();
        layout.altgr = altgr;
        let (at, void) = (u32::from(b'@'), 0x00ff_ffff);
        layout.syms.retain(|_, row| !row.contains(&at));
        let rows = if altgr {
            [(b'2', [0x32, 0x22, 0]), (b'Q', [0x71, 0x51, at])]
        } else {
            [(b'2', [0x32, at, void]), (b'Q', [0x71, 0x51, void])]
        };
        for (vk, row) in rows {
            layout.syms.insert(vk, row.to_vec());
            layout.native.insert(vk);
        }
        drop(layout);
        XTestKeyboard::new(link)
    }

    /// What Windows is told as a page with a German keyboard types `a`, the character of `sign` with
    /// AltGr down, and `b`.
    fn between_a_and_b(altgr: bool, sign: u32) -> Vec<Event> {
        const ALTGR: u32 = 0xfe03;
        let mut keyboard = shim(altgr);
        let altgr = keyboard.link().keysym_to_keycode(ALTGR);
        for keysym in [u32::from(b'a'), sign, u32::from(b'b')] {
            let level = keysym == sign;
            if level {
                keyboard.link().fake_key(altgr, true);
            }
            let held = [ALTGR];
            keyboard
                .press(keysym, true, &held[..usize::from(level)])
                .unwrap();
            keyboard.release(keysym).unwrap();
            if level {
                keyboard.link().fake_key(altgr, false);
            }
        }
        let events = queued(keyboard.link());
        let letter = |events: &[Event], letter| {
            assert!(
                matches!(events, [Event::Key { vk: a, down: true, .. }, Event::Key { vk: b, down: false, .. }]
                    if (*a, *b) == (letter, letter)),
                "{events:?}"
            );
        };
        let (a, rest) = events.split_at(2);
        let (sign, b) = rest.split_at(rest.len() - 2);
        letter(a, b'A');
        letter(b, b'B');
        sign.to_vec()
    }

    /// `(virtual key, down)` of key events.
    fn keys(events: &[Event]) -> Vec<(u8, bool)> {
        events
            .iter()
            .map(|event| match event {
                Event::Key { vk, down, .. } => (*vk, *down),
                other => panic!("a key event, not {other:?}"),
            })
            .collect()
    }

    /// The key that has it is pressed with what that layout wants, and no Alt goes down and up alone
    /// before it, which would open the window's menu.
    #[test]
    fn a_character_typed_with_altgr_is_the_key_of_the_hosts_layout() {
        let at = u32::from(b'@');
        assert_eq!(
            keys(&between_a_and_b(false, at)),
            [(0xa0, true), (b'2', true), (b'2', false), (0xa0, false)]
        );
        assert_eq!(
            keys(&between_a_and_b(true, at)),
            [(0xa5, true), (b'Q', true), (b'Q', false), (0xa5, false)]
        );
    }

    #[test]
    fn a_character_typed_with_altgr_that_the_layout_lacks_is_text() {
        // The Vietnamese dong, which neither layout has.
        let text = [true, false].map(|down| Event::Unicode { unit: 0x20ab, down });
        assert_eq!(between_a_and_b(false, 0x0100_20ab), text);
        let events = between_a_and_b(true, 0x0100_20ab);
        let lifted = events.iter().position(|event| *event == text[0]).unwrap();
        assert_eq!(events[lifted..lifted + 2], text);
        assert_eq!(keys(&events[..lifted]), [(0xa5, true), (0xa5, false)]);
    }

    /// The layouts Windows brings, read by its own call: a German one and a US one.
    #[test]
    fn what_altgr_types_is_read_from_the_layouts_of_windows() {
        let read = |name| {
            // SAFETY: the layout is this process's alone, and is let go of once it is read.
            unsafe {
                let hkl = LoadKeyboardLayoutW(name, KLF_NOTELLSHELL).expect("a layout");
                let layout = read_layout(hkl.0 as usize);
                let _ = UnloadKeyboardLayout(hkl);
                layout
            }
        };
        let german = read(windows::core::w!("00000407"));
        let us = read(windows::core::w!("00000409"));
        if german.syms.get(&0xba) == us.syms.get(&0xba) {
            eprintln!("skipped: every layout is the same one here, as Wine has it");
            return;
        }
        assert!(german.altgr);
        for (keysym, vk) in [(0x40, b'Q'), (0x20ac, b'E'), (0x7b, b'7'), (0x5c, 0xdb)] {
            let row = german.syms.get(&vk).expect("a key with characters");
            assert_eq!(row[2], keysym, "{keysym:#x}: {row:x?}");
            assert_eq!(windows_keys::key_with(&german.syms, keysym), Some(vk));
        }
        assert!(!us.altgr);
        assert_eq!(us.syms[&b'Q'][..2], [0x71, 0x51]);
        assert_eq!(windows_keys::key_with(&us.syms, 0x40), Some(b'2'));
        assert_eq!(windows_keys::key_with(&us.syms, 0x20ac), None);
    }

    /// Windows lets go of the left Control key with AltGr.
    #[test]
    fn a_control_held_through_altgr_stays_down() {
        for (altgr, again) in [(true, &[(0xa2, true)][..]), (false, &[])] {
            let link = X11Link::connect(None).expect("Windows input connection");
            link.layout.lock().unwrap().altgr = altgr;
            for (key, down) in [(0xa2, true), (0xa5, true), (0xa5, false)] {
                link.fake_key(key, down);
            }
            let pressed = [(0xa2, true), (0xa5, true), (0xa5, false)];
            assert_eq!(keys(&queued(&link)), [&pressed, again].concat());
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
    fn pause_is_not_pressed_as_the_left_control_key() {
        let link = X11Link::connect(None).expect("Windows input connection");
        link.fake_key(link.keysym_to_keycode(0xff13), true);
        let pause = Event::Key {
            vk: 0x13,
            scan: 0x45,
            extended: false,
            down: true,
        };
        assert_eq!(queued(&link), [pause]);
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
        assert_eq!(row[..2], [u32::from(b'a'), u32::from(b'A')]);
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
    fn a_wheel_turns_by_less_than_a_notch() {
        let link = X11Link::connect(None).expect("Windows input connection");
        assert!(link.turns_wheel_in_fractions());
        link.turn_wheel(false, -7);
        link.turn_wheel(true, 30);
        let turned: Vec<(u32, u32)> = queued(&link)
            .into_iter()
            .map(|event| {
                // SAFETY: a wheel event is of the mouse.
                let mouse = unsafe { native(event).Anonymous.mi };
                (mouse.dwFlags.0, mouse.mouseData)
            })
            .collect();
        assert_eq!(
            turned,
            [
                (MOUSEEVENTF_WHEEL.0, (-7i32) as u32),
                (MOUSEEVENTF_HWHEEL.0, 30)
            ]
        );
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
