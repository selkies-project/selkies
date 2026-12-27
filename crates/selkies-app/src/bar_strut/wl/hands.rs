/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Fingers and pens on the session's bar, which is a surface of its own on a Wayland desktop.
//!
//! A Wayland compositor tells of a mouse, of fingers, and of a tablet's pens apart. On the bar the
//! first finger and every pen are the mouse, as a panel has nothing for them but its buttons.

use std::collections::HashSet;

use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_seat, wl_surface, wl_touch};
use wayland_client::{
    Connection, Dispatch, Proxy as _, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
    zwp_tablet_v2::{self, ZwpTabletV2},
};

use super::State;

/// The buttons, as the bar counts them.
const LEFT: u32 = 1;
const MIDDLE: u32 = 2;
const RIGHT: u32 = 3;

/// The fingers and the pens there are.
#[derive(Default)]
pub struct Hands {
    manager: Option<ZwpTabletManagerV2>,
    tablets: Option<ZwpTabletSeatV2>,
    touch: Option<wl_touch::WlTouch>,
    /// The finger that is the pointer.
    finger: Option<i32>,
    /// The pens over the bar.
    pens: HashSet<ObjectId>,
}

impl Hands {
    pub fn manage(&mut self, manager: ZwpTabletManagerV2) {
        self.manager = Some(manager);
    }

    /// Hears of the seat's pens, once the compositor has said that it tells of them.
    pub fn sit(&mut self, seat: Option<&wl_seat::WlSeat>, names: &QueueHandle<State>) {
        if self.tablets.is_none()
            && let (Some(manager), Some(seat)) = (&self.manager, seat)
        {
            self.tablets = Some(manager.get_tablet_seat(seat, names, ()));
        }
    }

    /// Follows whether the seat `has` a touchscreen.
    pub fn touch(&mut self, seat: &wl_seat::WlSeat, has: bool, names: &QueueHandle<State>) {
        if !has {
            self.finger = None;
            if let Some(touch) = self.touch.take().filter(|touch| touch.version() >= 3) {
                touch.release();
            }
        } else if self.touch.is_none() {
            self.touch = Some(seat.get_touch(names, ()));
        }
    }
}

impl State {
    fn is_bar(&self, surface: &wl_surface::WlSurface) -> bool {
        let bar = self.bar.as_ref();
        bar.is_some_and(|bar| bar.wl_surface == *surface)
    }

    /// Lifts the finger that is the pointer, where it is.
    fn lift(&mut self) {
        if self.hands.finger.take().is_some() {
            self.turn(LEFT, false);
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_touch::WlTouch,
        event: wl_touch::Event,
        (): &(),
        _: &Connection,
        names: &QueueHandle<Self>,
    ) {
        match event {
            wl_touch::Event::Down {
                serial,
                surface,
                id,
                x,
                y,
                ..
            } if state.hands.finger.is_none() && state.is_bar(&surface) => {
                state.hands.finger = Some(id);
                state.move_to((x as f32, y as f32));
                state.ask_to_raise(serial, names);
                state.turn(LEFT, true);
            }
            wl_touch::Event::Motion { id, x, y, .. } if state.hands.finger == Some(id) => {
                state.move_to((x as f32, y as f32));
            }
            wl_touch::Event::Up { id, .. } if state.hands.finger == Some(id) => state.lift(),
            wl_touch::Event::Cancel => state.lift(),
            _ => {}
        }
    }
}

impl Dispatch<ZwpTabletToolV2, ()> for State {
    fn event(
        state: &mut Self,
        tool: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        (): &(),
        _: &Connection,
        names: &QueueHandle<Self>,
    ) {
        use zwp_tablet_tool_v2::Event;
        let id = tool.id();
        if let Event::ProximityIn { surface, .. } = &event {
            if state.is_bar(surface) {
                state.hands.pens.insert(id);
            }
            return;
        }
        let is_over = state.hands.pens.contains(&id);
        match event {
            Event::Motion { x, y } if is_over => {
                state.move_to((x as f32, y as f32));
            }
            Event::Down { serial } if is_over => {
                state.ask_to_raise(serial, names);
                state.turn(LEFT, true);
            }
            Event::Up if is_over => state.turn(LEFT, false),
            Event::Button {
                button,
                state: WEnum::Value(is),
                ..
            } if is_over => {
                let down = is == zwp_tablet_tool_v2::ButtonState::Pressed;
                match button {
                    // The two of the barrel.
                    0x14b => state.turn(RIGHT, down),
                    0x14c => state.turn(MIDDLE, down),
                    _ => {}
                }
            }
            Event::ProximityOut => {
                state.hands.pens.remove(&id);
            }
            Event::Removed => {
                state.hands.pens.remove(&id);
                tool.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpTabletSeatV2, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpTabletSeatV2,
        _: zwp_tablet_seat_v2::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(Self, ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<ZwpTabletV2, ()> for State {
    fn event(
        _: &mut Self,
        tablet: &ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_tablet_v2::Event::Removed) {
            tablet.destroy();
        }
    }
}

impl Dispatch<ZwpTabletPadV2, ()> for State {
    fn event(
        _: &mut Self,
        pad: &ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_tablet_pad_v2::Event::Removed) {
            pad.destroy();
        }
    }

    event_created_child!(Self, ZwpTabletPadV2, [
        zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadGroupV2, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadGroupV2,
        _: zwp_tablet_pad_group_v2::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(Self, ZwpTabletPadGroupV2, [
        zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
        zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
    ]);
}

delegate_noop!(State: ignore ZwpTabletPadRingV2);
delegate_noop!(State: ignore ZwpTabletPadStripV2);
delegate_noop!(State: ZwpTabletManagerV2);
