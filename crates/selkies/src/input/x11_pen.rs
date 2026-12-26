/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A browser's pen on the X server's pen and eraser devices.
//!
//! The images' Xvfb has the two (`xvfb-tablet.patch`), named as `X11Link` looks them up, with the
//! axes a Wacom tablet's driver and Xwayland give theirs, and XTEST drives them. A server that
//! reads the kernel's input devices, as a desktop's Xorg does, takes a uinput tablet instead
//! ([`KernelPen`]), where `/dev/uinput` serves one and the server is seen to have it, and Windows
//! one it makes itself. Any other server has no tablet to give a pen. X has one pointer, which every device moves, so there is one pen at a time: where
//! several browsers bring one, the pen that touches keeps the tablet until it lifts, the others'
//! samples dropped meanwhile.

use std::time::Instant;

use log::debug;
use pixelflux::PenSample;
#[cfg(target_os = "linux")]
use pixelflux::uinput::abs_position;

use super::x11_link::XLink;

#[cfg(not(target_os = "linux"))]
fn abs_position(v: f64, span: i32) -> i32 {
    (v.clamp(0.0, f64::from(span - 1)) / f64::from(span - 1) * POSITION_MAX as f64).round() as i32
}

/// A tablet the kernel serves, or the interposer in its place, its positions already on its axes.
pub trait KernelPen: Send {
    fn sample(&mut self, sample: &PenSample, x: i32, y: i32) -> Result<(), String>;

    /// When the pen's state has to be given again for the system to keep it; `None` where it keeps
    /// it by itself, or has no pen in range.
    fn keep_alive_due(&self) -> Option<Instant> {
        None
    }

    /// Give the pen's state again.
    fn keep_alive(&mut self) {}
}

#[cfg(target_os = "linux")]
impl KernelPen for pixelflux::uinput::Pen {
    fn sample(&mut self, sample: &PenSample, x: i32, y: i32) -> Result<(), String> {
        pixelflux::uinput::Pen::sample(self, sample, x, y)
    }
}

/// The tablet's axes: x, y, pressure, tilt x, tilt y, and the wheel, which carries the twist.
pub type PenAxes = [i32; 6];

/// The largest value of the x and y axes, which span the screen.
const POSITION_MAX: i64 = 262_143;
/// The largest value of the pressure axis.
const PRESSURE_MAX: f64 = 65_535.0;
/// The tip, or the eraser's end, is the left button to an application that knows no tablet.
const TIP: u8 = 1;
/// The X buttons of the barrel's: the first is the right button, as a pen's is in a browser.
const BARREL: [(u8, u8); 2] = [(1, 3), (2, 2)];

/// What a pen device reports beside its axes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PenEvent {
    ProximityIn,
    ProximityOut,
    Motion,
    Button(u8, bool),
}

/// The pen in range.
struct Near {
    pen: u64,
    eraser: bool,
    /// It is the mouse, the kernel's tablet being out of the server's reach.
    pointer: bool,
    contact: bool,
    barrel: u8,
    axes: PenAxes,
}

/// The tablet's state: which pen is in range, and what it holds down.
#[derive(Default)]
pub struct XPen {
    near: Option<Near>,
    kernel: Option<Box<dyn KernelPen>>,
}

impl XPen {
    /// Report samples on `pen`, which the server reads, rather than over XTEST.
    pub fn use_kernel(&mut self, pen: Box<dyn KernelPen>) {
        self.kernel = Some(pen);
    }

    /// When the pen's state is due again ([`KernelPen::keep_alive_due`]).
    pub fn keep_alive_due(&self) -> Option<Instant> {
        self.kernel.as_ref()?.keep_alive_due()
    }

    /// Give the pen's state again once that is due.
    pub fn keep_alive_if_due(&mut self) {
        if let Some(kernel) = &mut self.kernel
            && kernel
                .keep_alive_due()
                .is_some_and(|at| at <= Instant::now())
        {
            kernel.keep_alive();
        }
    }

    /// Report one sample, its position in root coordinates, and flush it.
    pub fn sample(&mut self, link: &dyn XLink, s: &PenSample) {
        if let Some(near) = &self.near
            && near.pen != s.pen
            && (s.out || near.contact || near.barrel != 0)
        {
            return;
        }
        if self.kernel.is_some() {
            self.kernel_sample(link, s);
        } else {
            self.xtest_sample(link, s);
        }
        link.flush();
    }

    fn xtest_sample(&mut self, link: &dyn XLink, s: &PenSample) {
        if let Some(near) = &mut self.near
            && (s.out || near.pen != s.pen || near.eraser != s.eraser)
        {
            near.axes[2] = 0;
            near.buttons(link, false, 0);
            link.fake_pen(near.eraser, PenEvent::ProximityOut, near.axes);
            self.near = None;
        }
        if s.out {
            return;
        }
        let Some(size) = link.root_size() else {
            return;
        };
        let axes = axes(s, size);
        let near = self.near.get_or_insert_with(|| {
            link.fake_pen(s.eraser, PenEvent::ProximityIn, axes);
            Near::new(s, false)
        });
        near.axes = axes;
        link.fake_pen(near.eraser, PenEvent::Motion, axes);
        near.buttons(link, s.contact, s.barrel);
    }

    /// Report one sample on the kernel's tablet. Every display server of the machine may read it,
    /// so it goes there only while this one does, and is the mouse otherwise; a stroke the server
    /// loses ends, and the pen draws again once it has lifted. The server spans the tablet over
    /// its whole screen, which a pen coming into range makes sure of.
    fn kernel_sample(&mut self, link: &dyn XLink, s: &PenSample) {
        let screen = link.kernel_pen_screen();
        if screen.is_none() {
            self.leave_kernel();
        }
        if self
            .near
            .as_ref()
            .is_some_and(|n| n.pointer && screen.is_some() && !n.contact && n.barrel == 0)
        {
            self.near = None;
        }
        if s.out && self.near.is_none() {
            return;
        }
        let near = self.near.get_or_insert_with(|| {
            if screen.is_some() {
                link.span_kernel_pen();
            }
            Near::new(s, screen.is_none())
        });
        if near.pointer {
            if s.out {
                near.buttons(link, false, 0);
            } else {
                let at = |v: f64| v.clamp(0.0, f64::from(i16::MAX)) as i16;
                link.fake_motion(at(s.x), at(s.y), false);
                near.buttons(link, s.contact, s.barrel);
            }
        } else if let (Some(kernel), Some(screen)) = (&mut self.kernel, screen) {
            report(&mut **kernel, screen, s);
            (near.contact, near.barrel) = (s.contact, s.barrel);
        }
        (near.pen, near.eraser) = (s.pen, s.eraser);
        if s.out {
            self.near = None;
        }
    }

    /// The server's devices changed: a tablet it no longer reads loses the pen at once.
    pub fn devices_changed(&mut self, link: &dyn XLink) {
        if self.near.as_ref().is_some_and(|n| !n.pointer)
            && self.kernel.is_some()
            && link.kernel_pen_screen().is_none()
        {
            self.leave_kernel();
        }
    }

    /// Take the pen out of the kernel tablet's range. The server released its buttons with the
    /// device, so what it holds is only waited for to lift.
    fn leave_kernel(&mut self) {
        if let (Some(kernel), Some(near)) = (&mut self.kernel, &mut self.near)
            && !near.pointer
        {
            let out = PenSample {
                out: true,
                ..PenSample::default()
            };
            report(&mut **kernel, (2, 2), &out);
            near.pointer = true;
        }
    }
}

impl Near {
    fn new(s: &PenSample, pointer: bool) -> Self {
        Self {
            pen: s.pen,
            eraser: s.eraser,
            pointer,
            contact: false,
            barrel: 0,
            axes: PenAxes::default(),
        }
    }

    /// Press and release what `contact` and `barrel` changed.
    fn buttons(&mut self, link: &dyn XLink, contact: bool, barrel: u8) {
        let send = |button, down| {
            if self.pointer {
                link.fake_button(button, down);
            } else {
                link.fake_pen(self.eraser, PenEvent::Button(button, down), self.axes);
            }
        };
        if contact != self.contact {
            send(TIP, contact);
        }
        for (bit, button) in BARREL {
            if (barrel ^ self.barrel) & bit != 0 {
                send(button, barrel & bit != 0);
            }
        }
        (self.contact, self.barrel) = (contact, barrel);
    }
}

/// Write one sample to the kernel's tablet, whose axes span a screen of `width` by `height`.
/// Every browser's pen is one tool there: the libinput driver makes an X device of each tool's
/// serial and keeps it, and a server has room for few. The barrel's buttons change places, since
/// X drivers make the first the middle button.
fn report(kernel: &mut dyn KernelPen, (width, height): (u16, u16), s: &PenSample) {
    let sample = PenSample {
        pen: 0,
        barrel: (s.barrel & 1) << 1 | s.barrel >> 1 & 1,
        ..*s
    };
    let axis = |v, extent: u16| abs_position(v, i32::from(extent).max(2));
    if let Err(e) = kernel.sample(&sample, axis(s.x, width), axis(s.y, height)) {
        debug!(target: "input", "uinput pen: {e}");
    }
}

/// Bring the kernel tablet's eraser into range and out again, where the pointer is; its pen does
/// the same first of its own (`pixelflux::uinput::Pen`).
pub fn show_tools(kernel: &mut dyn KernelPen, link: &dyn XLink) {
    let (Some(screen), Ok((x, y, _))) = (link.kernel_pen_screen(), link.query_pointer()) else {
        return;
    };
    for out in [false, true] {
        let sample = PenSample {
            x: x.into(),
            y: y.into(),
            eraser: true,
            out,
            ..PenSample::default()
        };
        report(kernel, screen, &sample);
    }
}

/// A sample's axes on a screen of `size`: a pixel is the first position the server maps back to
/// it, the tilt is in degrees, and the wheel counts fifths of a degree from the twist a quarter
/// turn on, as Xwayland and the Wacom driver report an art pen's.
fn axes(s: &PenSample, (width, height): (u16, u16)) -> PenAxes {
    let position = |v: f64, size: u16| {
        let size = i64::from(size.max(1));
        let v = (v as i64).clamp(0, size - 1);
        ((v * (POSITION_MAX + 1) + size - 1) / size) as i32
    };
    let twist = (s.twist + 90.0 + 180.0).rem_euclid(360.0) - 180.0;
    [
        position(s.x, width),
        position(s.y, height),
        (s.pressure * PRESSURE_MAX).round() as i32,
        s.tilt.0.round() as i32,
        s.tilt.1.round() as i32,
        (twist * 5.0).round() as i32,
    ]
}
