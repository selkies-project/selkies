/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The C interface of `driver/driver.c`, declared in `driver/pads.h`: each function takes what the
//! framework handed over as a pointer and a length, and the safe code of this crate reads it.

use core::slice;

use crate::{Kind, OUTPUT_SIZE, Output, Refusal, read_plug, read_slot, read_state};

/// `struct pads_device`.
#[repr(C)]
pub struct Device {
    descriptor: *const u8,
    hardware_ids: *const u16,
    descriptor_size: u16,
    /// In bytes.
    hardware_ids_size: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

/// The bytes of a message, none for a null pointer.
///
/// # Safety
/// `bytes` is null or has `size` bytes that stay as they are for the call.
unsafe fn message<'a>(bytes: *const u8, size: usize) -> &'a [u8] {
    if bytes.is_null() {
        return &[];
    }
    // SAFETY: the caller's word.
    unsafe { slice::from_raw_parts(bytes, size) }
}

/// The gamepad `kind` as a HID device; false where there is none of that name.
///
/// # Safety
/// `out` has room for a [`Device`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pads_device(kind: u8, out: *mut Device) -> bool {
    let Some(device) = Kind::from_byte(kind).map(Kind::device) else {
        return false;
    };
    // SAFETY: the caller's word. Both sizes are of constants far below 65536.
    unsafe {
        out.write(Device {
            descriptor: device.descriptor.as_ptr(),
            hardware_ids: device.hardware_ids.as_ptr(),
            descriptor_size: device.descriptor.len() as u16,
            hardware_ids_size: (2 * device.hardware_ids.len()) as u16,
            vendor: device.vendor,
            product: device.product,
            version: device.version,
        });
    }
    true
}

/// Read a message that plugs a gamepad in: 0, or 1 for another version, or 2 for no such message.
///
/// # Safety
/// `bytes` as for [`message`]; `slot` and `kind` have room for a byte each.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pads_plug(
    bytes: *const u8,
    size: usize,
    slot: *mut u8,
    kind: *mut u8,
) -> u32 {
    // SAFETY: the caller's word.
    match read_plug(unsafe { message(bytes, size) }) {
        Ok((at, named)) => {
            // SAFETY: the caller's word.
            unsafe {
                slot.write(at);
                kind.write(named as u8);
            }
            0
        }
        Err(Refusal::Version) => 1,
        Err(Refusal::Message) => 2,
    }
}

/// Read the slot a message names first; false where it names none.
///
/// # Safety
/// `bytes` as for [`message`]; `slot` has room for a byte.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pads_slot(bytes: *const u8, size: usize, slot: *mut u8) -> bool {
    // SAFETY: the caller's word.
    match read_slot(unsafe { message(bytes, size) }) {
        Ok(at) => {
            // SAFETY: the caller's word.
            unsafe { slot.write(at) };
            true
        }
        Err(_) => false,
    }
}

/// The size of the input report that begins at the second byte of a message for a gamepad of
/// `kind`, or 0 where it is not that gamepad's.
///
/// # Safety
/// `bytes` as for [`message`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pads_state(kind: u8, bytes: *const u8, size: usize) -> usize {
    // SAFETY: the caller's word.
    let bytes = unsafe { message(bytes, size) };
    Kind::from_byte(kind)
        .and_then(|kind| read_state(kind, bytes).ok())
        .map_or(0, <[u8]>::len)
}

/// Write the feature report `number` of the pad `pad` of `kind` into `out`, its number first; its
/// size, or 0 where there is none or no room for it.
///
/// # Safety
/// `out` is null or has room for `room` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pads_feature(
    kind: u8,
    pad: u8,
    number: u8,
    out: *mut u8,
    room: usize,
) -> usize {
    let Some(report) = Kind::from_byte(kind).and_then(|kind| kind.feature(pad, number)) else {
        return 0;
    };
    let report = report.bytes();
    if out.is_null() || report.len() > room {
        return 0;
    }
    // SAFETY: the caller's word, and the report is this function's own.
    unsafe { out.copy_from_nonoverlapping(report.as_ptr(), report.len()) };
    report.len()
}

/// Put what the output report `bytes` sets on the gamepad in `slot` over `pending`, which `waits`
/// says is still to be read; false where it sets nothing.
///
/// # Safety
/// `bytes` as for [`message`]; `pending` is an array of [`OUTPUT_SIZE`] bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pads_output(
    kind: u8,
    slot: u8,
    bytes: *const u8,
    size: usize,
    pending: *mut [u8; OUTPUT_SIZE],
    waits: bool,
) -> bool {
    // SAFETY: the caller's word.
    let (bytes, pending) = unsafe { (message(bytes, size), &mut *pending) };
    let Some(output) = Kind::from_byte(kind).and_then(|kind| kind.output(slot, bytes)) else {
        return false;
    };
    let before = if waits {
        Output::from_bytes(pending)
    } else {
        None
    };
    *pending = output.over(before.unwrap_or_default()).to_bytes();
    true
}

/// Nothing in this crate panics; a host process that got here ends.
#[cfg(not(any(test, feature = "client")))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe extern "C" {
        fn abort() -> !;
    }
    // SAFETY: the C library's, which takes nothing and does not return.
    unsafe { abort() }
}
