/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Selkies' virtual camera on Windows 11.
//!
//! Windows makes a camera out of a COM class (`MFCreateVirtualCamera`): its Camera Frame Server, a
//! service of the LocalService account outside every user's session, loads the class's library when
//! an application opens the camera and hands the pictures on. So there are two ends in two accounts:
//!
//! - The library (`source`, exported by `dll`) is the class: a media source of one stream. It
//!   runs in a system service, so it touches no file and no registry key, does nothing before it is
//!   started, and believes nothing it is sent.
//! - The server (`client`) makes the camera with the user's rights, for that user alone and for
//!   as long as it holds it, and serves the pictures over a named pipe that only LocalService and
//!   SYSTEM may open.
//!
//! The server tells the library the pipe's name, its own account, and the size of a picture in
//! attributes it sets on the camera ([`wire`]). The library puts the name into a path of this
//! machine's pipes itself, refuses a pipe that another account made, and says which camera it is of.
//! The server serves the library of its own camera and no other.
//!
//! What both sides must agree on, and every check of what crosses the border, is in [`wire`] and
//! [`picture`], which are the same code on both ends and are tested on every system.

#![warn(clippy::undocumented_unsafe_blocks)]

#[cfg(all(windows, feature = "client"))]
pub mod client;
#[cfg(all(windows, feature = "dll"))]
mod dll;
#[cfg(windows)]
mod library;
pub mod picture;
#[cfg(windows)]
pub mod source;
#[cfg(all(test, windows, feature = "client"))]
mod tests;
pub mod wire;

/// The class Windows makes the camera of: `{95F8F9F6-9056-4F2E-9038-F9480ABCF663}`.
pub const CLASS: u128 = 0x95f8f9f6_9056_4f2e_9038_f9480abcf663;

/// [`CLASS`] as the registry and Windows' camera functions write it.
pub const CLASS_TEXT: &str = "{95F8F9F6-9056-4F2E-9038-F9480ABCF663}";

/// The key the installer registers the class under, for every user and so for the service.
pub const CLASS_KEY: &str =
    r"SOFTWARE\Classes\CLSID\{95F8F9F6-9056-4F2E-9038-F9480ABCF663}\InprocServer32";

#[cfg(test)]
mod class_tests {
    #[test]
    fn the_class_is_written_one_way() {
        let hex = format!("{:032X}", super::CLASS);
        let text = format!(
            "{{{}-{}-{}-{}-{}}}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        assert_eq!(text, super::CLASS_TEXT);
        assert!(super::CLASS_KEY.contains(super::CLASS_TEXT));
    }

    /// Read as the test runs: the build of the Windows tests has the crates alone.
    #[cfg(not(windows))]
    #[test]
    fn the_installer_registers_this_class() {
        let installer = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../infra/windows/selkies.wxs"
        );
        let installer = std::fs::read_to_string(installer).unwrap();
        assert!(installer.contains(super::CLASS_TEXT));
    }
}
