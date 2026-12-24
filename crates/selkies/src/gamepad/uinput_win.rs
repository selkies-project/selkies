/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The settings of the kernel's gamepads on Windows, which has neither `/dev/uinput` nor the
//! interposer.

/// Whether a slot has a kernel device beside it (`uinput_gamepad`): never.
pub fn uinput_gamepads_enabled(_mode: &str) -> bool {
    false
}

/// Whether applications are started with the Input Interposer: never.
pub fn interposer_configured() -> bool {
    false
}
