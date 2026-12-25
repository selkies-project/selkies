/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The accessibility routes on Windows, where no desktop tree is read yet: none is mounted.

/// The applications the routes start.
pub mod apps {
    use std::sync::Arc;

    use crate::session_screens::AppsRunner;

    /// Nothing starts applications without the routes.
    pub fn install(_runner: Arc<AppsRunner>) {}
}

/// Whether `route` is one of the accessibility routes: none is.
pub fn is_api_route(_route: &str) -> bool {
    false
}

/// No routes.
pub fn routes() -> crate::http::access::Routes {
    crate::http::access::Routes::new()
}
