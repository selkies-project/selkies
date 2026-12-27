/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Authenticated Selkies REST API client sharing the core TOFU TLS configuration.

mod abroad;
pub mod api;
pub mod download;
pub mod newest;

pub use api::{
    BrowseEntry, BrowseResponse, RecordingStatus, SELKIES_TOKEN_HEADER, SelkiesHttpClient,
    ServerStatus, UPLOAD_PATH_HEADER, parse_base_endpoint, patience,
};
pub use download::{Download, Source};
