/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pelorus: the desktop described for a caller that cannot see it, its API served under
//! [`API_PREFIX`] and its page under `/pelorus/`.
//!
//! A model without vision, or a script, drives a session from text: which windows are open,
//! where each one is, and where to click. The window manager is the one source of that
//! ([`session::desktop_view`]): it places every window, so its answer is exact where an
//! accessibility tree is not, since toolkits disagree on what their coordinates count from.
//! Without the window manager (`--wm` off) nothing here can say where a window is, and the
//! answer says so (`"wm": false`), leaving a caller the picture alone.
//!
//! What is inside a window comes from the applications over the accessibility bus, read and
//! placed by the `pelorus` crate; this module joins the two per request and serves the result
//! as an outline, the text a model reads, or as the tree it was written from. What Selkies draws
//! itself, the window manager's menus and the desktop shell's bar, popups, and windows, is
//! described by them directly instead ([`surfaces`]). What asks the window manager, the bus, and the
//! shell is [`session`] alone; the rest works from their answers. On Windows it asks the desktop and
//! UI Automation instead, and no shell of Selkies' own runs there.
//!
//! Everything is in the pixels the Computer Use actions take: the window manager's logical
//! layout coordinates multiplied by the output's scale. A caller here holds what the session's
//! user holds, so every route is declared a controller's, and none is mounted unless
//! `--pelorus` is on. The API sits under `/api/` so the session cookie, scoped to `/api/`,
//! reaches it from the page; the gate refuses a write from another site's page on any server
//! ([`crate::http::auth`]), since a run or a tool call acts as the session user.
//!
//! An agent that brings its own model comes in by [`mcp`] instead, on a credential of its own. Who
//! is at work, and what a person does about it, is [`presence`]'s, and what such an agent asks the
//! person [`questions`]'.

#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

mod agent;
pub mod apps;
pub mod configs;
pub mod credentials;
#[cfg_attr(windows, path = "pelorus/launch_win.rs")]
mod launch;
mod mcp;
mod model;
mod pace;
pub mod presence;
mod questions;
#[cfg_attr(windows, path = "pelorus/session_win.rs")]
mod session;
mod surfaces;
mod tools;

use ::pelorus::{Element, Miss, Placement, Protocol, outline};
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use pixelflux::wm::{DesktopView, OutputInfo, Rect, Request, WindowKind, WindowView};
use serde_json::{Value as Json, json};

use crate::http::AppState;
use crate::http::access::{Access, Refusal, Routes};
use crate::http::auth::Grant;
use crate::http::routes::json_error;

/// The most controls read of one window.
const TREE_BUDGET: usize = 1500;

/// The most lines an outline holds.
const OUTLINE_LINES: usize = 400;

/// Where every API route is mounted, under the subfolder prefix.
pub const API_PREFIX: &str = "/api/pelorus";

/// Whether a route, the subfolder prefix taken off, is one of the API's.
pub fn is_api_route(route: &str) -> bool {
    route
        .strip_prefix(API_PREFIX)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// What every route takes: a controller's credential.
const CONTROLLER: Access =
    Access::Controller(Refusal::Json("Pelorus takes a controller's credential"));

/// The routes under [`API_PREFIX`], written from the root the `http` module nests under the
/// subfolder prefix.
pub fn routes() -> Routes {
    Routes::new()
        .get("/desktop", CONTROLLER, handle_desktop)
        .get("/window/{id}/outline", CONTROLLER, handle_outline)
        .get("/window/{id}/tree", CONTROLLER, handle_tree)
        .post("/window/{id}/{verb}", CONTROLLER, handle_window)
        .get("/tools", CONTROLLER, tools::handle_tools)
        .post("/tool", CONTROLLER, tools::handle_tool)
        .get("/models", CONTROLLER, configs::handle_list)
        .post("/models", CONTROLLER, configs::handle_create)
        .post("/models/names", CONTROLLER, configs::handle_names)
        .put("/models/{id}", CONTROLLER, configs::handle_update)
        .delete("/models/{id}", CONTROLLER, configs::handle_delete)
        .post("/run", CONTROLLER, agent::handle_run)
        .delete("/session/{id}", CONTROLLER, agent::handle_forget)
        .nest(API_PREFIX)
}

/// The routes for agents from outside under [`API_PREFIX`], served with `--pelorus-mcp`: the one
/// they come in by, on a credential of their own, and a controller's to make and revoke those.
pub fn agent_routes() -> Routes<AppState> {
    Routes::new()
        .any(mcp::ROUTE, Access::Agent, mcp::handle)
        .get("/agents", CONTROLLER, credentials::handle_list)
        .post("/agents", CONTROLLER, credentials::handle_create)
        .delete("/agents/{id}", CONTROLLER, credentials::handle_revoke)
        .nest(API_PREFIX)
}

/// The request a window verb of the API stands for.
fn window_verb(verb: &str) -> Option<Request> {
    match verb {
        "activate" => Some(Request::Activate),
        "close" => Some(Request::Close),
        "minimize" => Some(Request::Minimize),
        "restore" => Some(Request::Unminimize),
        "maximize" => Some(Request::Maximize),
        "unmaximize" => Some(Request::Unmaximize),
        _ => None,
    }
}

/// `POST /api/pelorus/window/{id}/{verb}`: ask the window manager to activate (focus and
/// raise), close, minimize, restore, maximize, or unmaximize a window, as its taskbar button
/// or frame would. A close is the client's to honor: one with unsaved work may ask first.
async fn handle_window(_grant: Grant, Path((id, verb)): Path<(u32, String)>) -> Response {
    let Some(request) = window_verb(&verb) else {
        return json_error(StatusCode::NOT_FOUND, "unknown window verb");
    };
    match tokio::task::spawn_blocking(move || session::window_request(id, request)).await {
        Ok(true) => axum::Json(json!({"status": "ok"})).into_response(),
        Ok(false) => json_error(StatusCode::NOT_FOUND, "no window manager knows that window"),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the request could not be sent",
        ),
    }
}

/// `GET /api/pelorus/desktop`: the outputs and every window, bottom of the stack first, and
/// the menu and desktop surfaces Selkies draws itself, top first.
async fn handle_desktop(_grant: Grant) -> Response {
    let read = tokio::task::spawn_blocking(|| {
        let view = session::desktop_view()?;
        let listed = surfaces::surfaces(&view, session::read_shell().as_ref());
        Some((view, listed))
    });
    match read.await {
        Ok(read) => {
            axum::Json(desktop_json(read.as_ref().map(|(v, l)| (v, l.as_slice())))).into_response()
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the desktop could not be read",
        ),
    }
}

/// Why a window's controls could not be read, as a caller is told.
#[derive(Debug, PartialEq, Eq)]
enum Unreadable {
    /// No window manager runs, so nothing says where a window is.
    NoWindowManager,
    /// The window manager knows no window of that id.
    NoWindow,
    /// The window's process is unknown, so no application can be matched to it.
    #[cfg(target_os = "linux")]
    NoProcess,
    /// The accessibility bus could not be reached.
    #[cfg(target_os = "linux")]
    NoBus(String),
    /// The application gave no tree.
    Miss(Miss),
}

impl Unreadable {
    /// The status and the sentence a caller gets: what is wrong and what to do about it.
    fn answer(&self) -> (StatusCode, String) {
        match self {
            Unreadable::NoWindowManager => (
                StatusCode::CONFLICT,
                format!(
                    "{}{}, so windows cannot be located; use screenshots.",
                    session::NO_VIEW,
                    session::NO_VIEW_HINT
                ),
            ),
            Unreadable::NoWindow => (StatusCode::NOT_FOUND, "No such window.".to_string()),
            #[cfg(target_os = "linux")]
            Unreadable::NoProcess => (
                StatusCode::CONFLICT,
                "The window's process is not known, so its controls cannot be read; use a screenshot \
                 of the window."
                    .to_string(),
            ),
            #[cfg(target_os = "linux")]
            Unreadable::NoBus(why) => (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("The accessibility bus is not reachable ({why}); use screenshots."),
            ),
            Unreadable::Miss(Miss::Bare) => (
                StatusCode::CONFLICT,
                "This is a Chromium-based application started without accessibility, so it describes \
                 nothing inside its window. Close it and start it again with \
                 --force-renderer-accessibility, or use a screenshot of the window."
                    .to_string(),
            ),
            Unreadable::Miss(Miss::Unmatched) => (
                StatusCode::CONFLICT,
                "This application describes its windows, but none of them could be matched to this \
                 one; use a screenshot of the window."
                    .to_string(),
            ),
            Unreadable::Miss(Miss::Hung) => (
                StatusCode::GATEWAY_TIMEOUT,
                "This application did not answer in time, so it is busy or hangs. Wait and look again, \
                 or use a screenshot of the window."
                    .to_string(),
            ),
            Unreadable::Miss(_) => (
                StatusCode::CONFLICT,
                "This application does not describe its window (it draws its own interface); use a \
                 screenshot of the window."
                    .to_string(),
            ),
        }
    }
}

/// A logical rectangle in pixels at `scale`, as the reader's rectangle.
fn px_rect(rect: Rect, scale: f64) -> ::pelorus::Rect {
    ::pelorus::Rect {
        x: px(rect.x, scale) as i32,
        y: px(rect.y, scale) as i32,
        w: px(rect.w, scale) as i32,
        h: px(rect.h, scale) as i32,
    }
}

/// Where the window manager put a window, in pixels, for the reader. An X11 client counts in
/// the server's pixels, a Wayland one in logical units the output's scale multiplies.
fn placement(window: &WindowView, scale: f64) -> Placement {
    let x11 = matches!(window.info.kind, Some(WindowKind::X11 { .. }));
    Placement {
        protocol: if x11 {
            Protocol::X11
        } else {
            Protocol::Wayland
        },
        rect: px_rect(window.rect, scale),
        origin: (
            px(window.origin.0, scale) as i32,
            px(window.origin.1, scale) as i32,
        ),
        scale: if x11 { 1.0 } else { scale },
    }
}

/// What a read of one window gives: its tree, its client area, and the frames of the windows
/// stacked over it, all in pixels.
struct WindowRead {
    title: String,
    tree: Element,
    clip: ::pelorus::Rect,
    above: Vec<::pelorus::Rect>,
}

/// Read the controls of window `id`: the window manager's view for where it is and what lies
/// over it, then the application's tree placed by that. Blocks; runs on a blocking thread.
fn read_window(id: u32) -> Result<WindowRead, Unreadable> {
    let view = session::desktop_view().ok_or(Unreadable::NoWindowManager)?;
    let shell = session::read_shell();
    let mut listed = surfaces::surfaces(&view, shell.as_ref());
    if surfaces::is_surface(id) {
        let index = listed
            .iter()
            .position(|s| s.id == id)
            .ok_or(Unreadable::NoWindow)?;
        let above = listed[..index].iter().map(|s| s.clip).collect();
        let surface = listed.swap_remove(index);
        return Ok(WindowRead {
            title: surface.title,
            tree: surface.tree,
            clip: surface.clip,
            above,
        });
    }
    let index = view
        .windows
        .iter()
        .position(|w| w.info.id == id)
        .ok_or(Unreadable::NoWindow)?;
    let window = &view.windows[index];
    let scale = scale_at(&view.outputs, window.rect.x, window.rect.y);
    let placement = placement(window, scale);
    let above = view.windows[index + 1..]
        .iter()
        .filter(|w| w.mapped && !w.states.minimized && !w.states.hidden)
        .map(|w| {
            px_rect(
                w.rect.grown(w.frame),
                scale_at(&view.outputs, w.rect.x, w.rect.y),
            )
        })
        .chain(listed.iter().map(|s| s.clip))
        .collect();
    if let Some(tree) = shell
        .as_ref()
        .and_then(|shell| surfaces::shell_window(&view, window, scale, shell))
    {
        return Ok(WindowRead {
            title: window.info.title.clone(),
            tree,
            clip: placement.rect,
            above,
        });
    }
    Ok(WindowRead {
        title: window.info.title.clone(),
        tree: session::window_tree(window, &placement)?,
        clip: placement.rect,
        above,
    })
}

/// The answer for a window that could not be read.
fn unreadable(why: &Unreadable) -> Response {
    let (status, message) = why.answer();
    json_error(status, &message)
}

/// `GET /api/pelorus/window/{id}/outline`: the window's controls as text, a line a control
/// with the point to click it at (the `pelorus` crate's `outline` module has the format).
async fn handle_outline(_grant: Grant, Path(id): Path<u32>) -> Response {
    match tokio::task::spawn_blocking(move || read_window(id)).await {
        Ok(Ok(read)) => {
            let covered = |x: i32, y: i32| read.above.iter().any(|frame| frame.contains(x, y));
            let body = outline::write(
                &read.tree,
                &outline::Options {
                    marks: outline::Marks::Points,
                    clip: read.clip,
                    covered: &covered,
                    lines: OUTLINE_LINES,
                },
            )
            .text;
            let text = format!("window {id} \"{}\"\n{body}", read.title);
            ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
        }
        Ok(Err(why)) => unreadable(&why),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the window could not be read",
        ),
    }
}

/// `GET /api/pelorus/window/{id}/tree`: the window's controls as the tree the outline is
/// written from, every control with its rectangle in pixels and nothing folded away.
async fn handle_tree(_grant: Grant, Path(id): Path<u32>) -> Response {
    match tokio::task::spawn_blocking(move || read_window(id)).await {
        Ok(Ok(read)) => axum::Json(json!({
            "id": id,
            "title": read.title,
            "rect": read.clip,
            "tree": read.tree,
        }))
        .into_response(),
        Ok(Err(why)) => unreadable(&why),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the window could not be read",
        ),
    }
}

/// The scale of the output a logical point lies on, the primary's where it lies on none.
fn scale_at(outputs: &[OutputInfo], x: i32, y: i32) -> f64 {
    outputs
        .iter()
        .find(|o| o.rect.contains(x, y))
        .or_else(|| outputs.iter().find(|o| o.primary))
        .or(outputs.first())
        .map_or(1.0, |o| o.scale)
}

/// A logical length in pixels at `scale`.
fn px(value: i32, scale: f64) -> i64 {
    (f64::from(value) * scale).round() as i64
}

/// A logical rectangle as `[x, y, width, height]` in pixels at `scale`.
fn rect_json(rect: Rect, scale: f64) -> Json {
    json!([
        px(rect.x, scale),
        px(rect.y, scale),
        px(rect.w, scale),
        px(rect.h, scale)
    ])
}

/// One window: who it is, where its client area and its frame are, where its own coordinates
/// count from, and its state.
fn window_json(window: &WindowView, focus: Option<u32>, outputs: &[OutputInfo]) -> Json {
    let info = &window.info;
    let scale = scale_at(outputs, window.rect.x, window.rect.y);
    json!({
        "id": info.id,
        "pid": info.pid,
        "title": info.title,
        "app_id": info.app_id,
        "protocol": match info.kind {
            Some(WindowKind::Xdg) => "wayland",
            Some(WindowKind::X11 { .. }) => "x11",
            None => "unknown",
        },
        "type": format!("{:?}", info.window_type).to_lowercase(),
        "parent": info.parent,
        "modal": info.modal,
        "output": info.output,
        "scale": scale,
        "rect": rect_json(window.rect, scale),
        "frame": rect_json(window.rect.grown(window.frame), scale),
        "origin": [px(window.origin.0, scale), px(window.origin.1, scale)],
        "focused": focus == Some(info.id),
        "mapped": window.mapped,
        "minimized": window.states.minimized,
        "maximized": window.states.maximized,
        "fullscreen": window.states.fullscreen,
        "shaded": window.shaded,
        "other_desktop": window.states.hidden,
        "desktop": window.desktop,
        "listed": window.listed,
    })
}

/// The desktop as JSON; `{"wm": false}` where no window manager answers.
fn desktop_json(read: Option<(&DesktopView, &[surfaces::Surface])>) -> Json {
    let Some((view, listed)) = read else {
        return json!({"wm": false});
    };
    let outputs: Vec<Json> = view
        .outputs
        .iter()
        .map(|o| {
            json!({
                "id": o.id,
                "primary": o.primary,
                "scale": o.scale,
                "rect": rect_json(o.rect, o.scale),
                "workarea": rect_json(o.workarea, o.scale),
            })
        })
        .collect();
    let windows: Vec<Json> = view
        .windows
        .iter()
        .map(|w| window_json(w, view.focus, &view.outputs))
        .collect();
    let listed: Vec<Json> = listed
        .iter()
        .map(|s| {
            let r = s.clip;
            json!({"id": s.id, "title": s.title, "rect": [r.x, r.y, r.w, r.h]})
        })
        .collect();
    json!({
        "wm": true,
        "outputs": outputs,
        "windows": windows,
        "surfaces": listed,
        "focus": view.focus,
        "desktops": {"count": view.desktop_count, "current": view.current_desktop},
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pixelflux::wm::{Extents, WindowInfo};

    fn output(scale: f64) -> OutputInfo {
        OutputInfo {
            id: 0,
            rect: Rect::new(0, 0, 960, 540),
            workarea: Rect::new(0, 0, 960, 500),
            scale,
            primary: true,
            agent: false,
        }
    }

    #[test]
    fn a_session_without_a_window_manager_says_so() {
        assert_eq!(desktop_json(None), json!({"wm": false}));
    }

    #[test]
    fn geometry_is_reported_in_pixels_at_the_outputs_scale() {
        let view = DesktopView {
            outputs: vec![output(2.0)],
            windows: vec![WindowView {
                info: WindowInfo {
                    id: 7,
                    pid: Some(42),
                    ..WindowInfo::default()
                },
                rect: Rect::new(100, 50, 300, 200),
                frame: Extents {
                    top: 30,
                    left: 4,
                    right: 4,
                    bottom: 4,
                },
                origin: (90, 40),
                ..WindowView::default()
            }],
            focus: Some(7),
            desktop_count: 1,
            current_desktop: 0,
            menus: Vec::new(),
            ..DesktopView::default()
        };
        let json = desktop_json(Some((&view, &[])));
        let window = &json["windows"][0];
        assert_eq!(window["rect"], json!([200, 100, 600, 400]));
        assert_eq!(window["frame"], json!([192, 40, 616, 468]));
        assert_eq!(window["origin"], json!([180, 80]));
        assert_eq!(window["focused"], json!(true));
        assert_eq!(json["outputs"][0]["rect"], json!([0, 0, 1920, 1080]));
    }

    /// The router's answer to a controller's `method path`, as status and JSON body.
    async fn as_controller(method: &str, path: &str) -> (u16, Json) {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        request
            .extensions_mut()
            .insert(crate::http::auth::principal_for_tests(
                crate::core::Role::Controller,
            ));
        let response = routes().into_router().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Json::Null))
    }

    fn tool_names(body: &Json) -> Vec<String> {
        body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["name"].as_str().map(str::to_string))
            .collect()
    }

    /// Locked, every model write is refused; with commands off, no `shell` is offered.
    #[tokio::test]
    async fn a_locked_session_refuses_model_writes_and_offers_no_shell_without_commands() {
        if crate::http::testing::rerun_alone(
            "pelorus::tests::a_locked_session_refuses_model_writes_and_offers_no_shell_without_commands",
        ) {
            return;
        }
        crate::settings::install(crate::http::testing::parse_settings(
            &["--pelorus=true|locked"],
            &[],
        ));
        assert!(configs::locked());
        for (method, path) in [
            ("POST", "/api/pelorus/models"),
            ("POST", "/api/pelorus/models/names"),
            ("PUT", "/api/pelorus/models/any"),
            ("DELETE", "/api/pelorus/models/any"),
        ] {
            assert_eq!(as_controller(method, path).await.0, 403, "{method} {path}");
        }
        let (status, body) = as_controller("GET", "/api/pelorus/tools").await;
        let names = tool_names(&body);
        assert!(
            status == 200 && !names.is_empty() && !names.iter().any(|n| n == "shell"),
            "{status} {names:?}"
        );
    }

    /// With commands on, `shell` is offered.
    #[tokio::test]
    async fn the_shell_tool_is_offered_where_commands_are_enabled() {
        if crate::http::testing::rerun_alone(
            "pelorus::tests::the_shell_tool_is_offered_where_commands_are_enabled",
        ) {
            return;
        }
        crate::settings::install(crate::http::testing::parse_settings(
            &["--pelorus=true", "--command-enabled=true"],
            &[],
        ));
        let (status, body) = as_controller("GET", "/api/pelorus/tools").await;
        let names = tool_names(&body);
        assert!(
            status == 200 && names.iter().any(|n| n == "shell"),
            "{status} {names:?}"
        );
    }
}
