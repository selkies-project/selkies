/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pens on an X server, over a connection of our own.
//!
//! An X server has each end of a pen as a device beside the mouse, all of which move its one
//! pointer. `winit` hears the pointer; here the devices themselves are heard, which are pens by
//! what their driver says of them, or by their axes and names, looked up again as devices come and go. The server tells of a device
//! before it tells of the pointer the device moves, so once it has answered a question of ours, all
//! that it says of the pen up to the pointer's last event is there ([`System::heard`]).
//!
//! What it says of a device comes with the place the pointer had before, so where the pen is is read
//! off the device's own axes, which span the screen.
//!
//! That a pen leaves is an event of the first version of the extension alone, with a selection of
//! its own.
//!
//! No connection is made before there is a window of an X server whose session takes pens.

use std::collections::HashMap;

use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use selkies_client_core::input::Nib;
use winit::event::MouseButton;
use winit::window::Window;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, DeviceClassData, Fp1616, Fp3232};
use x11rb::protocol::xproto::{AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask};
use x11rb::rust_connection::RustConnection;

use super::{Made, Report};

/// Where the driver of most tablets says what a device is, and what it calls the ends of a pen.
const KIND: &[u8] = b"Wacom Tool Type";
const ENDS: [&[u8]; 2] = [b"STYLUS", b"ERASER"];
/// The names the axes have, whichever driver made them.
const PRESSURE: &[u8] = b"Abs Pressure";
const TILT: [&[u8]; 2] = [b"Abs Tilt X", b"Abs Tilt Y"];
/// What the drivers put the twist of a pen on that has one.
const WHEEL: &[u8] = b"Abs Wheel";

/// The events of a pen that leaves, as the extension counts them from those of its kind.
const LEAVES: u32 = 1;

type Failure = Box<dyn std::error::Error>;

/// The pens of the X server.
#[derive(Debug, Default)]
pub struct System {
    link: Link,
    /// The connection ended, and nobody was told yet.
    ended: bool,
    /// It was opened a second time, which is the last.
    again: bool,
}

#[derive(Debug, Default)]
enum Link {
    #[default]
    Unasked,
    /// There is none to be had.
    Missing,
    Open(Box<Server>),
}

impl System {
    /// Hear of the pens over `windows` from now on.
    pub fn watch(&mut self, windows: &[&Window]) {
        let xid = |window: &&Window| match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok(),
            RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
            _ => None,
        };
        let windows: Vec<u32> = windows.iter().filter_map(xid).collect();
        if matches!(self.link, Link::Unasked) && !windows.is_empty() {
            self.link = Server::open().map_or_else(
                |error| {
                    log::info!(target: "desktop", "no pens on this X server: {error}");
                    Link::Missing
                },
                |server| Link::Open(Box::new(server)),
            );
        }
        self.with(|server| server.watch(windows));
    }

    /// What the server says of the pens; `sure` waits for all that it has to say by now.
    pub fn heard(&mut self, sure: bool) -> Vec<Report> {
        let mut reports = Vec::new();
        self.with(|server| server.read(sure, &mut reports));
        if std::mem::take(&mut self.ended) {
            reports.push(Report::GONE);
        }
        reports
    }

    /// Work with the server, for as long as it is there.
    fn with(&mut self, work: impl FnOnce(&mut Server) -> Result<(), Failure>) {
        if let Link::Open(server) = &mut self.link
            && let Err(error) = work(server)
        {
            log::warn!(target: "desktop", "the X server tells of no pens anymore: {error}");
            self.ended = true;
            self.link = if std::mem::replace(&mut self.again, true) {
                Link::Missing
            } else {
                Link::Unasked
            };
        }
    }
}

#[derive(Debug)]
struct Server {
    link: RustConnection,
    root: u32,
    /// The size of the screen, all its monitors together.
    size: (u16, u16),
    kind: u32,
    pressure: u32,
    tilt: [u32; 2],
    wheel: u32,
    tools: HashMap<u16, Tool>,
    /// The windows the tools are heard over.
    windows: Vec<u32>,
    /// The devices are not those the tools were made of.
    stale: bool,
}

impl Server {
    fn open() -> Result<Self, Failure> {
        let (link, screen) = x11rb::connect(None)?;
        link.xinput_xi_query_version(2, 0)?.reply()?;
        let root = link.setup().roots.get(screen).ok_or("no screen")?.root;
        let resized = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
        link.change_window_attributes(root, &resized)?.check()?;
        let now = link.get_geometry(root)?.reply()?;
        let devices = xinput::EventMask {
            deviceid: xinput::Device::ALL.into(),
            mask: vec![xinput::XIEventMask::HIERARCHY],
        };
        link.xinput_xi_select_events(root, &[devices])?.check()?;
        let atom = |name: &[u8]| -> Result<u32, Failure> {
            Ok(link.intern_atom(false, name)?.reply()?.atom)
        };
        Ok(Self {
            kind: atom(KIND)?,
            pressure: atom(PRESSURE)?,
            tilt: [atom(TILT[0])?, atom(TILT[1])?],
            wheel: atom(WHEEL)?,
            root,
            size: (now.width, now.height),
            link,
            tools: HashMap::new(),
            windows: Vec::new(),
            stale: true,
        })
    }

    fn watch(&mut self, windows: Vec<u32>) -> Result<(), Failure> {
        if std::mem::take(&mut self.stale) {
            self.tools = self.look()?;
            self.windows.clear();
        }
        for window in &windows {
            if !self.windows.contains(window) {
                self.select(*window)?;
            }
        }
        self.windows = windows;
        self.link.flush()?;
        Ok(())
    }

    /// The pens the server has now.
    fn look(&self) -> Result<HashMap<u16, Tool>, Failure> {
        let devices = self.link.xinput_xi_query_device(xinput::Device::ALL)?;
        let mut tools = HashMap::new();
        for device in devices.reply()?.infos {
            let slave = device.type_ == xinput::DeviceType::SLAVE_POINTER;
            let Some(mut tool) = self.tool(&device).filter(|_| slave && device.enabled) else {
                continue;
            };
            let id = u8::try_from(device.deviceid)?;
            // A device may go at any time, and one that tells nothing when it leaves is a pen too.
            if let Ok(opened) = self.link.xinput_open_device(id)?.reply() {
                let mut kinds = opened.class_info.iter();
                let kind = kinds.find(|info| info.class_id == xinput::InputClass::PROXIMITY);
                tool.leaves = kind
                    .map(|kind| u32::from(id) << 8 | (u32::from(kind.event_type_base) + LEAVES));
            }
            let name = String::from_utf8_lossy(&device.name);
            log::info!(target: "desktop", "a pen on the X server: {name}");
            tools.insert(device.deviceid, tool);
        }
        Ok(tools)
    }

    /// What the driver says that a device is.
    fn kind(&self, device: u16) -> Option<Vec<u8>> {
        let atom = u32::from(AtomEnum::ATOM);
        let asked = self
            .link
            .xinput_xi_get_property(device, false, self.kind, atom, 0, 1);
        let kind = match asked.ok()?.reply().ok()?.items {
            xinput::XIGetPropertyItems::Data32(atoms) => *atoms.first()?,
            _ => return None,
        };
        Some(self.link.get_atom_name(kind).ok()?.reply().ok()?.name)
    }

    /// The pen that `device` is, if it is one.
    fn tool(&self, device: &xinput::XIDeviceInfo) -> Option<Tool> {
        let name = String::from_utf8_lossy(&device.name).to_lowercase();
        // A touchscreen tells of pressure as well, and a tablet's mouse lies on it.
        let touched = |class: &xinput::DeviceClass| matches!(class.data, DeviceClassData::Touch(_));
        if device.classes.iter().any(touched) || name.contains("cursor") {
            return None;
        }
        let kind = self.kind(device.deviceid);
        if kind.as_deref().is_some_and(|kind| !ENDS.contains(&kind)) {
            return None;
        }
        let find = |is: &dyn Fn(&xinput::DeviceClassDataValuator) -> bool| {
            device.classes.iter().find_map(|class| match &class.data {
                DeviceClassData::Valuator(axis) if is(axis) => Some(Axis {
                    number: usize::from(axis.number),
                    least: real(axis.min),
                    most: real(axis.max),
                    value: real(axis.value),
                    used: false,
                }),
                _ => None,
            })
        };
        let axis = |label| find(&|axis| axis.label == label);
        // The first two are the pointer's, and a tablet that works as a mouse has none that span.
        let place = |number| {
            find(&|axis| axis.number == number && axis.mode == xinput::ValuatorMode::ABSOLUTE)
        };
        let tilt = self.tilt.map(axis);
        let named = ["pen", "stylus", "eraser"]
            .iter()
            .any(|is| name.contains(is));
        // The pad of a tablet, and the part of it for fingers, may tell of pressure too.
        if kind.is_none() && !named && tilt.iter().any(Option::is_none) {
            return None;
        }
        Some(Tool {
            eraser: kind.map_or_else(|| name.contains("eraser"), |kind| kind == ENDS[1]),
            place: place(0).zip(place(1)).map(<[Axis; 2]>::from),
            pressure: axis(self.pressure).filter(|axis| axis.most > axis.least)?,
            tilt,
            wheel: axis(self.wheel),
            leaves: None,
        })
    }

    /// Have the server tell of the pens over `window`, which may be gone by now.
    fn select(&self, window: u32) -> Result<(), Failure> {
        let mask = xinput::XIEventMask::MOTION
            | xinput::XIEventMask::BUTTON_PRESS
            | xinput::XIEventMask::BUTTON_RELEASE;
        let masks = self.tools.keys().map(|&deviceid| xinput::EventMask {
            deviceid,
            mask: vec![mask],
        });
        let masks: Vec<_> = masks.collect();
        if masks.is_empty() {
            return Ok(());
        }
        let selected = self.link.xinput_xi_select_events(window, &masks)?;
        selected.ignore_error();
        let leaves: Vec<_> = self.tools.values().filter_map(|tool| tool.leaves).collect();
        let selected = self.link.xinput_select_extension_event(window, &leaves)?;
        selected.ignore_error();
        Ok(())
    }

    fn read(&mut self, sure: bool, reports: &mut Vec<Report>) -> Result<(), Failure> {
        if sure && !self.tools.is_empty() {
            self.link.get_input_focus()?.reply()?;
        }
        while let Some(event) = self.link.poll_for_event()? {
            let (event, down) = match event {
                Event::XinputMotion(event) => (event, None),
                Event::XinputButtonPress(event) => (event, Some(true)),
                Event::XinputButtonRelease(event) => (event, Some(false)),
                Event::ConfigureNotify(event) if event.window == self.root => {
                    self.size = (event.width, event.height);
                    continue;
                }
                Event::XinputHierarchy(_) => {
                    self.stale = true;
                    continue;
                }
                Event::XinputProximityOut(event) => {
                    // The highest bit says that more of the same follows.
                    if let Some(tool) = self.tools.get_mut(&u16::from(event.device_id & 0x7f)) {
                        tool.pressure.value = tool.pressure.least;
                        reports.push(Report {
                            window: u64::from(event.event),
                            tool: u32::from(event.device_id & 0x7f),
                            at: (f64::from(event.event_x), f64::from(event.event_y)),
                            nib: None,
                            ms: event.time,
                            made: Made::Move,
                        });
                    }
                    continue;
                }
                _ => continue,
            };
            if let Some(tool) = self.tools.get_mut(&event.deviceid) {
                reports.extend(tool.did(&event, down, self.size));
            }
        }
        Ok(())
    }
}

/// An axis of a device.
#[derive(Clone, Copy, Debug)]
struct Axis {
    number: usize,
    least: f64,
    most: f64,
    value: f64,
    /// Whether it ever told of anything but zero.
    used: bool,
}

impl Axis {
    /// How far along the axis it is, from 0 to 1.
    fn part(&self) -> f64 {
        ((self.value - self.least) / (self.most - self.least)).clamp(0.0, 1.0)
    }

    /// Where along `length` pixels it is, of which each has the same share of the axis.
    fn along(&self, length: f64) -> f64 {
        (self.value - self.least) / (self.most - self.least + 1.0).max(1.0) * length
    }

    /// The degrees of a tilt. The drivers count them as they are; one whose axis is longer than
    /// that has it stand for the 64 degrees a pen can lean.
    fn degrees(&self) -> f64 {
        let end = self.most.abs().max(self.least.abs());
        if end <= 90.0 {
            self.value
        } else {
            self.value / end * 64.0
        }
    }

    /// The twist on the wheel, which goes around once from end to end and stands at zero a quarter
    /// turn before the pen's own; zero for a pen that has none.
    fn twist(&self) -> f64 {
        if self.used {
            (self.value * 360.0 / (self.most - self.least + 1.0).max(1.0) - 90.0).rem_euclid(360.0)
        } else {
            0.0
        }
    }
}

/// One end of a pen, which is a device of its own.
#[derive(Debug)]
struct Tool {
    eraser: bool,
    /// Where it is on the screen, across and down.
    place: Option<[Axis; 2]>,
    pressure: Axis,
    tilt: [Option<Axis>; 2],
    wheel: Option<Axis>,
    /// What to ask the server for to hear that it leaves.
    leaves: Option<u32>,
}

impl Tool {
    /// What the event says of the pen on a screen of `size`: motion, or a button that went `down` or
    /// up.
    fn did(
        &mut self,
        event: &xinput::MotionEvent,
        down: Option<bool>,
        size: (u16, u16),
    ) -> Vec<Report> {
        let told = valuators(&event.valuator_mask, &event.axisvalues);
        let place = self.place.iter_mut().flatten();
        let lean = self.tilt.iter_mut().flatten();
        let axes = place.chain(lean).chain(&mut self.wheel);
        for axis in axes.chain([&mut self.pressure]) {
            if let Some((_, value)) = told.iter().find(|(number, _)| *number == axis.number) {
                (axis.value, axis.used) = (*value, axis.used || *value != 0.0);
            }
        }
        // The buttons are those before the event.
        let held = |button: u32| {
            if down.is_some() && event.detail == button {
                return down == Some(true);
            }
            let buttons = event.button_mask.first().copied().unwrap_or(0);
            buttons & 1 << button != 0
        };
        let tilt = self
            .tilt
            .map(|axis| axis.map_or(0.0, |axis| axis.degrees() as f32));
        let nib = Nib {
            pressure: if held(1) {
                self.pressure.part() as f32
            } else {
                0.0
            },
            tilt: (tilt[0], tilt[1]),
            twist: self.wheel.map_or(0.0, |axis| axis.twist() as f32),
            contact: held(1),
            eraser: self.eraser,
            barrel: u8::from(held(3)) | u8::from(held(2)) << 1,
        };
        let at = self.at(event, size);
        let report = |made| Report {
            window: u64::from(event.event),
            tool: u32::from(event.deviceid),
            at,
            nib: Some(nib),
            ms: event.time,
            made,
        };
        let button = match event.detail {
            1 => MouseButton::Left,
            2 => MouseButton::Middle,
            3 => MouseButton::Right,
            _ => return vec![report(Made::Move)],
        };
        match down {
            // The pointer may be told to be here first, where the window is one it comes into.
            Some(down) => vec![report(Made::Move), report(Made::Button(button, down))],
            None => vec![report(Made::Move)],
        }
    }

    /// Where in the event's window the pen is, on a screen of `size`.
    fn at(&self, event: &xinput::MotionEvent, size: (u16, u16)) -> (f64, f64) {
        let Some([across, down]) = &self.place else {
            return (point(event.event_x), point(event.event_y));
        };
        let on = |axis: &Axis, size: u16, root, inside| {
            let corner = point(root) - point(inside);
            axis.along(f64::from(size)) - corner
        };
        (
            on(across, size.0, event.root_x, event.event_x),
            on(down, size.1, event.root_y, event.event_y),
        )
    }
}

/// The axes an event tells of, by their numbers.
fn valuators(mask: &[u32], values: &[Fp3232]) -> Vec<(usize, f64)> {
    let numbers = (0..mask.len() * 32).filter(|n| mask[n / 32] & 1 << (n % 32) != 0);
    numbers
        .zip(values.iter().map(|value| real(*value)))
        .collect()
}

fn real(value: Fp3232) -> f64 {
    f64::from(value.integral) + f64::from(value.frac) / 4_294_967_296.0
}

fn point(value: Fp1616) -> f64 {
    f64::from(value) / 65_536.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn axis(number: usize, least: f64, most: f64) -> Axis {
        Axis {
            number,
            least,
            most,
            value: 0.0,
            used: false,
        }
    }

    fn tool() -> Tool {
        Tool {
            eraser: false,
            place: Some([axis(0, 0.0, 65535.0), axis(1, 0.0, 65535.0)]),
            pressure: axis(2, 0.0, 65535.0),
            tilt: [Some(axis(3, -64.0, 63.0)), Some(axis(4, -64.0, 63.0))],
            wheel: Some(axis(5, -900.0, 899.0)),
            leaves: None,
        }
    }

    const SCREEN: (u16, u16) = (1024, 512);

    /// An event over a window at (100, 50) of a pointer that was at (110.5, 70), with the values of
    /// the first axes and the buttons `held` before it.
    fn event(detail: u32, held: u32, values: &[i32]) -> xinput::MotionEvent {
        let axisvalues = values.iter().map(|&integral| Fp3232 { integral, frac: 0 });
        xinput::MotionEvent {
            response_type: 35,
            extension: 131,
            sequence: 1,
            length: 0,
            event_type: xinput::MOTION_EVENT,
            deviceid: 8,
            time: 77,
            detail,
            root: 1,
            event: 5,
            child: 0,
            root_x: 110 << 16 | 1 << 15,
            root_y: 70 << 16,
            event_x: 10 << 16 | 1 << 15,
            event_y: 20 << 16,
            sourceid: 8,
            flags: xinput::PointerEventFlags::default(),
            mods: xinput::ModifierInfo::default(),
            group: xinput::GroupInfo::default(),
            button_mask: vec![held],
            valuator_mask: vec![(1 << values.len()) - 1],
            axisvalues: axisvalues.collect(),
        }
    }

    #[test]
    fn a_device_tells_what_its_pen_does() {
        let mut tool = tool();
        let to = [65536 * 3 / 8, 65536 / 4];
        let hover = tool.did(&event(0, 0, &[to[0], to[1], 0, 30, -20, 675]), None, SCREEN);
        let nib = hover[0].nib.expect("in range");
        assert_eq!(hover.len(), 1);
        assert_eq!((hover[0].at, hover[0].ms), ((284.0, 78.0), 77));
        assert_eq!((nib.tilt, nib.twist), ((30.0, -20.0), 45.0));
        assert!(!nib.contact && nib.barrel == 0);

        let down = event(1, 0, &[to[0], to[1], 32768]);
        let press = tool.did(&down, Some(true), SCREEN);
        let nib = press[1].nib.expect("in range");
        assert_eq!(press[1].made, Made::Button(MouseButton::Left, true));
        assert!(nib.contact && (nib.pressure - 0.5).abs() < 0.001);
        assert_eq!(nib.tilt, (30.0, -20.0), "what is not told of stays");
        let held = |reports: &[Report]| reports[0].nib.map(|nib| (nib.contact, nib.barrel));
        let barrel = tool.did(&event(3, 1 << 1, &[]), Some(true), SCREEN);
        assert_eq!(
            (held(&barrel), barrel[0].at),
            (Some((true, 1)), (284.0, 78.0))
        );
        let other = tool.did(&event(0, 1 << 2, &[]), None, SCREEN);
        assert_eq!(held(&other), Some((false, 2)));
        let lift = tool.did(&event(1, 1 << 1, &[to[0], to[1], 0]), Some(false), SCREEN);
        let nib = lift[1].nib.expect("in range");
        assert!(!nib.contact && nib.pressure == 0.0);
        assert_eq!(lift[1].made, Made::Button(MouseButton::Left, false));
    }

    #[test]
    fn a_tablet_that_works_as_a_mouse_is_where_the_pointer_is() {
        let mut tool = Tool {
            place: None,
            ..tool()
        };
        let moved = tool.did(&event(0, 0, &[5, 5]), None, SCREEN);
        assert_eq!(moved[0].at, (10.5, 20.0));
    }

    #[test]
    fn a_pen_that_never_turns_has_no_twist() {
        let mut tool = tool();
        let mut twist = |wheel| {
            let told = tool.did(&event(0, 0, &[0, 0, 0, 0, 0, wheel]), None, SCREEN);
            told[0].nib.map(|nib| nib.twist)
        };
        assert_eq!(twist(0), Some(0.0));
        assert_eq!(twist(-675), Some(135.0));
        assert_eq!(twist(0), Some(270.0));
    }

    #[test]
    fn a_long_tilt_axis_stands_for_what_a_pen_can_lean() {
        let mut long = axis(3, -32768.0, 32767.0);
        long.value = -16384.0;
        assert_eq!(long.degrees(), -32.0);
    }
}
