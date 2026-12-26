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
use std::time::Duration;

use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::time::Instant;
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_touch::{self, WlTouch};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::{
    self, ZwpRelativePointerV1,
};

use crate::event::{InputEvent, TouchKind};
use crate::wayland::surface::WaylandState;

const INPUT_BACKLOG: usize = 512;
/// How long input waits at most for the text of a copy on the host. The compositor answers in
/// about a millisecond; a program that never does costs this once per copy.
const COPY_WAIT: Duration = Duration::from_millis(80);

/// Ordered, bounded staging for input produced while the D-Bus input channel is full, or while
/// the text of a copy on the host is read: whatever pastes in the guest, a shortcut of any
/// layout or a menu, comes after the copy.
#[derive(Debug, Default)]
pub(crate) struct InputOutbox {
    events: VecDeque<InputEvent>,
    /// Input since a copy whose text is being read, and until when it waits.
    held: Option<(VecDeque<InputEvent>, Instant)>,
}

impl InputOutbox {
    pub(crate) fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub(crate) fn held_until(&self) -> Option<Instant> {
        self.held.as_ref().map(|(_, until)| *until)
    }

    /// Holds the input from here on until `release`, or for `COPY_WAIT`. One copy after another
    /// does not prolong it.
    pub(crate) fn hold(&mut self) {
        self.held
            .get_or_insert_with(|| (VecDeque::new(), Instant::now() + COPY_WAIT));
    }

    /// Ends the hold: `copy` goes ahead of what waited for it.
    pub(crate) fn release(&mut self, copy: Option<InputEvent>) {
        self.events.extend(copy);
        if let Some((held, _)) = self.held.take() {
            self.events.extend(held);
        }
    }

    pub(crate) fn emit(&mut self, sender: &mpsc::Sender<InputEvent>, event: InputEvent) {
        self.flush(sender);
        if let Some((held, _)) = &mut self.held {
            stage(held, event);
        } else if !self.events.is_empty() {
            stage(&mut self.events, event);
        } else if let Err(TrySendError::Full(event)) = sender.try_send(event) {
            stage(&mut self.events, event);
        }
    }

    pub(crate) fn flush(&mut self, sender: &mpsc::Sender<InputEvent>) -> usize {
        // A backlog that fills up would lose a key's release.
        if self.held.as_ref().is_some_and(|(held, until)| {
            held.len() >= INPUT_BACKLOG / 2 || Instant::now() >= *until
        }) {
            self.release(None);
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
        if let Some(event) = self.events.pop_front() {
            permit.send(event);
        }
        self.flush(sender);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.events.len()
    }
}

fn stage(events: &mut VecDeque<InputEvent>, event: InputEvent) {
    if events
        .back_mut()
        .is_some_and(|last| merge_motion(last, &event))
    {
        return;
    }
    if events.len() >= INPUT_BACKLOG {
        if is_motion(&event) {
            return;
        }
        if let Some(pos) = events.iter().position(is_motion) {
            events.remove(pos);
        } else {
            events.pop_front();
        }
    }
    events.push_back(event);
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
#[derive(Debug, Default)]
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
}

impl SeatInputState {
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
                state.emit_input(InputEvent::Key {
                    console: state.keyboard_console,
                    evdev_code: key,
                    pressed,
                });
            }
            wl_keyboard::Event::Leave { .. } => state.keyboard_leave(),
            wl_keyboard::Event::Keymap { fd, .. } => drop(fd),
            _ => {}
        }
    }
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
        let mut state = WaylandState::new(2, sender, false, false);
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
        let mut state = WaylandState::new(1, sender, false, false);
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
        let mut state = WaylandState::new(2, sender, false, false);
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
        let mut state = WaylandState::new(2, sender, false, false);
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
    fn a_hold_ends_before_the_backlog_would_lose_an_event() {
        let (sender, mut receiver) = mpsc::channel(INPUT_BACKLOG);
        let mut outbox = InputOutbox::default();
        let key = |evdev_code| InputEvent::Key {
            console: 0,
            evdev_code,
            pressed: true,
        };
        outbox.held = Some((VecDeque::new(), Instant::now() + Duration::from_secs(60)));
        for code in 0..100 {
            outbox.emit(&sender, key(code));
        }
        assert!(receiver.try_recv().is_err());
        for code in 100..400 {
            outbox.emit(&sender, key(code));
        }
        for code in 0..400 {
            assert_eq!(receiver.try_recv().ok(), Some(key(code)));
        }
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
}
