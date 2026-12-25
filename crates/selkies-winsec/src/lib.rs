/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Who may reach what Selkies keeps on Windows, where the owner and mode of a file are an owner and
//! an access control list instead.
//!
//! [`acl`] reads and writes those lists, and [`files`] holds the rules the server's crates share:
//! the one state directory ([`files::state_dir`]), a file only this user reads, and the check a key,
//! a tokens file, or a configuration file passes before it is believed. [`pipe`] has the two ends of
//! a named pipe that make sure of each other. The crate is empty on every other system.

#![warn(clippy::undocumented_unsafe_blocks)]

#[cfg(windows)]
pub mod acl;
#[cfg(windows)]
pub mod files;
#[cfg(windows)]
pub mod pipe;

/// `error` as the standard library knows it, its kind included: a Win32 error arrives wrapped, which
/// the plain conversion keeps wrapped.
#[cfg(windows)]
fn os_error(error: windows::core::Error) -> std::io::Error {
    let code = error.code().0 as u32;
    if code >> 16 == 0x8007 {
        std::io::Error::from_raw_os_error((code & 0xffff) as i32)
    } else {
        error.into()
    }
}
