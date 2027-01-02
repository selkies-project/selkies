/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where the user's clock is, for the applications that are started for them.

/// The system's time zone by its name, such as `Asia/Seoul`, or none where the system says none.
pub fn here() -> Option<String> {
    #[cfg(not(target_family = "wasm"))]
    let name = iana_time_zone::get_timezone().ok();
    #[cfg(target_family = "wasm")]
    let name: Option<String> = None;
    name.filter(|name| !name.is_empty())
}
