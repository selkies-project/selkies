/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's own compositor on Windows, where there is none: nothing answers.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value as Json;

use super::AppScreens;

/// An enabled screen as its compositor lists it: name, position, and size.
pub type AppScreen = (String, i32, i32, i32, i32);

/// No client of a compositor.
pub fn backend() -> Option<Arc<dyn AppScreens>> {
    None
}

/// No control socket.
pub async fn answers(_path: &Path) -> bool {
    false
}

/// No socket to tell from another.
pub fn socket_identity(_path: &Path) -> (u64, i128) {
    (0, 0)
}

/// No reply.
pub async fn command(_path: &Path, _command: &str) -> Json {
    Json::Object(Default::default())
}
