/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pen Windows makes for a program that asks, with no driver: a synthetic pointer device, which
//! applications see as a pen of the machine's. It stands behind [`KernelPen`], as the kernel's
//! tablet does on X11.
//!
//! The functions came with Windows 10 1809, so they are looked up as the pen is made; without them
//! a pen is the mouse. Windows ends the contact of a pen it has not heard of for a while, however
//! still it is held, so the pen's state is said again while it is in range
//! ([`KernelPen::keep_alive_due`]).

use std::time::{Duration, Instant};

use log::{debug, warn};
use pixelflux::PenSample;
use windows::Win32::Foundation::{ERROR_NOT_READY, POINT};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Controls::{
    HSYNTHETICPOINTERDEVICE, POINTER_FEEDBACK_DEFAULT, POINTER_FEEDBACK_MODE, POINTER_TYPE_INFO,
    POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::Pointer::{POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PEN_MASK_PRESSURE, PEN_MASK_ROTATION, PEN_MASK_TILT_X, PEN_MASK_TILT_Y,
    POINTER_INPUT_TYPE, PT_PEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::{BOOL, Error, PCSTR, s, w};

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

/// A pen device, and the pen as it last was.
pub struct WindowsPen {
    device: HSYNTHETICPOINTERDEVICE,
    inject: Inject,
    destroy: Destroy,
    stroke: Stroke,
    /// When the last frame went out.
    said: Instant,
    warned: Option<Instant>,
}

// SAFETY: the device is a handle, good on every thread, and the functions are the system library's,
// which stays loaded.
unsafe impl Send for WindowsPen {}

impl WindowsPen {
    /// Make a pen; `None` where Windows has no such function or refuses.
    pub fn open() -> Option<Self> {
        // SAFETY: user32 is loaded for the life of the process, and each function is called by the
        // signature its documentation gives.
        unsafe {
            let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
            let find = |name: PCSTR| GetProcAddress(user32, name);
            let create: Create = std::mem::transmute(find(s!("CreateSyntheticPointerDevice"))?);
            let inject: Inject = std::mem::transmute(find(s!("InjectSyntheticPointerInput"))?);
            let destroy: Destroy = std::mem::transmute(find(s!("DestroySyntheticPointerDevice"))?);
            let device = create(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT);
            if device.is_invalid() {
                debug!(target: "input", "Windows makes no pen: {}", Error::from_thread());
                return None;
            }
            Some(Self {
                device,
                inject,
                destroy,
                stroke: Stroke::default(),
                said: Instant::now(),
                warned: None,
            })
        }
    }

    /// Give Windows one frame, on the desktop that has the input.
    fn inject(&mut self, frame: Frame) -> Result<(), Error> {
        let info = native(frame);
        let mut failed = None;
        for _ in 0..3 {
            // SAFETY: the device is this pen's, and `info` is one structure of its type.
            if unsafe { (self.inject)(self.device, &info, 1) }.as_bool() {
                self.said = Instant::now();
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

    /// Give Windows `frames` in order. One it does not take ends the stroke: the pen comes near
    /// again with its next sample.
    fn say(&mut self, frames: &[Frame]) -> Result<(), String> {
        for frame in frames {
            if let Err(e) = self.inject(*frame) {
                self.stroke.forget();
                if self.warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                    self.warned = Some(Instant::now());
                    warn!(target: "input", "Windows did not take the pen's input: {e}");
                }
                return Err(e.to_string());
            }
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

impl Drop for WindowsPen {
    fn drop(&mut self) {
        // SAFETY: the device is this pen's and not used again.
        unsafe { (self.destroy)(self.device) };
    }
}

/// A frame as Windows takes it. The position counts from the corner of the virtual screen, which a
/// monitor left of the primary or above it moves away from the desktop's origin.
fn native(frame: Frame) -> POINTER_TYPE_INFO {
    prepare_input_thread();
    // SAFETY: the calls read two numbers of the system.
    let corner = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    };
    let at = POINT {
        x: frame.at.0 - corner.0,
        y: frame.at.1 - corner.1,
    };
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
    use crate::input::windows_pen::{pen, pointer};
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
        let info = native(*stroke.frames(&sample, false).last().unwrap());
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

    /// A Windows without the functions, or a display that takes no pen, answers without one.
    #[test]
    fn a_pen_is_probed_and_not_assumed() {
        if let Some(mut pen) = WindowsPen::open() {
            assert_eq!(pen.keep_alive_due(), None);
            pen.keep_alive();
        }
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
