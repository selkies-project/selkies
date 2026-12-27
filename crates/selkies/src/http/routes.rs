/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The supervisor's own routes: liveness and status, the mode switch, the desktop or
//! application session mode, the session listing and disconnect, the token table, the metrics
//! exposition, the UI quality preset catalog, and the TURN configuration.
//!
//! Every route is written as `/api/<name>`; [`super::build`] nests them under the subfolder
//! prefix. JSON bodies are capped at 1 MiB.
//! Every route that changes host or session state is declared a controller's, and a view-only
//! credential may read everything the session shows anyway.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path as FsPath;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use super::access::{Access, Refusal, Routes};
use super::auth::Grant;
use super::{AppState, HttpConfig, TurnVerdict, tokens};

/// The most a JSON request body may hold.
const JSON_BODY_LIMIT: usize = 1 << 20;

/// Schema version required for `/api/ui/presets` catalog files.
const PRESET_CATALOG_VERSION: u32 = 1;

/// Maximum byte size read from an operator-configured preset catalog file (256 KiB).
const MAX_PRESET_FILE_BYTES: usize = 256 * 1024;

/// Maximum number of presets permitted in a catalog served by `/api/ui/presets`.
const MAX_PRESETS: usize = 32;

/// Maximum length in bytes of a preset identifier.
const MAX_PRESET_ID_LEN: usize = 64;

/// Maximum length in Unicode scalar values of a preset display label.
const MAX_PRESET_LABEL_LEN: usize = 64;

/// Single quality preset entry validated and served by `/api/ui/presets`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UiQualityPreset {
    id: String,
    label: String,
    #[serde(default)]
    summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video_bitrate_kbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    framerate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crf: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encoder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    use_paint_over_quality: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ten_bit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chroma_444: Option<bool>,
}

/// Versioned quality preset catalog served by `/api/ui/presets`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UiPresetCatalog {
    version: u32,
    presets: Vec<UiQualityPreset>,
}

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
        .get("/api/ui/presets", Access::Viewer, handle_ui_presets)
        .get(
            "/api/diagnostics",
            Access::Controller(Refusal::Json(
                "View-only credentials cannot read server diagnostics",
            )),
            handle_diagnostics,
        );
    if config.enable_metrics_http {
        routes = routes.get("/api/metrics", Access::Viewer, handle_metrics);
    }
    #[cfg(windows)]
    {
        routes = routes.merge(super::displays::routes());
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
/// before any stream connects (the dual-mode toggle, the layout and the layouts allowed, the
/// pure-Rust UI shell flags, and whether Pelorus is served, which decides whether its panel is
/// offered).
async fn handle_status(State(state): State<AppState>) -> Response {
    let body = json!({
        "current_mode": state.supervisor.current_mode(),
        "available_modes": state.supervisor.available_modes(),
        "enable_dual_mode": state.config.enable_dual_mode,
        "ui_layout": state.config.ui_layout,
        "ui_layout_allowed": state.config.ui_layout_allowed,
        "ui_rust": state.config.ui_rust,
        "ui_rust_shell": state.config.ui_rust_shell,
        "ui_rust_shell_allowed": state.config.ui_rust_shell_allowed,
        "pelorus": state.config.pelorus,
    });
    axum::Json(body).into_response()
}

/// Built-in placeholder quality preset catalog matching `selkies-ui`'s defaults, served when
/// `ui_presets_file` is unset, unreadable, oversized, or invalid.
fn placeholder_preset_catalog() -> UiPresetCatalog {
    UiPresetCatalog {
        version: PRESET_CATALOG_VERSION,
        presets: vec![
            UiQualityPreset {
                id: "placeholder_crisp".to_string(),
                label: "Crisp".to_string(),
                summary: "Sharp text, and still pictures refined further.".to_string(),
                video_bitrate_kbps: Some(12_000),
                framerate: Some(60),
                crf: Some(18),
                encoder: None,
                use_paint_over_quality: Some(true),
                ten_bit: Some(false),
                chroma_444: Some(true),
            },
            UiQualityPreset {
                id: "placeholder_balanced".to_string(),
                label: "Balanced".to_string(),
                summary: "For everyday desktop work.".to_string(),
                video_bitrate_kbps: Some(8_000),
                framerate: Some(60),
                crf: Some(25),
                encoder: None,
                use_paint_over_quality: Some(false),
                ten_bit: Some(false),
                chroma_444: Some(false),
            },
            UiQualityPreset {
                id: "placeholder_low_bandwidth".to_string(),
                label: "Low Bandwidth".to_string(),
                summary: "Fewer pictures and less data, for a slow connection.".to_string(),
                video_bitrate_kbps: Some(2_500),
                framerate: Some(30),
                crf: Some(32),
                encoder: None,
                use_paint_over_quality: Some(false),
                ten_bit: Some(false),
                chroma_444: Some(false),
            },
            UiQualityPreset {
                id: "placeholder_cinema".to_string(),
                label: "Cinema".to_string(),
                summary: "Smooth video in 10-bit color, for a fast connection.".to_string(),
                video_bitrate_kbps: Some(20_000),
                framerate: Some(60),
                crf: Some(16),
                encoder: None,
                use_paint_over_quality: Some(false),
                ten_bit: Some(true),
                chroma_444: Some(false),
            },
        ],
    }
}

/// Validate a parsed quality preset catalog against schema, count, ID, and label bounds.
fn validate_preset_catalog(catalog: &UiPresetCatalog) -> Result<(), String> {
    if catalog.version != PRESET_CATALOG_VERSION {
        return Err(format!(
            "unsupported preset catalog version {} (expected {PRESET_CATALOG_VERSION})",
            catalog.version
        ));
    }
    if catalog.presets.is_empty() || catalog.presets.len() > MAX_PRESETS {
        return Err(format!(
            "preset catalog must contain 1..={MAX_PRESETS} entries (found {})",
            catalog.presets.len()
        ));
    }
    let mut seen = HashSet::with_capacity(catalog.presets.len());
    for preset in &catalog.presets {
        let valid_id = !preset.id.is_empty()
            && preset.id.len() <= MAX_PRESET_ID_LEN
            && preset
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !valid_id {
            return Err(format!("invalid preset id {:?}", preset.id));
        }
        if !seen.insert(preset.id.as_str()) {
            return Err(format!("duplicate preset id {:?}", preset.id));
        }
        let trimmed_label = preset.label.trim();
        if trimmed_label.is_empty() || trimmed_label.chars().count() > MAX_PRESET_LABEL_LEN {
            return Err(format!("invalid label for preset {:?}", preset.id));
        }
    }
    Ok(())
}

/// Read and validate an operator-configured preset catalog file with a hard 256 KiB cap.
fn load_preset_catalog(path: &FsPath) -> Result<UiPresetCatalog, String> {
    let limit_u64 = u64::try_from(MAX_PRESET_FILE_BYTES).unwrap_or(u64::MAX);
    let file = File::open(path).map_err(|e| format!("failed to open preset file: {e}"))?;
    if let Ok(meta) = file.metadata()
        && meta.len() > limit_u64
    {
        return Err(format!(
            "preset file exceeds {MAX_PRESET_FILE_BYTES} byte limit"
        ));
    }
    let mut buf = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read preset file: {e}"))?;
    if buf.len() > MAX_PRESET_FILE_BYTES {
        return Err(format!(
            "preset file exceeds {MAX_PRESET_FILE_BYTES} byte limit"
        ));
    }
    let catalog: UiPresetCatalog =
        serde_json::from_slice(&buf).map_err(|e| format!("invalid preset JSON: {e}"))?;
    validate_preset_catalog(&catalog)?;
    Ok(catalog)
}

/// `GET /api/ui/presets`: quality preset catalog for the pure-Rust UI.
///
/// Reads the operator-configured `ui_presets_file` on a blocking thread with a strict 256 KiB
/// cap and schema validation. When unset, unreadable, oversized, or invalid, falls back cleanly
/// to the built-in placeholder presets without ever disclosing the server filesystem path.
async fn handle_ui_presets(State(state): State<AppState>) -> Response {
    let configured = state.config.ui_presets_file.trim();
    let catalog = if configured.is_empty() {
        placeholder_preset_catalog()
    } else {
        let path = crate::core::expand_user(configured);
        match tokio::task::spawn_blocking(move || load_preset_catalog(&path)).await {
            Ok(Ok(catalog)) => catalog,
            Ok(Err(reason)) => {
                log::warn!(
                    target: "server",
                    "Failed to load ui_presets_file ({reason}); falling back to built-in placeholder presets"
                );
                placeholder_preset_catalog()
            }
            Err(err) => {
                log::warn!(
                    target: "server",
                    "Preset catalog loader task failed ({err}); falling back to built-in placeholder presets"
                );
                placeholder_preset_catalog()
            }
        }
    };
    ([(header::CACHE_CONTROL, "no-cache")], axum::Json(catalog)).into_response()
}

/// `GET /api/health`: liveness probe, always 200.
async fn handle_health() -> &'static str {
    "OK"
}

/// `POST /api/switch`: change the active streaming mode.
///
/// A controller may switch: it already drives the desktop, so withholding the transport from
/// it protects nothing; the master token remains the operator's way in. Refused when dual mode
/// is disabled, and to a mode that is not among those available.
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
    if !state.supervisor.available_modes().contains(&mode) {
        let message = format!("Service {mode} not found");
        return json_error(StatusCode::BAD_REQUEST, &message);
    }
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

/// How long `/api/turn` waits for a service that is starting, which may have to ask for its TURN
/// server first (`turn_host_command`, a TURN REST API).
const TURN_WAIT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(400)
} else {
    std::time::Duration::from_secs(15)
};

/// `GET /api/turn`: the WebRTC ICE configuration, by the verdict the service gives. While the
/// service starts the answer waits for it, up to [`TURN_WAIT`]: a page that is refused here
/// connects without the TURN server, and may find no path.
async fn handle_turn(State(state): State<AppState>, uri: axum::http::Uri) -> Response {
    let verdict = || {
        let turn = state.turn.as_ref();
        turn.map_or(TurnVerdict::Inactive, |turn| turn.rtc_config())
    };
    let until = tokio::time::Instant::now() + TURN_WAIT;
    let verdict = loop {
        match verdict() {
            TurnVerdict::Starting if tokio::time::Instant::now() < until => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            verdict => break verdict,
        }
    };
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
