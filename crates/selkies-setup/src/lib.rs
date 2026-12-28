/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The steps of the Windows installer (`infra/windows/selkies.wxs`) that its tables have no word for:
//! the firewall's rules, what `selkies.exe` does itself for its service, its printer, its driver, and
//! its user, the copy of the installer that Windows repairs from, and links that are left behind.
//! `infra/windows/build.sh` makes the library, `msi.sh` puts it into the installer, and Windows
//! Installer calls a function of it for each step, as SYSTEM but for `ForgetUser` and the two that look
//! for the installer Windows wants.
//!
//! A program runs without a console window, so nothing of SYSTEM's stands on the user's desktop, and
//! with its arguments as they are, past no shell. Whatever it runs is named by its full path, in the
//! folder of the installer or the system's, which are asked of Windows and not of the environment.
//! Starting and removing the service takes no program at all. The crate is empty on every other system.

#![warn(clippy::undocumented_unsafe_blocks)]

#[cfg(windows)]
mod keep;
#[cfg(windows)]
mod links;
#[cfg(windows)]
mod run;
#[cfg(windows)]
mod steps;
