/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pens on a Wayland desktop, whose compositor tells of tablets apart from the pointer.
//!
//! The windows are those of `winit`'s connection, so that one is heard, with a queue of our own.
//! `winit` hears nothing of a pen, and the program's own
//! interface is told of one as of a pointer ([`Made::Itself`]).
//!
//! The loop does not wake for what `winit` hears nothing of, and an idle one, as in the hub, would
//! sleep through a pen. So once a tablet is there the queue is a thread's ([`hear`]), which reads the connection beside
//! `winit`, as the library has it for several readers, and wakes the loop with what it heard. It
//! ends before the loop does, whose connection it is ([`System`]'s drop).
//!
//! A tablet's pads are named to a client that asks for its pens; what they do is left alone.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use raw_window_handle::{HasDisplayHandle as _, RawDisplayHandle};
use rustix::event::{PollFd, PollFlags, poll};
use selkies_client_core::input::Nib;
use wayland_client::backend::{Backend, ObjectId, WaylandError};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ButtonState, Capability, ZwpTabletToolV2},
    zwp_tablet_v2::{self, ZwpTabletV2},
};
use winit::event::MouseButton;
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use super::{Made, Report};

/// The kernel's numbers of a barrel's buttons.
const STYLUS: u32 = 0x14b;
const STYLUS2: u32 = 0x14c;

/// The tablets of the compositor.
#[derive(Debug, Default)]
pub struct System {
    link: Link,
    /// The thread ended, and nobody was told yet.
    ended: bool,
    /// It was begun a second time, which is the last.
    again: bool,
    /// The scales of our windows, by their numbers.
    scales: HashMap<u64, f64>,
}

#[derive(Debug, Default)]
enum Link {
    #[default]
    Unasked,
    /// There are none to be had.
    Missing,
    /// No tablet is there yet; `winit` reads what the desktop says of one.
    Waits(Box<Waits>),
    Open(Ear),
}

/// What the thread is made of.
#[derive(Debug)]
struct Waits {
    queue: EventQueue<Tablets>,
    tablets: Tablets,
}

/// The thread that hears the tablets.
#[derive(Debug)]
struct Ear {
    reports: Receiver<Report>,
    /// Ends the thread as it is closed.
    stop: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Ear {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl System {
    /// Hear of the pens over `windows` from now on, and `wake` the loop for them.
    pub fn watch(&mut self, windows: &[&Window], wake: &EventLoopProxy<()>) {
        if matches!(self.link, Link::Unasked)
            && let Some(window) = windows.first()
        {
            self.link = open(window).map_or(Link::Missing, |waits| Link::Waits(Box::new(waits)));
        }
        self.look(wake);
        if matches!(self.link, Link::Open(_)) {
            let scale = |window: &&Window| (u64::from(window.id()), window.scale_factor());
            self.scales = windows.iter().map(scale).collect();
        }
    }

    /// Begin the thread once a tablet is there, and see whether it goes on.
    fn look(&mut self, wake: &EventLoopProxy<()>) {
        let over = match &mut self.link {
            Link::Waits(waits) => match waits.queue.dispatch_pending(&mut waits.tablets) {
                Ok(_) if !waits.tablets.there => return,
                Ok(_) => false,
                Err(_) => true,
            },
            Link::Open(ear) if ear.thread.as_ref().is_some_and(JoinHandle::is_finished) => true,
            _ => return,
        };
        let link = std::mem::take(&mut self.link);
        if let (false, Link::Waits(waits)) = (over, link) {
            self.link = begin(*waits, wake).map_or(Link::Missing, Link::Open);
            return;
        }
        self.ended = true;
        if std::mem::replace(&mut self.again, true) {
            self.link = Link::Missing;
        }
    }

    /// What was heard of the pens over our windows.
    pub fn heard(&mut self) -> Vec<Report> {
        let mut reports = Vec::new();
        if let Link::Open(ear) = &self.link {
            let told = ear.reports.try_iter();
            reports.extend(told.filter_map(|report| in_pixels(report, &self.scales)));
        }
        if std::mem::take(&mut self.ended) {
            reports.push(Report::GONE);
        }
        reports
    }
}

/// The report of a point of a window as one of a pixel; `None` over a window that is not ours.
fn in_pixels(report: Report, scales: &HashMap<u64, f64>) -> Option<Report> {
    let scale = scales.get(&report.window)?;
    let at = (report.at.0 * scale, report.at.1 * scale);
    Some(Report { at, ..report })
}

/// Tells of the tablets until `stop` closes, or the connection does.
fn hear(
    mut queue: EventQueue<Tablets>,
    mut tablets: Tablets,
    stop: &UnixStream,
    told: &Sender<Report>,
    wake: &EventLoopProxy<()>,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        queue.dispatch_pending(&mut tablets)?;
        // What the desktop has no room for goes once it has.
        let full = match queue.flush() {
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => true,
            flushed => {
                flushed?;
                false
            }
        };
        if !tablets.reports.is_empty() {
            for report in tablets.reports.drain(..) {
                told.send(report)?;
            }
            wake.send_event(())?;
        }
        // There is something to dispatch already where nobody may read.
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let connection = guard.connection_fd();
        let mut there = [
            PollFd::new(
                &connection,
                if full {
                    PollFlags::IN | PollFlags::OUT
                } else {
                    PollFlags::IN
                },
            ),
            PollFd::new(stop, PollFlags::IN),
        ];
        match poll(&mut there, None) {
            Err(rustix::io::Errno::INTR) => continue,
            polled => polled?,
        };
        if !there[1].revents().is_empty() {
            return Ok(());
        }
        match guard.read() {
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            read => {
                read?;
            }
        }
    }
}

fn open(window: &Window) -> Option<Waits> {
    let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: `winit` keeps its connection for as long as its loop runs, and the pens are let go of
    // before that ends (`Pens::close`).
    let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
    let link = Connection::from_backend(backend);
    match listen(&link) {
        Ok(open) => open,
        Err(error) => {
            log::info!(target: "desktop", "no pens on this desktop: {error}");
            None
        }
    }
}

fn listen(link: &Connection) -> Result<Option<Waits>, Box<dyn std::error::Error>> {
    let (globals, queue): (GlobalList, EventQueue<Tablets>) = registry_queue_init(link)?;
    let names = queue.handle();
    let Ok(manager) = globals.bind::<ZwpTabletManagerV2, _, _>(&names, 1..=1, ()) else {
        return Ok(None);
    };
    let kind = wl_seat::WlSeat::interface().name;
    for seat in globals.contents().clone_list() {
        if seat.interface == kind {
            let registry = globals.registry();
            let seat = registry.bind::<wl_seat::WlSeat, _, _>(seat.name, 1, &names, ());
            manager.get_tablet_seat(&seat, &names, ());
        }
    }
    link.flush()?;
    let tablets = Tablets {
        shapes: globals.bind(&names, 1..=1, ()).ok(),
        ..Tablets::default()
    };
    Ok(Some(Waits { queue, tablets }))
}

/// Begin the thread.
fn begin(waits: Waits, wake: &EventLoopProxy<()>) -> std::io::Result<Ear> {
    let Waits { queue, tablets } = waits;
    let (stop, stopped) = UnixStream::pair()?;
    let (told, reports) = channel();
    let wake = wake.clone();
    let ear = move || {
        if let Err(error) = hear(queue, tablets, &stopped, &told, &wake) {
            log::warn!(target: "desktop", "the desktop tells of no pens anymore: {error}");
        }
    };
    let thread = std::thread::Builder::new().name("pens".to_owned());
    Ok(Ear {
        reports,
        stop: Some(stop),
        thread: Some(thread.spawn(ear)?),
    })
}

/// What is heard of the tablets.
#[derive(Debug, Default)]
struct Tablets {
    /// Whether there is a tablet, or was one.
    there: bool,
    reports: Vec<Report>,
    tools: HashMap<ObjectId, Tool>,
    /// What gives a pen its pointer; without one the desktop chooses.
    shapes: Option<WpCursorShapeManagerV1>,
}

/// One end of a pen.
#[derive(Debug, Default)]
struct Tool {
    /// What tells it from the others.
    number: u32,
    nib: Nib,
    /// Whether it can tell how hard it is pressed.
    presses: bool,
    pressure: f32,
    /// The window it is over, by its number, and where in it, in points.
    window: Option<u64>,
    at: (f64, f64),
    /// The buttons that went down or up in this frame, and whether it leaves with it.
    turned: Vec<(MouseButton, bool)>,
    leaves: bool,
    shape: Option<WpCursorShapeDeviceV1>,
}

impl Tool {
    /// Note that `button` went `down` or up.
    fn turn(&mut self, button: MouseButton, down: bool) {
        self.turned.push((button, down));
        let bit = match button {
            MouseButton::Left => {
                self.nib.contact = down;
                return;
            }
            MouseButton::Right => 1,
            _ => 2,
        };
        self.nib.barrel = if down {
            self.nib.barrel | bit
        } else {
            self.nib.barrel & !bit
        };
    }

    /// What it did in the frame that ends at `ms`, at points of the window.
    fn frame(&mut self, ms: u32) -> Vec<Report> {
        let turned = std::mem::take(&mut self.turned);
        let leaves = std::mem::take(&mut self.leaves);
        let Some(window) = self.window else {
            return Vec::new();
        };
        self.nib.pressure = match (self.nib.contact, self.presses) {
            (false, _) => 0.0,
            (true, true) => self.pressure,
            (true, false) => 0.5,
        };
        let report = |nib, button| Report {
            window,
            tool: self.number,
            at: self.at,
            nib,
            ms,
            made: Made::Itself(button),
        };
        let mut reports = Vec::new();
        if turned.is_empty() && !leaves {
            reports.push(report(Some(self.nib), None));
        }
        for button in turned {
            reports.push(report(Some(self.nib), Some(button)));
        }
        if leaves {
            reports.push(report(None, None));
            self.window = None;
        }
        reports
    }
}

impl Dispatch<ZwpTabletToolV2, ()> for Tablets {
    fn event(
        state: &mut Self,
        tool: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _data: &(),
        _link: &Connection,
        names: &QueueHandle<Self>,
    ) {
        use zwp_tablet_tool_v2::Event;
        let known = state.tools.entry(tool.id()).or_insert_with(|| Tool {
            number: tool.id().protocol_id(),
            ..Tool::default()
        });
        match event {
            Event::Type { tool_type } => {
                known.nib.eraser = tool_type == WEnum::Value(zwp_tablet_tool_v2::Type::Eraser);
            }
            Event::Capability { capability } => {
                known.presses |= capability == WEnum::Value(Capability::Pressure);
            }
            Event::ProximityIn {
                serial, surface, ..
            } => {
                let window = surface.id().as_ptr() as u64;
                known.window = Some(window);
                if let Some(shapes) = &state.shapes {
                    let shape = known
                        .shape
                        .get_or_insert_with(|| shapes.get_tablet_tool_v2(tool, names, ()));
                    shape.set_shape(serial, Shape::Default);
                }
            }
            Event::ProximityOut => known.leaves = true,
            Event::Down { .. } => known.turn(MouseButton::Left, true),
            Event::Up => known.turn(MouseButton::Left, false),
            Event::Motion { x, y } => known.at = (x, y),
            Event::Pressure { pressure } => known.pressure = pressure as f32 / 65_535.0,
            Event::Tilt { tilt_x, tilt_y } => known.nib.tilt = (tilt_x as f32, tilt_y as f32),
            Event::Rotation { degrees } => known.nib.twist = degrees as f32,
            Event::Button { button, state, .. } => {
                let down = state == WEnum::Value(ButtonState::Pressed);
                match button {
                    STYLUS => known.turn(MouseButton::Right, down),
                    STYLUS2 => known.turn(MouseButton::Middle, down),
                    _ => {}
                }
            }
            Event::Frame { time } => {
                let reports = known.frame(time);
                state.reports.extend(reports);
            }
            Event::Removed => {
                known.leaves = true;
                let reports = known.frame(0);
                state.reports.extend(reports);
                let shape = known.shape.take();
                state.tools.remove(&tool.id());
                if let Some(shape) = shape {
                    shape.destroy();
                }
                tool.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpTabletSeatV2, ()> for Tablets {
    fn event(
        state: &mut Self,
        _seat: &ZwpTabletSeatV2,
        _event: zwp_tablet_seat_v2::Event,
        _data: &(),
        _link: &Connection,
        _names: &QueueHandle<Self>,
    ) {
        // All it tells of are tablets, their pens, and their pads.
        state.there = true;
    }

    event_created_child!(Self, ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<ZwpTabletV2, ()> for Tablets {
    fn event(
        _state: &mut Self,
        tablet: &ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        _data: &(),
        _link: &Connection,
        _names: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_tablet_v2::Event::Removed) {
            tablet.destroy();
        }
    }
}

impl Dispatch<ZwpTabletPadV2, ()> for Tablets {
    fn event(
        _state: &mut Self,
        pad: &ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        _data: &(),
        _link: &Connection,
        _names: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_tablet_pad_v2::Event::Removed) {
            pad.destroy();
        }
    }

    event_created_child!(Self, ZwpTabletPadV2, [
        zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadGroupV2, ()> for Tablets {
    fn event(
        _state: &mut Self,
        _group: &ZwpTabletPadGroupV2,
        _event: zwp_tablet_pad_group_v2::Event,
        _data: &(),
        _link: &Connection,
        _names: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(Self, ZwpTabletPadGroupV2, [
        zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
        zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
    ]);
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Tablets {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _link: &Connection,
        _names: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Tablets: ignore wl_seat::WlSeat);
delegate_noop!(Tablets: ignore ZwpTabletPadRingV2);
delegate_noop!(Tablets: ignore ZwpTabletPadStripV2);
delegate_noop!(Tablets: ZwpTabletManagerV2);
delegate_noop!(Tablets: WpCursorShapeManagerV1);
delegate_noop!(Tablets: WpCursorShapeDeviceV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_tells_all_that_happened_in_it() {
        let mut tool = Tool {
            presses: true,
            window: Some(7),
            at: (10.0, 20.0),
            pressure: 0.25,
            ..Tool::default()
        };
        let hover = tool.frame(1);
        assert_eq!(hover.len(), 1);
        assert_eq!((hover[0].window, hover[0].at), (7, (10.0, 20.0)));
        assert_eq!(hover[0].nib.map(|nib| nib.pressure), Some(0.0));

        tool.turn(MouseButton::Left, true);
        tool.turn(MouseButton::Right, true);
        let down = tool.frame(2);
        assert_eq!(down.len(), 2);
        let nib = down[0].nib.expect("in range");
        assert_eq!((nib.contact, nib.pressure, nib.barrel), (true, 0.25, 1));
        assert_eq!(down[0].made, Made::Itself(Some((MouseButton::Left, true))));

        tool.turn(MouseButton::Left, false);
        tool.turn(MouseButton::Right, false);
        tool.leaves = true;
        let out = tool.frame(3);
        assert_eq!(out.len(), 3, "it lifts, and leaves: {out:?}");
        assert_eq!(
            out[0].nib.map(|nib| (nib.contact, nib.barrel)),
            Some((false, 0))
        );
        assert!(out[2].nib.is_none());
        assert!(tool.frame(4).is_empty(), "it is over nothing");
    }

    #[test]
    fn a_point_is_a_pixel_of_a_window_that_is_ours() {
        let mut tool = Tool {
            window: Some(7),
            at: (10.0, 20.0),
            ..Tool::default()
        };
        let report = tool.frame(1)[0];
        let ours = in_pixels(report, &HashMap::from([(7, 1.5)]));
        assert_eq!(ours.map(|report| report.at), Some((15.0, 30.0)));
        assert!(in_pixels(report, &HashMap::from([(8, 1.5)])).is_none());
    }
}
