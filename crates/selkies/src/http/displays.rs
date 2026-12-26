/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The display manager's routes: the host's monitors, and the virtual ones of the Virtual Display
//! Driver, whose number and modes a controller changes.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value as Json, json};

use super::AppState;
use super::access::{Access, Refusal, Routes};
use super::auth::Grant;
use super::routes::{json_body, json_error};

/// The routes, relative to the prefix; [`super::routes::api_routes`] bounds their bodies.
pub fn routes() -> Routes<AppState> {
    let controller = || {
        Access::Controller(Refusal::Json(
            "View-only credentials cannot manage displays",
        ))
    };
    Routes::new()
        .get("/api/displays", controller(), handle_list)
        .post("/api/displays/vdd", controller(), handle_change)
}

/// `GET /api/displays`: the detected host outputs and the Virtual Display Driver state.
async fn handle_list() -> Response {
    let snapshot = crate::display::manager::snapshot().await;
    display_manager_response(snapshot)
}

/// Insert the `status` marker into a display-manager snapshot object.
fn display_manager_response(snapshot: crate::display::manager::DisplayManagerState) -> Response {
    let mut value = serde_json::to_value(snapshot).unwrap_or_else(|_| json!({}));
    if let Some(object) = value.as_object_mut() {
        object.insert("status".into(), json!("ok"));
    }
    axum::Json(value).into_response()
}

/// `POST /api/displays/vdd`: change the Virtual Display Driver's virtual monitor count,
/// resolution list, and/or mode source. The body carries `count`, `resolutions` (`width`,
/// `height`, `refreshRates`), and/or `edidMode` (`manual`, `edid`, `combined`); the driver
/// settings are backed up, rewritten, and reloaded.
async fn handle_change(State(state): State<AppState>, _grant: Grant, body: Bytes) -> Response {
    let parsed = match json_body(&body) {
        Ok(Json::Object(map)) => map,
        Ok(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Request body must be a JSON object",
            );
        }
        Err(error) => return json_error(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let count = match parsed.get("count") {
        None | Some(Json::Null) => None,
        Some(value) => match value.as_u64().and_then(|value| u32::try_from(value).ok()) {
            Some(count) => Some(count),
            None => {
                return json_error(StatusCode::BAD_REQUEST, "count must be a whole number");
            }
        },
    };
    let resolutions = match parsed.get("resolutions") {
        None | Some(Json::Null) => None,
        Some(value) => {
            match serde_json::from_value::<Vec<crate::display::vdd::VddResolution>>(value.clone()) {
                Ok(list) => Some(list),
                Err(error) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        &format!("resolutions is invalid: {error}"),
                    );
                }
            }
        }
    };
    let edid_mode = match parsed.get("edidMode") {
        None | Some(Json::Null) => None,
        Some(value) => {
            match serde_json::from_value::<crate::display::vdd::VddMode>(value.clone()) {
                Ok(mode) => Some(mode),
                Err(_) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "edidMode must be manual, edid, or combined",
                    );
                }
            }
        }
    };
    if count.is_none() && resolutions.is_none() && edid_mode.is_none() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Specify a virtual display count, resolution list, or EDID mode",
        );
    }
    match crate::display::manager::apply_vdd(count, resolutions, edid_mode).await {
        Ok(_) => {
            state.supervisor.refresh_displays().await;
            let snapshot = crate::display::manager::snapshot().await;
            display_manager_response(snapshot)
        }
        Err(message) => json_error(StatusCode::BAD_REQUEST, &message),
    }
}
