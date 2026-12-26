/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Media Foundation's functions, looked up as a camera is first asked for.
//!
//! The editions of Windows without the Media Feature Pack have none of its libraries, and a program
//! linked to one does not start there at all.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaSource, IMFSourceReader, MF_VERSION, MFSTARTUP_LITE,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{Error, HRESULT, Interface as _, PCSTR, PCWSTR, Result, s, w};

type Object = *mut c_void;

/// The functions, each as Windows declares it.
pub(super) struct Loaded {
    startup: unsafe extern "system" fn(u32, u32) -> HRESULT,
    shutdown: unsafe extern "system" fn() -> HRESULT,
    create_attributes: unsafe extern "system" fn(*mut Object, u32) -> HRESULT,
    enum_device_sources: unsafe extern "system" fn(Object, *mut *mut Object, *mut u32) -> HRESULT,
    create_source_reader: unsafe extern "system" fn(Object, Object, *mut Object) -> HRESULT,
}

/// The library `name` of the system's own folder, which stays loaded.
fn library(name: PCWSTR) -> Option<HMODULE> {
    // SAFETY: the name ends in a zero, and only the system's folder is looked in.
    unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()
}

/// The function `name` of `library`.
///
/// # Safety
/// `F` is a pointer to a function with the signature Windows declares for it.
unsafe fn function<F: Copy>(library: HMODULE, name: PCSTR) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<unsafe extern "system" fn() -> isize>()) };
    // SAFETY: the library stays loaded, and the caller answers for the signature.
    unsafe {
        let found = GetProcAddress(library, name)?;
        Some(std::mem::transmute_copy(&found))
    }
}

/// Media Foundation, or `None` where this Windows has none.
pub(super) fn loaded() -> Option<&'static Loaded> {
    static LOADED: OnceLock<Option<Loaded>> = OnceLock::new();
    let load = || {
        let platform = library(w!("mfplat.dll"))?;
        let sources = library(w!("mf.dll"))?;
        let readers = library(w!("mfreadwrite.dll"))?;
        // SAFETY: the signatures are those of mfapi.h, mfidl.h, and mfreadwrite.h.
        unsafe {
            Some(Loaded {
                startup: function(platform, s!("MFStartup"))?,
                shutdown: function(platform, s!("MFShutdown"))?,
                create_attributes: function(platform, s!("MFCreateAttributes"))?,
                enum_device_sources: function(sources, s!("MFEnumDeviceSources"))?,
                create_source_reader: function(readers, s!("MFCreateSourceReaderFromMediaSource"))?,
            })
        }
    };
    LOADED.get_or_init(load).as_ref()
}

impl Loaded {
    /// Begins Media Foundation for the program; undone by as many of [`Self::shutdown`].
    pub(super) fn startup(&self) -> Result<()> {
        // SAFETY: a plain call.
        unsafe { (self.startup)(MF_VERSION, MFSTARTUP_LITE) }.ok()
    }

    pub(super) fn shutdown(&self) {
        // SAFETY: called once for each `startup` that succeeded.
        let _ = unsafe { (self.shutdown)() };
    }

    pub(super) fn create_attributes(&self, size: u32) -> Result<IMFAttributes> {
        let mut made: Object = std::ptr::null_mut();
        // SAFETY: what is made is this one's to own.
        unsafe {
            (self.create_attributes)(&mut made, size).ok()?;
            owned(made).map(|object| IMFAttributes::from_raw(object))
        }
    }

    /// The sources with `attributes`: a list whose interfaces and memory are the caller's.
    ///
    /// # Safety
    /// `list` and `count` may be written to.
    pub(super) unsafe fn enum_device_sources(
        &self,
        attributes: &IMFAttributes,
        list: *mut *mut Option<IMFActivate>,
        count: *mut u32,
    ) -> Result<()> {
        // SAFETY: an interface and an `Option` of one are the pointer Windows writes.
        unsafe { (self.enum_device_sources)(attributes.as_raw(), list.cast(), count) }.ok()
    }

    pub(super) fn create_source_reader(&self, source: &IMFMediaSource) -> Result<IMFSourceReader> {
        let mut made: Object = std::ptr::null_mut();
        // SAFETY: the attributes may be left out, and what is made is this one's to own.
        unsafe {
            (self.create_source_reader)(source.as_raw(), std::ptr::null_mut(), &mut made).ok()?;
            owned(made).map(|object| IMFSourceReader::from_raw(object))
        }
    }
}

fn owned(made: Object) -> Result<Object> {
    if made.is_null() {
        return Err(Error::empty());
    }
    Ok(made)
}
