/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What each route takes, declared where it is registered.
//!
//! A route enters the application only through [`Routes`], each registration naming its
//! [`Access`], and [`super::build`] takes routes in no other form. The gate reads the
//! declarations ([`Table`]) for which credentials a request's path takes, and every route runs
//! behind [`admit`], which holds the [`Principal`] the gate resolved to the declared level, so a
//! request the gate passed without a credential, or one that reached a route past the gate, is
//! refused there rather than served.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Request, State};
use axum::handler::Handler;
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{self, MethodRouter};
use serde_json::json;
use tower::ServiceExt;

use super::auth::{Principal, bearer_challenge};
use super::computer_use;
use crate::pelorus::credentials;

/// What a route takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Nothing, in every mode: liveness.
    Open,
    /// The Basic login where one is on, and nothing else: the web client.
    Page,
    /// A WebSocket handshake, which checks its own token: an upgrade takes what the page does
    /// and skips the Basic login in secure mode, any other request (the reconnect probe) what a
    /// viewer's route does. The route admits every principal the gate passes.
    Socket,
    /// A viewer's or a controller's credential.
    Viewer,
    /// A controller's credential; a viewer is answered with the refusal.
    Controller(Refusal),
    /// The master token where one is set, and the login elsewhere.
    Master,
    /// The Computer Use token alone.
    ComputerUse,
    /// The credential of an agent from outside alone ([`credentials`]).
    Agent,
}

/// The 403 a controller's route answers a viewer with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Text(&'static str),
    /// `{"status": "error", "message": ...}`, the shape the dashboards read.
    Json(&'static str),
}

impl Refusal {
    fn response(self) -> Response {
        match self {
            Refusal::Text(text) => (StatusCode::FORBIDDEN, text).into_response(),
            Refusal::Json(message) => (
                StatusCode::FORBIDDEN,
                axum::Json(json!({"status": "error", "message": message})),
            )
                .into_response(),
        }
    }
}

impl Access {
    /// The answer to a request whose principal falls short of this access, or none.
    fn refusal(self, request: &Request) -> Option<Response> {
        match self {
            Access::Open | Access::Page | Access::Socket => None,
            Access::ComputerUse => request
                .extensions()
                .get::<computer_use::Granted>()
                .is_none()
                .then(computer_use::unauthorized),
            Access::Agent => request
                .extensions()
                .get::<credentials::Granted>()
                .is_none()
                .then(credentials::unauthorized),
            Access::Viewer | Access::Controller(_) | Access::Master => {
                match (self, Principal::of(request.extensions())) {
                    (_, Principal::Anonymous) => Some(bearer_challenge("Unauthorized")),
                    (Access::Controller(refusal), Principal::Viewer) => Some(refusal.response()),
                    _ => None,
                }
            }
        }
    }

    /// The access as the gate reads it: a viewer's route and a controller's take the same
    /// credentials.
    fn credentials(self) -> Access {
        match self {
            Access::Controller(_) => Access::Viewer,
            other => other,
        }
    }
}

/// One route as registered.
struct Entry<S> {
    path: String,
    method: Option<Method>,
    access: Access,
    endpoint: MethodRouter<S>,
    /// What answers a viewer in place of the declared refusal.
    refusal: Option<MethodRouter<S>>,
}

/// One route's declaration, as [`Routes::declarations`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declared {
    pub path: String,
    /// None for a route that takes every method.
    pub method: Option<Method>,
    pub access: Access,
}

/// Routes, each with the access it declares, over handlers of state `S`.
pub struct Routes<S = ()> {
    entries: Vec<Entry<S>>,
}

impl<S: Clone + Send + Sync + 'static> Default for Routes<S> {
    fn default() -> Self {
        Routes {
            entries: Vec::new(),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Routes<S> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get<H: Handler<T, S>, T: 'static>(self, path: &str, access: Access, handler: H) -> Self {
        self.add(path, Some(Method::GET), access, routing::get(handler))
    }

    pub fn post<H: Handler<T, S>, T: 'static>(
        self,
        path: &str,
        access: Access,
        handler: H,
    ) -> Self {
        self.add(path, Some(Method::POST), access, routing::post(handler))
    }

    pub fn put<H: Handler<T, S>, T: 'static>(self, path: &str, access: Access, handler: H) -> Self {
        self.add(path, Some(Method::PUT), access, routing::put(handler))
    }

    pub fn delete<H: Handler<T, S>, T: 'static>(
        self,
        path: &str,
        access: Access,
        handler: H,
    ) -> Self {
        self.add(path, Some(Method::DELETE), access, routing::delete(handler))
    }

    /// `path` for every method.
    pub fn any<H: Handler<T, S>, T: 'static>(self, path: &str, access: Access, handler: H) -> Self {
        self.add(path, None, access, routing::any(handler))
    }

    fn add(
        mut self,
        path: &str,
        method: Option<Method>,
        access: Access,
        endpoint: MethodRouter<S>,
    ) -> Self {
        self.entries.push(Entry {
            path: path.to_string(),
            method,
            access,
            endpoint,
            refusal: None,
        });
        self
    }

    /// The route registered last answers a viewer through `handler` in place of its declared
    /// refusal, for a refusal that records itself; the route's own handler never runs for one.
    pub fn refusing<H: Handler<T, S>, T: 'static>(mut self, handler: H) -> Self {
        let entry = self.entries.last_mut().expect("a route to refuse for");
        entry.refusal = Some(routing::any(handler));
        self
    }

    pub fn merge(mut self, other: Routes<S>) -> Self {
        self.entries.extend(other.entries);
        self
    }

    /// Every route under `prefix`.
    pub fn nest(mut self, prefix: &str) -> Self {
        for entry in &mut self.entries {
            entry.path.insert_str(0, prefix);
        }
        self
    }

    /// Every handler through `f`, for a layer they all take; the access check stays outside it.
    pub fn map(self, f: impl Fn(MethodRouter<S>) -> MethodRouter<S>) -> Self {
        Routes {
            entries: self
                .entries
                .into_iter()
                .map(|entry| Entry {
                    endpoint: f(entry.endpoint),
                    ..entry
                })
                .collect(),
        }
    }

    /// The routes with their handlers' state given.
    pub fn with_state<S2: Clone + Send + Sync + 'static>(self, state: S) -> Routes<S2> {
        Routes {
            entries: self
                .entries
                .into_iter()
                .map(|entry| Entry {
                    path: entry.path,
                    method: entry.method,
                    access: entry.access,
                    endpoint: entry.endpoint.with_state(state.clone()),
                    refusal: entry.refusal.map(|r| r.with_state(state.clone())),
                })
                .collect(),
        }
    }

    pub fn declarations(&self) -> Vec<Declared> {
        self.entries
            .iter()
            .map(|entry| Declared {
                path: entry.path.clone(),
                method: entry.method.clone(),
                access: entry.access,
            })
            .collect()
    }
}

impl Routes {
    /// The router, each route behind [`admit`] for its declared access.
    pub fn into_router(self) -> Router {
        self.entries
            .into_iter()
            .fold(Router::new(), |router, entry| {
                let check = middleware::from_fn_with_state(
                    Check {
                        access: entry.access,
                        refusal: entry.refusal,
                    },
                    admit,
                );
                // A route of every method is its router's fallback, which only `layer` reaches.
                let endpoint = match entry.method {
                    Some(_) => entry.endpoint.route_layer(check),
                    None => entry.endpoint.layer(check),
                };
                router.route(&entry.path, endpoint)
            })
    }
}

/// What [`admit`] holds a route's requests to.
#[derive(Clone)]
struct Check {
    access: Access,
    refusal: Option<MethodRouter>,
}

/// Hold a request to the access its route declares, before its handler reads any of it.
async fn admit(State(check): State<Check>, request: Request, next: Next) -> Response {
    let Some(refused) = check.access.refusal(&request) else {
        return next.run(request).await;
    };
    match check.refusal {
        Some(refusal) if matches!(Principal::of(request.extensions()), Principal::Viewer) => {
            refusal.oneshot(request).await.into_response()
        }
        _ => refused,
    }
}

/// The access the gate authenticates each path by, from the declarations.
pub struct Table(matchit::Router<Access>);

impl Table {
    /// The table of `routes`. A path declared twice with accesses that take different
    /// credentials panics, as a method routed twice does.
    pub fn of<S>(routes: &Routes<S>) -> Table {
        let mut paths: HashMap<&str, Access> = HashMap::new();
        for entry in &routes.entries {
            let access = entry.access.credentials();
            let held = *paths.entry(entry.path.as_str()).or_insert(access);
            assert!(
                held == access,
                "{} is declared both {held:?} and {access:?}",
                entry.path
            );
        }
        let mut table = matchit::Router::new();
        for (path, access) in paths {
            table
                .insert(path, access)
                .unwrap_or_else(|e| panic!("{path}: {e}"));
        }
        Table(table)
    }

    /// The access the gate reads for `route`, a path with the prefix taken off. A path no
    /// route takes is the web client's, or under `/api/` a viewer's route, so a caller with no
    /// credential learns nothing of which routes a deployment serves.
    pub fn access(&self, route: Option<&str>) -> Access {
        let Some(route) = route else {
            return Access::Page;
        };
        match self.0.at(route) {
            Ok(found) => *found.value,
            Err(_) if route.starts_with("/api/") => Access::Viewer,
            Err(_) => Access::Page,
        }
    }
}

#[cfg(test)]
mod tests {
    /// The table matches paths with the matchit axum routes them with: of two versions, one
    /// could take a path for another route than the other does, and the gate would hold a
    /// request to the access of a route other than the one that serves it.
    #[test]
    fn the_table_matches_paths_as_axum_routes_them() {
        let lock = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
        let Ok(lock) = std::fs::read_to_string(lock) else {
            return;
        };
        let versions = lock.matches("\nname = \"matchit\"\n").count();
        assert_eq!(
            versions, 1,
            "Cargo.lock holds {versions} versions of matchit; the access table's has to be axum's"
        );
    }
}
