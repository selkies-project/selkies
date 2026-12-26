/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What COM makes: the attributes of the camera, and out of them the source.

use std::ffi::c_void;

use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFActivate_Impl, IMFAttributes, IMFAttributes_Impl, IMFMediaSourceEx,
    MF_ATTRIBUTE_TYPE, MF_ATTRIBUTES_MATCH_TYPE,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{BOOL, GUID, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement};

use super::{Settings, Source, hand};
use crate::library::Library;

/// The class of the camera. The Frame Server sets the camera's attributes on it, then asks it for
/// the source.
#[implement(IMFActivate)]
pub struct Activate {
    attributes: IMFAttributes,
}

impl Activate {
    /// # Errors
    /// A Windows without Media Foundation.
    pub fn new() -> Result<Self> {
        Ok(Activate {
            attributes: Library::get()?.attributes()?,
        })
    }
}

impl IMFActivate_Impl for Activate_Impl {
    /// A new source at each call: one that was shut down is of no use to anybody.
    fn ActivateObject(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        // SAFETY: the caller's pointers, the first checked for null here, which the call after
        // finds valid.
        unsafe {
            hand(ppv, std::ptr::null_mut())?;
            let settings = Settings::read(&self.attributes);
            let source: IMFMediaSourceEx = Source::new(&self.attributes, settings)?.into();
            source.query(riid, ppv).ok()
        }
    }

    /// Not for a source of the Frame Server, which shuts it down itself.
    fn ShutdownObject(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn DetachObject(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

/// Every method of `IMFAttributes`, carried out by the system's own store with the caller's
/// arguments as they are.
macro_rules! forward {
    ($($name:ident($($argument:ident: $type:ty),*);)*
     $(=> $gives:ident($($given:ident: $kind:ty),*) -> $result:ty;)*) => {
        impl IMFAttributes_Impl for Activate_Impl {
            $(fn $name(&self, $($argument: $type),*) -> Result<()> {
                let store = &self.attributes;
                // SAFETY: the store is the system's and gets what the caller of this one gave.
                unsafe { (Interface::vtable(store).$name)(store.as_raw(), $($argument.raw()),*).ok() }
            })*
            $(fn $gives(&self, $($given: $kind),*) -> Result<$result> {
                let store = &self.attributes;
                let mut result = <$result>::default();
                // SAFETY: as above, and the result is written before it is read.
                unsafe {
                    (Interface::vtable(store).$gives)(store.as_raw(), $($given.raw(),)* &mut result)
                        .ok()?;
                }
                Ok(result)
            })*
        }
    };
}

/// An argument as the system's table of functions takes it.
trait Raw {
    type As;
    fn raw(self) -> Self::As;
}

macro_rules! as_it_is {
    ($($type:ty),*) => {
        $(impl Raw for $type {
            type As = Self;
            fn raw(self) -> Self {
                self
            }
        })*
    };
}
as_it_is!(u32, u64, f64, PWSTR, MF_ATTRIBUTES_MATCH_TYPE);

impl<T> Raw for *const T {
    type As = Self;
    fn raw(self) -> Self {
        self
    }
}

impl<T> Raw for *mut T {
    type As = Self;
    fn raw(self) -> Self {
        self
    }
}

impl Raw for &PCWSTR {
    type As = PCWSTR;
    fn raw(self) -> PCWSTR {
        *self
    }
}

impl<T: Interface> Raw for Ref<'_, T> {
    type As = *mut c_void;
    fn raw(self) -> *mut c_void {
        self.as_ref()
            .map_or(std::ptr::null_mut(), Interface::as_raw)
    }
}

type Key = *const GUID;

forward! {
    GetItem(key: Key, value: *mut PROPVARIANT);
    GetString(key: Key, value: PWSTR, size: u32, length: *mut u32);
    GetAllocatedString(key: Key, value: *mut PWSTR, length: *mut u32);
    GetBlob(key: Key, value: *mut u8, size: u32, length: *mut u32);
    GetAllocatedBlob(key: Key, value: *mut *mut u8, length: *mut u32);
    GetUnknown(key: Key, interface: Key, value: *mut *mut c_void);
    SetItem(key: Key, value: *const PROPVARIANT);
    DeleteItem(key: Key);
    DeleteAllItems();
    SetUINT32(key: Key, value: u32);
    SetUINT64(key: Key, value: u64);
    SetDouble(key: Key, value: f64);
    SetGUID(key: Key, value: Key);
    SetString(key: Key, value: &PCWSTR);
    SetBlob(key: Key, value: *const u8, size: u32);
    SetUnknown(key: Key, value: Ref<IUnknown>);
    LockStore();
    UnlockStore();
    GetItemByIndex(index: u32, key: *mut GUID, value: *mut PROPVARIANT);
    CopyAllItems(to: Ref<IMFAttributes>);
    => GetItemType(key: Key) -> MF_ATTRIBUTE_TYPE;
    => CompareItem(key: Key, value: *const PROPVARIANT) -> BOOL;
    => Compare(theirs: Ref<IMFAttributes>, how: MF_ATTRIBUTES_MATCH_TYPE) -> BOOL;
    => GetUINT32(key: Key) -> u32;
    => GetUINT64(key: Key) -> u64;
    => GetDouble(key: Key) -> f64;
    => GetGUID(key: Key) -> GUID;
    => GetStringLength(key: Key) -> u32;
    => GetBlobSize(key: Key) -> u32;
    => GetCount() -> u32;
}
