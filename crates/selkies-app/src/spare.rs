/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Memory that was let go of, and that the allocator keeps for the next one who asks.

/// Gives the system what the allocator keeps, after work that took much and is done for good. It
/// takes a millisecond or so, which a session that plays has no room for.
pub fn give_back() {
    // SAFETY: it may be called at any time and from any thread.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}
