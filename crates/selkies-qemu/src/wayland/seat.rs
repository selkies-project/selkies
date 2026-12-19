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

use tokio::sync::mpsc::{self, error::TrySendError};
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

/// Ordered, bounded staging for input produced while the D-Bus input channel is full.
#[derive(Debug, Default)]
pub(crate) struct InputOutbox {
    events: VecDeque<InputEvent>,
}

impl InputOutbox {
    pub(crate) fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub(crate) fn emit(&mut self, sender: &mpsc::Sender<InputEvent>, event: InputEvent) {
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
            self.events.pop_front();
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
            },
            InputEvent::PointerAbsolute {
                console,
                x,
                y,
                surface_width,
                surface_height,
                enter: false,
            },
        ) if *last_console == *console => {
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
            },
            InputEvent::PointerRelative { console, dx, dy },
        ) if *last_console == *console => {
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

/// Wheel, fractional-detent, and active touch state for one seat.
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
    touches: HashMap<i32, ActiveTouch>,
}

impl SeatInputState {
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
                state.pointer_enter_serial = None;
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
                state.seat_state.touches.clear();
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
                    state.focused_console = console;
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
                    console: state.focused_console,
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
                state.focused_console = console;
                state.pointer_surface_is_toplevel = is_toplevel;
                state.pointer_enter_serial = Some(serial);
                state.apply_cursor();
                let (x, y, surface_width, surface_height) =
                    state.map_surface_coords(console, is_toplevel, surface_x, surface_y);
                state.emit_input(InputEvent::PointerAbsolute {
                    console,
                    x,
                    y,
                    surface_width,
                    surface_height,
                    enter: true,
                });
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let console = state.focused_console;
                let (x, y, surface_width, surface_height) = state.map_surface_coords(
                    console,
                    state.pointer_surface_is_toplevel,
                    surface_x,
                    surface_y,
                );
                state.emit_input(InputEvent::PointerAbsolute {
                    console,
                    x,
                    y,
                    surface_width,
                    surface_height,
                    enter: false,
                });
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
                state.emit_input(InputEvent::PointerButton {
                    console: state.focused_console,
                    linux_button: button,
                    pressed,
                });
            }
            wl_pointer::Event::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            } => state.seat_state.axis_120(axis, value120),
            wl_pointer::Event::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
            } => state.seat_state.axis_discrete(axis, discrete),
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => state.seat_state.axis_continuous(axis, value),
            wl_pointer::Event::Frame => {
                let console = state.focused_console;
                if let Some(event) = state.seat_state.take_axis(console) {
                    state.emit_input(event);
                }
            }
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
                state.focused_console = console;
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
            wl_touch::Event::Cancel => {
                let active: Vec<(i32, ActiveTouch)> = state.seat_state.touches.drain().collect();
                for (id, touch) in active {
                    if let Ok(slot) = u64::try_from(id) {
                        let (_, _, surface_width, surface_height) = state.map_surface_coords(
                            touch.console,
                            touch.is_toplevel,
                            touch.x,
                            touch.y,
                        );
                        state.emit_input(InputEvent::Touch {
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
            if dx != 0.0 || dy != 0.0 {
                state.emit_input(InputEvent::PointerRelative {
                    console: state.focused_console,
                    dx,
                    dy,
                });
            }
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
        state.focused_console = 1;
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
