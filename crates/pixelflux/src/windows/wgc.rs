/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A monitor through Windows.Graphics.Capture: the desktop's composition copies each frame that
//! changed the monitor into a texture of the capture's, on whichever adapter the capture's device
//! is.
//!
//! The frame pool is free of any dispatcher and tells of a frame on a thread of the system's,
//! which wakes the capture. Every frame is taken off the pool as it comes, so that one is always
//! free to be drawn into and no frame waits behind an older one; the newest is held until the
//! next replaces it, and the areas the ones between changed are kept with it.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
    GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CO_E_NOTINITIALIZED, REGDB_E_CLASSNOTREG};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::core::{HRESULT, HSTRING, IUnknown, Interface, RuntimeName, Type, factory};

use super::adapters::Gpu;
use super::monitors::Monitor;
use super::thrown::thrown_or;
use super::wait::{Alarm, Event};
use crate::capturer::{Area, Capturer, Facts, Lost, Payload, Picture};

/// What this way in is called.
pub(super) const PATH: &str = "Windows.Graphics.Capture";

/// Textures of the pool: the one the encoder reads, the one on its way, and one to draw into.
const FRAMES: i32 = 3;

/// The monitor's item made last, kept until there is another one: the system's capture service ends
/// with the last of all, and may answer who asks for one at that moment only after two minutes.
static KEPT: Mutex<Option<GraphicsCaptureItem>> = Mutex::new(None);

/// How long the system may take to say whether a capture goes without its yellow border.
const BORDER_ANSWER: Duration = Duration::from_millis(500);

/// The newest frame of the pool, which its texture belongs to.
struct Held {
    frame: Direct3D11CaptureFrame,
    texture: ID3D11Texture2D,
    captured_ns: i64,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.frame.Close();
    }
}

/// One running capture session.
pub(super) struct Wgc {
    facts: Facts,
    held: Option<Held>,
    area: Area,
    arrived: Arc<Event>,
    /// The monitor's capture item is gone.
    closed: Arc<AtomicBool>,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    item: GraphicsCaptureItem,
    tokens: (i64, i64),
    alarm: Alarm,
}

/// Whether this Windows has the class `C`, for whose sake the `windows` crate otherwise loads any
/// file named for it (`Windows.Graphics.Capture.dll` and shorter) beside the program: it takes a
/// class the system does not know for one of the program's own.
pub fn known<C: RuntimeName>() -> bool {
    let name = HSTRING::from(C::NAME);
    // SAFETY: the name outlives the call, which gives a reference of its own.
    let ask = || unsafe { RoGetActivationFactory::<IUnknown>(&name) };
    let mut answer = ask();
    if answer
        .as_ref()
        .is_err_and(|e| e.code() == CO_E_NOTINITIALIZED)
    {
        // SAFETY: COM stays up for the life of the process, as the crate itself has it.
        let _ = unsafe { CoIncrementMTAUsage() };
        answer = ask();
    }
    !answer.is_err_and(|e| e.code() == REGDB_E_CLASSNOTREG)
}

/// Have the captures of this process go without the yellow border, asked once. The system answers
/// an application of the desktop without asking the user.
fn borderless() -> bool {
    static ANSWER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ANSWER.get_or_init(|| {
        // Windows 10 captures, and has no such class.
        if !known::<GraphicsCaptureAccess>() {
            return false;
        }
        let Ok(asked) =
            GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        else {
            return false;
        };
        let until = Instant::now() + BORDER_ANSWER;
        // The states of the system's `AsyncStatus`.
        let (started, completed) = (0, 1);
        let is = |state: i32| asked.Status().is_ok_and(|now| now.0 == state);
        while is(started) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        is(completed)
    })
}

/// The capture item of `monitor`. Where the system has none, as for a monitor that has just gone,
/// Windows 10 throws out of the call.
fn item_of(monitor: HMONITOR) -> windows::core::Result<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let mut item: *mut c_void = std::ptr::null_mut();
    // SAFETY: the method takes these four arguments, and writes an item where it succeeds.
    unsafe {
        thrown_or(
            interop.as_raw(),
            monitor.0,
            std::ptr::from_ref(&GraphicsCaptureItem::IID).cast(),
            (&raw mut item).cast(),
            interop.vtable().CreateForMonitor as *const c_void,
        )
        .and_then(|| Type::from_abi(item))
    }
}

impl Wgc {
    /// Start capturing `monitor` on `gpu`, in linear floats where `white` tells an HDR desktop's
    /// SDR white, with the pointer drawn in where `cursor`.
    pub fn open(
        gpu: &Gpu,
        monitor: &Monitor,
        white: Option<f32>,
        cursor: bool,
    ) -> Result<Self, String> {
        let said = |what: &'static str| move |e: windows::core::Error| format!("{what}: {e}");
        if !known::<GraphicsCaptureSession>()
            || !GraphicsCaptureSession::IsSupported().map_err(said("no such capture"))?
        {
            return Err("the system does not support it".into());
        }
        let device: IDirect3DDevice = gpu
            .device
            .cast::<IDXGIDevice>()
            // SAFETY: the call wraps the device it is handed.
            .and_then(|dxgi| unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) })
            .and_then(|device| device.cast())
            .map_err(said("the device"))?;
        let item = item_of(monitor.handle).map_err(said("the monitor's capture item"))?;
        let before = KEPT.lock().unwrap().replace(item.clone());
        if before.is_none() {
            // SAFETY: COM stays up for the life of the process, as the item kept needs it.
            let _ = unsafe { CoIncrementMTAUsage() };
        }
        let size = item.Size().map_err(said("the monitor's size"))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            if white.is_some() {
                DirectXPixelFormat::R16G16B16A16Float
            } else {
                DirectXPixelFormat::B8G8R8A8UIntNormalized
            },
            FRAMES,
            size,
        )
        .map_err(said("the frame pool"))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(said("the capture session"))?;
        let arrived = Arc::new(Event::new()?);
        let closed = Arc::new(AtomicBool::new(false));
        let wake = arrived.clone();
        let frame_token = pool
            .FrameArrived(&TypedEventHandler::new(move |_, _| {
                wake.set();
                Ok(())
            }))
            .map_err(said("FrameArrived"))?;
        let (wake, gone) = (arrived.clone(), closed.clone());
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                gone.store(true, Ordering::Release);
                wake.set();
                Ok(())
            }))
            .map_err(said("Closed"))?;
        let mut wgc = Self {
            facts: Facts {
                path: PATH,
                width: size.Width.max(0) as u32,
                height: size.Height.max(0) as u32,
                hdr_white: white,
            },
            held: None,
            area: Area::default(),
            arrived,
            closed,
            session,
            pool,
            item,
            tokens: (frame_token, closed_token),
            alarm: Alarm::new()?,
        };
        wgc.show_cursor(cursor);
        // What follows only some versions of the system know, and a capture does without.
        if (!borderless() || wgc.session.SetIsBorderRequired(false).is_err())
            && wgc.session.IsBorderRequired() != Ok(false)
        {
            crate::log::debug!(
                "[Windows] The system draws its border around the captured monitor."
            );
        }
        // The system's own interval holds a faster screen to 60 frames a second.
        let _ = wgc
            .session
            .SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        wgc.session.StartCapture().map_err(said("StartCapture"))?;
        Ok(wgc)
    }

    /// Take every frame off the pool, and keep the newest.
    fn drain(&mut self) -> Result<bool, Lost> {
        let mut any = false;
        loop {
            let frame = match self.pool.TryGetNextFrame() {
                Ok(frame) => frame,
                // An empty pool answers with no frame and no error.
                Err(e) if e.code() == HRESULT(0) => return Ok(any),
                Err(e) => return Err(Lost::source(format!("no frame can be taken: {e}"))),
            };
            let size = frame.ContentSize().unwrap_or(SizeInt32 {
                Width: self.facts.width as i32,
                Height: self.facts.height as i32,
            });
            if (size.Width, size.Height) != (self.facts.width as i32, self.facts.height as i32) {
                let _ = frame.Close();
                return Err(Lost::source(format!(
                    "the monitor is {}x{} now",
                    size.Width, size.Height
                )));
            }
            let texture = frame
                .Surface()
                .and_then(|surface| surface.cast::<IDirect3DDxgiInterfaceAccess>())
                // SAFETY: the surface of a frame is a texture of the pool's device.
                .and_then(|access| unsafe { access.GetInterface::<ID3D11Texture2D>() })
                .map_err(|e| Lost::source(format!("a frame has no texture: {e}")))?;
            // The regions tell the frame from the one before it, and the first has none: what it
            // differs from is the last picture of a source that was lost.
            if self.held.is_none() {
                self.area.add_unknown();
            }
            match frame.DirtyRegions() {
                Ok(regions) => regions
                    .into_iter()
                    .for_each(|r| self.area.add(r.X, r.Y, r.Width, r.Height)),
                Err(_) => self.area.add_unknown(),
            }
            let captured_ns = frame
                .SystemRelativeTime()
                .map_or_else(|_| crate::clock::now_ns(), |at| at.Duration * 100);
            self.held = Some(Held {
                frame,
                texture,
                captured_ns,
            });
            any = true;
        }
    }
}

impl Capturer for Wgc {
    fn facts(&self) -> &Facts {
        &self.facts
    }

    fn poll(&mut self, wait: Duration) -> Result<bool, Lost> {
        let until = Instant::now() + wait;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(Lost::source("the monitor is gone"));
            }
            if self.drain()? {
                return Ok(true);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            self.alarm.wait(Some(&self.arrived), left);
        }
    }

    fn picture(&self) -> Option<Picture<'_>> {
        let held = self.held.as_ref()?;
        Some(Picture {
            payload: Payload::Texture(&held.texture),
            changed: self.area.changed(),
            captured_ns: held.captured_ns,
        })
    }

    fn coded(&mut self) {
        self.area.clear();
    }

    fn show_cursor(&mut self, shown: bool) {
        if let Err(e) = self.session.SetIsCursorCaptureEnabled(shown) {
            eprintln!("[Windows] The capture shows the pointer as the system chooses: {e}");
        }
    }
}

impl Drop for Wgc {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.tokens.0);
        let _ = self.item.RemoveClosed(self.tokens.1);
        self.held = None;
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Planted;

    impl RuntimeName for Planted {
        const NAME: &'static str = "Pixelflux.Planted.Class";
    }

    struct Stock;

    impl RuntimeName for Stock {
        const NAME: &'static str = "Windows.Foundation.Uri";
    }

    /// A class only a library beside the program could have is not asked of one.
    #[test]
    fn a_class_the_system_does_not_have_is_unknown() {
        assert!(!known::<Planted>());
        assert!(known::<Stock>());
    }

    #[test]
    fn a_monitor_that_is_not_there_has_no_item() {
        let nowhere = HMONITOR(std::ptr::without_provenance_mut(0x12345));
        assert!(item_of(nowhere).is_err());
    }
}
