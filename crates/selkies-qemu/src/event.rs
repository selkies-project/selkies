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
//! alone wait for room.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;

/// Pixman's 32-bit little-endian xRGB format code used by QEMU.
pub const PIXMAN_X8R8G8B8: u32 = 0x2002_0888;
/// Pixman's 32-bit little-endian ARGB format code used by QEMU.
pub const PIXMAN_A8R8G8B8: u32 = 0x2002_8888;
/// Pixman's 32-bit BGRx format code, accepted by the inline conversion path.
pub const PIXMAN_B8G8R8X8: u32 = 0x2003_0888;
/// Pixman's 32-bit BGRA format code, accepted by the inline conversion path.
pub const PIXMAN_B8G8R8A8: u32 = 0x2003_8888;
/// Pixman's 32-bit RGBx format code, accepted by the inline conversion path.
pub const PIXMAN_R8G8B8X8: u32 = 0x2005_0888;
/// Pixman's 32-bit RGBA format code, accepted by the inline conversion path.
pub const PIXMAN_R8G8B8A8: u32 = 0x2005_8888;

/// Largest display side accepted from a peer.
pub const MAX_DISPLAY_SIDE: u32 = 16_384;
/// Maximum UTF-8 clipboard payload bridged in either direction (4 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;
/// UTF-8 plain text MIME type used by QEMU `org.qemu.Display1.Clipboard` and Wayland.
pub const CLIPBOARD_MIME_UTF8: &str = "text/plain;charset=utf-8";
/// QEMU selection id for the regular clipboard (`QEMU_CLIPBOARD_SELECTION_CLIPBOARD`).
pub const CLIPBOARD_SELECTION_CLIPBOARD: u32 = 0;
/// Maximum time a paste shortcut (`Ctrl+V` / `Cmd+V` / `Shift+Insert`) waits for an in-flight
/// host clipboard `Grab` to flush into QEMU before being released anyway.
pub(crate) const CLIPBOARD_PASTE_GATE_MAX: Duration = Duration::from_millis(80);

/// Tracks in-flight host-to-QEMU clipboard reads and queued `Grab` calls so a paste shortcut
/// arriving immediately after WebSocket clipboard sync waits for `Grab` to reach QEMU instead of
/// pasting stale content.
#[derive(Debug, Default)]
pub(crate) struct ClipboardSyncGate {
    in_flight: AtomicUsize,
    notify: Notify,
}

impl ClipboardSyncGate {
    /// Creates an idle gate.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Marks a Wayland clipboard pipe read in flight until the returned guard is dropped.
    pub(crate) fn begin_read(self: &Arc<Self>) -> ClipboardReadGuard {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        ClipboardReadGuard {
            gate: Arc::clone(self),
        }
    }

    /// Marks a host `SetText` event queued for QEMU `Grab` delivery. Call this before dropping
    /// the [`ClipboardReadGuard`] so there is no gap between pipe completion and QEMU dispatch.
    pub(crate) fn note_grab_queued(&self) {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
    }

    /// Marks a queued host `SetText` event flushed to QEMU (or dropped on channel failure) and
    /// wakes any waiting paste gate once no clipboard sync remains in flight.
    pub(crate) fn note_grab_flushed(&self) {
        let mut cur = self.in_flight.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_sub(1);
            match self.in_flight.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if next == 0 {
                        self.notify.notify_waiters();
                    }
                    break;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Whether a host clipboard read or QEMU `Grab` flush is currently in flight.
    pub(crate) fn is_busy(&self) -> bool {
        self.in_flight.load(Ordering::Acquire) > 0
    }

    /// Returns a future that resolves when the gate notifies waiters.
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }
}

/// RAII guard for an active Wayland clipboard pipe read registered on [`ClipboardSyncGate`].
pub(crate) struct ClipboardReadGuard {
    gate: Arc<ClipboardSyncGate>,
}

impl ClipboardReadGuard {
    pub(crate) fn gate(&self) -> &Arc<ClipboardSyncGate> {
        &self.gate
    }
}

impl Drop for ClipboardReadGuard {
    fn drop(&mut self) {
        self.gate.note_grab_flushed();
    }
}

const DISPLAY_QUEUE_CAPACITY: usize = 64;

/// A buffer damage rectangle `(x, y, width, height)`.
pub type Damage = (i32, i32, i32, i32);

/// Whether a pixman code has the native byte layout of Wayland XRGB or ARGB.
pub fn is_native_shm_format(format: u32) -> bool {
    matches!(format, PIXMAN_X8R8G8B8 | PIXMAN_A8R8G8B8)
}

/// Whether the inline converter supports this 32-bit pixman format.
pub fn is_supported_inline_format(format: u32) -> bool {
    matches!(
        format,
        PIXMAN_X8R8G8B8
            | PIXMAN_A8R8G8B8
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

/// A bidirectional clipboard update between Wayland and QEMU `org.qemu.Display1.Clipboard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// Set the selection's UTF-8 text content.
    SetText { selection: u32, text: String },
    /// Clear ownership of the selection.
    Clear { selection: u32 },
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
        width: i32,
        height: i32,
        hot_x: i32,
        hot_y: i32,
        data: Vec<u8>,
    },
    CursorPosition {
        x: i32,
        y: i32,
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
            | Self::Disable { console } => Some(*console),
            Self::CursorDefine { .. } | Self::CursorPosition { .. } => None,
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

    fn damage_mut(&mut self) -> Option<&mut Damage> {
        match self {
            Self::UpdateMap { damage, .. } | Self::UpdateDmabuf { damage, .. } => Some(damage),
            _ => None,
        }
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
        width: u32,
        height: u32,
    },
    DisableOutput {
        console: u32,
    },
    ReleasePointerButtons,
    ReleaseAll,
}

#[derive(Default)]
struct QueueState {
    events: VecDeque<DisplayEvent>,
    producers: usize,
    receiver_gone: bool,
}

impl QueueState {
    /// Keeps of a full queue what shows the newest state: a console's last scanout or disable
    /// and what came after it, its damage as one rectangle, and the last cursor. Inline updates
    /// stay, as nothing else holds their pixels.
    fn compact(&mut self) {
        let mut kept: VecDeque<DisplayEvent> = VecDeque::new();
        let mut replaced = Vec::new();
        let (mut shape, mut position) = (false, false);
        for event in self.events.drain(..).rev() {
            let stale = match &event {
                DisplayEvent::CursorDefine { .. } => std::mem::replace(&mut shape, true),
                DisplayEvent::CursorPosition { .. } => std::mem::replace(&mut position, true),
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
        if state.events.len() >= DISPLAY_QUEUE_CAPACITY {
            state.compact();
            if state.events.len() >= DISPLAY_QUEUE_CAPACITY
                && matches!(event, DisplayEvent::UpdateInline { .. })
            {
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
    fn stale_scanouts_and_their_damage_are_superseded() {
        let (tx, mut rx) = display_channel();
        assert!(tx.push(scanout(0, 4096)));
        assert!(tx.push(DisplayEvent::UpdateMap {
            console: 0,
            damage: (0, 0, 8, 8),
        }));
        assert!(tx.push(scanout(0, 12_288)));
        assert!(tx.push(DisplayEvent::CursorPosition {
            x: 2,
            y: 3,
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
        assert!(tx.push(DisplayEvent::CursorPosition {
            x: 0,
            y: 0,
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
