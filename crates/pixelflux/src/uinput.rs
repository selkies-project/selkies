//! Kernel input devices for host-capture injection, over `/dev/uinput`.
//!
//! A host session takes its input from the kernel, so a uinput keyboard and
//! pointer reach it whatever display server it runs: no compositor protocol to
//! advertise, no portal on the bus, and no consent dialog to answer. That puts
//! it on the host-capture input ladder below libei and the virtual keyboard and
//! pointer protocols, which a compositor may not offer, and above the portal's
//! own methods (a socket write to the compositor lands in about 4 us, a uinput
//! write in about 12 us, a portal call in about 2 ms); it is taken only where
//! `/dev/uinput` is writable — a bare-metal host rather than an unprivileged
//! container.
//!
//! The pointer carries a normalized absolute axis rather than the layout's own
//! pixels: a uinput device fixes its axis range when the kernel creates it,
//! while the union layout changes whenever a display is added or resized.

use std::ffi::c_ulong;
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, OwnedFd};

const IOC_WRITE: c_ulong = 1;
const UINPUT_NAME_LEN: usize = 80;

/// `_IOW('U', nr, size)`, the encoding `<linux/uinput.h>` gives its setup ioctls.
const fn iow(nr: c_ulong, size: c_ulong) -> c_ulong {
    (IOC_WRITE << 30) | (size << 16) | (b'U' as c_ulong) << 8 | nr
}
/// `_IO('U', nr)`, for the ioctls that carry no argument.
const fn io(nr: c_ulong) -> c_ulong {
    ((b'U' as c_ulong) << 8) | nr
}

const UI_DEV_CREATE: c_ulong = io(1);
const UI_DEV_DESTROY: c_ulong = io(2);
const UI_DEV_SETUP: c_ulong = iow(3, std::mem::size_of::<UinputSetup>() as c_ulong);
const UI_ABS_SETUP: c_ulong = iow(4, std::mem::size_of::<UinputAbsSetup>() as c_ulong);
const UI_SET_EVBIT: c_ulong = iow(100, 4);
const UI_SET_KEYBIT: c_ulong = iow(101, 4);
const UI_SET_RELBIT: c_ulong = iow(102, 4);
const UI_SET_ABSBIT: c_ulong = iow(103, 4);
const UI_SET_MSCBIT: c_ulong = iow(104, 4);
const UI_SET_PROPBIT: c_ulong = iow(110, 4);

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_MSC: u16 = 0x04;
pub const MSC_SERIAL: u16 = 0x00;
pub const INPUT_PROP_DIRECT: u16 = 0x01;
const SYN_REPORT: u16 = 0;
const BTN_MISC: u16 = 0x100;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_TOOL_PEN: u16 = 0x140;
const BTN_TOOL_RUBBER: u16 = 0x141;
const BTN_TOUCH: u16 = 0x14a;
const BARREL: [(u8, u16); 2] = [(1, 0x14b), (2, 0x14c)];
pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
const ABS_PRESSURE: u16 = 0x18;
const ABS_TILT_X: u16 = 0x1a;
const ABS_TILT_Y: u16 = 0x1b;
const BUS_VIRTUAL: u16 = 0x06;

/// The span an absolute axis is declared over; positions are scaled onto it.
pub const ABS_RANGE: i32 = 65535;
/// The tablet's position units per millimetre: libinput takes no tablet whose axes have no
/// resolution, and this one gives a plausible size.
const POSITION_RESOLUTION: i32 = 200;
const PRESSURE_RANGE: i32 = 4095;
/// Tilt in hundredths of a degree, its resolution in units per radian as the kernel defines it.
const TILT_RANGE: i32 = 9000;
const TILT_RESOLUTION: i32 = 5730;
/// What the tablet is, for whoever serves one other than through the kernel ([`PenTip`]): its
/// name and product, its keys, its `MSC_SERIAL` and `INPUT_PROP_DIRECT` beside them, and each
/// axis with its range and resolution.
pub const TABLET_NAME: &str = "Selkies Virtual Pen";
pub const TABLET_PRODUCT: u16 = 0x0003;
pub const TABLET_KEYS: [u16; 5] = [
    BTN_TOOL_PEN,
    BTN_TOOL_RUBBER,
    BTN_TOUCH,
    BARREL[0].1,
    BARREL[1].1,
];
pub const TABLET_AXES: [(u16, i32, i32, i32); 5] = [
    (ABS_X, 0, ABS_RANGE, POSITION_RESOLUTION),
    (ABS_Y, 0, ABS_RANGE, POSITION_RESOLUTION),
    (ABS_PRESSURE, 0, PRESSURE_RANGE, 0),
    (ABS_TILT_X, -TILT_RANGE, TILT_RANGE, TILT_RESOLUTION),
    (ABS_TILT_Y, -TILT_RANGE, TILT_RANGE, TILT_RESOLUTION),
];

/// `v` of a `span`-pixel extent on an absolute axis: 0 at the first pixel, `ABS_RANGE` at the last.
pub fn abs_position(v: f64, span: i32) -> i32 {
    (v.clamp(0.0, f64::from(span - 1)) / f64::from(span - 1) * f64::from(ABS_RANGE)).round() as i32
}

#[repr(C)]
#[derive(Default)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; UINPUT_NAME_LEN],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Default)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    absinfo: AbsInfo,
}

#[repr(C)]
struct InputEvent {
    sec: i64,
    usec: i64,
    kind: u16,
    code: u16,
    value: i32,
}

#[cfg(test)]
pub(crate) fn test_events(bytes: &[u8]) -> Vec<(u16, u16, i32)> {
    let kind = std::mem::offset_of!(InputEvent, kind);
    let code = std::mem::offset_of!(InputEvent, code);
    let value = std::mem::offset_of!(InputEvent, value);
    bytes
        .as_chunks::<{ std::mem::size_of::<InputEvent>() }>()
        .0
        .iter()
        .map(|e| {
            (
                u16::from_ne_bytes(e[kind..kind + 2].try_into().unwrap()),
                u16::from_ne_bytes(e[code..code + 2].try_into().unwrap()),
                i32::from_ne_bytes(e[value..value + 4].try_into().unwrap()),
            )
        })
        .collect()
}

/// Whether this process can create kernel input devices.
pub fn available() -> bool {
    OpenOptions::new().write(true).open("/dev/uinput").is_ok()
}

/// Declare absolute axis `code` over `minimum..=maximum`.
unsafe fn abs(
    fd: i32,
    code: u16,
    minimum: i32,
    maximum: i32,
    resolution: i32,
) -> Result<(), String> {
    unsafe { set(fd, UI_SET_ABSBIT, c_ulong::from(code))? };
    let setup = UinputAbsSetup {
        code,
        absinfo: AbsInfo {
            minimum,
            maximum,
            resolution,
            ..AbsInfo::default()
        },
    };
    if unsafe { libc::ioctl(fd, UI_ABS_SETUP as _, &setup as *const _) } < 0 {
        return Err(format!(
            "UI_ABS_SETUP {code}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

unsafe fn set(fd: i32, request: c_ulong, value: c_ulong) -> Result<(), String> {
    if unsafe { libc::ioctl(fd, request as _, value) } < 0 {
        return Err(format!(
            "uinput ioctl {request:#x}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// One kernel device: the fd that created it carries its events until it drops.
pub struct Device {
    fd: OwnedFd,
}

impl Device {
    #[cfg(test)]
    pub(crate) fn from_test_fd(fd: OwnedFd) -> Self {
        Self { fd }
    }

    fn open(
        name: &str,
        product: u16,
        build: impl Fn(i32) -> Result<(), String>,
    ) -> Result<Self, String> {
        let file = OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .map_err(|e| format!("open /dev/uinput: {e}"))?;
        let fd: OwnedFd = file.into();
        let raw = fd.as_raw_fd();
        unsafe { set(raw, UI_SET_EVBIT, c_ulong::from(EV_SYN))? };
        build(raw)?;
        let mut setup = UinputSetup {
            id: InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x1d6b,
                product,
                version: 1,
            },
            name: [0; UINPUT_NAME_LEN],
            ff_effects_max: 0,
        };
        let bytes = name.as_bytes();
        let n = bytes.len().min(UINPUT_NAME_LEN - 1);
        setup.name[..n].copy_from_slice(&bytes[..n]);
        if unsafe { libc::ioctl(raw, UI_DEV_SETUP as _, &setup as *const _) } < 0 {
            return Err(format!("UI_DEV_SETUP: {}", std::io::Error::last_os_error()));
        }
        if unsafe { libc::ioctl(raw, UI_DEV_CREATE as _) } < 0 {
            return Err(format!(
                "UI_DEV_CREATE: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { fd })
    }

    /// A keyboard carrying the whole `KEY_*` block; the `BTN_*` codes above it
    /// are left out, or the device reads as a pad rather than a keyboard.
    pub fn keyboard() -> Result<Self, String> {
        Self::open("Selkies Virtual Keyboard", 0x0001, |fd| unsafe {
            set(fd, UI_SET_EVBIT, c_ulong::from(EV_KEY))?;
            for code in 1..BTN_MISC {
                set(fd, UI_SET_KEYBIT, c_ulong::from(code))?;
            }
            Ok(())
        })
    }

    /// A pointer with both motion kinds: absolute for a placed position,
    /// relative for a locked pointer whose delta must stay a delta.
    pub fn pointer() -> Result<Self, String> {
        Self::open("Selkies Virtual Pointer", 0x0002, |fd| unsafe {
            set(fd, UI_SET_EVBIT, c_ulong::from(EV_KEY))?;
            set(fd, UI_SET_EVBIT, c_ulong::from(EV_REL))?;
            set(fd, UI_SET_EVBIT, c_ulong::from(EV_ABS))?;
            for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                set(fd, UI_SET_KEYBIT, c_ulong::from(code))?;
            }
            for code in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL] {
                set(fd, UI_SET_RELBIT, c_ulong::from(code))?;
            }
            for code in [ABS_X, ABS_Y] {
                abs(fd, code, 0, ABS_RANGE, 0)?;
            }
            Ok(())
        })
    }

    /// A screen tablet for browsers' pens: a pen end and an eraser end, each pen told apart by
    /// its serial, with pressure, tilt and two barrel buttons.
    pub fn tablet() -> Result<Self, String> {
        Self::open(TABLET_NAME, TABLET_PRODUCT, |fd| unsafe {
            for kind in [EV_KEY, EV_ABS, EV_MSC] {
                set(fd, UI_SET_EVBIT, c_ulong::from(kind))?;
            }
            for code in TABLET_KEYS {
                set(fd, UI_SET_KEYBIT, c_ulong::from(code))?;
            }
            set(fd, UI_SET_MSCBIT, c_ulong::from(MSC_SERIAL))?;
            set(fd, UI_SET_PROPBIT, c_ulong::from(INPUT_PROP_DIRECT))?;
            for (code, minimum, maximum, resolution) in TABLET_AXES {
                abs(fd, code, minimum, maximum, resolution)?;
            }
            Ok(())
        })
    }

    /// Write one event and the `SYN_REPORT` that closes its report.
    pub fn emit(&self, kind: u16, code: u16, value: i32) -> Result<(), String> {
        self.emit_report(&[(kind, code, value)])
    }

    /// Write one report: its events, then the `SYN_REPORT` that closes it.
    pub fn emit_report(&self, report: &[(u16, u16, i32)]) -> Result<(), String> {
        let events: Vec<InputEvent> = report
            .iter()
            .chain([&(EV_SYN, SYN_REPORT, 0)])
            .map(|&(kind, code, value)| InputEvent {
                sec: 0,
                usec: 0,
                kind,
                code,
                value,
            })
            .collect();
        let bytes = unsafe {
            std::slice::from_raw_parts(
                events.as_ptr() as *const u8,
                std::mem::size_of_val(events.as_slice()),
            )
        };
        let written = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                bytes.as_ptr() as *const libc::c_void,
                bytes.len(),
            )
        };
        if written < 0 {
            return Err(format!("uinput write: {}", std::io::Error::last_os_error()));
        }
        Ok(())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { libc::ioctl(self.fd.as_raw_fd(), UI_DEV_DESTROY as _) };
    }
}

/// The keyboard and pointer one host session injects through.
pub struct Pair {
    pub keyboard: Device,
    pub pointer: Device,
}

impl Pair {
    /// Both devices, or `None` where the kernel cannot serve them, which is
    /// what sends injection down to the libei and portal rungs.
    pub fn open() -> Option<Self> {
        if !available() {
            return None;
        }
        match (Device::keyboard(), Device::pointer()) {
            (Ok(keyboard), Ok(pointer)) => Some(Self { keyboard, pointer }),
            (keyboard, pointer) => {
                for err in [keyboard.err(), pointer.err()].into_iter().flatten() {
                    eprintln!("[HostCapture] uinput unavailable: {err}");
                }
                None
            }
        }
    }
}

/// The tablet browsers' pens reach a host session by, and the tool its last report left in
/// range: the host's own libinput makes a tablet tool of each pen end and serial.
pub struct Pen {
    device: Device,
    tip: PenTip,
}

impl Pen {
    /// The tablet, or `None` where the kernel cannot serve it.
    pub fn open() -> Option<Self> {
        if !available() {
            return None;
        }
        match Device::tablet() {
            Ok(device) => Some(Self {
                device,
                tip: PenTip::default(),
            }),
            Err(err) => {
                eprintln!("[HostCapture] uinput tablet unavailable: {err}");
                None
            }
        }
    }

    /// One sample, its position already on the tablet's axes.
    pub fn sample(&mut self, s: &crate::PenSample, x: i32, y: i32) -> Result<(), String> {
        for report in self.tip.reports(s, x, y) {
            self.device.emit_report(&report)?;
        }
        Ok(())
    }
}

/// The tablet's reports for a pen's samples, and the tool the last one left in range.
#[derive(Default)]
pub struct PenTip {
    /// The pen in range and whether its eraser end is.
    near: Option<(u64, bool)>,
    contact: bool,
    barrel: u8,
    /// A pen end has left range once. Until a tablet's pen end does, libinput takes it for one
    /// that never reports leaving and ends a still hover after 50 ms itself.
    primed: bool,
}

impl PenTip {
    /// The reports that carry `s` to the tablet. The tool in range leaves first when the sample
    /// is out of range, or from another pen or the other end; a tool comes into range hovering,
    /// so the first pressure libinput reads of it is never taken for the tool's rest, and the
    /// first that comes is preceded by a pen end entering and leaving ([`PenTip::primed`]).
    pub fn reports(&mut self, s: &crate::PenSample, x: i32, y: i32) -> Vec<Vec<(u16, u16, i32)>> {
        let tool = |eraser: bool| {
            if eraser {
                BTN_TOOL_RUBBER
            } else {
                BTN_TOOL_PEN
            }
        };
        // MSC_SERIAL is an int, and zero means a tool without one.
        let serial = |pen: u64| (pen % 0x7fff_ffff) as i32 + 1;
        let tilt = |degrees: f64| (degrees * 100.0).round().clamp(-9000.0, 9000.0) as i32;
        let mut reports = Vec::new();
        if let Some((pen, eraser)) = self
            .near
            .filter(|&(pen, eraser)| s.out || pen != s.pen || eraser != s.eraser)
        {
            let mut leave = vec![(EV_MSC, MSC_SERIAL, serial(pen))];
            if self.contact {
                leave.extend([(EV_ABS, ABS_PRESSURE, 0), (EV_KEY, BTN_TOUCH, 0)]);
            }
            for (bit, code) in BARREL {
                if self.barrel & bit != 0 {
                    leave.push((EV_KEY, code, 0));
                }
            }
            leave.push((EV_KEY, tool(eraser), 0));
            reports.push(leave);
            (self.near, self.contact, self.barrel) = (None, false, 0);
        }
        if s.out {
            return reports;
        }
        let axes = [
            (EV_MSC, MSC_SERIAL, serial(s.pen)),
            (EV_ABS, ABS_X, x),
            (EV_ABS, ABS_Y, y),
            (EV_ABS, ABS_TILT_X, tilt(s.tilt.0)),
            (EV_ABS, ABS_TILT_Y, tilt(s.tilt.1)),
        ];
        if !self.primed {
            let mut enter = axes.to_vec();
            enter.extend([(EV_ABS, ABS_PRESSURE, 0), (EV_KEY, BTN_TOOL_PEN, 1)]);
            reports.extend([enter, vec![(EV_KEY, BTN_TOOL_PEN, 0)]]);
            self.primed = true;
        }
        if self.near.is_none() {
            let mut enter = axes.to_vec();
            enter.extend([(EV_ABS, ABS_PRESSURE, 0), (EV_KEY, tool(s.eraser), 1)]);
            reports.push(enter);
            self.near = Some((s.pen, s.eraser));
        }
        let mut report = axes.to_vec();
        let pressure = (s.pressure.clamp(0.0, 1.0) * f64::from(PRESSURE_RANGE)).round() as i32;
        report.push((EV_ABS, ABS_PRESSURE, if s.contact { pressure } else { 0 }));
        if s.contact != self.contact {
            report.push((EV_KEY, BTN_TOUCH, i32::from(s.contact)));
            self.contact = s.contact;
        }
        for (bit, code) in BARREL {
            if (s.barrel ^ self.barrel) & bit != 0 {
                report.push((EV_KEY, code, i32::from(s.barrel & bit != 0)));
            }
        }
        self.barrel = s.barrel;
        reports.push(report);
        reports
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Component, Path};

    /// The events a device emits reach its consumer byte for byte.
    ///
    /// Needs the `/dev/uinput` emulator preloaded, which stands in for a kernel
    /// this machine has no node for, so it is not part of the default run:
    /// `LD_PRELOAD=<selkies>/tests/tools/uinput_shim.so UINPUT_SHIM_STREAM=/tmp/ui.bin
    /// cargo test --lib uinput -- --ignored`
    ///
    /// The emulator's ioctl log is a buffered `FILE*` this process cannot flush,
    /// so the assertion is on the event stream, which it writes straight through.
    #[test]
    #[ignore]
    fn emitted_events_reach_the_device_byte_for_byte() {
        let path = std::env::var("UINPUT_SHIM_STREAM").expect("UINPUT_SHIM_STREAM");
        let stream = Path::new(&path);
        if !(stream.is_absolute() && !stream.components().any(|c| c == Component::ParentDir)) {
            panic!("UINPUT_SHIM_STREAM={path} is not an absolute path without '..'");
        }
        let keyboard = Device::keyboard().expect("the emulator serves /dev/uinput");
        keyboard.emit(EV_KEY, 30, 1).unwrap();
        keyboard.emit(EV_KEY, 30, 0).unwrap();
        drop(keyboard);
        let raw = std::fs::read(stream).expect("event stream");
        let size = std::mem::size_of::<InputEvent>();
        let mut events: Vec<(u16, u16, i32)> = Vec::new();
        let mut at = 0;
        while at + size <= raw.len() {
            let c = &raw[at..at + size];
            events.push((
                u16::from_ne_bytes([c[16], c[17]]),
                u16::from_ne_bytes([c[18], c[19]]),
                i32::from_ne_bytes([c[20], c[21], c[22], c[23]]),
            ));
            at += size;
        }
        assert_eq!(
            events,
            vec![
                (EV_KEY, 30, 1),
                (EV_SYN, SYN_REPORT, 0),
                (EV_KEY, 30, 0),
                (EV_SYN, SYN_REPORT, 0),
            ],
            "stream was {events:?}"
        );
    }

    /// A pen's samples become the reports of a tablet tool: into range hovering, the tip and a
    /// barrel button, the eraser end and another pen as tools of their own, out of range.
    #[test]
    fn a_pen_is_reported_as_a_tablet_tool() {
        let sample = |pen, contact, eraser, barrel, out| crate::PenSample {
            pressure: 0.5,
            tilt: (30.0, -20.0),
            contact,
            eraser,
            barrel,
            out,
            pen,
            ..Default::default()
        };
        let axes = |pen: i32| {
            vec![
                (EV_MSC, MSC_SERIAL, pen + 1),
                (EV_ABS, ABS_X, 10),
                (EV_ABS, ABS_Y, 20),
                (EV_ABS, ABS_TILT_X, 3000),
                (EV_ABS, ABS_TILT_Y, -2000),
            ]
        };
        let with = |mut report: Vec<(u16, u16, i32)>, more: &[(u16, u16, i32)]| {
            report.extend_from_slice(more);
            report
        };
        let mut tip = PenTip::default();
        let enter = with(
            axes(1),
            &[(EV_ABS, ABS_PRESSURE, 0), (EV_KEY, BTN_TOOL_PEN, 1)],
        );
        assert!(
            tip.reports(&sample(1, false, false, 0, true), 10, 20)
                .is_empty(),
            "a pen never in range has nothing to leave"
        );
        assert_eq!(
            tip.reports(&sample(1, false, false, 0, false), 10, 20),
            [
                enter.clone(),
                vec![(EV_KEY, BTN_TOOL_PEN, 0)],
                enter,
                with(axes(1), &[(EV_ABS, ABS_PRESSURE, 0)]),
            ],
            "the first pen enters and leaves once, then comes into range hovering"
        );
        assert_eq!(
            tip.reports(&sample(1, true, false, 1, false), 10, 20),
            [with(
                axes(1),
                &[
                    (EV_ABS, ABS_PRESSURE, 2048),
                    (EV_KEY, BTN_TOUCH, 1),
                    (EV_KEY, 0x14b, 1)
                ]
            )],
            "its tip touches with its pressure, the first barrel button down"
        );
        assert_eq!(
            tip.reports(&sample(1, true, true, 0, false), 10, 20),
            [
                vec![
                    (EV_MSC, MSC_SERIAL, 2),
                    (EV_ABS, ABS_PRESSURE, 0),
                    (EV_KEY, BTN_TOUCH, 0),
                    (EV_KEY, 0x14b, 0),
                    (EV_KEY, BTN_TOOL_PEN, 0),
                ],
                with(
                    axes(1),
                    &[(EV_ABS, ABS_PRESSURE, 0), (EV_KEY, BTN_TOOL_RUBBER, 1)]
                ),
                with(
                    axes(1),
                    &[(EV_ABS, ABS_PRESSURE, 2048), (EV_KEY, BTN_TOUCH, 1)]
                ),
            ],
            "turned over, the pen end lifts and leaves before the eraser comes"
        );
        let other = tip.reports(&sample(7, false, false, 0, false), 10, 20);
        assert_eq!(
            (other.len(), other[0].last(), other[1][0], other[1].last()),
            (
                3,
                Some(&(EV_KEY, BTN_TOOL_RUBBER, 0)),
                (EV_MSC, MSC_SERIAL, 8),
                Some(&(EV_KEY, BTN_TOOL_PEN, 1))
            ),
            "another pen leaves the first and comes in with its own serial"
        );
        assert_eq!(
            tip.reports(&sample(7, false, false, 0, true), 10, 20),
            [vec![(EV_MSC, MSC_SERIAL, 8), (EV_KEY, BTN_TOOL_PEN, 0)]],
            "out of range, it leaves"
        );
        assert!(
            tip.reports(&sample(7, false, false, 0, true), 10, 20)
                .is_empty(),
            "and nothing is left to leave"
        );
    }

    #[test]
    fn ioctls_and_structs_match_the_kernel_abi() {
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_DESTROY, 0x5502);
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
        assert_eq!(UI_SET_KEYBIT, 0x4004_5565);
        assert_eq!(UI_SET_RELBIT, 0x4004_5566);
        assert_eq!(UI_SET_ABSBIT, 0x4004_5567);
        assert_eq!(UI_SET_MSCBIT, 0x4004_5568);
        assert_eq!(UI_SET_PROPBIT, 0x4004_556e);
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
        assert_eq!(std::mem::size_of::<InputEvent>(), 24);
        assert_eq!(std::mem::offset_of!(UinputAbsSetup, absinfo), 4);
        assert_eq!(std::mem::offset_of!(UinputSetup, name), 8);
        assert_eq!(std::mem::offset_of!(UinputSetup, ff_effects_max), 88);
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_ABS_SETUP, 0x401c_5504);
    }
}
