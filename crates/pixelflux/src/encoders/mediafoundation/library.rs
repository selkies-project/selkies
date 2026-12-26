/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The functions of `mfplat.dll`, looked up as the program runs: an edition of Windows without its
//! media features has no such file, and a program that names it among its imports does not start
//! there.

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType,
    IMFSample, MF_VERSION, MFMediaType_Video, MFSTARTUP_LITE, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_REGISTER_TYPE_INFO, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoTaskMemFree};
use windows::core::{BOOL, Error, GUID, HRESULT, Interface};

use crate::encoders::driver_library;

type Out = *mut *mut c_void;

/// The functions this backend calls, valid for the life of the process.
pub(super) struct Library {
    enumerate: unsafe extern "system" fn(
        GUID,
        u32,
        *const MFT_REGISTER_TYPE_INFO,
        *const MFT_REGISTER_TYPE_INFO,
        *mut c_void,
        *mut *mut Option<IMFActivate>,
        *mut u32,
    ) -> HRESULT,
    attributes: unsafe extern "system" fn(Out, u32) -> HRESULT,
    media_type: unsafe extern "system" fn(Out) -> HRESULT,
    sample: unsafe extern "system" fn(Out) -> HRESULT,
    memory_buffer: unsafe extern "system" fn(u32, Out) -> HRESULT,
    surface_buffer: unsafe extern "system" fn(*const GUID, *mut c_void, u32, BOOL, Out) -> HRESULT,
    device_manager: unsafe extern "system" fn(*mut u32, Out) -> HRESULT,
}

/// The object `call` writes.
fn made<T: Interface>(call: impl FnOnce(Out) -> HRESULT) -> windows::core::Result<T> {
    let mut raw = ptr::null_mut();
    call(&mut raw).ok()?;
    if raw.is_null() {
        return Err(Error::empty());
    }
    // SAFETY: a call that succeeds hands over one reference to an object of this interface.
    Ok(unsafe { T::from_raw(raw) })
}

impl Library {
    /// The system's Media Foundation, started once and kept for the life of the process, and with
    /// it the multithreaded apartment its objects live in, which any thread that entered none is
    /// then in.
    ///
    /// # Errors
    /// A Windows without it.
    pub fn get() -> Result<&'static Self, String> {
        static LOADED: OnceLock<Result<Library, String>> = OnceLock::new();
        LOADED
            .get_or_init(Self::load)
            .as_ref()
            .map_err(Clone::clone)
    }

    fn load() -> Result<Self, String> {
        let library =
            driver_library("mfplat.dll").map_err(|e| format!("no Media Foundation here: {e}"))?;
        macro_rules! function {
            ($name:literal) => {
                // SAFETY: the field it is stored in has the signature the system's header declares.
                *unsafe { library.get(concat!($name, "\0").as_bytes()) }
                    .map_err(|e| format!("this Media Foundation has no {}: {e}", $name))?
            };
        }
        let start: unsafe extern "system" fn(u32, u32) -> HRESULT = function!("MFStartup");
        let functions = Self {
            enumerate: function!("MFTEnum2"),
            attributes: function!("MFCreateAttributes"),
            media_type: function!("MFCreateMediaType"),
            sample: function!("MFCreateSample"),
            memory_buffer: function!("MFCreateMemoryBuffer"),
            surface_buffer: function!("MFCreateDXGISurfaceBuffer"),
            device_manager: function!("MFCreateDXGIDeviceManager"),
        };
        // SAFETY: the calls take numbers alone.
        unsafe { CoIncrementMTAUsage().and_then(|_| start(MF_VERSION, MFSTARTUP_LITE).ok()) }
            .map_err(|e| format!("Media Foundation does not start: {e}"))?;
        std::mem::forget(library);
        Ok(functions)
    }

    /// The hardware encoders on the adapter `luid` that take NV12 and give `coded`, the system's
    /// first choice first.
    pub fn encoders(&self, coded: GUID, luid: LUID) -> windows::core::Result<Vec<IMFActivate>> {
        let of = |subtype| MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let (input, output) = (of(MFVideoFormat_NV12), of(coded));
        let mut place = [0; 8];
        place[..4].copy_from_slice(&luid.LowPart.to_ne_bytes());
        place[4..].copy_from_slice(&luid.HighPart.to_ne_bytes());
        // SAFETY: the calls read what they are handed and write the list, whose entries are read
        // once each before its memory goes back.
        unsafe {
            let attributes: IMFAttributes = made(|out| (self.attributes)(out, 1))?;
            attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &place)?;
            let (mut list, mut count) = (ptr::null_mut(), 0);
            (self.enumerate)(
                MFT_CATEGORY_VIDEO_ENCODER,
                (MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER).0 as u32,
                &input,
                &output,
                attributes.as_raw(),
                &mut list,
                &mut count,
            )
            .ok()?;
            let found = (0..count as usize)
                .filter_map(|i| ptr::read(list.add(i)))
                .collect();
            CoTaskMemFree(Some(list as *const c_void));
            Ok(found)
        }
    }

    pub fn media_type(&self) -> windows::core::Result<IMFMediaType> {
        // SAFETY: the call writes the object.
        made(|out| unsafe { (self.media_type)(out) })
    }

    pub fn sample(&self) -> windows::core::Result<IMFSample> {
        // SAFETY: the call writes the object.
        made(|out| unsafe { (self.sample)(out) })
    }

    /// An empty buffer with room for `bytes`.
    pub fn memory(&self, bytes: u32) -> windows::core::Result<IMFMediaBuffer> {
        // SAFETY: the call writes the object.
        made(|out| unsafe { (self.memory_buffer)(bytes, out) })
    }

    /// `texture` as a sample's buffer, nothing of it copied.
    pub fn surface(&self, texture: &ID3D11Texture2D) -> windows::core::Result<IMFMediaBuffer> {
        // SAFETY: the buffer keeps the texture, which is of the interface named.
        let buffer: IMFMediaBuffer = made(|out| unsafe {
            (self.surface_buffer)(
                &ID3D11Texture2D::IID,
                texture.as_raw(),
                0,
                BOOL::from(false),
                out,
            )
        })?;
        // SAFETY: the calls ask the buffer for its size and tell it that all of it is filled.
        unsafe {
            let bytes = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(bytes)?;
        }
        Ok(buffer)
    }

    /// What hands `device` to an encoder.
    pub fn device_manager(
        &self,
        device: &ID3D11Device,
    ) -> windows::core::Result<IMFDXGIDeviceManager> {
        let mut token = 0;
        // SAFETY: the calls write the two they are handed, and the manager keeps the device.
        unsafe {
            let manager: IMFDXGIDeviceManager = made(|out| (self.device_manager)(&mut token, out))?;
            manager.ResetDevice(device, token)?;
            Ok(manager)
        }
    }
}
