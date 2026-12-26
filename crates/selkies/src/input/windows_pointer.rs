/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pen and the touchscreen Windows makes for a program that asks, with no driver: synthetic
//! pointer devices, which applications see as the machine's own. The pen stands behind
//! [`KernelPen`], as the kernel's tablet does on X11, and the touchscreen behind [`TouchPanel`].
//!
//! The functions came with Windows 10 1809, so they are looked up as a device is made; without them
//! a pen and a finger are the mouse. Windows ends the contact of a pen it has not heard of for a
//! while, however still it is held, so the pen's state is said again while it is in range
//! ([`KernelPen::keep_alive_due`]), as [`super::touch`] does the fingers'.

use std::time::{Duration, Instant};

use log::{debug, warn};
use pixelflux::PenSample;
use windows::Win32::Foundation::{ERROR_NOT_READY, POINT};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Controls::{
    HSYNTHETICPOINTERDEVICE, POINTER_FEEDBACK_DEFAULT, POINTER_FEEDBACK_MODE, POINTER_TYPE_INFO,
    POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::Pointer::{
    POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PEN_MASK_PRESSURE, PEN_MASK_ROTATION, PEN_MASK_TILT_X, PEN_MASK_TILT_Y,
    POINTER_INPUT_TYPE, PT_PEN, PT_TOUCH, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::{BOOL, Error, PCSTR, s, w};

use super::touch::{CONTACTS, Contact, TouchPanel};
use super::windows_link::{follow_input_desktop, prepare_input_thread};
use super::windows_pen::{Frame, Stroke};
use super::windows_queue::Follow;
use super::x11_pen::KernelPen;

/// How often a pen in range is said again.
const KEEP_ALIVE: Duration = Duration::from_millis(50);
/// How long to wait where Windows is not ready for another frame, which it is a tenth of a
/// millisecond after the last.
const NOT_READY: Duration = Duration::from_micros(500);
/// How often a pen Windows does not take is said to be so.
const WARN_EVERY: Duration = Duration::from_secs(5);

type Create = unsafe extern "system" fn(
    POINTER_INPUT_TYPE,
    u32,
    POINTER_FEEDBACK_MODE,
) -> HSYNTHETICPOINTERDEVICE;
type Inject =
    unsafe extern "system" fn(HSYNTHETICPOINTERDEVICE, *const POINTER_TYPE_INFO, u32) -> BOOL;
type Destroy = unsafe extern "system" fn(HSYNTHETICPOINTERDEVICE);

/// A synthetic pointer device.
struct Device {
    handle: HSYNTHETICPOINTERDEVICE,
    inject: Inject,
    destroy: Destroy,
}

// SAFETY: the device is a handle, good on every thread, and the functions are the system library's,
// which stays loaded.
unsafe impl Send for Device {}

impl Device {
    /// Make a device for `contacts` pointers of the type `kind`; `None` where Windows has no such
    /// function or refuses.
    fn open(kind: POINTER_INPUT_TYPE, contacts: u32) -> Option<Self> {
        // SAFETY: user32 is loaded for the life of the process, and each function is called by the
        // signature its documentation gives.
        unsafe {
            let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
            let find = |name: PCSTR| GetProcAddress(user32, name);
            let create: Create = std::mem::transmute(find(s!("CreateSyntheticPointerDevice"))?);
            let inject: Inject = std::mem::transmute(find(s!("InjectSyntheticPointerInput"))?);
            let destroy: Destroy = std::mem::transmute(find(s!("DestroySyntheticPointerDevice"))?);
            let handle = create(kind, contacts, POINTER_FEEDBACK_DEFAULT);
            if handle.is_invalid() {
                let error = Error::from_thread();
                debug!(target: "input", "Windows makes no pointer of type {}: {error}", kind.0);
                return None;
            }
            Some(Self {
                handle,
                inject,
                destroy,
            })
        }
    }

    /// Give Windows one frame of the device's pointers, on the desktop that has the input.
    fn inject(&self, frame: &[POINTER_TYPE_INFO]) -> Result<(), Error> {
        let count = u32::try_from(frame.len()).unwrap_or(u32::MAX);
        let mut failed = None;
        for _ in 0..3 {
            // SAFETY: the device is this one, and `frame` is `count` structures of its type.
            if unsafe { (self.inject)(self.handle, frame.as_ptr(), count) }.as_bool() {
                return Ok(());
            }
            let error = Error::from_thread();
            if error.code() == ERROR_NOT_READY.to_hresult() {
                std::thread::sleep(NOT_READY);
            } else if follow_input_desktop() != Follow::Moved {
                return Err(error);
            }
            failed = Some(error);
        }
        Err(failed.unwrap_or_else(Error::empty))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the device is this one's and not used again.
        unsafe { (self.destroy)(self.handle) };
    }
}

/// A pen device, and the pen as it last was.
pub struct WindowsPen {
    device: Device,
    stroke: Stroke,
    /// When the last frame went out.
    said: Instant,
    warned: Option<Instant>,
}

impl WindowsPen {
    /// Make a pen; `None` where Windows makes none.
    pub fn open() -> Option<Self> {
        Some(Self {
            device: Device::open(PT_PEN, 1)?,
            stroke: Stroke::default(),
            said: Instant::now(),
            warned: None,
        })
    }

    /// Give Windows `frames` in order. One it does not take ends the stroke: the pen comes near
    /// again with its next sample.
    fn say(&mut self, frames: &[Frame]) -> Result<(), String> {
        for frame in frames {
            if let Err(e) = self.device.inject(&[native(*frame, virtual_screen())]) {
                self.stroke.forget();
                if self.warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                    self.warned = Some(Instant::now());
                    warn!(target: "input", "Windows did not take the pen's input: {e}");
                }
                return Err(e.to_string());
            }
            self.said = Instant::now();
        }
        Ok(())
    }
}

impl KernelPen for WindowsPen {
    /// The position on the tablet's own axes is not used: Windows takes the desktop's pixels. The
    /// first barrel button comes as the second bit ([`super::x11_pen`]).
    fn sample(&mut self, sample: &PenSample, _x: i32, _y: i32) -> Result<(), String> {
        let frames = self.stroke.frames(sample, sample.barrel & 2 != 0);
        self.say(&frames)
    }

    fn keep_alive_due(&self) -> Option<Instant> {
        self.stroke.in_range().then(|| self.said + KEEP_ALIVE)
    }

    fn keep_alive(&mut self) {
        if let Some(frame) = self.stroke.still() {
            let _ = self.say(&[frame]);
        }
    }
}

/// A touchscreen, which has as many contacts at once as [`super::touch`] tells apart.
pub struct WindowsTouch(Device);

impl WindowsTouch {
    /// Make a touchscreen; `None` where Windows makes none.
    pub fn open() -> Option<Self> {
        Device::open(PT_TOUCH, CONTACTS as u32).map(Self)
    }
}

impl TouchPanel for WindowsTouch {
    fn inject(&mut self, frame: &[Contact]) -> Result<(), String> {
        let screen = virtual_screen();
        let frame: Vec<_> = frame.iter().map(|c| native_contact(c, screen)).collect();
        self.0.inject(&frame).map_err(|e| e.to_string())
    }
}

/// The corner and the size of the virtual screen, in pixels.
fn virtual_screen() -> [i32; 4] {
    prepare_input_thread();
    // SAFETY: the calls read four numbers of the system.
    [
        SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
        SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN,
    ]
    .map(|metric| unsafe { GetSystemMetrics(metric) })
}

/// The desktop's pixel `at` as a pointer's position on the virtual screen `screen`: counted from its
/// corner, which a monitor left of the primary or above it moves away from the desktop's origin, and
/// within it, since one outside fails the frame and ends the stroke, or every contact.
fn on_screen(at: (i32, i32), [left, top, width, height]: [i32; 4]) -> POINT {
    let within =
        |v: i32, corner: i32, size: i32| v.saturating_sub(corner).clamp(0, (size - 1).max(0));
    POINT {
        x: within(at.0, left, width),
        y: within(at.1, top, height),
    }
}

/// A contact as Windows takes it, on the virtual screen `screen`.
fn native_contact(contact: &Contact, screen: [i32; 4]) -> POINTER_TYPE_INFO {
    let at = on_screen(contact.at, screen);
    POINTER_TYPE_INFO {
        r#type: PT_TOUCH,
        Anonymous: POINTER_TYPE_INFO_0 {
            touchInfo: POINTER_TOUCH_INFO {
                pointerInfo: POINTER_INFO {
                    pointerType: PT_TOUCH,
                    pointerId: contact.id,
                    pointerFlags: POINTER_FLAGS(contact.pointer_flags),
                    ptPixelLocation: at,
                    ptPixelLocationRaw: at,
                    ..Default::default()
                },
                ..Default::default()
            },
        },
    }
}

/// A frame as Windows takes it, on the virtual screen `screen`.
fn native(frame: Frame, screen: [i32; 4]) -> POINTER_TYPE_INFO {
    let at = on_screen(frame.at, screen);
    POINTER_TYPE_INFO {
        r#type: PT_PEN,
        Anonymous: POINTER_TYPE_INFO_0 {
            penInfo: POINTER_PEN_INFO {
                pointerInfo: POINTER_INFO {
                    pointerType: PT_PEN,
                    pointerFlags: POINTER_FLAGS(frame.pointer_flags),
                    ptPixelLocation: at,
                    ptPixelLocationRaw: at,
                    ..Default::default()
                },
                penFlags: frame.pen_flags,
                penMask: PEN_MASK_PRESSURE | PEN_MASK_ROTATION | PEN_MASK_TILT_X | PEN_MASK_TILT_Y,
                pressure: frame.pressure,
                rotation: frame.rotation,
                tiltX: frame.tilt.0,
                tiltY: frame.tilt.1,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::touch::pointer;
    use crate::input::windows_pen::pen;
    use windows::Win32::UI::Input::Pointer as flags;
    use windows::Win32::UI::WindowsAndMessaging as wm;

    #[test]
    fn the_flags_are_windows_own() {
        for (ours, theirs) in [
            (pointer::NEW, flags::POINTER_FLAG_NEW),
            (pointer::INRANGE, flags::POINTER_FLAG_INRANGE),
            (pointer::INCONTACT, flags::POINTER_FLAG_INCONTACT),
            (pointer::FIRSTBUTTON, flags::POINTER_FLAG_FIRSTBUTTON),
            (pointer::SECONDBUTTON, flags::POINTER_FLAG_SECONDBUTTON),
            (pointer::CANCELED, flags::POINTER_FLAG_CANCELED),
            (pointer::DOWN, flags::POINTER_FLAG_DOWN),
            (pointer::UPDATE, flags::POINTER_FLAG_UPDATE),
            (pointer::UP, flags::POINTER_FLAG_UP),
        ] {
            assert_eq!(ours, theirs.0);
        }
        assert_eq!(
            [pen::BARREL, pen::INVERTED, pen::ERASER],
            [
                wm::PEN_FLAG_BARREL,
                wm::PEN_FLAG_INVERTED,
                wm::PEN_FLAG_ERASER
            ]
        );
    }

    #[test]
    fn a_frame_carries_the_whole_pen() {
        let mut stroke = Stroke::default();
        let sample = PenSample {
            x: 640.0,
            y: 480.0,
            pressure: 1.0,
            tilt: (10.0, -20.0),
            twist: 30.0,
            contact: true,
            eraser: true,
            ..PenSample::default()
        };
        let info = native(*stroke.frames(&sample, false).last().unwrap(), SCREEN);
        assert_eq!(info.r#type, PT_PEN);
        // SAFETY: the union holds the pen its type names.
        let pen = unsafe { info.Anonymous.penInfo };
        assert_eq!((pen.pressure, pen.rotation), (1024, 30));
        assert_eq!((pen.tiltX, pen.tiltY), (10, -20));
        assert_eq!(pen.penMask, 0xf);
        assert_eq!(
            pen.pointerInfo.ptPixelLocation,
            pen.pointerInfo.ptPixelLocationRaw
        );
    }

    /// A virtual screen with a monitor left of the primary and one above it.
    const SCREEN: [i32; 4] = [-1920, -200, 4480, 1440];

    /// A contact and a pen left of the primary monitor, on the far edge, which a page gives as the
    /// stream's width, and past the screen.
    #[test]
    fn a_pointer_is_within_the_virtual_screen_and_counted_from_its_corner() {
        for (at, expected) in [
            ((-1910, 30), (10, 230)),
            ((2560, 1240), (4479, 1439)),
            ((i32::MIN, i32::MAX), (0, 1439)),
        ] {
            let contact = Contact {
                id: 3,
                pointer_flags: pointer::DOWN,
                at,
            };
            let info = native_contact(&contact, SCREEN);
            assert_eq!(info.r#type, PT_TOUCH);
            // SAFETY: the union holds the contact its type names.
            let touch = unsafe { info.Anonymous.touchInfo }.pointerInfo;
            assert_eq!((touch.pointerType, touch.pointerId), (PT_TOUCH, 3));
            assert_eq!((touch.ptPixelLocation.x, touch.ptPixelLocation.y), expected);
            let sample = PenSample {
                x: f64::from(at.0),
                y: f64::from(at.1),
                ..PenSample::default()
            };
            let frames = Stroke::default().frames(&sample, false);
            // SAFETY: the union holds the pen its type names.
            let pen = unsafe { native(frames[0], SCREEN).Anonymous.penInfo }.pointerInfo;
            assert_eq!((pen.ptPixelLocation.x, pen.ptPixelLocation.y), expected);
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; pinches what is at its middle"]
    fn two_fingers_are_taken_by_the_desktop() {
        let mut screen = WindowsTouch::open().expect("Windows 10 1809 or later");
        let mut frame = |change: u32, apart: i32| {
            let fingers = [400 - apart, 400 + apart].into_iter().enumerate();
            let contacts: Vec<_> = fingers
                .map(|(id, x)| Contact {
                    id: id as u32,
                    pointer_flags: change,
                    at: (x, 300),
                })
                .collect();
            screen.inject(&contacts).expect("the fingers are taken");
            std::thread::sleep(Duration::from_millis(8));
        };
        let touching = pointer::INRANGE | pointer::INCONTACT;
        frame(touching | pointer::DOWN, 20);
        for apart in 20..100 {
            frame(touching | pointer::UPDATE, apart);
        }
        frame(pointer::UP, 99);
    }

    /// A Windows without the functions, or a display that takes no pen, answers without one.
    #[test]
    fn a_pen_is_probed_and_not_assumed() {
        if let Some(mut pen) = WindowsPen::open() {
            assert_eq!(pen.keep_alive_due(), None);
            pen.keep_alive();
        }
        drop(WindowsTouch::open());
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; draws with a pen on what is at its middle"]
    fn a_stroke_is_taken_by_the_desktop() {
        let mut pen = WindowsPen::open().expect("Windows 10 1809 or later");
        let mut sample = PenSample {
            x: 400.0,
            y: 300.0,
            ..PenSample::default()
        };
        pen.sample(&sample, 0, 0).expect("the pen comes near");
        (sample.contact, sample.pressure) = (true, 0.5);
        for _ in 0..40 {
            sample.x += 2.0;
            pen.sample(&sample, 0, 0).expect("the pen draws");
            std::thread::sleep(Duration::from_millis(4));
        }
        for _ in 0..40 {
            std::thread::sleep(KEEP_ALIVE);
            pen.keep_alive();
        }
        assert!(pen.keep_alive_due().is_some(), "held still for two seconds");
        sample.out = true;
        pen.sample(&sample, 0, 0).expect("the pen leaves");
        assert_eq!(pen.keep_alive_due(), None);
    }
}
