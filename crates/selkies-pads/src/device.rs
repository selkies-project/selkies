/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A client's side of the driver on Windows: where its device is, and one request with an end to its
//! wait.

use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::time::Duration;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CR_SUCCESS,
};
use windows::Win32::Foundation::{ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForMultipleObjects};
use windows::core::{GUID, Owned};

/// `error` as the standard library knows it, its kind included.
fn os_error(error: windows::core::Error) -> io::Error {
    let code = error.code().0.cast_unsigned();
    if code >> 16 == 0x8007 {
        io::Error::from_raw_os_error((code & 0xffff).cast_signed())
    } else {
        error.into()
    }
}

/// The path of the first device of the interface `class`, where its driver is installed and running.
pub fn interface(class: u128) -> Option<String> {
    interfaces(class).into_iter().next()
}

/// The paths of the devices of the interface `class` that are there.
pub fn interfaces(class: u128) -> Vec<String> {
    let class = GUID::from_u128(class);
    let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    let mut length = 0;
    // SAFETY: the class outlives the calls, and the list is as long as it says. One that grew in
    // between is refused rather than written past its end.
    let list = unsafe {
        if CM_Get_Device_Interface_List_SizeW(&mut length, &class, None, flags) != CR_SUCCESS {
            return Vec::new();
        }
        let mut list = vec![0u16; length as usize];
        if CM_Get_Device_Interface_ListW(&class, None, &mut list, flags) != CR_SUCCESS {
            return Vec::new();
        }
        list
    };
    let paths = list
        .split(|unit| *unit == 0)
        .filter(|path| !path.is_empty());
    paths.map(String::from_utf16_lossy).collect()
}

/// Open the device at `path`, one of [`interface`]'s, for [`request`].
pub fn open(path: &str) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .open(path)
}

/// What ends the wait of a [`request`] before its answer.
#[derive(Clone, Copy, Debug)]
pub enum Until<'a> {
    /// So much time.
    Passed(Duration),
    /// This event.
    Signaled(&'a OwnedHandle),
}

/// Send `device` the request `code` with `input` and wait for its answer; its size in `output`.
///
/// # Errors
/// What the driver or Windows says; [`io::ErrorKind::TimedOut`] where the wait ended first, the
/// request canceled.
pub fn request(
    device: &File,
    code: u32,
    input: &[u8],
    output: &mut [u8],
    until: Until<'_>,
) -> io::Result<usize> {
    let handle = HANDLE(device.as_raw_handle());
    let mut length = 0;
    // SAFETY: the event, the buffers, and the state of the request stay where they are until the
    // request has ended: one whose wait ends first is canceled and its end waited for.
    unsafe {
        let event = Owned::new(CreateEventW(None, true, false, None).map_err(os_error)?);
        let mut state = OVERLAPPED {
            hEvent: *event,
            ..Default::default()
        };
        let started = DeviceIoControl(
            handle,
            code,
            (!input.is_empty()).then(|| input.as_ptr().cast()),
            input.len() as u32,
            (!output.is_empty()).then(|| output.as_mut_ptr().cast()),
            output.len() as u32,
            None,
            Some(&mut state),
        );
        if let Err(error) = started
            && error.code() != ERROR_IO_PENDING.to_hresult()
        {
            return Err(os_error(error));
        }
        let ended = match until {
            Until::Passed(time) => {
                let time = u32::try_from(time.as_millis()).unwrap_or(INFINITE);
                WaitForMultipleObjects(&[*event], false, time)
            }
            Until::Signaled(end) => {
                WaitForMultipleObjects(&[*event, HANDLE(end.as_raw_handle())], false, INFINITE)
            }
        };
        if ended != WAIT_OBJECT_0 {
            let _ = CancelIoEx(handle, Some(&state));
        }
        match GetOverlappedResult(handle, &state, &mut length, true) {
            Ok(()) => Ok(length as usize),
            Err(_) if ended != WAIT_OBJECT_0 => Err(io::ErrorKind::TimedOut.into()),
            Err(error) => Err(os_error(error)),
        }
    }
}
