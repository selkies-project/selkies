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
//! their order. The cap applies only when no stale frame can be coalesced or shed.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, PoisonError};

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

    fn is_frame(&self) -> bool {
        self.console().is_some() && !matches!(self, Self::Disable { .. })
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
    },
    PointerRelative {
        console: u32,
        dx: f64,
        dy: f64,
        surface_width: u32,
        surface_height: u32,
        paired_with_absolute: bool,
    },
    RelativePointerAvailable(bool),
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
}

#[derive(Default)]
struct SharedQueue {
    state: Mutex<QueueState>,
    ready: Notify,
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
    /// Returns `false` only when all 64 slots hold non-droppable transitions. A rejected
    /// `ScanoutMap` is reported to QEMU so it can select its inline fallback.
    pub fn push(&self, event: DisplayEvent) -> bool {
        let mut state = self.shared.lock();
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
                state.events.push_back(event);
                drop(state);
                self.shared.ready.notify_one();
                return true;
            }
        }
        if state.events.len() == DISPLAY_QUEUE_CAPACITY {
            let Some(index) = state.events.iter().position(DisplayEvent::is_frame) else {
                return false;
            };
            state.events.remove(index);
        }
        state.events.push_back(event);
        drop(state);
        self.shared.ready.notify_one();
        true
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
        state.events.drain(..count).collect()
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
