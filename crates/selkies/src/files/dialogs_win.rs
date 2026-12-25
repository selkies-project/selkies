/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The file dialogs of the desktop portal, which Windows has none of: the routes answer that they
//! are unavailable, and no dialog is ever waiting.

use std::sync::Arc;

use axum::extract::{Path as UrlPath, Request, State};
use axum::http::StatusCode;
use axum::response::Response;

use super::{FilesState, json_error};
use crate::http::auth::Grant;

/// No portal hook where no portal runs.
pub fn portal_hook() -> Option<()> {
    None
}

/// Nothing to serve here.
pub fn serve_alone() {}

/// Nothing to attach here.
pub fn attach(_files: &Arc<FilesState>) {}

/// No dialog is ever waiting here.
pub fn pending_announcements() -> Vec<(String, serde_json::Value)> {
    Vec::new()
}

/// No earlier runs here.
pub fn clear_earlier_runs() {}

fn unavailable() -> Response {
    json_error(
        StatusCode::NOT_IMPLEMENTED,
        "File dialogs are not available on this platform",
    )
}

/// `POST /api/file-dialog/{id}/upload`, unavailable here.
pub async fn handle_upload(
    State(_state): State<Arc<FilesState>>,
    _grant: Grant,
    UrlPath(_id): UrlPath<String>,
    _request: Request,
) -> Response {
    unavailable()
}

/// `POST /api/file-dialog/{id}/answer`, unavailable here.
pub async fn handle_answer(
    State(_state): State<Arc<FilesState>>,
    _grant: Grant,
    UrlPath(_id): UrlPath<String>,
    _request: Request,
) -> Response {
    unavailable()
}

/// `GET /api/file-dialog/{id}/file`, unavailable here.
pub async fn handle_file(
    State(_state): State<Arc<FilesState>>,
    _grant: Grant,
    UrlPath(_id): UrlPath<String>,
    _request: Request,
) -> Response {
    unavailable()
}
