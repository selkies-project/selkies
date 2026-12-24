/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the session plays, on Windows, where no player is followed: none is announced, and nothing a
//! page asks of one is known.

use serde_json::Value as Json;

/// What a page asks of the players: nothing, where none is announced.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {}

impl Action {
    /// No action is known.
    pub fn parse(_fields: &[&str]) -> Option<Self> {
        None
    }
}

/// Have an action done, of which there is none.
pub fn press(action: Action) {
    match action {}
}

/// No player is announced.
pub fn pending_announcement() -> Option<(String, Json)> {
    None
}

/// No routes.
pub fn routes() -> crate::http::access::Routes {
    crate::http::access::Routes::new()
}
