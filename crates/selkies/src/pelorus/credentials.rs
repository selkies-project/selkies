/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The credentials agents from outside carry on [`super::mcp`]'s route, and on no other.
//!
//! A controller makes one for each agent while the server runs, with a name to know it by and
//! what it may do: look alone, or look and act, and whether it is given pictures of the screen. The token is shown in that answer and never
//! again, since only its SHA-256 is kept, in `pelorus-agents.json` beside the model
//! configurations. It is a random 256-bit value, so its hash needs no salt and no slow function.
//!
//! The gate asks [`grant`] on every request, so a credential is gone with the request after it is
//! revoked, and a call under way ends with it ([`revoked`]). It also goes with what it was made
//! under ([`maker`]): a controller whose session token is taken away leaves no agent behind, and
//! one made on a server without a login does not outlive the day that server is given one. A
//! changed login password leaves them in, as nothing of it is kept to tell by.

use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use aws_lc_rs::digest::{SHA256, digest};
use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, json};
use tokio::sync::watch;

use super::configs;
use crate::core::Role;
use crate::files::RequestAuth;
use crate::http::AppState;
use crate::http::auth::{Grant, ct_eq};
use crate::http::routes::json_error;

/// The name of the file the credentials are kept in.
pub const FILE: &str = "pelorus-agents.json";

/// The most credentials kept.
const KEPT_MOST: usize = 32;

/// The most characters a name keeps; a longer one is cut.
const NAME_MOST: usize = 80;

/// How long the file may be behind on when an agent was last at work, in seconds.
const LAST_KEPT_EVERY: i64 = 60 * 60;

/// How often it is looked at whether a credential still holds, while its agent's question waits.
const LOOKED_AT_EVERY: Duration = Duration::from_secs(5);

/// What a credential made on a server that asks nobody for one was made under.
const OPEN: &str = "open";

/// What a credential made under the Basic login was made under.
const LOGIN: &str = "login";

/// One agent's credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Credential {
    id: String,
    name: String,
    /// Whether the agent may act, or only look.
    acts: bool,
    /// Whether it may be given pictures of the screen.
    sees: bool,
    /// The SHA-256 of its token.
    hash: String,
    /// What it was made under ([`maker`]), and goes with.
    made_under: String,
    /// When it was made, in seconds since 1970.
    made: i64,
    /// When it was last used, in the same seconds; the file may be behind
    /// ([`LAST_KEPT_EVERY`]).
    last: Option<i64>,
}

impl Credential {
    fn listed(&self) -> Json {
        json!({"id": self.id, "name": self.name, "acts": self.acts, "sees": self.sees,
               "made": self.made, "last": self.last})
    }
}

/// The credentials, read from the file once; what changes them wakes the calls that wait.
static KEPT: LazyLock<Kept> = LazyLock::new(|| {
    // The tests keep theirs in memory, beside whatever the one who runs them has.
    Kept::new(if cfg!(test) {
        None
    } else {
        configs::read_list(FILE)
    })
});

fn write(list: &[Credential]) -> Result<(), String> {
    if cfg!(test) {
        return Ok(());
    }
    configs::write_list(FILE, list)
}

struct Kept {
    list: Mutex<Vec<Credential>>,
    changed: watch::Sender<()>,
}

impl Kept {
    fn new(list: Option<Vec<Credential>>) -> Kept {
        Kept {
            list: Mutex::new(list.unwrap_or_default()),
            changed: watch::Sender::new(()),
        }
    }

    fn with<T>(&self, with: impl FnOnce(&mut Vec<Credential>) -> T) -> T {
        with(&mut self.list.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The credential `token` is, where what it was made under still holds.
    fn find(&self, token: &str, holds: impl Fn(&str) -> bool) -> Option<Granted> {
        let given = hash(token);
        let mut found = None;
        self.with(|list| {
            for credential in list.iter() {
                if ct_eq(given.as_bytes(), credential.hash.as_bytes()) {
                    found = Some(credential.clone());
                }
            }
        });
        let found = found.filter(|credential| holds(&credential.made_under))?;
        Some(Granted {
            id: found.id,
            name: found.name,
            acts: found.acts,
            sees: found.sees,
        })
    }

    /// Note that the credential `id` was used at `now`, and `keep` the list where its file is due:
    /// before anything else changes it, or one revoked meanwhile would be written back.
    fn used(&self, id: &str, now: i64, keep: impl FnOnce(&[Credential])) {
        self.with(|list| {
            let Some(credential) = list.iter_mut().find(|c| c.id == id) else {
                return;
            };
            let before = credential.last.replace(now);
            if before.is_none_or(|before| before / LAST_KEPT_EVERY != now / LAST_KEPT_EVERY) {
                keep(list);
            }
        });
    }

    /// Resolves once the credential `id` is no more.
    async fn revoked(&self, id: &str) {
        let mut changed = self.changed.subscribe();
        while self.with(|list| list.iter().any(|c| c.id == id)) {
            if changed.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Proof that a request carried an agent's credential; only [`grant`] makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Granted {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) acts: bool,
    pub(super) sees: bool,
}

/// `text` as others are shown it: one line, without the characters that only steer how a line is
/// written, which could have it read as something else.
pub(super) fn written_line(text: &str) -> String {
    let steers = |c: char| {
        c.is_control()
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
    };
    let shown: String = text.chars().filter(|c| !steers(*c)).collect();
    shown.trim().to_string()
}

/// A name as others are shown it, of no more than [`NAME_MOST`] characters.
fn shown_name(name: &str) -> String {
    let shown: String = written_line(name).chars().take(NAME_MOST).collect();
    shown.trim_end().to_string()
}

fn hash(secret: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, secret.as_bytes()))
}

/// The grant of a request whose `Authorization` is `Bearer <token>` of a credential kept here.
pub fn grant(state: &AppState, headers: &HeaderMap) -> Option<Granted> {
    let given = std::str::from_utf8(headers.get(header::AUTHORIZATION)?.as_bytes())
        .ok()?
        .strip_prefix("Bearer ")?;
    KEPT.find(given, |made_under| holds(state, made_under))
}

/// Resolves once a grant's credential is revoked, or what it was made under is gone, which is looked
/// at now and then.
pub(super) async fn over(state: &AppState, granted: &Granted) {
    let made_under = KEPT.with(|list| {
        let credential = list.iter().find(|c| c.id == granted.id);
        credential.map(|c| c.made_under.clone())
    });
    let Some(made_under) = made_under else { return };
    let gone = async {
        while holds(state, &made_under) {
            tokio::time::sleep(LOOKED_AT_EVERY).await;
        }
    };
    tokio::select! {
        () = revoked(granted) => {}
        () = gone => {}
    }
}

/// Resolves once a grant's credential is revoked.
pub(super) async fn revoked(granted: &Granted) {
    KEPT.revoked(&granted.id).await;
}

/// Note that a grant's agent is at work.
pub(super) fn used(granted: &Granted) {
    let now = jiff::Timestamp::now().as_second();
    KEPT.used(&granted.id, now, |list| {
        if let Err(e) = write(list) {
            log::debug!(target: "pelorus", "when an agent was last at work is not kept: {e}");
        }
    });
}

/// The refusal of a request without a credential.
pub fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        axum::Json(json!({"status": "error", "message": "an agent's credential is required"})),
    )
        .into_response()
}

fn under_token(token: &str) -> String {
    format!("token:{}", hash(token))
}

fn under_master(token: &str) -> String {
    format!("master:{}", hash(token))
}

/// What a controller's request was let in by, as a credential made with it remembers.
fn maker(state: &AppState, grant: Grant, tokens: &[String]) -> Option<String> {
    let config = &state.config;
    if !config.secure_mode() {
        return Some(
            if config.enable_basic_auth {
                LOGIN
            } else {
                OPEN
            }
            .to_string(),
        );
    }
    if grant.is_operator() {
        return Some(under_master(&config.master_token));
    }
    let is_controller = |token: &&String| {
        let entry = state.tokens.lookup(token);
        entry.is_some_and(|entry| entry.role == Role::Controller)
    };
    tokens.iter().find(is_controller).map(|t| under_token(t))
}

/// Whether what a credential was made under is still what lets a controller in.
fn holds(state: &AppState, made_under: &str) -> bool {
    let config = &state.config;
    if !config.secure_mode() {
        return made_under
            == if config.enable_basic_auth {
                LOGIN
            } else {
                OPEN
            };
    }
    made_under == under_master(&config.master_token)
        || state.tokens.snapshot().iter().any(|(token, entry)| {
            entry.role == Role::Controller && made_under == under_token(token)
        })
}

/// Record what was done to a credential, never its token.
fn audit(event: &str, credential: &Credential) {
    let mut fields = Map::new();
    fields.insert("agent".into(), json!(credential.id));
    fields.insert("name".into(), json!(credential.name));
    fields.insert("acts".into(), json!(credential.acts));
    fields.insert("sees".into(), json!(credential.sees));
    crate::http::audit::emit(event, fields);
}

/// `GET /api/pelorus/agents`: the credentials there are, without their tokens.
pub async fn handle_list(_grant: Grant) -> Response {
    let agents: Vec<Json> = KEPT.with(|list| list.iter().map(Credential::listed).collect());
    axum::Json(json!({"agents": agents})).into_response()
}

/// `POST /api/pelorus/agents`: make a credential for the agent `name`, which looks alone unless
/// `acts` is true, and is given no picture unless `sees` is. The answer is the only one that carries its `token`.
pub async fn handle_create(
    grant: Grant,
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    body: Bytes,
) -> Response {
    let Ok(request) = crate::http::routes::json_body(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "the body must be JSON");
    };
    let name = shown_name(request.get("name").and_then(Json::as_str).unwrap_or(""));
    if name.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "`name` is required");
    }
    let Some(made_under) = maker(&state, grant, &auth.session_tokens) else {
        return json_error(StatusCode::FORBIDDEN, "a controller's token is required");
    };
    let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let credential = Credential {
        id: format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff),
        name: name.clone(),
        acts: request.get("acts") == Some(&Json::Bool(true)),
        sees: request.get("sees") == Some(&Json::Bool(true)),
        hash: hash(&token),
        made_under,
        made: jiff::Timestamp::now().as_second(),
        last: None,
    };
    let written = KEPT.with(|list| {
        if list.len() >= KEPT_MOST {
            // What was made under a credential that is gone holds no place.
            list.retain(|c| holds(&state, &c.made_under));
        }
        if list.len() >= KEPT_MOST {
            return None;
        }
        list.push(credential.clone());
        Some(write(list))
    });
    match written {
        None => {
            return json_error(
                StatusCode::CONFLICT,
                "No more agents can be let in; revoke one first.",
            );
        }
        Some(Err(e)) => {
            log::warn!(target: "pelorus", "the agent's credential holds until the server ends: {e}");
        }
        Some(Ok(())) => {}
    }
    log::info!(target: "pelorus", "a credential was made for the agent {name} ({})",
               if credential.acts { "looks and acts" } else { "looks" });
    audit("agent.create", &credential);
    let mut answer = credential.listed();
    answer["token"] = json!(token);
    axum::Json(answer).into_response()
}

/// `DELETE /api/pelorus/agents/{id}`: revoke a credential, and end the calls made with it.
pub async fn handle_revoke(_grant: Grant, Path(id): Path<String>) -> Response {
    let revoked = KEPT.with(|list| {
        let at = list.iter().position(|c| c.id == id)?;
        let credential = list.remove(at);
        Some((credential, write(list)))
    });
    let Some((credential, written)) = revoked else {
        return json_error(StatusCode::NOT_FOUND, "no such agent");
    };
    KEPT.changed.send_replace(());
    log::info!(target: "pelorus", "the credential of the agent {} was revoked", credential.name);
    audit("agent.revoke", &credential);
    if let Err(e) = written {
        log::error!(target: "pelorus", "a revoked credential is back once the server starts again: {e}");
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The agent is out, but its credential could not be taken from the server's file and \
             would hold again after a restart.",
        );
    }
    axum::Json(json!({"status": "ok"})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_short_line_that_reads_as_it_was_written() {
        assert_eq!(shown_name("  My helper  "), "My helper");
        assert_eq!(shown_name("a\r\nWARNING:x\u{1b}[2J"), "aWARNING:x[2J");
        assert_eq!(shown_name("a\u{202e}gpj.exe\u{2066}\u{200b}"), "agpj.exe");
        assert_eq!(shown_name("도우미 \u{1f916}"), "도우미 \u{1f916}");
        assert_eq!(shown_name(&"x".repeat(500)).chars().count(), NAME_MOST);
        assert_eq!(shown_name("\u{200b} \n"), "");
    }

    #[test]
    fn when_an_agent_was_last_at_work_is_written_once_an_hour() {
        let kept = Kept::new(Some(vec![Credential {
            id: "a".into(),
            name: "A".into(),
            acts: false,
            sees: false,
            hash: hash("t"),
            made_under: OPEN.into(),
            made: 0,
            last: None,
        }]));
        let written = |id: &str, now: i64| {
            let mut last = None;
            kept.used(id, now, |list| {
                last = Some(list[0].last);
                assert!(kept.list.try_lock().is_err(), "none is revoked meanwhile");
            });
            last
        };
        let hour = 7200;
        assert_eq!(written("a", hour), Some(Some(hour)), "its first time");
        assert_eq!(written("a", hour + 5), None);
        assert_eq!(written("a", hour + 3599), None);
        assert_eq!(written("a", hour + 3600), Some(Some(hour + 3600)));
        assert_eq!(written("gone", hour), None);
        assert_eq!(kept.find("t", |under| under == OPEN).unwrap().id, "a");
        assert_eq!(kept.find("t", |_| false), None, "its maker is gone");
        assert_eq!(kept.find("T", |_| true), None);
    }
}
