/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The native client as the library Android loads.
//!
//! Every other system starts the program `selkies-client`. Android starts an activity, whose
//! `NativeActivity` loads this library, named in `infra/client/AndroidManifest.xml`, and calls
//! [`android_main`]. On the others the library is empty.

/// Runs the client until the activity ends. What it fails with goes to the system's log, where the
/// activity's glue sends the standard streams.
#[cfg(target_os = "android")]
// SAFETY: the name is the glue's, and no other symbol of the library has it.
#[unsafe(no_mangle)]
pub fn android_main(app: selkies_app::desktop::AndroidApp) {
    if let Err(err) = selkies_app::desktop::run_android_app(app) {
        eprintln!("selkies-client error: {err}");
    }
}
