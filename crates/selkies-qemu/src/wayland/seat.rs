// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `wl_seat` keyboard, pointer, high-resolution wheel, relative-pointer, and multi-touch input.
//!
//! Absolute and relative motion coalesce only when adjacent and for the same console. Discrete
//! keys, buttons, wheel events, touch endpoints, and resize transitions retain chronological order
//! through the bounded channel and its ordered overflow queue.

use std::collections::{HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;

use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::time::Instant;
use wayland_client::protocol::wl_keyboard::{self, KeymapFormat, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_touch::{self, WlTouch};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::{
    self, ZwpRelativePointerV1,
};

use crate::event::{CLIPBOARD_PASTE_GATE_MAX, ClipboardSyncGate, InputEvent, TouchKind};
use crate::wayland::surface::WaylandState;

const INPUT_BACKLOG: usize = 512;
const EVDEV_KEY_LEFTCTRL: u32 = 29;
const EVDEV_KEY_LEFTSHIFT: u32 = 42;
const EVDEV_KEY_V: u32 = 47;
const EVDEV_KEY_RIGHTSHIFT: u32 = 54;
const EVDEV_KEY_RIGHTCTRL: u32 = 97;
const EVDEV_KEY_INSERT: u32 = 110;
const EVDEV_KEY_LEFTMETA: u32 = 125;
const EVDEV_KEY_RIGHTMETA: u32 = 126;
/// Standard XKB depressed modifier bits delivered by `wl_keyboard::Event::Modifiers`.
const XKB_MOD_SHIFT: u32 = 1 << 0;
const XKB_MOD_CTRL: u32 = 1 << 2;
const XKB_MOD_MOD4: u32 = 1 << 6;
/// Upper bound on XKB v1 keymap text read from `wl_keyboard::Event::Keymap` to resolve `v`.
const MAX_KEYMAP_BYTES: usize = 256 * 1024;

/// Ordered, bounded staging for input produced while the D-Bus input channel is full or while a
/// `Ctrl+V` / `Cmd+V` press waits briefly for an in-flight host clipboard `Grab` to flush.
#[derive(Debug, Default)]
pub(crate) struct InputOutbox {
    events: VecDeque<InputEvent>,
    paste_gate_deadline: Option<Instant>,
}

impl InputOutbox {
    pub(crate) fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub(crate) fn arm_paste_gate(&mut self, deadline: Instant) {
        if self.paste_gate_deadline.is_none() {
            self.paste_gate_deadline = Some(deadline);
        }
    }

    pub(crate) fn paste_gate_deadline(&self) -> Option<Instant> {
        self.paste_gate_deadline
    }

    pub(crate) fn paste_gate_active(
        &mut self,
        sync_gate: Option<&ClipboardSyncGate>,
        now: Instant,
    ) -> bool {
        let Some(deadline) = self.paste_gate_deadline else {
            return false;
        };
        if now >= deadline || !sync_gate.is_some_and(ClipboardSyncGate::is_busy) {
            self.paste_gate_deadline = None;
            return false;
        }
        true
    }

    pub(crate) fn emit(&mut self, sender: &mpsc::Sender<InputEvent>, event: InputEvent) {
        if self.paste_gate_deadline.is_some() {
            self.stage(event);
            return;
        }
        self.flush(sender);
        if self.events.is_empty() {
            match sender.try_send(event) {
                Ok(()) => return,
                Err(TrySendError::Closed(_)) => return,
                Err(TrySendError::Full(event)) => {
                    self.stage(event);
                    return;
                }
            }
        }
        self.stage(event);
    }

    pub(crate) fn flush(&mut self, sender: &mpsc::Sender<InputEvent>) -> usize {
        if self.paste_gate_deadline.is_some() {
            return 0;
        }
        let mut sent = 0;
        while let Some(event) = self.events.pop_front() {
            match sender.try_send(event) {
                Ok(()) => sent += 1,
                Err(TrySendError::Full(event)) => {
                    self.events.push_front(event);
                    break;
                }
                Err(TrySendError::Closed(_)) => {
                    self.events.clear();
                    break;
                }
            }
        }
        sent
    }

    pub(crate) fn flush_with_permit(
        &mut self,
        permit: mpsc::Permit<'_, InputEvent>,
        sender: &mpsc::Sender<InputEvent>,
    ) {
        if self.paste_gate_deadline.is_some() {
            return;
        }
        if let Some(event) = self.events.pop_front() {
            permit.send(event);
        }
        self.flush(sender);
    }

    fn stage(&mut self, event: InputEvent) {
        if self
            .events
            .back_mut()
            .is_some_and(|last| merge_motion(last, &event))
        {
            return;
        }
        if self.events.len() == INPUT_BACKLOG {
            if is_motion(&event) {
                return;
            }
            if let Some(pos) = self.events.iter().position(is_motion) {
                self.events.remove(pos);
            } else {
                self.events.pop_front();
            }
        }
        self.events.push_back(event);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.events.len()
    }
}

fn is_motion(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::PointerAbsolute { .. }
            | InputEvent::PointerRelative { .. }
            | InputEvent::Touch {
                kind: TouchKind::Update,
                ..
            }
    )
}

fn merge_motion(last: &mut InputEvent, next: &InputEvent) -> bool {
    match (last, next) {
        (
            InputEvent::PointerAbsolute {
                console: last_console,
                x: last_x,
                y: last_y,
                surface_width: last_width,
                surface_height: last_height,
                enter: false,
                delta: last_delta,
            },
            InputEvent::PointerAbsolute {
                console,
                x,
                y,
                surface_width,
                surface_height,
                enter: false,
                delta,
            },
        ) if *last_console == *console && last_delta.is_some() == delta.is_some() => {
            if let (Some(last), Some(next)) = (last_delta, delta) {
                *last = (last.0 + next.0, last.1 + next.1);
            }
            *last_x = *x;
            *last_y = *y;
            *last_width = *surface_width;
            *last_height = *surface_height;
            true
        }
        (
            InputEvent::PointerRelative {
                console: last_console,
                dx: last_dx,
                dy: last_dy,
                surface_width: last_width,
                surface_height: last_height,
            },
            InputEvent::PointerRelative {
                console,
                dx,
                dy,
                surface_width,
                surface_height,
            },
        ) if *last_console == *console
            && *last_width == *surface_width
            && *last_height == *surface_height =>
        {
            *last_dx += *dx;
            *last_dy += *dy;
            true
        }
        (
            InputEvent::Touch {
                console: last_console,
                kind: TouchKind::Update,
                slot: last_slot,
                x: last_x,
                y: last_y,
                surface_width: last_width,
                surface_height: last_height,
            },
            InputEvent::Touch {
                console,
                kind: TouchKind::Update,
                slot,
                x,
                y,
                surface_width,
                surface_height,
            },
        ) if *last_console == *console && *last_slot == *slot => {
            *last_x = *x;
            *last_y = *y;
            *last_width = *surface_width;
            *last_height = *surface_height;
            true
        }
        _ => false,
    }
}

/// Active multi-touch contact tracked across `wl_touch` `down`/`motion`/`up`/`cancel`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ActiveTouch {
    console: u32,
    is_toplevel: bool,
    x: f64,
    y: f64,
}

/// Pending absolute pointer motion staged within the current `wl_pointer.frame`.
#[derive(Debug, Clone, Copy)]
struct PendingAbsoluteMotion {
    console: u32,
    x: f64,
    y: f64,
    surface_width: u32,
    surface_height: u32,
}

/// Wheel, pointer-frame motion deduplication, fractional-detent, and active touch state for one seat.
#[derive(Debug)]
pub(crate) struct SeatInputState {
    vertical_120: i32,
    horizontal_120: i32,
    continuous_vertical: f64,
    continuous_horizontal: f64,
    frame_vertical: i32,
    frame_horizontal: i32,
    frame_continuous_vertical: f64,
    frame_continuous_horizontal: f64,
    frame_discrete: bool,
    frame_had_absolute: bool,
    frame_emitted_relative: bool,
    frame_absolute: Option<PendingAbsoluteMotion>,
    frame_relative: Option<(f64, f64)>,
    touches: HashMap<i32, ActiveTouch>,
    ctrl_left: bool,
    ctrl_right: bool,
    meta_left: bool,
    meta_right: bool,
    shift_left: bool,
    shift_right: bool,
    /// Depressed modifier mask from `wl_keyboard::Event::Modifiers`, keeping modifier state
    /// accurate when Ctrl/Meta/Shift is already held across focus enter.
    mods_depressed: u32,
    /// Evdev keycode mapped to keysym `v` in the active XKB keymap (defaults to US QWERTY `47`).
    paste_v_code: u32,
}

impl Default for SeatInputState {
    fn default() -> Self {
        Self {
            vertical_120: 0,
            horizontal_120: 0,
            continuous_vertical: 0.0,
            continuous_horizontal: 0.0,
            frame_vertical: 0,
            frame_horizontal: 0,
            frame_continuous_vertical: 0.0,
            frame_continuous_horizontal: 0.0,
            frame_discrete: false,
            frame_had_absolute: false,
            frame_emitted_relative: false,
            frame_absolute: None,
            frame_relative: None,
            touches: HashMap::new(),
            ctrl_left: false,
            ctrl_right: false,
            meta_left: false,
            meta_right: false,
            shift_left: false,
            shift_right: false,
            mods_depressed: 0,
            paste_v_code: EVDEV_KEY_V,
        }
    }
}

impl SeatInputState {
    fn record_key(&mut self, evdev_code: u32, pressed: bool) {
        match evdev_code {
            EVDEV_KEY_LEFTCTRL => {
                self.ctrl_left = pressed;
                if !pressed && !self.ctrl_right {
                    self.mods_depressed &= !XKB_MOD_CTRL;
                }
            }
            EVDEV_KEY_RIGHTCTRL => {
                self.ctrl_right = pressed;
                if !pressed && !self.ctrl_left {
                    self.mods_depressed &= !XKB_MOD_CTRL;
                }
            }
            EVDEV_KEY_LEFTMETA => {
                self.meta_left = pressed;
                if !pressed && !self.meta_right {
                    self.mods_depressed &= !XKB_MOD_MOD4;
                }
            }
            EVDEV_KEY_RIGHTMETA => {
                self.meta_right = pressed;
                if !pressed && !self.meta_left {
                    self.mods_depressed &= !XKB_MOD_MOD4;
                }
            }
            EVDEV_KEY_LEFTSHIFT => {
                self.shift_left = pressed;
                if !pressed && !self.shift_right {
                    self.mods_depressed &= !XKB_MOD_SHIFT;
                }
            }
            EVDEV_KEY_RIGHTSHIFT => {
                self.shift_right = pressed;
                if !pressed && !self.shift_left {
                    self.mods_depressed &= !XKB_MOD_SHIFT;
                }
            }
            _ => {}
        }
    }

    fn record_modifiers(&mut self, mods_depressed: u32) {
        self.mods_depressed = mods_depressed;
    }

    fn set_paste_v_code(&mut self, code: Option<u32>) {
        self.paste_v_code = code.unwrap_or(EVDEV_KEY_V);
    }

    fn clear_modifiers(&mut self) {
        self.ctrl_left = false;
        self.ctrl_right = false;
        self.meta_left = false;
        self.meta_right = false;
        self.shift_left = false;
        self.shift_right = false;
        self.mods_depressed = 0;
    }

    fn ctrl_or_meta_held(&self) -> bool {
        self.ctrl_left
            || self.ctrl_right
            || self.meta_left
            || self.meta_right
            || (self.mods_depressed & (XKB_MOD_CTRL | XKB_MOD_MOD4)) != 0
    }

    fn shift_held(&self) -> bool {
        self.shift_left || self.shift_right || (self.mods_depressed & XKB_MOD_SHIFT) != 0
    }

    /// Whether pressing `evdev_code` initiates a clipboard paste shortcut (`Ctrl+V`, `Cmd+V`, or
    /// `Shift+Insert`) using the active keymap's `v` keycode.
    fn is_paste_trigger(&self, evdev_code: u32, pressed: bool) -> bool {
        if !pressed {
            return false;
        }
        (evdev_code == self.paste_v_code && self.ctrl_or_meta_held())
            || (evdev_code == EVDEV_KEY_INSERT && self.shift_held())
    }
    fn note_pointer_enter(&mut self) {
        self.frame_had_absolute = true;
        self.frame_emitted_relative = false;
        self.frame_absolute = None;
        self.frame_relative = None;
    }

    fn record_absolute_motion(
        &mut self,
        console: u32,
        x: f64,
        y: f64,
        surface_width: u32,
        surface_height: u32,
    ) {
        if self.frame_emitted_relative {
            return;
        }
        self.frame_had_absolute = true;
        self.frame_absolute = Some(PendingAbsoluteMotion {
            console,
            x,
            y,
            surface_width,
            surface_height,
        });
    }

    fn record_relative_motion(&mut self, dx: f64, dy: f64) {
        let position_gone = self.frame_had_absolute && self.frame_absolute.is_none();
        if position_gone || (dx == 0.0 && dy == 0.0) {
            return;
        }
        match &mut self.frame_relative {
            Some((rx, ry)) => {
                *rx += dx;
                *ry += dy;
            }
            None => self.frame_relative = Some((dx, dy)),
        }
    }

    /// Extracts pending motion before a discrete pointer event (such as a button press) while
    /// preserving per-frame suppression flags until `wl_pointer.frame` so a trailing opposite-kind
    /// motion event in the same frame cannot double-deliver movement.
    fn take_pending_motion(
        &mut self,
        console: u32,
        surface_width: u32,
        surface_height: u32,
    ) -> Option<InputEvent> {
        if let Some(abs) = self.frame_absolute.take() {
            return Some(InputEvent::PointerAbsolute {
                console: abs.console,
                x: abs.x,
                y: abs.y,
                surface_width: abs.surface_width,
                surface_height: abs.surface_height,
                enter: false,
                delta: self.frame_relative.take(),
            });
        }
        if !self.frame_had_absolute
            && let Some((dx, dy)) = self.frame_relative.take()
            && (dx != 0.0 || dy != 0.0)
        {
            self.frame_emitted_relative = true;
            return Some(InputEvent::PointerRelative {
                console,
                dx,
                dy,
                surface_width,
                surface_height,
            });
        }
        None
    }

    fn finish_pointer_frame(
        &mut self,
        console: u32,
        surface_width: u32,
        surface_height: u32,
    ) -> (Option<InputEvent>, Option<InputEvent>) {
        let motion = self.take_pending_motion(console, surface_width, surface_height);
        self.frame_had_absolute = false;
        self.frame_emitted_relative = false;
        self.frame_absolute = None;
        self.frame_relative = None;
        let axis = self.take_axis(console);
        (motion, axis)
    }

    fn axis_120(&mut self, axis: wl_pointer::Axis, value: i32) {
        self.frame_discrete = true;
        match axis {
            wl_pointer::Axis::VerticalScroll => {
                self.vertical_120 = self.vertical_120.saturating_add(value);
                let detents = self.vertical_120 / 120;
                self.vertical_120 %= 120;
                self.frame_vertical = self.frame_vertical.saturating_sub(detents);
            }
            wl_pointer::Axis::HorizontalScroll => {
                self.horizontal_120 = self.horizontal_120.saturating_add(value);
                let detents = self.horizontal_120 / 120;
                self.horizontal_120 %= 120;
                self.frame_horizontal = self.frame_horizontal.saturating_add(detents);
            }
            _ => {}
        }
    }

    fn axis_discrete(&mut self, axis: wl_pointer::Axis, value: i32) {
        self.frame_discrete = true;
        match axis {
            wl_pointer::Axis::VerticalScroll => {
                self.frame_vertical = self.frame_vertical.saturating_sub(value);
            }
            wl_pointer::Axis::HorizontalScroll => {
                self.frame_horizontal = self.frame_horizontal.saturating_add(value);
            }
            _ => {}
        }
    }

    fn axis_continuous(&mut self, axis: wl_pointer::Axis, value: f64) {
        match axis {
            wl_pointer::Axis::VerticalScroll => self.frame_continuous_vertical += value,
            wl_pointer::Axis::HorizontalScroll => self.frame_continuous_horizontal += value,
            _ => {}
        }
    }

    fn take_axis(&mut self, console: u32) -> Option<InputEvent> {
        const CONTINUOUS_STEP: f64 = 10.0;
        let (vertical, horizontal) = if self.frame_discrete {
            self.continuous_vertical = 0.0;
            self.continuous_horizontal = 0.0;
            (self.frame_vertical, self.frame_horizontal)
        } else {
            self.continuous_vertical += self.frame_continuous_vertical;
            self.continuous_horizontal += self.frame_continuous_horizontal;
            let vertical = (self.continuous_vertical / CONTINUOUS_STEP).trunc() as i32;
            let horizontal = (self.continuous_horizontal / CONTINUOUS_STEP).trunc() as i32;
            self.continuous_vertical -= f64::from(vertical) * CONTINUOUS_STEP;
            self.continuous_horizontal -= f64::from(horizontal) * CONTINUOUS_STEP;
            (-vertical, horizontal)
        };
        self.frame_vertical = 0;
        self.frame_horizontal = 0;
        self.frame_continuous_vertical = 0.0;
        self.frame_continuous_horizontal = 0.0;
        self.frame_discrete = false;
        (vertical != 0 || horizontal != 0).then_some(InputEvent::PointerAxis {
            console,
            vertical,
            horizontal,
        })
    }

    fn reset_pointer(&mut self) {
        self.vertical_120 = 0;
        self.horizontal_120 = 0;
        self.continuous_vertical = 0.0;
        self.continuous_horizontal = 0.0;
        self.frame_vertical = 0;
        self.frame_horizontal = 0;
        self.frame_continuous_vertical = 0.0;
        self.frame_continuous_horizontal = 0.0;
        self.frame_discrete = false;
        self.frame_had_absolute = false;
        self.frame_emitted_relative = false;
        self.frame_absolute = None;
        self.frame_relative = None;
    }
}

/// Selects unaccelerated relative deltas when present, with accelerated deltas as fallback.
pub(crate) fn relative_delta(
    dx: f64,
    dy: f64,
    unaccelerated_x: f64,
    unaccelerated_y: f64,
) -> (f64, f64) {
    if unaccelerated_x != 0.0 || unaccelerated_y != 0.0 {
        (unaccelerated_x, unaccelerated_y)
    } else {
        (dx, dy)
    }
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _connection: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            let pointer = capabilities.contains(wl_seat::Capability::Pointer);
            if pointer && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(queue, ()));
                state.ensure_relative_pointer(queue);
            } else if !pointer && let Some(pointer) = state.pointer.take() {
                if let Some(relative) = state.relative_pointer.take() {
                    relative.destroy();
                }
                pointer.release();
                state.pointer_leave();
                state.emit_input(InputEvent::ReleasePointerButtons);
            }

            let keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
            if keyboard && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(queue, ()));
            } else if !keyboard && let Some(keyboard) = state.keyboard.take() {
                keyboard.release();
                state.seat_state.clear_modifiers();
                state.emit_input(InputEvent::ReleaseAll);
            }

            let touch = capabilities.contains(wl_seat::Capability::Touch);
            if touch && state.touch.is_none() {
                state.touch = Some(seat.get_touch(queue, ()));
            } else if !touch && let Some(touch) = state.touch.take() {
                touch.release();
                state.cancel_all_touches();
            }
        }
    }
}

impl WaylandState {
    fn pointer_leave(&mut self) {
        self.pointer_enter_serial = None;
        self.seat_state.reset_pointer();
    }

    fn keyboard_leave(&mut self) {
        self.seat_state.clear_modifiers();
        self.emit_input(InputEvent::ReleaseAll);
    }

    fn flush_pointer_motion(&mut self) {
        let console = self.pointer_console;
        let (surface_width, surface_height) = self.pointer_surface_dimensions(console);
        if let Some(motion) =
            self.seat_state
                .take_pending_motion(console, surface_width, surface_height)
        {
            self.emit_input(motion);
        }
    }

    fn handle_pointer_motion(
        &mut self,
        console: u32,
        x: f64,
        y: f64,
        surface_width: u32,
        surface_height: u32,
    ) {
        if self.has_pointer_frame {
            self.seat_state
                .record_absolute_motion(console, x, y, surface_width, surface_height);
        } else {
            self.emit_input(InputEvent::PointerAbsolute {
                console,
                x,
                y,
                surface_width,
                surface_height,
                enter: false,
                delta: None,
            });
        }
    }

    fn handle_relative_motion(&mut self, dx: f64, dy: f64) {
        if self.has_pointer_frame {
            self.seat_state.record_relative_motion(dx, dy);
        } else if dx != 0.0 || dy != 0.0 {
            let console = self.pointer_console;
            let (surface_width, surface_height) = self.pointer_surface_dimensions(console);
            self.emit_input(InputEvent::PointerRelative {
                console,
                dx,
                dy,
                surface_width,
                surface_height,
            });
        }
    }

    fn flush_pointer_frame(&mut self) {
        let console = self.pointer_console;
        let (surface_width, surface_height) = self.pointer_surface_dimensions(console);
        let (motion, axis) =
            self.seat_state
                .finish_pointer_frame(console, surface_width, surface_height);
        if let Some(motion) = motion {
            self.emit_input(motion);
        }
        if let Some(axis) = axis {
            self.emit_input(axis);
        }
    }

    fn cancel_all_touches(&mut self) {
        let active: Vec<(i32, ActiveTouch)> = self.seat_state.touches.drain().collect();
        for (id, touch) in active {
            if let Ok(slot) = u64::try_from(id) {
                let (_, _, surface_width, surface_height) =
                    self.map_surface_coords(touch.console, touch.is_toplevel, touch.x, touch.y);
                self.emit_input(InputEvent::Touch {
                    console: touch.console,
                    kind: TouchKind::Cancel,
                    slot,
                    x: touch.x,
                    y: touch.y,
                    surface_width,
                    surface_height,
                });
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _keyboard: &WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                if let Some(console) = state.surface_console(&surface) {
                    state.keyboard_console = console;
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(key_state),
                ..
            } => {
                let pressed = match key_state {
                    wl_keyboard::KeyState::Pressed => true,
                    wl_keyboard::KeyState::Released => false,
                    _ => return,
                };
                state.seat_state.record_key(key, pressed);
                if state.seat_state.is_paste_trigger(key, pressed)
                    && state
                        .clipboard_sync
                        .as_deref()
                        .is_some_and(ClipboardSyncGate::is_busy)
                {
                    state
                        .input_outbox
                        .arm_paste_gate(Instant::now() + CLIPBOARD_PASTE_GATE_MAX);
                }
                state.emit_input(InputEvent::Key {
                    console: state.keyboard_console,
                    evdev_code: key,
                    pressed,
                });
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                state.seat_state.record_modifiers(mods_depressed);
            }
            wl_keyboard::Event::Leave { .. } => state.keyboard_leave(),
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if matches!(format, WEnum::Value(KeymapFormat::XkbV1)) {
                    state
                        .seat_state
                        .set_paste_v_code(read_xkb_v_evdev_code(fd, size));
                } else {
                    drop(fd);
                }
            }
            _ => {}
        }
    }
}

/// Reads an XKB v1 keymap `memfd` from offset 0 without perturbing any shared file offset and
/// resolves the evdev keycode mapped to keysym `v`.
fn read_xkb_v_evdev_code(fd: OwnedFd, size: u32) -> Option<u32> {
    let cap = usize::try_from(size).ok()?.min(MAX_KEYMAP_BYTES);
    if cap == 0 {
        return None;
    }
    let file = std::fs::File::from(fd);
    let mut buf = vec![0u8; cap];
    let mut total = 0usize;
    while total < cap {
        let Ok(n) = file.read_at(&mut buf[total..], u64::try_from(total).ok()?) else {
            break;
        };
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    // Strip trailing NUL byte included in XKB v1 keymap buffers.
    while buf.last() == Some(&0) {
        buf.pop();
    }
    let text = std::str::from_utf8(&buf).ok()?;
    parse_xkb_v_evdev_code(text)
}

/// Resolves the Linux evdev keycode (`xkb_keycode - 8`) bound to the base keysym `v` in an XKB v1
/// text keymap, supporting non-QWERTY layouts such as Dvorak (`<AB09> = 60` -> `52`) and Colemak
/// without adding a native `libxkbcommon` dependency.
fn parse_xkb_v_evdev_code(keymap: &str) -> Option<u32> {
    let mut codes: HashMap<&str, u32> = HashMap::new();
    let mut aliases: Vec<(&str, &str)> = Vec::new();
    let mut in_keycodes = false;
    let mut in_symbols = false;

    for raw_line in keymap.lines() {
        let line = raw_line.trim();
        if line.starts_with("xkb_keycodes") {
            in_keycodes = true;
            in_symbols = false;
            continue;
        }
        if line.starts_with("xkb_symbols") {
            in_keycodes = false;
            in_symbols = true;
            // Resolve any recorded keycode aliases once before scanning symbols.
            for (alias, target) in aliases.drain(..) {
                if let Some(&code) = codes.get(target) {
                    codes.entry(alias).or_insert(code);
                }
            }
            continue;
        }
        if line.starts_with("xkb_") {
            in_keycodes = false;
            in_symbols = false;
            continue;
        }

        if in_keycodes {
            if let Some(rest) = line.strip_prefix("alias") {
                if let Some((lhs, rhs)) = rest.split_once('=')
                    && let (Some(a), Some(b)) =
                        (extract_xkb_key_name(lhs), extract_xkb_key_name(rhs))
                {
                    aliases.push((a, b));
                }
            } else if let Some((lhs, rhs)) = line.split_once('=')
                && let Some(name) = extract_xkb_key_name(lhs)
                && let Ok(code) = rhs.trim().trim_end_matches(';').trim().parse::<u32>()
            {
                codes.insert(name, code);
            }
        } else if in_symbols
            && let Some(rest) = line.strip_prefix("key")
            && rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '<')
            && let Some((name, after_name)) = extract_xkb_key_name_and_rest(rest)
            && let Some(first_sym) = extract_first_xkb_keysym(after_name)
            && first_sym == "v"
        {
            return codes.get(name).and_then(|&xkb| xkb.checked_sub(8));
        }
    }
    None
}

fn extract_xkb_key_name(text: &str) -> Option<&str> {
    let start = text.find('<')?;
    let end = text[start + 1..].find('>')?;
    Some(&text[start + 1..start + 1 + end])
}

fn extract_xkb_key_name_and_rest(text: &str) -> Option<(&str, &str)> {
    let start = text.find('<')?;
    let end = text[start + 1..].find('>')?;
    let name = &text[start + 1..start + 1 + end];
    let rest = &text[start + 2 + end..];
    Some((name, rest))
}

fn extract_first_xkb_keysym(text: &str) -> Option<&str> {
    let open = text.find('[')?;
    let close = text[open + 1..].find(']')?;
    let inner = &text[open + 1..open + 1 + close];
    let first = inner.split(',').next()?.trim();
    (!first.is_empty()).then_some(first)
}

impl Dispatch<WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _pointer: &WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                let Some((console, is_toplevel)) = state.surface_target(&surface) else {
                    return;
                };
                state.pointer_console = console;
                state.pointer_surface_is_toplevel = is_toplevel;
                state.pointer_enter_serial = Some(serial);
                state.apply_cursor();
                let (x, y, surface_width, surface_height) =
                    state.map_surface_coords(console, is_toplevel, surface_x, surface_y);
                if state.has_pointer_frame {
                    state.seat_state.note_pointer_enter();
                }
                state.emit_input(InputEvent::PointerAbsolute {
                    console,
                    x,
                    y,
                    surface_width,
                    surface_height,
                    enter: true,
                    delta: None,
                });
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let console = state.pointer_console;
                let (x, y, surface_width, surface_height) = state.map_surface_coords(
                    console,
                    state.pointer_surface_is_toplevel,
                    surface_x,
                    surface_y,
                );
                state.handle_pointer_motion(console, x, y, surface_width, surface_height);
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(button_state),
                ..
            } => {
                let pressed = match button_state {
                    wl_pointer::ButtonState::Pressed => true,
                    wl_pointer::ButtonState::Released => false,
                    _ => return,
                };
                state.flush_pointer_motion();
                state.emit_input(InputEvent::PointerButton {
                    console: state.pointer_console,
                    linux_button: button,
                    pressed,
                });
            }
            wl_pointer::Event::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            } => {
                state.seat_state.axis_120(axis, value120);
                if !state.has_pointer_frame {
                    state.flush_pointer_frame();
                }
            }
            wl_pointer::Event::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
            } => {
                state.seat_state.axis_discrete(axis, discrete);
                if !state.has_pointer_frame {
                    state.flush_pointer_frame();
                }
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => {
                state.seat_state.axis_continuous(axis, value);
                if !state.has_pointer_frame {
                    state.flush_pointer_frame();
                }
            }
            wl_pointer::Event::Frame => state.flush_pointer_frame(),
            wl_pointer::Event::Leave { .. } => state.pointer_leave(),
            _ => {}
        }
    }
}

impl Dispatch<WlTouch, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _touch: &WlTouch,
        event: wl_touch::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_touch::Event::Down {
                surface, id, x, y, ..
            } => {
                let Some((console, is_toplevel)) = state.surface_target(&surface) else {
                    return;
                };
                let Ok(slot) = u64::try_from(id) else {
                    return;
                };
                state.pointer_console = console;
                let (x, y, surface_width, surface_height) =
                    state.map_surface_coords(console, is_toplevel, x, y);
                state.seat_state.touches.insert(
                    id,
                    ActiveTouch {
                        console,
                        is_toplevel,
                        x,
                        y,
                    },
                );
                state.emit_input(InputEvent::Touch {
                    console,
                    kind: TouchKind::Begin,
                    slot,
                    x,
                    y,
                    surface_width,
                    surface_height,
                });
            }
            wl_touch::Event::Motion { id, x, y, .. } => {
                let Ok(slot) = u64::try_from(id) else {
                    return;
                };
                let Some((console, is_toplevel)) = state
                    .seat_state
                    .touches
                    .get(&id)
                    .map(|active| (active.console, active.is_toplevel))
                else {
                    return;
                };
                let (x, y, surface_width, surface_height) =
                    state.map_surface_coords(console, is_toplevel, x, y);
                if let Some(active) = state.seat_state.touches.get_mut(&id) {
                    active.x = x;
                    active.y = y;
                }
                state.emit_input(InputEvent::Touch {
                    console,
                    kind: TouchKind::Update,
                    slot,
                    x,
                    y,
                    surface_width,
                    surface_height,
                });
            }
            wl_touch::Event::Up { id, .. } => {
                let Ok(slot) = u64::try_from(id) else {
                    return;
                };
                let Some(active) = state.seat_state.touches.remove(&id) else {
                    return;
                };
                let (_, _, surface_width, surface_height) = state.map_surface_coords(
                    active.console,
                    active.is_toplevel,
                    active.x,
                    active.y,
                );
                state.emit_input(InputEvent::Touch {
                    console: active.console,
                    kind: TouchKind::End,
                    slot,
                    x: active.x,
                    y: active.y,
                    surface_width,
                    surface_height,
                });
            }
            wl_touch::Event::Cancel => state.cancel_all_touches(),
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _pointer: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        {
            let (dx, dy) = relative_delta(dx, dy, dx_unaccel, dy_unaccel);
            state.handle_relative_motion(dx, dy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_resolution_wheel_accumulates_and_ignores_duplicate_continuous_data() {
        let mut state = SeatInputState::default();
        state.axis_120(wl_pointer::Axis::VerticalScroll, -60);
        assert!(state.take_axis(0).is_none());
        state.axis_120(wl_pointer::Axis::VerticalScroll, -60);
        state.axis_continuous(wl_pointer::Axis::VerticalScroll, -15.0);
        assert_eq!(
            state.take_axis(0),
            Some(InputEvent::PointerAxis {
                console: 0,
                vertical: 1,
                horizontal: 0,
            })
        );
        state.axis_120(wl_pointer::Axis::HorizontalScroll, 240);
        assert_eq!(
            state.take_axis(1),
            Some(InputEvent::PointerAxis {
                console: 1,
                vertical: 0,
                horizontal: 2,
            })
        );
    }

    #[test]
    fn continuous_wheel_is_the_fallback() {
        let mut state = SeatInputState::default();
        state.axis_continuous(wl_pointer::Axis::VerticalScroll, 15.0);
        state.axis_continuous(wl_pointer::Axis::HorizontalScroll, 10.0);
        assert_eq!(
            state.take_axis(0),
            Some(InputEvent::PointerAxis {
                console: 0,
                vertical: -1,
                horizontal: 1,
            })
        );
    }

    #[test]
    fn relative_motion_prefers_unaccelerated_deltas() {
        assert_eq!(relative_delta(2.0, 3.0, 5.5, -4.25), (5.5, -4.25));
        assert_eq!(relative_delta(2.0, -3.0, 0.0, 0.0), (2.0, -3.0));
    }

    #[test]
    fn pointer_focus_changes_do_not_release_held_keys() {
        let (sender, mut receiver) = mpsc::channel(4);
        let mut state = WaylandState::new(2, sender, None);
        state.emit_input(InputEvent::Key {
            console: 0,
            evdev_code: 30,
            pressed: true,
        });
        state.pointer_leave();
        state.pointer_console = 1;
        assert_eq!(state.keyboard_console, 0);
        assert!(matches!(
            receiver.try_recv(),
            Ok(InputEvent::Key {
                console: 0,
                pressed: true,
                ..
            })
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_pointer_frame_is_one_event_with_its_position_and_its_delta() {
        let mut seat = SeatInputState::default();
        // Standard compositor order: wl_pointer.motion followed by relative_motion in one frame.
        seat.record_absolute_motion(0, 120.0, 80.0, 1920, 1080);
        seat.record_relative_motion(10.0, -5.0);
        let (motion, axis) = seat.finish_pointer_frame(0, 1920, 1080);
        assert!(axis.is_none());
        assert_eq!(
            motion,
            Some(InputEvent::PointerAbsolute {
                console: 0,
                x: 120.0,
                y: 80.0,
                surface_width: 1920,
                surface_height: 1080,
                enter: false,
                delta: Some((10.0, -5.0)),
            })
        );

        // Reversed order: relative_motion before wl_pointer.motion in the same frame.
        seat.record_relative_motion(10.0, -5.0);
        seat.record_absolute_motion(0, 130.0, 75.0, 1920, 1080);
        let (motion, _) = seat.finish_pointer_frame(0, 1920, 1080);
        assert_eq!(
            motion,
            Some(InputEvent::PointerAbsolute {
                console: 0,
                x: 130.0,
                y: 75.0,
                surface_width: 1920,
                surface_height: 1080,
                enter: false,
                delta: Some((10.0, -5.0)),
            })
        );

        // Pointer lock: only relative_motion arrives in the frame -> forwarded with surface size.
        seat.record_relative_motion(4.0, -2.5);
        seat.record_relative_motion(1.5, 0.5);
        let (motion, _) = seat.finish_pointer_frame(0, 960, 540);
        assert_eq!(
            motion,
            Some(InputEvent::PointerRelative {
                console: 0,
                dx: 5.5,
                dy: -2.0,
                surface_width: 960,
                surface_height: 540,
            })
        );
    }

    #[test]
    fn pointer_button_flushes_motion_in_order_and_keeps_relative_suppressed_until_frame() {
        let mut seat = SeatInputState::default();
        seat.record_absolute_motion(0, 50.0, 60.0, 100, 100);
        let before_button = seat.take_pending_motion(0, 100, 100);
        assert_eq!(
            before_button,
            Some(InputEvent::PointerAbsolute {
                console: 0,
                x: 50.0,
                y: 60.0,
                surface_width: 100,
                surface_height: 100,
                enter: false,
                delta: None,
            })
        );
        // A trailing relative_motion in the same frame is still suppressed.
        seat.record_relative_motion(8.0, 4.0);
        let (at_frame, _) = seat.finish_pointer_frame(0, 100, 100);
        assert!(at_frame.is_none());
    }

    #[test]
    fn pointer_button_flushing_relative_suppresses_later_absolute_in_same_frame() {
        let mut seat = SeatInputState::default();
        // relative_motion -> button (flushes relative) -> wl_pointer.motion -> frame
        seat.record_relative_motion(6.0, -3.0);
        let before_button = seat.take_pending_motion(0, 1920, 1080);
        assert_eq!(
            before_button,
            Some(InputEvent::PointerRelative {
                console: 0,
                dx: 6.0,
                dy: -3.0,
                surface_width: 1920,
                surface_height: 1080,
            })
        );
        // Trailing absolute motion in the same frame must not double-deliver movement.
        seat.record_absolute_motion(0, 106.0, 97.0, 1920, 1080);
        let (at_frame, _) = seat.finish_pointer_frame(0, 1920, 1080);
        assert!(at_frame.is_none());

        // Next frame starts fresh and delivers absolute motion normally.
        seat.record_absolute_motion(0, 110.0, 95.0, 1920, 1080);
        let (next_frame, _) = seat.finish_pointer_frame(0, 1920, 1080);
        assert_eq!(
            next_frame,
            Some(InputEvent::PointerAbsolute {
                console: 0,
                x: 110.0,
                y: 95.0,
                surface_width: 1920,
                surface_height: 1080,
                enter: false,
                delta: None,
            })
        );
    }

    #[test]
    fn legacy_seat_without_pointer_frame_dispatches_motion_immediately() {
        let (sender, mut receiver) = mpsc::channel(8);
        let mut state = WaylandState::new(1, sender, None);
        state.has_pointer_frame = false;

        state.handle_pointer_motion(0, 42.0, 24.0, 800, 600);
        assert_eq!(
            receiver.try_recv().unwrap(),
            InputEvent::PointerAbsolute {
                console: 0,
                x: 42.0,
                y: 24.0,
                surface_width: 800,
                surface_height: 600,
                enter: false,
                delta: None,
            }
        );

        state.handle_relative_motion(-4.0, 7.0);
        assert_eq!(
            receiver.try_recv().unwrap(),
            InputEvent::PointerRelative {
                console: 0,
                dx: -4.0,
                dy: 7.0,
                surface_width: 0,
                surface_height: 0,
            }
        );
    }

    #[test]
    fn wayland_state_pointer_frame_emits_single_motion_event_for_dual_motion_frame() {
        let (sender, mut receiver) = mpsc::channel(8);
        let mut state = WaylandState::new(2, sender, None);
        state.pointer_console = 0;
        state
            .seat_state
            .record_absolute_motion(0, 400.0, 300.0, 1920, 1080);
        state.seat_state.record_relative_motion(12.0, -7.0);
        state.flush_pointer_frame();

        assert_eq!(
            receiver.try_recv().unwrap(),
            InputEvent::PointerAbsolute {
                console: 0,
                x: 400.0,
                y: 300.0,
                surface_width: 1920,
                surface_height: 1080,
                enter: false,
                delta: Some((12.0, -7.0)),
            }
        );
        assert!(receiver.try_recv().is_err());

        // Relative-only frame (pointer lock) emits exactly one PointerRelative event.
        state.pointer_console = 1;
        state.seat_state.record_relative_motion(-5.0, 9.0);
        state.flush_pointer_frame();
        assert_eq!(
            receiver.try_recv().unwrap(),
            InputEvent::PointerRelative {
                console: 1,
                dx: -5.0,
                dy: 9.0,
                surface_width: 0,
                surface_height: 0,
            }
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn outbox_backlog_evicts_motion_before_discrete_events() {
        let (sender, _receiver) = mpsc::channel(1);
        let mut outbox = InputOutbox::default();
        // Fill channel so subsequent emits stage into outbox.
        outbox.emit(
            &sender,
            InputEvent::Key {
                console: 0,
                evdev_code: 1,
                pressed: true,
            },
        );
        // Alternate motion and discrete key events until full, then push one more discrete release.
        for i in 0..INPUT_BACKLOG {
            let event = if i % 2 == 0 {
                InputEvent::PointerAbsolute {
                    console: 0,
                    x: f64::from(u32::try_from(i).unwrap()),
                    y: 0.0,
                    surface_width: 100,
                    surface_height: 100,
                    enter: false,
                    delta: None,
                }
            } else {
                InputEvent::Key {
                    console: 0,
                    evdev_code: 30,
                    pressed: i % 4 == 1,
                }
            };
            outbox.emit(&sender, event);
        }
        assert_eq!(outbox.len(), INPUT_BACKLOG);
        let discrete_before = outbox.events.iter().filter(|e| !is_motion(e)).count();
        outbox.emit(
            &sender,
            InputEvent::Key {
                console: 0,
                evdev_code: 30,
                pressed: false,
            },
        );
        let discrete_after = outbox.events.iter().filter(|e| !is_motion(e)).count();
        assert_eq!(discrete_after, discrete_before + 1);
    }

    #[test]
    fn keyboard_leave_releases_held_keys() {
        let (sender, mut receiver) = mpsc::channel(4);
        let mut state = WaylandState::new(2, sender, None);
        state.emit_input(InputEvent::Key {
            console: 1,
            evdev_code: 30,
            pressed: true,
        });
        state.keyboard_leave();
        assert!(matches!(receiver.try_recv(), Ok(InputEvent::Key { .. })));
        assert!(matches!(receiver.try_recv(), Ok(InputEvent::ReleaseAll)));
    }

    #[test]
    fn outbox_preserves_discrete_events_and_latest_motion() {
        let (sender, mut receiver) = mpsc::channel(2);
        let mut outbox = InputOutbox::default();
        for index in 0..500 {
            outbox.emit(
                &sender,
                InputEvent::PointerAbsolute {
                    console: 0,
                    x: f64::from(index),
                    y: 10.0,
                    surface_width: 500,
                    surface_height: 100,
                    enter: false,
                    delta: None,
                },
            );
            if index == 100 {
                outbox.emit(
                    &sender,
                    InputEvent::Key {
                        console: 0,
                        evdev_code: 30,
                        pressed: true,
                    },
                );
            }
            if index == 250 {
                outbox.emit(
                    &sender,
                    InputEvent::PointerButton {
                        console: 0,
                        linux_button: 0x110,
                        pressed: true,
                    },
                );
            }
        }
        assert!(outbox.len() < 16);
        let mut events = Vec::new();
        loop {
            while let Ok(event) = receiver.try_recv() {
                events.push(event);
            }
            if outbox.is_empty() {
                break;
            }
            outbox.flush(&sender);
        }
        assert_eq!(events.iter().filter(|event| !is_motion(event)).count(), 2);
        assert!(matches!(
            events.last(),
            Some(InputEvent::PointerAbsolute { x: 499.0, .. })
        ));
    }

    #[test]
    fn paste_gate_defers_keys_in_fifo_order_until_grab_flushes_or_cap_expires() {
        let (sender, mut receiver) = mpsc::channel(16);
        let mut outbox = InputOutbox::default();
        let mut seat = SeatInputState::default();
        let gate = std::sync::Arc::new(ClipboardSyncGate::new());

        // Modifier tracking enables paste gating for Ctrl/Meta+V and Shift+Insert, including
        // authoritative `wl_keyboard::Event::Modifiers` across focus changes.
        assert!(!seat.ctrl_or_meta_held());
        seat.record_key(EVDEV_KEY_LEFTCTRL, true);
        assert!(seat.is_paste_trigger(EVDEV_KEY_V, true));
        assert!(!seat.is_paste_trigger(EVDEV_KEY_V, false));
        seat.clear_modifiers();
        assert!(!seat.ctrl_or_meta_held());
        seat.record_modifiers(XKB_MOD_CTRL);
        assert!(seat.is_paste_trigger(EVDEV_KEY_V, true));
        seat.clear_modifiers();
        seat.record_key(EVDEV_KEY_LEFTMETA, true);
        assert!(seat.is_paste_trigger(EVDEV_KEY_V, true));
        seat.clear_modifiers();
        seat.record_key(EVDEV_KEY_LEFTSHIFT, true);
        assert!(seat.is_paste_trigger(EVDEV_KEY_INSERT, true));
        assert!(!seat.is_paste_trigger(EVDEV_KEY_V, true));

        // Non-QWERTY keymap resolves `v` (e.g. Dvorak `<AB09> = 60` -> evdev `52`).
        let dvorak = r#"
            xkb_keymap {
                xkb_keycodes "(unnamed)" {
                    <AB04> = 55;
                    <AB09> = 60;
                    alias <DOT> = <AB09>;
                };
                xkb_symbols "(unnamed)" {
                    key <AB04> { [ k, K ] };
                    key <DOT> { [ v, V ] };
                };
            };
        "#;
        assert_eq!(parse_xkb_v_evdev_code(dvorak), Some(52));
        seat.set_paste_v_code(parse_xkb_v_evdev_code(dvorak));
        seat.clear_modifiers();
        seat.record_modifiers(XKB_MOD_CTRL);
        assert!(seat.is_paste_trigger(52, true));
        assert!(!seat.is_paste_trigger(EVDEV_KEY_V, true));

        // Arm the gate while a clipboard Grab is in flight: V press + release stage in FIFO order.
        let now = Instant::now();
        gate.note_grab_queued();
        outbox.arm_paste_gate(now + CLIPBOARD_PASTE_GATE_MAX);
        assert!(outbox.paste_gate_active(Some(&gate), now));

        let v_down = InputEvent::Key {
            console: 0,
            evdev_code: EVDEV_KEY_V,
            pressed: true,
        };
        let v_up = InputEvent::Key {
            console: 0,
            evdev_code: EVDEV_KEY_V,
            pressed: false,
        };
        outbox.emit(&sender, v_down.clone());
        outbox.emit(&sender, v_up.clone());
        assert_eq!(outbox.flush(&sender), 0);
        assert!(receiver.try_recv().is_err());

        // Flushing the clipboard Grab immediately clears the gate and drains keys in FIFO order.
        gate.note_grab_flushed();
        assert!(!outbox.paste_gate_active(Some(&gate), now));
        assert_eq!(outbox.flush(&sender), 2);
        assert_eq!(receiver.try_recv().ok(), Some(v_down.clone()));
        assert_eq!(receiver.try_recv().ok(), Some(v_up));

        // Even if the Grab never finishes, the 80 ms hard cap releases queued keys.
        gate.note_grab_queued();
        let start = Instant::now();
        outbox.arm_paste_gate(start + CLIPBOARD_PASTE_GATE_MAX);
        outbox.emit(&sender, v_down.clone());
        assert!(
            outbox.paste_gate_active(Some(&gate), start + std::time::Duration::from_millis(40))
        );
        assert!(!outbox.paste_gate_active(Some(&gate), start + CLIPBOARD_PASTE_GATE_MAX));
        assert_eq!(outbox.flush(&sender), 1);
        assert_eq!(receiver.try_recv().ok(), Some(v_down));
    }
}
