/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The functions of Media Foundation, looked up as the program runs: an edition of Windows without
//! its media features has none, and a program that names them among its imports does not start there.

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Media::KernelStreaming::KSCAMERAPROFILE_Legacy;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaBuffer, IMFMediaEventQueue, IMFMediaType, IMFPresentationDescriptor,
    IMFSample, IMFSensorProfile, IMFSensorProfileCollection, IMFStreamDescriptor, MF_VERSION,
    MFSTARTUP_LITE,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{BOOL, Error, GUID, HRESULT, Interface, PCSTR, PCWSTR, Result, s, w};

/// Where a function of the system writes the object it makes.
pub type Out = *mut *mut c_void;

/// The object `call` writes.
///
/// # Errors
/// What the call says.
pub fn made<T: Interface>(call: impl FnOnce(Out) -> HRESULT) -> Result<T> {
    let mut raw = ptr::null_mut();
    call(&mut raw).ok()?;
    if raw.is_null() {
        return Err(E_POINTER.into());
    }
    // SAFETY: a call that succeeds hands over one reference to an object of this interface.
    Ok(unsafe { T::from_raw(raw) })
}

/// The library `name` of the system's own folder, never let go of.
///
/// # Errors
/// This Windows has none.
pub fn system(name: PCWSTR) -> Result<HMODULE> {
    // SAFETY: the name is a string of this program's; the flag keeps the search to one folder.
    unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

/// The function `name` of `library`, as the pointer it is stored as.
///
/// # Safety
/// `F` is a pointer to a function of the signature the system's header declares for the name.
///
/// # Errors
/// The library has none of that name.
pub unsafe fn function<F: Copy>(library: HMODULE, name: PCSTR) -> Result<F> {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: the library stays loaded, as `system` has it; the type is the caller's to have right,
    // and as large as what is read.
    unsafe {
        let found = GetProcAddress(library, name).ok_or_else(Error::from_thread)?;
        Ok(std::mem::transmute_copy::<_, F>(&found))
    }
}

/// The functions the source calls.
pub struct Library {
    event_queue: unsafe extern "system" fn(Out) -> HRESULT,
    attributes: unsafe extern "system" fn(Out, u32) -> HRESULT,
    media_type: unsafe extern "system" fn(Out) -> HRESULT,
    stream: unsafe extern "system" fn(u32, u32, *const *mut c_void, Out) -> HRESULT,
    presentation: unsafe extern "system" fn(u32, *const *mut c_void, Out) -> HRESULT,
    sample: unsafe extern "system" fn(Out) -> HRESULT,
    surface: unsafe extern "system" fn(u32, u32, u32, BOOL, Out) -> HRESULT,
    time: unsafe extern "system" fn() -> i64,
}

impl Library {
    /// The system's Media Foundation, started once and kept for the life of the process.
    ///
    /// # Errors
    /// A Windows without it.
    pub fn get() -> Result<&'static Self> {
        static LOADED: OnceLock<Result<Library>> = OnceLock::new();
        LOADED
            .get_or_init(Self::load)
            .as_ref()
            .map_err(Clone::clone)
    }

    fn load() -> Result<Self> {
        let library = system(w!("mfplat.dll"))?;
        type Start = unsafe extern "system" fn(u32, u32) -> HRESULT;
        // SAFETY: the fields and the type have the signatures of mfapi.h and mfidl.h, and the one
        // call takes numbers alone.
        unsafe {
            let functions = Self {
                event_queue: function(library, s!("MFCreateEventQueue"))?,
                attributes: function(library, s!("MFCreateAttributes"))?,
                media_type: function(library, s!("MFCreateMediaType"))?,
                stream: function(library, s!("MFCreateStreamDescriptor"))?,
                presentation: function(library, s!("MFCreatePresentationDescriptor"))?,
                sample: function(library, s!("MFCreateSample"))?,
                surface: function(library, s!("MFCreate2DMediaBuffer"))?,
                time: function(library, s!("MFGetSystemTime"))?,
            };
            function::<Start>(library, s!("MFStartup"))?(MF_VERSION, MFSTARTUP_LITE).ok()?;
            Ok(functions)
        }
    }

    pub fn event_queue(&self) -> Result<IMFMediaEventQueue> {
        // SAFETY: the call writes the object.
        made(|out| unsafe { (self.event_queue)(out) })
    }

    pub fn attributes(&self) -> Result<IMFAttributes> {
        // SAFETY: the call writes the object.
        made(|out| unsafe { (self.attributes)(out, 8) })
    }

    pub fn media_type(&self) -> Result<IMFMediaType> {
        // SAFETY: the call writes the object.
        made(|out| unsafe { (self.media_type)(out) })
    }

    /// The description of stream 0, which comes in `types`.
    pub fn stream(&self, types: &[IMFMediaType]) -> Result<IMFStreamDescriptor> {
        let types: Vec<_> = types.iter().map(Interface::as_raw).collect();
        // SAFETY: the call reads as many objects as are named, and takes references of its own.
        made(|out| unsafe { (self.stream)(0, types.len() as u32, types.as_ptr(), out) })
    }

    /// The description of a source with the one stream.
    pub fn presentation(&self, stream: &IMFStreamDescriptor) -> Result<IMFPresentationDescriptor> {
        let streams = [stream.as_raw()];
        // SAFETY: the call reads one object, and takes a reference of its own.
        made(|out| unsafe { (self.presentation)(1, streams.as_ptr(), out) })
    }

    pub fn sample(&self) -> Result<IMFSample> {
        // SAFETY: the call writes the object.
        made(|out| unsafe { (self.sample)(out) })
    }

    /// The memory of one picture in the format `fourcc`, its first row on top.
    pub fn surface(&self, width: u32, height: u32, fourcc: u32) -> Result<IMFMediaBuffer> {
        // SAFETY: the call takes numbers and writes the object.
        made(|out| unsafe { (self.surface)(width, height, fourcc, BOOL(0), out) })
    }

    /// The time samples are stamped with, in 100 ns.
    pub fn time(&self) -> i64 {
        // SAFETY: the call takes nothing.
        unsafe { (self.time)() }
    }
}

/// The one profile the camera has, by which programs that know of none find its stream.
///
/// # Errors
/// A Windows before 11.
pub fn profiles() -> Result<IMFSensorProfileCollection> {
    type Collection = unsafe extern "system" fn(Out) -> HRESULT;
    type Profile = unsafe extern "system" fn(*const GUID, u32, PCWSTR, Out) -> HRESULT;
    let library = system(w!("mfsensorgroup.dll"))?;
    // SAFETY: the types have the signatures of mfidl.h; the calls read a constant and write the
    // objects.
    unsafe {
        let collection = function::<Collection>(library, s!("MFCreateSensorProfileCollection"))?;
        let profile = function::<Profile>(library, s!("MFCreateSensorProfile"))?;
        let collection: IMFSensorProfileCollection = made(|out| collection(out))?;
        let profile: IMFSensorProfile =
            made(|out| profile(&KSCAMERAPROFILE_Legacy, 0, PCWSTR::null(), out))?;
        profile.AddProfileFilter(0, w!("((RES==;FRT<=30,1;SUT==))"))?;
        collection.AddProfile(&profile)?;
        Ok(collection)
    }
}
