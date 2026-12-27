// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Events and the bounded, latest-frame queue joining QEMU to Wayland.
//!
//! A producer never waits for a slow compositor. Consecutive scanouts for one console supersede
//! older ones, including their subsequent damage, while cursor and disable transitions retain
//! their order. At the cap the queue keeps each console's newest state and all its damage, so no
//! pixel that changed goes unannounced. Inline updates carry pixels nothing else holds: they
//! alone wait for room, which there is for so many events and for so many bytes of pixels.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;

use crate::agent::protocol::{Copied, Kind};

// Pixman's codes of the 32-bit formats QEMU sends (`PIXMAN_FORMAT`: bits, order, and the bits of
// each channel). Each names its channels from a pixel's highest byte down, so in memory the last
// one comes first.

/// Blue, green, red, unused in memory.
pub const PIXMAN_X8R8G8B8: u32 = 0x2002_0888;
/// Blue, green, red, alpha in memory.
pub const PIXMAN_A8R8G8B8: u32 = 0x2002_8888;
/// Red, green, blue, unused in memory.
pub const PIXMAN_X8B8G8R8: u32 = 0x2003_0888;
/// Red, green, blue, alpha in memory.
pub const PIXMAN_A8B8G8R8: u32 = 0x2003_8888;
/// Unused, red, green, blue in memory.
pub const PIXMAN_B8G8R8X8: u32 = 0x2008_0888;
/// Alpha, red, green, blue in memory.
pub const PIXMAN_B8G8R8A8: u32 = 0x2008_8888;
/// Unused, blue, green, red in memory.
pub const PIXMAN_R8G8B8X8: u32 = 0x2009_0888;
/// Alpha, blue, green, red in memory.
pub const PIXMAN_R8G8B8A8: u32 = 0x2009_8888;

/// Largest display side accepted from a peer.
pub const MAX_DISPLAY_SIDE: u32 = 16_384;
/// The most text QEMU's own clipboard carries in either direction (4 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;
/// UTF-8 plain text MIME type used by QEMU `org.qemu.Display1.Clipboard` and Wayland.
pub const CLIPBOARD_MIME_UTF8: &str = "text/plain;charset=utf-8";
/// QEMU selection id for the regular clipboard (`QEMU_CLIPBOARD_SELECTION_CLIPBOARD`).
pub const CLIPBOARD_SELECTION_CLIPBOARD: u32 = 0;

const DISPLAY_QUEUE_CAPACITY: usize = 64;
/// The most bytes of pixels the queue holds, but for one event with more: a guest that redraws a
/// large screen faster than it is shown would have the host keep every state of it.
const DISPLAY_QUEUE_BYTES: usize = 64 * 1024 * 1024;

/// A buffer damage rectangle `(x, y, width, height)`.
pub type Damage = (i32, i32, i32, i32);

/// Whether a pixman code has the native byte layout of Wayland XRGB or ARGB.
pub fn is_native_shm_format(format: u32) -> bool {
    matches!(format, PIXMAN_X8R8G8B8 | PIXMAN_A8R8G8B8)
}

/// Bytes to the left of the console in a shared framebuffer row.
///
/// A packed 32-bit image fills the row, so its byte offset starts the first row even
/// when a header before the pixels takes up only part of a stride.
pub(crate) fn scanout_left_bytes(offset: u32, width: u32, stride: u32) -> u32 {
    if width.checked_mul(4) == Some(stride) {
        0
    } else {
        offset % stride
    }
}

/// Whether the inline converter supports this 32-bit pixman format.
pub fn is_supported_inline_format(format: u32) -> bool {
    matches!(
        format,
        PIXMAN_X8R8G8B8
            | PIXMAN_A8R8G8B8
            | PIXMAN_X8B8G8R8
            | PIXMAN_A8B8G8R8
            | PIXMAN_B8G8R8X8
            | PIXMAN_B8G8R8A8
            | PIXMAN_R8G8B8X8
            | PIXMAN_R8G8B8A8
    )
}

/// QEMU `org.qemu.Display1.MultiTouch.SendEvent` contact transition kinds (`QemuMultiTouchKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum TouchKind {
    Begin = 0,
    Update = 1,
    End = 2,
    Cancel = 3,
}

/// A clipboard update between Wayland and the guest, either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// Set the selection's UTF-8 text content.
    SetText { selection: u32, text: String },
    /// Set the selection to a picture, which the guest's agent alone carries.
    SetPicture { selection: u32, picture: Copied },
    /// Clear ownership of the selection.
    Clear { selection: u32 },
}

impl ClipboardEvent {
    /// The update that gives `selection` what was copied, or clears it.
    pub fn of(selection: u32, copied: Option<Copied>) -> Self {
        match copied {
            Some(copied) if copied.kind != Kind::Text => Self::SetPicture {
                selection,
                picture: copied,
            },
            Some(copied) => match String::from_utf8(copied.data.into()) {
                Ok(text) => Self::SetText { selection, text },
                Err(_) => Self::Clear { selection },
            },
            None => Self::Clear { selection },
        }
    }

    /// Its selection, and what the selection has after it.
    pub fn into_copied(self) -> (u32, Option<Copied>) {
        match self {
            Self::SetText { selection, text } => {
                let (kind, data) = (Kind::Text, text.into());
                (selection, Some(Copied { kind, data }))
            }
            Self::SetPicture { selection, picture } => (selection, Some(picture)),
            Self::Clear { selection } => (selection, None),
        }
    }
}

/// A display or cursor transition produced by a QEMU listener.
#[derive(Debug)]
pub enum DisplayEvent {
    ScanoutMap {
        console: u32,
        fd: OwnedFd,
        backing_id: (u64, u64),
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        damage: Option<Damage>,
    },
    UpdateMap {
        console: u32,
        damage: Damage,
    },
    ScanoutInline {
        console: u32,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        data: Vec<u8>,
    },
    UpdateInline {
        console: u32,
        damage: Damage,
        stride: u32,
        format: u32,
        data: Vec<u8>,
    },
    ScanoutDmabuf {
        console: u32,
        fds: Vec<OwnedFd>,
        offsets: Vec<u32>,
        strides: Vec<u32>,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        backing_width: u32,
        backing_height: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    },
    UpdateDmabuf {
        console: u32,
        damage: Damage,
    },
    CursorDefine {
        console: u32,
        width: i32,
        height: i32,
        hot_x: i32,
        hot_y: i32,
        data: Vec<u8>,
    },
    CursorVisible {
        console: u32,
        visible: bool,
    },
    Disable {
        console: u32,
    },
}

impl DisplayEvent {
    fn console(&self) -> Option<u32> {
        match self {
            Self::ScanoutMap { console, .. }
            | Self::UpdateMap { console, .. }
            | Self::ScanoutInline { console, .. }
            | Self::UpdateInline { console, .. }
            | Self::ScanoutDmabuf { console, .. }
            | Self::UpdateDmabuf { console, .. }
            | Self::CursorDefine { console, .. }
            | Self::CursorVisible { console, .. }
            | Self::Disable { console } => Some(*console),
        }
    }

    fn is_scanout(&self) -> bool {
        matches!(
            self,
            Self::ScanoutMap { .. } | Self::ScanoutInline { .. } | Self::ScanoutDmabuf { .. }
        )
    }

    fn is_update_for(&self, console: u32) -> bool {
        self.console() == Some(console)
            && matches!(
                self,
                Self::UpdateMap { .. } | Self::UpdateInline { .. } | Self::UpdateDmabuf { .. }
            )
    }

    /// The rectangle of an update whose pixels are elsewhere.
    fn damage(&self) -> Option<Damage> {
        match self {
            Self::UpdateMap { damage, .. } | Self::UpdateDmabuf { damage, .. } => Some(*damage),
            _ => None,
        }
    }

    /// The bytes of the pixels it carries itself.
    fn pixel_bytes(&self) -> usize {
        match self {
            Self::ScanoutInline { data, .. }
            | Self::UpdateInline { data, .. }
            | Self::CursorDefine { data, .. } => data.len(),
            _ => 0,
        }
    }

    fn damage_mut(&mut self) -> Option<&mut Damage> {
        match self {
            Self::UpdateMap { damage, .. } | Self::UpdateDmabuf { damage, .. } => Some(damage),
            _ => None,
        }
    }
}

/// What a console is asked to be: the screen its picture is shown on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    /// Pixels per inch, or 0 where nothing says.
    pub dpi: u32,
    /// In millihertz, or 0 where nothing says.
    pub refresh: u32,
}

impl Screen {
    /// The size in millimetres, which tells a guest how far to scale itself; 0 by 0 where the
    /// density is unknown. In whole centimetres, as the monitor QEMU describes has them and cuts
    /// the rest off, which makes a small screen look denser than it is: KDE scales by 1.05 for it.
    /// A screen of 96 DPI or fewer is rounded up, as no desktop scales itself down.
    pub fn millimetres(&self) -> (u16, u16) {
        let length = |pixels: u32| {
            let dpi = u64::from(self.dpi) * 100;
            let rest = match self.dpi {
                0..=96 => dpi.saturating_sub(1),
                _ => dpi / 2,
            };
            (u64::from(pixels) * 254 + rest)
                .checked_div(dpi)
                .map_or(0, |length| u16::try_from(length * 10).unwrap_or(u16::MAX))
        };
        (length(self.width), length(self.height))
    }
}

/// Keyboard, pointer, touch, and resize input produced by Wayland.
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    Key {
        console: u32,
        evdev_code: u32,
        pressed: bool,
    },
    PointerAbsolute {
        console: u32,
        x: f64,
        y: f64,
        surface_width: u32,
        surface_height: u32,
        enter: bool,
        /// The movement behind it, where the compositor reports that too. The position stops at
        /// the output's edge and this does not, so a guest in relative mode follows it.
        delta: Option<(f64, f64)>,
    },
    PointerRelative {
        console: u32,
        dx: f64,
        dy: f64,
        surface_width: u32,
        surface_height: u32,
    },
    PointerButton {
        console: u32,
        linux_button: u32,
        pressed: bool,
    },
    PointerAxis {
        console: u32,
        vertical: i32,
        horizontal: i32,
    },
    Touch {
        console: u32,
        kind: TouchKind,
        slot: u64,
        x: f64,
        y: f64,
        surface_width: u32,
        surface_height: u32,
    },
    Resize {
        console: u32,
        screen: Screen,
    },
    DisableOutput {
        console: u32,
    },
    ReleasePointerButtons,
    ReleaseAll,
    /// The host's clipboard changed. It travels among the keys, so that one pressed after a copy
    /// reaches the guest after it.
    Clipboard(ClipboardEvent),
}

#[derive(Default)]
struct QueueState {
    events: VecDeque<DisplayEvent>,
    producers: usize,
    receiver_gone: bool,
}

impl QueueState {
    /// Whether `event` is one too many, or its pixels are.
    fn is_full_for(&self, event: &DisplayEvent) -> bool {
        let held: usize = self.events.iter().map(DisplayEvent::pixel_bytes).sum();
        let more = event.pixel_bytes();
        self.events.len() >= DISPLAY_QUEUE_CAPACITY
            || (held > 0 && more > 0 && held + more > DISPLAY_QUEUE_BYTES)
    }

    /// Keeps of a full queue what shows the newest state: a console's last scanout or disable
    /// and what came after it, its damage as one rectangle, and its last cursor. Inline updates
    /// stay, as nothing else holds their pixels.
    fn compact(&mut self) {
        let mut kept: VecDeque<DisplayEvent> = VecDeque::new();
        let mut replaced = Vec::new();
        let (mut shapes, mut visible) = (Vec::new(), Vec::new());
        for event in self.events.drain(..).rev() {
            let stale = match &event {
                DisplayEvent::CursorDefine { console, .. } => seen(&mut shapes, *console),
                DisplayEvent::CursorVisible { console, .. } => seen(&mut visible, *console),
                _ => replaced.contains(&event.console()),
            };
            if stale {
                continue;
            }
            if let Some(damage) = event.damage()
                && let Some(newer) = kept
                    .iter_mut()
                    .filter(|newer| newer.console() == event.console())
                    .find_map(DisplayEvent::damage_mut)
            {
                *newer = union(*newer, damage);
                continue;
            }
            if event.is_scanout() || matches!(event, DisplayEvent::Disable { .. }) {
                replaced.push(event.console());
            }
            kept.push_front(event);
        }
        self.events = kept;
    }
}

/// Whether `console` was in `consoles`, where it is afterwards.
fn seen(consoles: &mut Vec<u32>, console: u32) -> bool {
    let before = consoles.contains(&console);
    if !before {
        consoles.push(console);
    }
    before
}

/// The smallest rectangle holding both.
fn union(a: Damage, b: Damage) -> Damage {
    let (x, y) = (a.0.min(b.0), a.1.min(b.1));
    let right = a.0.saturating_add(a.2).max(b.0.saturating_add(b.2));
    let bottom = a.1.saturating_add(a.3).max(b.1.saturating_add(b.3));
    (x, y, right.saturating_sub(x), bottom.saturating_sub(y))
}

#[derive(Default)]
struct SharedQueue {
    state: Mutex<QueueState>,
    ready: Notify,
    room: Notify,
}

/// The non-blocking producer side of the display queue.
pub struct DisplaySender {
    shared: Arc<SharedQueue>,
}

impl Clone for DisplaySender {
    fn clone(&self) -> Self {
        self.shared.lock().producers += 1;
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for DisplaySender {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.producers = state.producers.saturating_sub(1);
        let closed = state.producers == 0;
        drop(state);
        if closed {
            self.shared.ready.notify_waiters();
        }
    }
}

/// The receiving side of the display queue, consumed by one Wayland session.
pub struct DisplayReceiver {
    shared: Arc<SharedQueue>,
}

/// Creates a bounded display queue. Stale frames are coalesced before the cap is reached.
pub fn display_channel() -> (DisplaySender, DisplayReceiver) {
    let shared = Arc::new(SharedQueue::default());
    shared.lock().producers = 1;
    (
        DisplaySender {
            shared: Arc::clone(&shared),
        },
        DisplayReceiver { shared },
    )
}

impl DisplaySender {
    /// Enqueues a frame or cursor event without waiting.
    ///
    /// Returns `false` when the receiver is gone, or for an inline update in a full queue. A
    /// rejected `ScanoutMap` is reported to QEMU so it can select its inline fallback.
    pub fn push(&self, event: DisplayEvent) -> bool {
        self.try_push(event).is_ok()
    }

    /// Enqueues an event, waiting for room; `false` once the receiver is gone.
    pub async fn push_waiting(&self, mut event: DisplayEvent) -> bool {
        loop {
            let room = self.shared.room.notified();
            event = match self.try_push(event) {
                Ok(()) => return true,
                Err(event) => event,
            };
            if self.shared.lock().receiver_gone {
                return false;
            }
            room.await;
        }
    }

    fn try_push(&self, event: DisplayEvent) -> Result<(), DisplayEvent> {
        let mut state = self.shared.lock();
        if state.receiver_gone {
            return Err(event);
        }
        if event.is_scanout() {
            let console = event.console().unwrap_or(0);
            let superseded = state.events.iter().rposition(|candidate| {
                candidate.is_scanout() && candidate.console() == Some(console)
            });
            if let Some(index) = superseded
                && state
                    .events
                    .range(index + 1..)
                    .all(|candidate| candidate.is_update_for(console))
            {
                state.events.truncate(index);
            }
        }
        if state.is_full_for(&event) {
            state.compact();
            if state.is_full_for(&event) && matches!(event, DisplayEvent::UpdateInline { .. }) {
                return Err(event);
            }
        }
        state.events.push_back(event);
        drop(state);
        self.shared.ready.notify_one();
        Ok(())
    }
}

impl DisplayReceiver {
    /// Receives the oldest queued event, or `None` after every producer is dropped.
    pub async fn recv(&mut self) -> Option<DisplayEvent> {
        loop {
            let notified = self.shared.ready.notified();
            {
                let mut state = self.shared.lock();
                if let Some(event) = state.events.pop_front() {
                    self.shared.room.notify_waiters();
                    return Some(event);
                }
                if state.producers == 0 {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// Applies all events available now, up to `limit`, without awaiting.
    pub fn drain_now(&mut self, limit: usize) -> Vec<DisplayEvent> {
        let mut state = self.shared.lock();
        let count = limit.min(state.events.len());
        self.shared.room.notify_waiters();
        state.events.drain(..count).collect()
    }
}

impl Drop for DisplayReceiver {
    fn drop(&mut self) {
        self.shared.lock().receiver_gone = true;
        self.shared.room.notify_waiters();
    }
}

trait QueueLock {
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState>;
}

impl QueueLock for SharedQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanout(console: u32, offset: u32) -> DisplayEvent {
        DisplayEvent::ScanoutMap {
            console,
            fd: std::fs::File::open("/dev/null").unwrap().into(),
            backing_id: (1, 2),
            offset,
            width: 64,
            height: 64,
            stride: 256,
            format: PIXMAN_X8R8G8B8,
            damage: None,
        }
    }

    #[test]
    fn a_screen_is_as_large_as_its_density_makes_it() {
        let screen = |dpi| Screen {
            width: 3840,
            height: 2160,
            dpi,
            refresh: 60_000,
        };
        assert_eq!(screen(96).millimetres(), (1020, 580));
        assert_eq!(screen(192).millimetres(), (510, 290));
        assert_eq!(screen(0).millimetres(), (0, 0));
        assert_eq!(screen(1).millimetres(), (u16::MAX, 54_870));
    }

    #[test]
    fn stale_scanouts_and_their_damage_are_superseded() {
        let (tx, mut rx) = display_channel();
        assert!(tx.push(scanout(0, 4096)));
        assert!(tx.push(DisplayEvent::UpdateMap {
            console: 0,
            damage: (0, 0, 8, 8),
        }));
        assert!(tx.push(scanout(0, 12_288)));
        assert!(tx.push(DisplayEvent::CursorVisible {
            console: 0,
            visible: true,
        }));
        let events = rx.drain_now(8);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            DisplayEvent::ScanoutMap { offset: 12_288, .. }
        ));
    }

    #[test]
    fn console_and_cursor_boundaries_prevent_coalescing() {
        let (tx, mut rx) = display_channel();
        assert!(tx.push(scanout(0, 0)));
        assert!(tx.push(scanout(1, 0)));
        assert!(tx.push(scanout(0, 8192)));
        assert!(tx.push(DisplayEvent::CursorVisible {
            console: 0,
            visible: false,
        }));
        assert!(tx.push(scanout(0, 16_384)));
        let events = rx.drain_now(8);
        assert_eq!(events.len(), 5);
        assert!(matches!(
            events[2],
            DisplayEvent::ScanoutMap {
                console: 0,
                offset: 8192,
                ..
            }
        ));
    }

    #[test]
    fn a_full_queue_keeps_the_scanout_and_every_damaged_pixel() {
        let (tx, mut rx) = display_channel();
        assert!(tx.push(scanout(0, 4096)));
        for row in 0..200 {
            assert!(tx.push(DisplayEvent::UpdateMap {
                console: 0,
                damage: (0, row, 8, 1),
            }));
        }
        let events = rx.drain_now(usize::MAX);
        assert!(events.len() <= DISPLAY_QUEUE_CAPACITY);
        assert!(matches!(
            events[0],
            DisplayEvent::ScanoutMap { offset: 4096, .. }
        ));
        for row in 0..200 {
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    DisplayEvent::UpdateMap { damage: (0, y, 8, h), .. }
                        if (*y..*y + *h).contains(&row)
                )),
                "row {row} was damaged and is in no queued update"
            );
        }
    }

    #[test]
    fn a_full_queue_takes_what_the_other_console_and_the_cursor_do() {
        let (tx, mut rx) = display_channel();
        let update = |console| DisplayEvent::UpdateMap {
            console,
            damage: (0, 0, 8, 8),
        };
        let shape = |hot_x| DisplayEvent::CursorDefine {
            console: 0,
            width: 1,
            height: 1,
            hot_x,
            hot_y: 0,
            data: vec![0; 4],
        };
        for _ in 0..DISPLAY_QUEUE_CAPACITY {
            assert!(tx.push(update(0)));
        }
        assert!(tx.push(update(1)));
        for hot_x in 0..100 {
            assert!(tx.push(shape(hot_x)));
        }
        assert!(tx.push(scanout(1, 4096)));
        assert!(tx.push(update(1)));
        assert!(tx.push(DisplayEvent::Disable { console: 0 }));
        for _ in 0..DISPLAY_QUEUE_CAPACITY {
            assert!(tx.push(update(1)));
        }
        let events = rx.drain_now(usize::MAX);
        assert!(events.len() <= DISPLAY_QUEUE_CAPACITY);
        let last = |wanted: fn(&DisplayEvent) -> bool| events.iter().rposition(wanted);
        assert!(matches!(
            events[last(|e| matches!(e, DisplayEvent::CursorDefine { .. })).unwrap()],
            DisplayEvent::CursorDefine { hot_x: 99, .. }
        ));
        assert!(last(|e| matches!(e, DisplayEvent::Disable { console: 0 })).is_some());
        let shown = last(|e| matches!(e, DisplayEvent::ScanoutMap { console: 1, .. })).unwrap();
        assert!(last(|e| matches!(e, DisplayEvent::UpdateMap { console: 1, .. })).unwrap() > shown);
    }

    #[test]
    fn a_full_queue_refuses_an_inline_update_rather_than_losing_another() {
        let (tx, mut rx) = display_channel();
        let update = |row| DisplayEvent::UpdateInline {
            console: 0,
            damage: (0, row, 1, 1),
            stride: 4,
            format: PIXMAN_X8R8G8B8,
            data: vec![0; 4],
        };
        let accepted = (0..200).filter(|&row| tx.push(update(row))).count();
        assert_eq!(rx.drain_now(usize::MAX).len(), accepted);
    }

    #[test]
    fn pixels_nobody_takes_are_bounded_and_the_newest_picture_is_not_refused() {
        const MIB: usize = 1024 * 1024;
        let (tx, mut rx) = display_channel();
        let update = |mib: usize| DisplayEvent::UpdateInline {
            console: 0,
            damage: (0, 0, 1, 1),
            stride: 4,
            format: PIXMAN_X8R8G8B8,
            data: vec![0; mib * MIB],
        };
        let picture = || DisplayEvent::ScanoutInline {
            console: 0,
            width: 1,
            height: 1,
            stride: 4,
            format: PIXMAN_X8R8G8B8,
            data: vec![0; 40 * MIB],
        };
        let pointer = || DisplayEvent::CursorVisible {
            console: 0,
            visible: true,
        };
        let held = |tx: &DisplaySender| {
            let state = tx.shared.lock();
            state.events.iter().map(DisplayEvent::pixel_bytes).sum()
        };
        // One larger than the bound goes alone.
        assert!(tx.push(update(100)));
        assert!(!tx.push(update(1)));
        assert_eq!(rx.drain_now(8).len(), 1);

        let taken = (0..200).filter(|_| tx.push(update(16))).count();
        assert_eq!(taken * 16 * MIB, DISPLAY_QUEUE_BYTES);
        for _ in 0..50 {
            assert!(tx.push(picture()) && tx.push(pointer()));
            let held: usize = held(&tx);
            assert!(held <= DISPLAY_QUEUE_BYTES + 40 * MIB, "{held} bytes");
        }
        let events = rx.drain_now(64);
        let last = events.iter().rfind(|event| event.is_scanout());
        assert!(matches!(last, Some(DisplayEvent::ScanoutInline { .. })));
    }

    #[tokio::test]
    async fn an_inline_update_waits_for_room_and_not_for_a_receiver_that_left() {
        let (tx, mut rx) = display_channel();
        let update = || DisplayEvent::UpdateInline {
            console: 0,
            damage: (0, 0, 1, 1),
            stride: 4,
            format: PIXMAN_X8R8G8B8,
            data: vec![0; 4],
        };
        while tx.push(update()) {}
        let waiting = tokio::spawn({
            let tx = tx.clone();
            async move {
                (
                    tx.push_waiting(update()).await,
                    tx.push_waiting(update()).await,
                )
            }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        assert!(rx.recv().await.is_some());
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(rx);
        assert_eq!(waiting.await.unwrap(), (true, false));
    }

    #[tokio::test]
    async fn receiver_ends_after_all_producers_drop() {
        let (tx, mut rx) = display_channel();
        let clone = tx.clone();
        assert!(clone.push(scanout(0, 0)));
        drop(tx);
        drop(clone);
        assert!(rx.recv().await.is_some());
        assert!(rx.recv().await.is_none());
    }
}
