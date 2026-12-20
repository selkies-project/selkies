/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The supervisor's own routes: liveness and status, the mode switch, the desktop or
//! application session mode, the session listing and disconnect, the token table, the metrics
//! exposition, and the TURN configuration.
//!
//! Every route is written as `/api/<name>`; [`super::build`] nests them under the subfolder
//! prefix. JSON bodies are capped at 1 MiB.
//! Every route that changes host or session state is declared a controller's, and a view-only
//! credential may read everything the session shows anyway.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value as Json, json};

use super::access::{Access, Refusal, Routes};
use super::auth::Grant;
use super::{AppState, HttpConfig, TurnVerdict, tokens};

/// The most a JSON request body may hold.
const JSON_BODY_LIMIT: usize = 1 << 20;

/// The supervisor's routes, relative to the prefix, with their body limit.
pub fn api_routes(config: &HttpConfig) -> Routes<AppState> {
    let mut routes = Routes::new()
        .get("/api/status", Access::Open, handle_status)
        .get("/api/health", Access::Open, handle_health)
        .post(
            "/api/switch",
            Access::Controller(Refusal::Json(
                "View-only credentials cannot switch streaming mode",
            )),
            handle_switch,
        )
        .get("/api/session", Access::Viewer, handle_session_mode)
        .post(
            "/api/session",
            Access::Controller(Refusal::Json(
                "View-only credentials cannot switch the session's mode",
            )),
            handle_session_mode_switch,
        )
        .post("/api/tokens", Access::Master, tokens::handle_tokens)
        .get("/api/sessions", Access::Viewer, handle_sessions)
        .delete(
            "/api/sessions/{id}",
            Access::Controller(Refusal::Text(
                "View-only credentials cannot disconnect a session",
            )),
            handle_session_delete,
        )
        .get("/api/turn", Access::Viewer, handle_turn)
        .get(
            "/api/diagnostics",
            Access::Controller(Refusal::Json(
                "View-only credentials cannot read server diagnostics",
            )),
            handle_diagnostics,
        )
        .get(
            "/api/displays",
            Access::Controller(Refusal::Json(
                "View-only credentials cannot manage displays",
            )),
            handle_displays,
        )
        .post(
            "/api/displays/vdd",
            Access::Controller(Refusal::Json(
                "View-only credentials cannot manage displays",
            )),
            handle_displays_vdd,
        );
    if config.enable_metrics_http {
        routes = routes.get("/api/metrics", Access::Viewer, handle_metrics);
    }
    routes.map(|endpoint| endpoint.route_layer(DefaultBodyLimit::max(JSON_BODY_LIMIT)))
}

/// A request body read as JSON, untyped: nothing in it chooses a type to build, and serde_json
/// refuses nesting past 128 levels. Every route that takes a JSON body reads it here.
pub fn json_body(body: &[u8]) -> serde_json::Result<Json> {
    let mut reader = serde_json::Deserializer::from_slice(body);
    let value = <Json as serde::Deserialize>::deserialize(&mut reader)?;
    reader.end()?;
    Ok(value)
}

/// A JSON error body of the shape the dashboards read: `{"status": "error", "message"}`.
pub fn json_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(json!({"status": "error", "message": message})),
    )
        .into_response()
}

/// `GET /api/status`: the active mode, the modes available, and what the dashboard paints
/// before any stream connects (the dual-mode toggle, the layout and the layouts allowed, and
/// whether Pelorus is served, which decides whether its panel is offered).
async fn handle_status(State(state): State<AppState>) -> Response {
    let body = json!({
        "current_mode": state.supervisor.current_mode(),
        "available_modes": state.supervisor.available_modes(),
        "enable_dual_mode": state.config.enable_dual_mode,
        "ui_layout": state.config.ui_layout,
        "ui_layout_allowed": state.config.ui_layout_allowed,
        "pelorus": state.config.pelorus,
    });
    axum::Json(body).into_response()
}

/// `GET /api/health`: liveness probe, always 200.
async fn handle_health() -> &'static str {
    "OK"
}

/// `POST /api/switch`: change the active streaming mode.
///
/// A controller may switch: it already drives the desktop, so withholding the transport from
/// it protects nothing; the master token remains the operator's way in. Refused when dual mode
/// is disabled.
async fn handle_switch(State(state): State<AppState>, _grant: Grant, body: Bytes) -> Response {
    if !state.config.enable_dual_mode {
        return json_error(StatusCode::FORBIDDEN, "Dual streaming mode disabled");
    }
    let parsed = json_body(&body);
    let mode = match parsed {
        Ok(Json::Object(map)) => match map.get("mode") {
            Some(Json::String(mode)) => mode.clone(),
            Some(other) => other.to_string(),
            None => "None".to_string(),
        },
        Ok(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Request body must be a JSON object",
            );
        }
        Err(e) => return json_error(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    match state.supervisor.switch_to_mode(&mode).await {
        Ok(()) => axum::Json(json!({"status": "success", "mode": mode})).into_response(),
        Err(message) => json_error(StatusCode::BAD_REQUEST, &message),
    }
}

/// The session's mode as `/api/session` answers it: whether the desktop shell runs, whether the
/// window manager's menus offer the switch, whether the server may switch it, and whether the
/// session's application runs (`null` where there is no `autostart`).
fn session_mode_body(mode: crate::wm::SessionMode) -> Json {
    json!({
        "desktop": mode.desktop,
        "switchable": mode.switchable,
        "server_switch": mode.server_switch,
        "application": mode.application,
    })
}

/// `GET /api/session`: the session's mode, the desktop or the application alone, as the window
/// manager holds it; 404 where no window manager runs.
async fn handle_session_mode() -> Response {
    match crate::wm::session_mode() {
        Some(mode) => axum::Json(session_mode_body(mode)).into_response(),
        None => json_error(
            StatusCode::NOT_FOUND,
            &crate::wm::ModeRefusal::NoWindowManager.to_string(),
        ),
    }
}

/// `POST /api/session`: switch the session to the desktop or to the application alone, the
/// body `{"desktop": true|false}`, answered with the mode as it stands after.
///
/// The operator (the master token, or anyone on a server without credentials) switches wherever
/// the desktop setting is not locked and the shell is installed, whether or not the menus offer
/// the switch, and the switch is not kept for the next session
/// ([`crate::wm::set_desktop_mode`]). Any other controller switches only where the menus offer
/// it, since there it could switch from them.
async fn handle_session_mode_switch(grant: Grant, body: Bytes) -> Response {
    let on = match json_body(&body) {
        Ok(Json::Object(map)) => match map.get("desktop") {
            Some(Json::Bool(on)) => *on,
            _ => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "The body must name \"desktop\": true or false",
                );
            }
        },
        Ok(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Request body must be a JSON object",
            );
        }
        Err(e) => return json_error(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let Some(mode) = crate::wm::session_mode() else {
        return json_error(
            StatusCode::NOT_FOUND,
            &crate::wm::ModeRefusal::NoWindowManager.to_string(),
        );
    };
    if !grant.is_operator() && !mode.switchable {
        return json_error(
            StatusCode::FORBIDDEN,
            "Only the master token switches a session whose menus do not offer the switch",
        );
    }
    let Ok(result) = tokio::task::spawn_blocking(move || crate::wm::set_desktop_mode(on)).await
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match result {
        Ok(mode) => axum::Json(session_mode_body(mode)).into_response(),
        Err(refusal) => {
            let status = match refusal {
                crate::wm::ModeRefusal::NoWindowManager => StatusCode::NOT_FOUND,
                crate::wm::ModeRefusal::Locked => StatusCode::CONFLICT,
                crate::wm::ModeRefusal::NoAnswer => StatusCode::SERVICE_UNAVAILABLE,
            };
            json_error(status, &refusal.to_string())
        }
    }
}

/// `GET /api/sessions`: the pages connected to the active transport.
async fn handle_sessions(State(state): State<AppState>) -> Response {
    let sessions = state.supervisor.sessions().await;
    axum::Json(json!({"sessions": sessions})).into_response()
}

/// `DELETE /api/sessions/{id}`: close that page's connection.
async fn handle_session_delete(
    State(state): State<AppState>,
    _grant: Grant,
    Path(id): Path<String>,
) -> Response {
    if !state.supervisor.disconnect_session(&id).await {
        return (StatusCode::NOT_FOUND, "No such session").into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/metrics`: the Prometheus exposition of the registry the stats agent exposes,
/// rendered on a blocking thread, never cached.
async fn handle_metrics(State(state): State<AppState>) -> Response {
    let Some(metrics) = state.metrics.clone() else {
        return (StatusCode::NOT_IMPLEMENTED, "no metrics registry").into_response();
    };
    let Ok((body, content_type)) = tokio::task::spawn_blocking(move || metrics.render()).await
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (
                header::CACHE_CONTROL,
                "no-cache, no-store, must-revalidate".to_string(),
            ),
            (header::PRAGMA, "no-cache".to_string()),
            (header::EXPIRES, "0".to_string()),
        ],
        body,
    )
        .into_response()
}

/// `GET /api/diagnostics`: redacted server and active-transport diagnostics bundle for bug
/// reports. Controller-only (`Grant`), never cached; the short server-log tail is included only
/// for the operator/owner when secure mode is active.
async fn handle_diagnostics(State(state): State<AppState>, grant: Grant) -> Response {
    crate::settings::encoder_probe::resolved().await;
    let (gpu, settings_json, startup) = match crate::settings::try_settings() {
        Some(settings_snap) => (
            settings_snap.diagnostics_gpu(),
            Json::Object(settings_snap.diagnostics_settings()),
            Some(crate::server::startup_summary()),
        ),
        None => (Json::Null, Json::Object(serde_json::Map::new()), None),
    };
    let include_log = !state.config.secure_mode() || grant.is_operator();
    let (server_log, server_log_omitted) = if include_log {
        (Some(crate::log::recent_lines(150)), None)
    } else {
        (None, Some("owner_only_in_secure_mode"))
    };
    let transport = state.supervisor.diagnostics().await;
    let body = json!({
        "server": {
            "version": env!("CARGO_PKG_VERSION"),
            "commit": option_env!("SELKIES_GIT_COMMIT"),
            "native_libraries": crate::native_libraries(),
            "startup_summary": startup,
            "mode": state.supervisor.current_mode(),
            "available_modes": state.supervisor.available_modes(),
            "gpu": gpu,
            "settings": settings_json,
        },
        "transport": transport,
        "server_log": server_log,
        "server_log_omitted": server_log_omitted,
    });
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate"),
            (header::PRAGMA, "no-cache"),
        ],
        body.to_string(),
    )
        .into_response()
}

/// `GET /api/displays`: the detected host outputs and the Virtual Display Driver state.
async fn handle_displays() -> Response {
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
async fn handle_displays_vdd(
    State(state): State<AppState>,
    _grant: Grant,
    body: Bytes,
) -> Response {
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

/// `GET /api/turn`: the WebRTC ICE configuration, by the verdict the service gives.
async fn handle_turn(State(state): State<AppState>, uri: axum::http::Uri) -> Response {
    let verdict = state
        .turn
        .as_ref()
        .map(|t| t.rtc_config())
        .unwrap_or(TurnVerdict::Inactive);
    match verdict {
        TurnVerdict::Inactive => (
            StatusCode::CONFLICT,
            axum::Json(json!({"error": "WebRTC mode is inactive"})),
        )
            .into_response(),
        TurnVerdict::Starting => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
            axum::Json(json!({"error": "WebRTC service is still starting"})),
        )
            .into_response(),
        TurnVerdict::Config(text) => {
            ([(header::CONTENT_TYPE, "application/json")], text).into_response()
        }
        TurnVerdict::Missing => {
            log::warn!(target: "server", "HTTP GET {} 404 NOT FOUND - Missing RTC config", uri.path());
            (StatusCode::NOT_FOUND, "404 NOT FOUND").into_response()
        }
    }
}
