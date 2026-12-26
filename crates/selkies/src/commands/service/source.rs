/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where the Event Viewer finds the text of the service's entries: in the program that the
//! registry names for their source. Every entry is [`MESSAGE`], which is the text it carries.

use std::path::Path;

use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_DWORD, REG_SZ, REG_VALUE_TYPE, RegDeleteTreeW, RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, w};

/// The message of the program's resources (`infra/windows/build.sh`). The bit of a program's own
/// messages is in it, or Windows would show its own error 1 where the source is not registered.
pub const MESSAGE: u32 = 0x2000_0001;

const KEY: PCWSTR = w!(r"SYSTEM\CurrentControlSet\Services\EventLog\Application\Selkies");
/// Errors, warnings, and information.
static TYPES: u32 = 7;

/// Have the text of the entries read from `program`, as the installer has it for the one it brings
/// (`infra/windows/selkies.wxs`).
///
/// # Errors
/// The registry took no value.
pub fn register(program: &Path) -> windows::core::Result<()> {
    let program = HSTRING::from(program.as_os_str());
    let set = |value, kind: REG_VALUE_TYPE, data: *const std::ffi::c_void, length: usize| {
        // SAFETY: the data is as long as it says, the end of the path included.
        unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                KEY,
                value,
                kind.0,
                Some(data),
                length as u32,
            )
        }
        .ok()
    };
    set(
        w!("EventMessageFile"),
        REG_SZ,
        program.as_ptr().cast(),
        (program.len() + 1) * size_of::<u16>(),
    )?;
    set(
        w!("TypesSupported"),
        REG_DWORD,
        (&raw const TYPES).cast(),
        size_of::<u32>(),
    )
}

/// Take the source away.
pub fn forget() {
    // SAFETY: the key is a constant, and one that is not there is no harm.
    let _ = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, KEY) };
}
