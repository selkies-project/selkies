/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The tools of `pelorus::tools` carried out on the running session.
//!
//! [`call`] is the one way in, for a model's loop and for a caller of the API alike, so both
//! get the same session through the same rules. A tool that reads asks the window manager and
//! the accessibility bus; one that acts goes to the Computer Use backend in process
//! (`pixelflux::computer_use::act`), the same injection a Computer Use client gets, and
//! answers with what its action changed among the windows, read a moment after it so a window
//! the action opens is there to be seen. `look` at a window activates it first: a control it
//! lists is then one a click reaches, not one under another window; for a caller that may only
//! look it leaves the window where it is and gives points in place of references. Calls run one at
//! a time, since two callers moving one pointer would each be told of the other's changes, but for
//! `wait`, which would hold the others up; and they give way to a person ([`super::presence`]). A
//! read that its caller leaves holds its turn until it is over, so that none pile up.
//!
//! `look` numbers the controls it lists and this module keeps where each number points
//! ([`References`]); the pointer tools take the number. Numbers are never reused, so one from
//! an earlier look cannot land on a different control: looking at a window again retires the
//! numbers its last look gave, and a retired number is refused with a sentence saying to look
//! again, which is what a caller holding a stale list needs to hear.
//!
//! `batch` carries out several steps in the one turn of its call, each by the same rules, and ends at
//! the first that fails: a caller far from the session saves the round trips between them. A person
//! who takes over, or a pause, comes in between two steps as between two parts of one. It takes no
//! command, whose failure only its caller can judge, and begins no step after [`BATCH_TIME`].
//!
//! What an agent from outside asks the person is carried out by [`questions`].
//!
//! `apps` is the dashboard's apps panel for a model ([`super::apps`]).
//!
//! `shell` runs a command as the session's user in the session's environment, and exists only
//! where the server lets a controller run commands at all (`command_enabled`), the setting the
//! hardened images turn off: Pelorus is never a way around it. Its output is cut to a bound as it
//! is read, keeping the end, and it is ended with all it started at its timeout, at a stop, or as
//! its caller goes. What it leaves in the background as it ends by itself goes on.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use ::pelorus::summary::{self, WindowLine};
use ::pelorus::tools::{BATCHED, Capabilities, Definition, Effect, STEPS_MOST, definitions};
use ::pelorus::{Rect as PxRect, outline};
use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use pixelflux::wm::{DesktopView, Request, WindowType};
use serde_json::{Value as Json, json};
use tokio::io::{AsyncRead, AsyncReadExt as _};

use super::presence::{Agent, Turn};
use super::questions;
use super::session;
use super::surfaces::{self, Surface};
use super::{OUTLINE_LINES, px_rect, read_window, scale_at};
use crate::http::auth::Grant;
use crate::http::routes::json_error;
use crate::settings::settings;

/// How long after an action the windows are first read for what it changed, how often again
/// until two reads agree, and the longest that is waited for.
const SETTLE: Duration = Duration::from_millis(300);
const SETTLE_AGAIN: Duration = Duration::from_millis(200);
const SETTLE_LONGEST: Duration = Duration::from_millis(1500);

/// How long a launch waits for the application's window.
const LAUNCH_WAIT: Duration = Duration::from_secs(6);

/// The most characters of a command's output returned, its end kept.
const SHELL_OUTPUT: usize = 6000;

/// The bytes of it that are held, which are as many characters at least.
const SHELL_HELD: usize = SHELL_OUTPUT * 4;

/// How long the output of a command that ended is read on, where something it left in the
/// background holds it open.
const LEFT_OPEN: Duration = Duration::from_millis(500);

/// The default and the longest a command may run, in seconds.
const SHELL_TIMEOUT: u64 = 30;
const SHELL_TIMEOUT_MAX: u64 = 300;

/// The most characters typed at once, about a second's worth: between two parts a person can take
/// over, pause the rest, or stop it.
const TYPED_AT_ONCE: usize = 50;

/// How long after its first step a batch begins another, so that it is answered within the minute a
/// client commonly gives a call.
const BATCH_TIME: Duration = Duration::from_secs(30);

/// The longest a `wait` waits, in seconds, and one that is a step of a batch, which holds the turn.
const WAIT_MOST: f64 = 30.0;
const WAIT_MOST_STEP: f64 = 10.0;

/// What a tool answers: text for the model, a PNG where it asked for a picture, and whether
/// the call failed.
#[derive(Debug, Default)]
pub struct Output {
    pub text: String,
    pub image: Option<Vec<u8>>,
    pub failed: bool,
}

impl Output {
    pub(super) fn ok(text: impl Into<String>) -> Output {
        Output {
            text: text.into(),
            ..Output::default()
        }
    }

    pub(super) fn fail(text: impl Into<String>) -> Output {
        Output {
            text: text.into(),
            failed: true,
            ..Output::default()
        }
    }
}

/// Where the reference numbers `look` gave out point.
#[derive(Default)]
struct References {
    /// The next number to give out.
    next: u32,
    /// Each window's current numbers: the first, and the points in order.
    current: BTreeMap<u32, (u32, Vec<(i32, i32)>)>,
}

impl References {
    /// The first number of a new look at `window`, which retires the window's earlier ones.
    fn begin(&mut self, window: u32) -> u32 {
        self.current.remove(&window);
        self.next.max(1)
    }

    /// Keep the points a look at `window` numbered from `first`.
    fn keep(&mut self, window: u32, first: u32, points: Vec<(i32, i32)>) {
        self.next = first + points.len() as u32;
        self.current.insert(window, (first, points));
    }

    /// The point a number stands for, or the sentence a caller is told.
    fn point(&self, reference: u32) -> Result<(i64, i64), String> {
        for (first, points) in self.current.values() {
            if let Some((x, y)) = reference
                .checked_sub(*first)
                .and_then(|index| points.get(index as usize))
            {
                return Ok((i64::from(*x), i64::from(*y)));
            }
        }
        Err(if reference < self.next {
            format!(
                "Reference e{reference} is from an earlier look and its window has changed or been read \
                 again since. Look at the window again and use the references from that list."
            )
        } else {
            format!(
                "There is no reference e{reference}. Use one written in square brackets by `look`."
            )
        })
    }
}

static REFERENCES: Mutex<References> = Mutex::new(References {
    next: 1,
    current: BTreeMap::new(),
});

/// What this session offers a model that does or does not take images.
pub async fn capabilities(vision: bool) -> Capabilities {
    let windows = tokio::task::spawn_blocking(|| session::desktop_view().is_some())
        .await
        .unwrap_or(false);
    let apps = super::apps::available().await;
    Capabilities {
        shell: settings().command_enabled().on,
        vision,
        windows,
        apps,
        looking: false,
        outside: false,
    }
}

/// The windows a model is told of, top of the stack first: the window manager's open menu and
/// the shell's bars and popups ([`super::surfaces`]), then the mapped windows that are not the
/// desktop's own surfaces or passing decorations.
fn window_lines(view: &DesktopView, listed: &[Surface]) -> Vec<WindowLine> {
    let surfaces = listed.iter().map(|s| WindowLine {
        id: s.id,
        title: s.title.clone(),
        app: "selkies".to_string(),
        rect: s.clip,
        focused: false,
        minimized: false,
        maximized: false,
        fullscreen: false,
        elsewhere: false,
    });
    let windows = view
        .windows
        .iter()
        .rev()
        .filter(|w| w.mapped)
        .filter(|w| {
            !matches!(
                w.info.window_type,
                WindowType::Desktop
                    | WindowType::Dock
                    | WindowType::Tooltip
                    | WindowType::Dnd
                    | WindowType::Notification
            )
        })
        .map(|w| {
            let scale = scale_at(&view.outputs, w.rect.x, w.rect.y);
            let title = if w.info.title.is_empty() {
                format!("({})", format!("{:?}", w.info.window_type).to_lowercase())
            } else {
                w.info.title.clone()
            };
            WindowLine {
                id: w.info.id,
                title,
                app: w.info.app_id.clone(),
                rect: px_rect(w.rect.grown(w.frame), scale),
                focused: view.focus == Some(w.info.id),
                minimized: w.states.minimized,
                maximized: w.states.maximized,
                fullscreen: w.states.fullscreen,
                elsewhere: w.states.hidden,
            }
        });
    surfaces.chain(windows).collect()
}

/// The windows now, and the size of the screen they are on; `None` with no window manager.
pub(super) async fn desktop() -> Option<(Vec<WindowLine>, (i32, i32))> {
    let (view, listed) = tokio::task::spawn_blocking(|| {
        let view = session::desktop_view()?;
        let listed = surfaces::surfaces(&view, session::read_shell().as_ref());
        Some((view, listed))
    })
    .await
    .ok()??;
    let screen = view.outputs.iter().fold((0, 0), |size, o| {
        let rect: PxRect = px_rect(o.rect, o.scale);
        (size.0.max(rect.x + rect.w), size.1.max(rect.y + rect.h))
    });
    Some((window_lines(&view, &listed), screen))
}

/// The windows once they stop changing after an action: a dialog an action closes, or the
/// window it opens, takes the application a moment, so the list is read until two reads in a
/// row agree, within a bound, and for longer while it still reads as it did `before`, since
/// "nothing changed" and "nothing changed yet" look the same at first.
pub(super) async fn settled(before: &[WindowLine]) -> Option<Vec<WindowLine>> {
    tokio::time::sleep(SETTLE).await;
    let started = tokio::time::Instant::now();
    let mut last = desktop().await?.0;
    let mut agreed = 0;
    while started.elapsed() < SETTLE_LONGEST {
        tokio::time::sleep(SETTLE_AGAIN).await;
        let now = desktop().await?.0;
        agreed = if now == last { agreed + 1 } else { 0 };
        last = now;
        if agreed >= if last.as_slice() == before { 3 } else { 1 } {
            break;
        }
    }
    Some(last)
}

/// What to tell of the application `name`, started where the windows were `before`: the window it
/// opened, or that it has opened none yet.
pub(super) async fn started(name: &str, before: &[WindowLine]) -> Output {
    log::info!(target: "pelorus", "launched {name}");
    let deadline = tokio::time::Instant::now() + LAUNCH_WAIT;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = desktop()
            .await
            .map(|(windows, _)| windows)
            .unwrap_or_default();
        if after.iter().any(|w| !before.iter().any(|b| b.id == w.id)) {
            let after = settled(&after).await.unwrap_or(after);
            let screen = screen_counter().await;
            return Output::ok(format!(
                "Started {name}. [screen {screen}]\n{}",
                summary::changes(before, &after)
            ));
        }
    }
    let screen = screen_counter().await;
    Output::ok(format!(
        "Started {name}; it has opened no window yet. Wait a moment and look at the window list. [screen {screen}]"
    ))
}

/// One Computer Use action, its reply's error where it has one.
async fn computer(action: Json) -> Result<Json, String> {
    let body = action.to_string();
    let reply = tokio::task::spawn_blocking(move || pixelflux::computer_use::act(&body))
        .await
        .map_err(|e| e.to_string())?;
    let reply: Json = serde_json::from_str(&reply).map_err(|e| e.to_string())?;
    match reply.get("error").and_then(Json::as_str) {
        Some(error) => Err(error.to_string()),
        None => Ok(reply),
    }
}

/// Current primary-screen visual change counter from pixelflux.
pub(super) async fn screen_counter() -> u64 {
    tokio::task::spawn_blocking(|| pixelflux::computer_use::screen_change_counter(0))
        .await
        .unwrap_or(0)
}

/// Format the reply for a change-driven [`wait`] call, combining the pixel-damage outcome with
/// any window-list changes observed across the wait.
fn format_wait_reply(
    result: pixelflux::screen_change::WaitResult,
    before: Option<&[WindowLine]>,
    after: Option<&[WindowLine]>,
) -> String {
    let elapsed_s = result.elapsed.as_secs_f64();
    let window_diff = match (before, after) {
        (Some(b), Some(a)) => summary::changes(b, a),
        _ => String::new(),
    };
    let region_desc = result
        .region
        .map(|r| format!("region {},{} {}x{}", r.x, r.y, r.width, r.height));
    let mut lines = Vec::new();
    match result.outcome {
        pixelflux::screen_change::WaitOutcome::Changed => {
            if result.elapsed.is_zero() {
                lines.push(format!(
                    "Screen had already changed ({} update(s)). [screen {}]",
                    result.changes, result.counter
                ));
            } else {
                lines.push(format!(
                    "Screen changed after {elapsed_s:.2}s ({} update(s)). [screen {}]",
                    result.changes, result.counter
                ));
            }
            if !window_diff.is_empty() {
                lines.push(window_diff);
            } else if let Some(region) = region_desc {
                lines.push(format!("Changed {region}."));
            }
        }
        pixelflux::screen_change::WaitOutcome::ContinuousChange => {
            let area = region_desc.map(|r| format!(" in {r}")).unwrap_or_default();
            lines.push(format!(
                "Screen kept changing without settling (e.g. a spinner or video{area}, {} updates over {elapsed_s:.2}s). [screen {}]",
                result.changes, result.counter
            ));
            if !window_diff.is_empty() {
                lines.push(window_diff);
            }
        }
        pixelflux::screen_change::WaitOutcome::Unchanged => {
            lines.push(format!(
                "Screen did not change for {elapsed_s:.2}s. [screen {}]",
                result.counter
            ));
            if !window_diff.is_empty() {
                lines.push(window_diff);
            }
        }
    }
    lines.join("\n")
}

/// [`computer`] in the turn it holds until it is over, whatever becomes of the call.
async fn in_turn(turn: &Turn, action: Json) -> Result<Json, String> {
    let part = turn.part();
    let action = tokio::spawn(async move {
        let answer = computer(action).await;
        drop(part);
        answer
    });
    action.await.unwrap_or_else(|e| Err(e.to_string()))
}

/// What `read` finds, in the turn it holds until it is over, as [`in_turn`] does.
async fn read_in_turn<T: Send + 'static>(
    turn: &Turn,
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let part = turn.part();
    let reading = tokio::task::spawn_blocking(move || {
        let found = read();
        drop(part);
        found
    });
    reading.await.ok()
}

/// Carry out input actions in order, for as long as `turn` goes on, and answer with what they
/// changed among the windows. Each action lets go of what it presses and is carried out whole,
/// whatever becomes of the call.
async fn act(turn: &Turn, actions: Vec<Json>) -> Output {
    let before = desktop().await;
    for (done, action) in actions.into_iter().enumerate() {
        if done > 0
            && let Err(why) = turn.go_on().await
        {
            return Output::fail(why);
        }
        if let Err(e) = in_turn(turn, action).await {
            return Output::fail(format!("The action failed: {e}"));
        }
    }
    let Some((before, _)) = before else {
        let screen = screen_counter().await;
        return Output::ok(format!("Done. [screen {screen}]"));
    };
    let Some(after) = settled(&before).await else {
        let screen = screen_counter().await;
        return Output::ok(format!("Done. [screen {screen}]"));
    };
    let screen = screen_counter().await;
    let changed = summary::changes(&before, &after);
    if changed.is_empty() {
        Output::ok(format!(
            "Done. No window opened, closed, or changed title or focus. [screen {screen}]"
        ))
    } else {
        Output::ok(format!("Done. [screen {screen}]\n{changed}"))
    }
}

/// A `[x, y]` argument.
fn point(args: &Json, name: &str) -> Result<(i64, i64), String> {
    let pair = args.get(name).and_then(Json::as_array);
    match pair.map(|p| {
        (
            p.first().and_then(Json::as_i64),
            p.get(1).and_then(Json::as_i64),
        )
    }) {
        Some((Some(x), Some(y))) => Ok((x, y)),
        _ => Err(format!("`{name}` must be a screen point [x, y]")),
    }
}

/// Where a pointer tool acts: the control `reference` names, else the point `at` names.
fn target(args: &Json, reference: &str, at: &str) -> Result<(i64, i64), String> {
    match args.get(reference).filter(|v| !v.is_null()) {
        Some(number) => {
            let number = match number {
                Json::String(text) => text
                    .trim()
                    .trim_start_matches(['e', 'E', '['])
                    .trim_end_matches(']')
                    .parse()
                    .ok(),
                other => other.as_u64().and_then(|n| u32::try_from(n).ok()),
            }
            .ok_or_else(|| format!("`{reference}` must be a reference from `look`, like e41"))?;
            REFERENCES
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .point(number)
        }
        None if args.get(at).is_some_and(|v| !v.is_null()) => point(args, at),
        None => Err(format!(
            "Name the control with `{reference}`, its reference from `look`."
        )),
    }
}

/// A window number argument.
fn window_id(args: &Json) -> Result<u32, String> {
    args.get("window")
        .and_then(Json::as_u64)
        .and_then(|id| u32::try_from(id).ok())
        .ok_or_else(|| "`window` must be a window number from the window list".to_string())
}

async fn look(turn: &Turn, args: &Json, looking: bool) -> Output {
    let Some(id) = args.get("window").filter(|v| !v.is_null()) else {
        let screen = screen_counter().await;
        return match desktop().await {
            Some((windows, bounds)) => Output::ok(format!(
                "{}\n[screen {screen}]",
                summary::write(bounds, &windows)
            )),
            None => Output::fail(format!(
                "{}, so windows cannot be listed.",
                session::NO_VIEW
            )),
        };
    };
    let Some(id) = id.as_u64().and_then(|id| u32::try_from(id).ok()) else {
        return Output::fail("`window` must be a window number from the window list");
    };
    if looking {
        let there = desktop().await.map(|(windows, _)| windows);
        let window = there.and_then(|windows| windows.into_iter().find(|w| w.id == id));
        if window.is_some_and(|w| w.minimized || w.elsewhere) {
            return Output::fail(format!(
                "Window #{id} is minimized or on another desktop, and you may not bring it up. Ask the \
                 user to."
            ));
        }
    } else if !surfaces::is_surface(id) {
        let raised = tokio::task::spawn_blocking(move || {
            session::window_request(id, Request::Unminimize);
            session::window_request(id, Request::Activate)
        })
        .await
        .unwrap_or(false);
        if !raised {
            return Output::fail(format!(
                "There is no window #{id}. Look without arguments for the window list."
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    match read_in_turn(turn, move || read_window(id)).await {
        Some(Ok(read)) => {
            let outline_text = {
                let covered = |x: i32, y: i32| read.above.iter().any(|frame| frame.contains(x, y));
                let write = |marks| {
                    outline::write(
                        &read.tree,
                        &outline::Options {
                            marks,
                            clip: read.clip,
                            covered: &covered,
                            lines: OUTLINE_LINES,
                        },
                    )
                };
                if looking {
                    // The references are for those who act, whose last look stays good.
                    write(outline::Marks::Points).text
                } else {
                    let mut references = REFERENCES.lock().unwrap_or_else(|p| p.into_inner());
                    let first = references.begin(id);
                    let outline = write(outline::Marks::Refs { first });
                    references.keep(id, first, outline.points);
                    outline.text
                }
            };
            let screen = screen_counter().await;
            Output::ok(format!(
                "Window #{id} \"{}\" [screen {screen}]:\n{outline_text}",
                read.title
            ))
        }
        Some(Err(why)) => {
            let screen = screen_counter().await;
            Output::ok(format!("{} [screen {screen}]", why.answer().1))
        }
        None => Output::fail("The window could not be read."),
    }
}

async fn click(turn: &Turn, args: &Json) -> Output {
    let (x, y) = match target(args, "ref", "at") {
        Ok(at) => at,
        Err(e) => return Output::fail(e),
    };
    let button = args.get("button").and_then(Json::as_str).unwrap_or("left");
    let count = args.get("count").and_then(Json::as_u64).unwrap_or(1);
    let action = match (button, count) {
        ("left", 1) => "left_click",
        ("left", 2) => "double_click",
        ("left", 3) => "triple_click",
        ("right", 1) => "right_click",
        ("middle", 1) => "middle_click",
        _ => {
            return Output::fail(
                "`button` is left, right, or middle, and only the left button takes a `count`",
            );
        }
    };
    act(turn, vec![json!({"action": action, "coordinate": [x, y]})]).await
}

/// `text` in the parts it is typed in; an empty one is typed as it is.
fn typed_parts(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let cut = text.char_indices().nth(TYPED_AT_ONCE).map(|(at, _)| at);
        rest = cut.map(|at| &text[at..]);
        Some(&text[..cut.unwrap_or(text.len())])
    })
}

async fn type_text(turn: &Turn, args: &Json) -> Output {
    let Some(text) = args.get("text").and_then(Json::as_str) else {
        return Output::fail("`text` is required");
    };
    let flag = |name: &str| args.get(name).and_then(Json::as_bool).unwrap_or(false);
    let mut actions = Vec::new();
    if args.get("ref").is_some_and(|v| !v.is_null()) {
        match target(args, "ref", "at") {
            Ok((x, y)) => actions.push(json!({"action": "left_click", "coordinate": [x, y]})),
            Err(e) => return Output::fail(e),
        }
    }
    if flag("replace") {
        actions.push(json!({"action": "key", "text": "ctrl+a"}));
    }
    actions.extend(typed_parts(text).map(|part| json!({"action": "type", "text": part})));
    if flag("enter") {
        actions.push(json!({"action": "key", "text": "Return"}));
    }
    act(turn, actions).await
}

async fn key(turn: &Turn, args: &Json) -> Output {
    match args.get("keys").and_then(Json::as_str) {
        Some(keys) if !keys.trim().is_empty() => {
            act(turn, vec![json!({"action": "key", "text": keys})]).await
        }
        _ => Output::fail("`keys` is required"),
    }
}

async fn scroll(turn: &Turn, args: &Json) -> Output {
    let (x, y) = match target(args, "ref", "at") {
        Ok(at) => at,
        Err(e) => return Output::fail(e),
    };
    let Some(direction) = args
        .get("direction")
        .and_then(Json::as_str)
        .filter(|d| matches!(*d, "up" | "down" | "left" | "right"))
    else {
        return Output::fail("`direction` is up, down, left, or right");
    };
    let amount = args
        .get("amount")
        .and_then(Json::as_i64)
        .unwrap_or(3)
        .clamp(1, 50);
    act(
        turn,
        vec![json!({
            "action": "scroll",
            "coordinate": [x, y],
            "scroll_direction": direction,
            "scroll_amount": amount,
        })],
    )
    .await
}

async fn drag(turn: &Turn, args: &Json) -> Output {
    match (
        target(args, "from_ref", "from"),
        target(args, "to_ref", "to"),
    ) {
        (Ok(from), Ok(to)) => {
            act(
                turn,
                vec![json!({
                    "action": "left_click_drag",
                    "start_coordinate": [from.0, from.1],
                    "coordinate": [to.0, to.1],
                })],
            )
            .await
        }
        (Err(e), _) | (_, Err(e)) => Output::fail(e),
    }
}

async fn window(args: &Json) -> Output {
    let id = match window_id(args) {
        Ok(id) => id,
        Err(e) => return Output::fail(e),
    };
    let request = match args.get("action").and_then(Json::as_str) {
        Some("close") => Request::Close,
        Some("minimize") => Request::Minimize,
        Some("maximize") => Request::Maximize,
        Some("unmaximize") => Request::Unmaximize,
        Some("restore") => Request::Unminimize,
        _ => return Output::fail("`action` is close, minimize, maximize, unmaximize, or restore"),
    };
    let before = desktop().await;
    let known = tokio::task::spawn_blocking(move || session::window_request(id, request))
        .await
        .unwrap_or(false);
    if !known {
        return Output::fail(format!("There is no window #{id}."));
    }
    let Some((before, _)) = before else {
        let screen = screen_counter().await;
        return Output::ok(format!("Done. [screen {screen}]"));
    };
    let Some(after) = settled(&before).await else {
        let screen = screen_counter().await;
        return Output::ok(format!("Done. [screen {screen}]"));
    };
    let screen = screen_counter().await;
    let changed = summary::changes(&before, &after);
    if changed.is_empty() {
        Output::ok(format!(
            "The window manager took the request and no window changed yet. A window asked to close may be \
             asking a question first: look at the window list. [screen {screen}]"
        ))
    } else {
        Output::ok(format!("Done. [screen {screen}]\n{changed}"))
    }
}

/// What a command writes, of which no more than its end is held, however much it is.
#[derive(Default)]
struct Written {
    end: Vec<u8>,
    /// The characters before it that are let go of.
    before: u64,
}

impl Written {
    /// Reads `pipe` until nothing holds it open for writing any more.
    async fn read(&mut self, pipe: Option<impl AsyncRead + Unpin>) {
        let Some(mut pipe) = pipe else { return };
        while pipe
            .read_buf(&mut self.end)
            .await
            .is_ok_and(|read| read > 0)
        {
            if self.end.len() > SHELL_HELD * 2 {
                let inside = |byte: &u8| byte & 0xc0 == 0x80;
                let from = self.end.len() - SHELL_HELD;
                let from = from
                    + self.end[from..]
                        .iter()
                        .take(3)
                        .take_while(|b| inside(b))
                        .count();
                let gone = self.end.drain(..from);
                self.before += gone.filter(|byte| !inside(byte)).count() as u64;
            }
        }
    }

    /// The end of it, cut to the bound.
    fn tail(&self) -> String {
        let text = crate::input::command::printed(&self.end);
        let over = text.chars().count().saturating_sub(SHELL_OUTPUT);
        let before = self.before + over as u64;
        if before == 0 {
            return text.into_owned();
        }
        let kept: String = text.chars().skip(over).collect();
        format!("… ({before} earlier characters not shown)\n{kept}")
    }
}

async fn shell(args: &Json) -> Output {
    if !settings().command_enabled().on {
        return Output::fail("Running commands is turned off in this session.");
    }
    let Some(command) = args
        .get("command")
        .and_then(Json::as_str)
        .filter(|c| !c.trim().is_empty())
    else {
        return Output::fail("`command` is required");
    };
    let seconds = args
        .get("timeout")
        .and_then(Json::as_u64)
        .unwrap_or(SHELL_TIMEOUT)
        .clamp(1, SHELL_TIMEOUT_MAX);
    let mut child = session::shell(command);
    child
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // A command can hold a password, and a log is what its user sends with a report.
    log::info!(target: "pelorus", "running a command of {} characters", command.chars().count());
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(e) => return Output::fail(format!("The command could not be started: {e}")),
    };
    let ending = session::Ending::of(&child);
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let run = async {
        let (mut out, mut err) = (Written::default(), Written::default());
        let status = {
            let reading = async { tokio::join!(out.read(stdout), err.read(stderr)) };
            tokio::pin!(reading);
            let mut read = false;
            let status = loop {
                tokio::select! {
                    status = child.wait() => break status,
                    _ = &mut reading, if !read => read = true,
                }
            };
            ending.over();
            if !read {
                let _ = tokio::time::timeout(LEFT_OPEN, reading).await;
            }
            status
        };
        (out, err, status)
    };
    let before = desktop().await;
    let result = tokio::time::timeout(Duration::from_secs(seconds), run).await;
    let mut text = match result {
        Ok((out, err, status)) => {
            let code = status
                .ok()
                .and_then(|s| s.code())
                .map_or("ended by a signal".to_string(), |c| {
                    format!("exit code {c}")
                });
            let mut text = format!("{code}\n");
            for (name, written) in [("stdout", out), ("stderr", err)] {
                if !written.end.is_empty() {
                    text.push_str(&format!("{name}:\n{}\n", written.tail().trim_end()));
                }
            }
            text
        }
        Err(_) => format!(
            "The command was still running after {seconds} seconds and was ended. Run a long-lived program \
             in the background with `&`, its output sent to a file.\n"
        ),
    };
    if let (Some((before, _)), Some((after, _))) = (before, desktop().await) {
        text.push_str(&summary::changes(&before, &after));
    }
    Output::ok(text)
}

async fn screenshot(turn: &Turn, args: &Json) -> Output {
    if let Some(since) = args.get("since").and_then(Json::as_u64) {
        let current = screen_counter().await;
        if current == since {
            return Output::ok(format!(
                "Screen unchanged since {since}. [screen {current}]"
            ));
        }
    }
    let Some(id) = args.get("window").filter(|v| !v.is_null()) else {
        return match read_in_turn(turn, || {
            let counter = pixelflux::computer_use::screen_change_counter(0);
            let png = pixelflux::screenshot_png(0).map_err(|e| e.to_string())?;
            Ok::<_, String>((png, counter))
        })
        .await
        {
            Some(Ok((png, counter))) => Output {
                text: format!("The screen. [screen {counter}]"),
                image: Some(png),
                failed: false,
            },
            Some(Err(e)) => Output::fail(format!("No screenshot: {e}")),
            None => Output::fail("No screenshot."),
        };
    };
    let Some(id) = id.as_u64() else {
        return Output::fail("`window` must be a window number from the window list");
    };
    let Some((windows, _)) = desktop().await else {
        return Output::fail(format!(
            "{}; take a screenshot of the screen.",
            session::NO_VIEW
        ));
    };
    let Some(window) = windows.iter().find(|w| u64::from(w.id) == id) else {
        return Output::fail(format!("There is no window #{id}."));
    };
    let rect = window.rect;
    let region = json!([
        rect.x.max(0),
        rect.y.max(0),
        rect.x + rect.w,
        rect.y + rect.h
    ]);
    match in_turn(turn, json!({"action": "zoom", "region": region})).await {
        Ok(reply) => {
            let counter = reply
                .get("change_counter")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let png = reply
                .get("data")
                .and_then(Json::as_str)
                .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok());
            match png {
                Some(png) => Output {
                    text: format!(
                        "Window #{id} as it shows on the screen. Its top-left corner is at screen point \
                         {},{} and it is {}x{}; a point in the picture may be scaled, so place it by its \
                         fraction of the window. [screen {counter}]",
                        rect.x, rect.y, rect.w, rect.h
                    ),
                    image: Some(png),
                    failed: false,
                },
                None => Output::fail("The screenshot came back empty."),
            }
        }
        Err(e) => Output::fail(format!("No screenshot: {e}")),
    }
}

async fn wait_for_change(args: &Json, longest: f64) -> Output {
    let seconds = args
        .get("seconds")
        .and_then(Json::as_f64)
        .filter(|s| s.is_finite())
        .unwrap_or(1.0)
        .clamp(0.0, longest);
    let since = args.get("since").and_then(Json::as_u64);
    let before = desktop().await.map(|(w, _)| w);
    let timeout = Duration::from_secs_f64(seconds);
    let quiet = Duration::from_millis(pixelflux::screen_change::DEFAULT_QUIET_MS);
    // Gone with this call, whose caller may leave it, or a person stop it.
    let call = std::sync::Arc::new(());
    let there = std::sync::Arc::downgrade(&call);
    let result = tokio::task::spawn_blocking(move || {
        let wanted = || there.strong_count() > 0;
        pixelflux::computer_use::wait_for_screen_change_while(0, since, timeout, quiet, &wanted)
    })
    .await
    .unwrap_or(pixelflux::screen_change::WaitResult {
        outcome: pixelflux::screen_change::WaitOutcome::Unchanged,
        counter: since.unwrap_or(0),
        changes: 0,
        elapsed: timeout,
        region: None,
    });
    drop(call);
    let after = desktop().await.map(|(w, _)| w);
    Output::ok(format_wait_reply(
        result,
        before.as_deref(),
        after.as_deref(),
    ))
}

/// The widest a picture of the screen made for a person watching is sent.
const WATCH_WIDTH: u32 = 1280;

/// The screen as a JPEG for a person watching a run, scaled down to [`WATCH_WIDTH`]: a picture
/// a step, so small enough that a long run does not weigh on the page that shows it. `None`
/// where the screen cannot be captured.
pub async fn watch_screen() -> Option<Vec<u8>> {
    tokio::task::spawn_blocking(|| {
        let png = pixelflux::screenshot_png(0).ok()?;
        let picture = image::load_from_memory_with_format(&png, image::ImageFormat::Png).ok()?;
        let picture = if picture.width() > WATCH_WIDTH {
            let height = (u64::from(picture.height()) * u64::from(WATCH_WIDTH)
                / u64::from(picture.width())) as u32;
            picture.resize_exact(
                WATCH_WIDTH,
                height.max(1),
                image::imageops::FilterType::Triangle,
            )
        } else {
            picture
        };
        let mut jpeg = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 72);
        picture.to_rgb8().write_with_encoder(encoder).ok()?;
        Some(jpeg)
    })
    .await
    .ok()
    .flatten()
}

/// Whether a tool changes what is on the screen, so a watcher is shown the screen after it.
pub fn acts(name: &str) -> bool {
    matches!(
        name,
        "click" | "type" | "key" | "scroll" | "drag" | "window" | "launch" | "shell"
    )
}

/// Whether a call does something a person at the desktop would be disturbed by, which a tool that
/// acts does not with every argument.
fn disturbs(effect: Effect, name: &str, args: &Json) -> bool {
    let only_reads = match name {
        "look" => args.get("window").is_none_or(Json::is_null),
        "apps" => super::apps::only_reads(args),
        _ => false,
    };
    effect != Effect::Reads && !only_reads
}

/// One step of a batch: the tool and its arguments.
struct Step<'a> {
    tool: &'a Definition,
    args: Json,
}

/// The steps a batch names, or why it cannot be carried out, which is found before any is.
fn steps<'a>(args: &Json, offered: &'a [Definition]) -> Result<Vec<Step<'a>>, String> {
    let given = args.get("steps").and_then(Json::as_array);
    let given = given.filter(|steps| (1..=STEPS_MOST).contains(&steps.len()));
    let given = given.ok_or_else(|| format!("`steps` is a list of 1 to {STEPS_MOST} steps."))?;
    let step = |(at, step): (usize, &Json)| {
        let name = step.get("tool").and_then(Json::as_str).unwrap_or("");
        let tool = offered
            .iter()
            .find(|tool| tool.name == name && BATCHED.contains(&name))
            .ok_or_else(|| {
                let number = at + 1;
                format!("Nothing was done: the tool of step {number} is none a batch takes.")
            })?;
        let args = step.get("arguments").cloned().unwrap_or_else(|| json!({}));
        Ok(Step { tool, args })
    };
    given.iter().enumerate().map(step).collect()
}

/// The names of the tools a batch calls, for a record of the call.
pub(super) fn step_names(args: &Json) -> Vec<&'static str> {
    let steps = args.get("steps").and_then(Json::as_array);
    let names = steps.into_iter().flatten().filter_map(|step| {
        let name = step.get("tool")?.as_str()?;
        BATCHED.iter().copied().find(|known| *known == name)
    });
    names.take(STEPS_MOST).collect()
}

/// Carries out `steps` in the one `turn`, until one fails or may not begin.
async fn batch(turn: &Turn, steps: &[Step<'_>], acts: bool, capabilities: Capabilities) -> Output {
    let began = tokio::time::Instant::now();
    let count = steps.len();
    let mut all = Output::default();
    for (at, step) in steps.iter().enumerate() {
        let (number, name) = (at + 1, step.tool.name);
        if at > 0 {
            // A person takes over only from who acts.
            let goes_on = if acts {
                turn.go_on().await
            } else {
                turn.held().await
            };
            let late = began.elapsed() > BATCH_TIME;
            let why = goes_on
                .err()
                .or(late.then_some("the batch has taken too long."));
            if let Some(why) = why {
                let text = format!("{}Stopped before step {number} of {count}: {why}", all.text);
                return Output::fail(text);
            }
        }
        let done = carry_out(turn, name, &step.args, capabilities, WAIT_MOST_STEP).await;
        all.text
            .push_str(&format!("Step {number}, {name}: {}\n", done.text));
        all.image = done.image.or(all.image);
        if done.failed {
            all.failed = true;
            all.text
                .push_str(&format!("Step {number} of {count} failed"));
            all.text.push_str(if number < count {
                ", so those after it were not done."
            } else {
                "."
            });
            return all;
        }
    }
    all
}

/// Carries out the tool `name` in `turn`, for no longer than `longest` seconds where it waits.
async fn carry_out(
    turn: &Turn,
    name: &str,
    args: &Json,
    capabilities: Capabilities,
    longest: f64,
) -> Output {
    match name {
        "look" => look(turn, args, capabilities.looking).await,
        "click" => click(turn, args).await,
        "type" => type_text(turn, args).await,
        "key" => key(turn, args).await,
        "scroll" => scroll(turn, args).await,
        "drag" => drag(turn, args).await,
        "window" => window(args).await,
        "launch" => super::launch::launch(args).await,
        "apps" => super::apps::call(args, capabilities.windows).await,
        "shell" => shell(args).await,
        "screenshot" => screenshot(turn, args).await,
        "wait" => wait_for_change(args, longest).await,
        _ => Output::fail(format!("There is no tool named `{name}` in this session.")),
    }
}

/// Carry out one tool call for `agent`, in its turn. An unknown tool, or one this session does not
/// offer, fails with a sentence the model can act on, as does a call that a person stops or does
/// not let through.
pub async fn call(name: &str, args: &Json, capabilities: Capabilities, agent: &Agent) -> Output {
    let offered = definitions(capabilities);
    let Some(tool) = offered.iter().find(|tool| tool.name == name) else {
        return Output::fail(format!("There is no tool named `{name}` in this session."));
    };
    let steps = match name {
        "batch" => match steps(args, &offered) {
            Ok(steps) => steps,
            Err(why) => return Output::fail(why),
        },
        _ => Vec::new(),
    };
    let acts = if name == "batch" {
        let acts = |step: &Step| disturbs(step.tool.effect, step.tool.name, &step.args);
        steps.iter().any(acts)
    } else {
        disturbs(tool.effect, name, args)
    };
    let begun = if name == "wait" || questions::is_one(name) {
        agent.begin_beside().await
    } else {
        agent.begin(acts).await
    };
    let turn = match begun {
        Ok(turn) => turn,
        Err(why) => return Output::fail(why),
    };
    let done = async {
        if name == "batch" {
            batch(&turn, &steps, acts, capabilities).await
        } else if questions::is_one(name) {
            questions::call(name, args, agent).await
        } else {
            carry_out(&turn, name, args, capabilities, WAIT_MOST).await
        }
    };
    let output = tokio::select! {
        output = done => output,
        why = turn.stopped() => return Output::fail(why),
    };
    match turn.held().await {
        Ok(()) => output,
        Err(why) => Output::fail(why),
    }
}

/// `GET /api/pelorus/tools`: the tools this session offers and their argument schemas, for a
/// caller that brings its own model. `screenshot` is listed, since the caller decides whether
/// its model sees.
pub async fn handle_tools(_grant: Grant) -> Response {
    let tools: Vec<Json> = definitions(capabilities(true).await)
        .into_iter()
        .map(|tool| json!({"name": tool.name, "description": tool.description, "parameters": tool.parameters}))
        .collect();
    axum::Json(json!({"tools": tools})).into_response()
}

/// `POST /api/pelorus/tool`: one tool call, `{"name": ..., "arguments": {...}}`, answered with
/// `{"text", "failed"}` and the picture as base64 PNG in `image` where the tool made one.
pub async fn handle_tool(_grant: Grant, body: Bytes) -> Response {
    let Ok(request) = crate::http::routes::json_body(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "the body must be JSON");
    };
    let Some(name) = request.get("name").and_then(Json::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "`name` is required");
    };
    let args = request
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let output = call(
        name,
        &args,
        capabilities(true).await,
        &Agent::outside("api", "API"),
    )
    .await;
    let image = output
        .image
        .map(|png| base64::engine::general_purpose::STANDARD.encode(png));
    axum::Json(json!({"text": output.text, "failed": output.failed, "image": image}))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What an agent types, runs, or presses stays out of the log at every level up to debug,
    /// whatever becomes of the call.
    #[tokio::test]
    async fn no_text_of_a_call_reaches_the_log() {
        use crate::http::testing::{Capture, parse_settings, rerun_alone};
        if rerun_alone("pelorus::tools::tests::no_text_of_a_call_reaches_the_log") {
            return;
        }
        crate::settings::install(parse_settings(&["--command-enabled=true"], &[]));
        let log = Capture::install();
        let secret = "hunter2-correct-horse";
        let all = Capabilities {
            shell: true,
            vision: true,
            windows: true,
            apps: false,
            looking: false,
            outside: true,
        };
        let agent = Agent::outside("log", "Logged");
        let ran = call(
            "shell",
            &json!({"command": format!("echo {secret}")}),
            all,
            &agent,
        )
        .await;
        assert!(ran.text.contains(secret), "{}", ran.text);
        for (name, args) in [
            ("shell", json!({"command": format!("exit 3 # {secret}")})),
            ("type", json!({"text": secret, "enter": true})),
            ("type", json!({"text": secret, "ref": secret})),
            ("key", json!({"keys": secret})),
            ("click", json!({"ref": secret})),
            ("click", json!({"at": [1, 1], "button": secret})),
            ("launch", json!({"app": secret})),
            ("batch", json!({"steps": [{"tool": secret}]})),
            (
                "batch",
                json!({"steps": [{"tool": "key", "arguments": {"keys": secret}}]}),
            ),
            ("confirm", json!({"question": "x".repeat(300) + secret})),
            (secret, json!({})),
        ] {
            call(name, &args, all, &agent).await;
        }
        let asked = json!({"question": format!("Send {secret}?")});
        let answer = async {
            while agent.question().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            crate::pelorus::presence::answer(&agent.question().unwrap().id, true);
        };
        let (asked, ()) = tokio::join!(call("confirm", &asked, all, &agent), answer);
        assert!(asked.text.contains("said yes"), "{}", asked.text);
        let lines = log.all();
        assert!(lines.iter().any(|line| line.contains("answered yes")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("running a command of 26")),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|line| line.contains(secret)), "{lines:?}");
    }

    /// The two scenes of a batch that a person or a mistake ends, on the one desk there is.
    #[tokio::test]
    async fn a_batch_ends_at_the_first_step_that_fails_and_where_a_person_takes_over() {
        if crate::http::testing::rerun_alone(
            "pelorus::tools::tests::a_batch_ends_at_the_first_step_that_fails_and_where_a_person_takes_over",
        ) {
            return;
        }
        let offered = Capabilities {
            shell: true,
            outside: true,
            ..Capabilities::default()
        };
        let agent = Agent::outside("batch", "Batch");
        let run =
            async |steps: Json| call("batch", &json!({"steps": steps}), offered, &agent).await;
        let wait = |seconds: f64| json!({"tool": "wait", "arguments": {"seconds": seconds}});
        let lost = json!({"tool": "click", "arguments": {"ref": "e99999999"}});

        let done = run(json!([wait(0.0), wait(0.0)])).await;
        assert!(
            !done.failed && done.text.contains("Step 2, wait: "),
            "{done:?}"
        );
        let failed = run(json!([wait(0.0), lost, wait(0.0)])).await;
        assert!(failed.failed && failed.text.contains("Step 1, wait: "));
        assert!(failed.text.contains("Step 2 of 3 failed, so"), "{failed:?}");
        assert!(!failed.text.contains("Step 3, "));

        for refused in [
            json!([]),
            json!(vec![wait(0.0); STEPS_MOST + 1]),
            json!([wait(0.0), {"tool": "shell", "arguments": {"command": "true"}}]),
            json!([{"tool": "batch", "arguments": {"steps": []}}]),
            json!([{"tool": "look"}]),
        ] {
            let refused = run(refused).await;
            assert!(
                refused.failed && !refused.text.contains("Step 1, "),
                "{refused:?}"
            );
        }

        let takes_over = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            crate::pelorus::presence::person_acted();
        };
        let acting = run(json!([wait(1.0), lost]));
        let (ended, ()) = tokio::join!(acting, takes_over);
        assert!(
            ended.text.contains("Stopped before step 2 of 2"),
            "{ended:?}"
        );
        assert!(ended.failed && ended.text.contains("Step 1, wait: "));
    }

    #[test]
    fn a_batch_is_recorded_by_the_names_of_its_tools_alone() {
        let args = json!({"steps": [{"tool": "click"}, {"tool": "hunter2"}, {"no": 1}, {"tool": "key", "arguments": {"keys": "x"}}]});
        assert_eq!(step_names(&args), ["click", "key"]);
        assert!(step_names(&json!({"steps": 3})).is_empty());
    }

    #[tokio::test]
    async fn an_output_without_end_is_held_to_its_end() {
        let count = 50_000_001_u64;
        let endless = tokio::io::repeat(b'a').take(count - 3);
        let mut written = Written::default();
        written.read(Some(endless.chain(&b"END"[..]))).await;
        assert!(
            written.end.capacity() < SHELL_HELD * 8,
            "{}",
            written.end.capacity()
        );
        let tail = written.tail();
        let before = count - SHELL_OUTPUT as u64;
        assert!(
            tail.starts_with(&format!("… ({before} earlier")),
            "{tail:.60}"
        );
        assert!(tail.ends_with("aEND"));

        let mut written = Written::default();
        let letters = "가나다라".repeat(20_000);
        written.read(Some(letters.as_bytes())).await;
        let before = 80_000 - SHELL_OUTPUT;
        assert!(written.tail().starts_with(&format!("… ({before} earlier")));
        assert!(!written.tail().contains('\u{fffd}'), "no letter is cut");
    }

    /// Has the settings of a session whose agents may run commands, in a process of its own.
    #[cfg(target_os = "linux")]
    fn commands() -> Capabilities {
        use crate::http::testing::parse_settings;
        crate::settings::install(parse_settings(&["--command-enabled=true"], &[]));
        Capabilities {
            shell: true,
            ..Capabilities::default()
        }
    }

    /// Whether a process whose command line has `words` runs.
    #[cfg(target_os = "linux")]
    fn runs(words: &str) -> bool {
        let processes = std::fs::read_dir("/proc").expect("the processes").flatten();
        processes.into_iter().any(|process| {
            let line = std::fs::read(process.path().join("cmdline")).unwrap_or_default();
            String::from_utf8_lossy(&line).replace('\0', " ").trim() == words
        })
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_command_ends_with_all_it_started_and_leaves_what_it_put_in_the_background() {
        if crate::http::testing::rerun_alone(
            "pelorus::tools::tests::a_command_ends_with_all_it_started_and_leaves_what_it_put_in_the_background",
        ) {
            return;
        }
        let (offered, agent) = (commands(), Agent::outside("shell", "Shell"));
        let whole = Duration::from_secs(20);
        // Its caller goes, or a person stops it.
        let args = json!({"command": "sleep 4711.1 & sleep 4711.2; true"});
        let left = call("shell", &args, offered, &agent);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), left)
                .await
                .is_err()
        );
        let gone = async {
            while runs("sleep 4711.1") || runs("sleep 4711.2") {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        assert!(
            tokio::time::timeout(whole, gone).await.is_ok(),
            "it runs on"
        );

        let args = json!({"command": "sleep 4711.3 & echo started", "timeout": 60});
        let answered = call("shell", &args, offered, &agent);
        let answered = tokio::time::timeout(whole, answered)
            .await
            .expect("an answer at once");
        assert!(
            answered.text.starts_with("exit code 0\nstdout:\nstarted"),
            "{}",
            answered.text
        );
        assert!(
            runs("sleep 4711.3"),
            "what it left in the background goes on"
        );
        let _ = call(
            "shell",
            &json!({"command": "pkill -f 'sleep 4711.3'"}),
            offered,
            &agent,
        )
        .await;
    }

    #[test]
    fn a_long_output_keeps_its_end() {
        let cut = |text: String| {
            let end = text.into_bytes();
            Written { end, before: 0 }.tail()
        };
        let long = cut("a".repeat(SHELL_OUTPUT) + "END");
        assert!(long.ends_with("END"));
        assert!(long.starts_with("… (3 earlier characters not shown)"));
        assert_eq!(cut("short".into()), "short");
    }

    #[test]
    fn a_long_text_is_typed_in_parts_and_none_of_it_is_lost() {
        let text = "한글 text ".repeat(100);
        let parts: Vec<&str> = typed_parts(&text).collect();
        assert_eq!(parts.concat(), text);
        assert!(parts.iter().all(|p| p.chars().count() <= TYPED_AT_ONCE));
        assert_eq!(typed_parts("short").collect::<Vec<_>>(), ["short"]);
        assert_eq!(typed_parts("").collect::<Vec<_>>(), [""]);
        let whole = "x".repeat(TYPED_AT_ONCE);
        assert_eq!(typed_parts(&whole).count(), 1);
    }

    #[test]
    fn only_a_call_that_does_something_waits_for_a_person() {
        let none = json!({});
        assert!(!disturbs(Effect::Moves, "look", &none));
        assert!(disturbs(Effect::Moves, "look", &json!({"window": 3})));
        assert!(!disturbs(Effect::Reads, "look", &json!({"window": 3})));
        assert!(!disturbs(Effect::Reads, "wait", &none));
        assert!(disturbs(Effect::Changes, "click", &none));
        assert!(!disturbs(
            Effect::Changes,
            "apps",
            &json!({"action": "status"})
        ));
        assert!(disturbs(
            Effect::Changes,
            "apps",
            &json!({"action": "remove"})
        ));
    }

    #[test]
    fn a_reference_points_where_its_look_put_it_until_the_window_is_read_again() {
        let mut references = References::default();
        let first = references.begin(7);
        assert_eq!(first, 1);
        references.keep(7, first, vec![(10, 20), (30, 40)]);
        let other = references.begin(9);
        assert_eq!(other, 3);
        references.keep(9, other, vec![(50, 60)]);
        assert_eq!(references.point(2), Ok((30, 40)));
        assert_eq!(references.point(3), Ok((50, 60)));
        let again = references.begin(7);
        references.keep(7, again, vec![(11, 21)]);
        assert_eq!(references.point(4), Ok((11, 21)));
        assert!(references.point(2).unwrap_err().contains("earlier look"));
        assert!(references.point(99).unwrap_err().contains("no reference"));
    }

    #[test]
    fn a_reference_is_read_as_look_writes_it() {
        let mut references = REFERENCES.lock().unwrap_or_else(|p| p.into_inner());
        let first = references.begin(4242);
        references.keep(4242, first, vec![(7, 9)]);
        drop(references);
        for written in [
            json!(format!("e{first}")),
            json!(format!("[e{first}]")),
            json!(first),
        ] {
            assert_eq!(target(&json!({"ref": written}), "ref", "at"), Ok((7, 9)));
        }
        assert!(target(&json!({"ref": "seven"}), "ref", "at").is_err());
        assert_eq!(target(&json!({"at": [3, 4]}), "ref", "at"), Ok((3, 4)));
        assert!(target(&json!({}), "ref", "at").is_err());
    }

    #[test]
    fn a_point_argument_is_two_integers() {
        assert_eq!(point(&json!({"at": [3, 4]}), "at"), Ok((3, 4)));
        assert!(point(&json!({"at": [3]}), "at").is_err());
        assert!(point(&json!({}), "at").is_err());
    }

    #[test]
    fn wait_reply_names_opened_window_already_changed_still_screen_and_spinner() {
        use pelorus::element::Rect;
        use pixelflux::screen_change::{ChangeRect, WaitOutcome, WaitResult};

        let existing = WindowLine {
            id: 1,
            title: "Editor".into(),
            app: "editor".into(),
            rect: Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 600,
            },
            focused: true,
            minimized: false,
            maximized: false,
            fullscreen: false,
            elsewhere: false,
        };
        let dialog = WindowLine {
            id: 2,
            title: "Save As".into(),
            app: "editor".into(),
            rect: Rect {
                x: 200,
                y: 150,
                w: 400,
                h: 300,
            },
            focused: true,
            minimized: false,
            maximized: false,
            fullscreen: false,
            elsewhere: false,
        };

        let changed = format_wait_reply(
            WaitResult {
                outcome: WaitOutcome::Changed,
                counter: 5,
                changes: 2,
                elapsed: Duration::from_millis(600),
                region: Some(ChangeRect {
                    x: 200,
                    y: 150,
                    width: 400,
                    height: 300,
                }),
            },
            Some(std::slice::from_ref(&existing)),
            Some(&[
                WindowLine {
                    focused: false,
                    ..existing.clone()
                },
                dialog,
            ]),
        );
        assert!(changed.contains("Screen changed after 0.60s"), "{changed}");
        assert!(changed.contains("[screen 5]"), "{changed}");
        assert!(changed.contains("Save As"), "{changed}");

        let immediate = format_wait_reply(
            WaitResult {
                outcome: WaitOutcome::Changed,
                counter: 6,
                changes: 1,
                elapsed: Duration::ZERO,
                region: Some(ChangeRect {
                    x: 10,
                    y: 10,
                    width: 100,
                    height: 50,
                }),
            },
            Some(std::slice::from_ref(&existing)),
            Some(std::slice::from_ref(&existing)),
        );
        assert!(immediate.contains("already changed"), "{immediate}");
        assert!(immediate.contains("region 10,10 100x50"), "{immediate}");

        let spinner = format_wait_reply(
            WaitResult {
                outcome: WaitOutcome::ContinuousChange,
                counter: 20,
                changes: 14,
                elapsed: Duration::from_millis(1250),
                region: Some(ChangeRect {
                    x: 600,
                    y: 300,
                    width: 32,
                    height: 32,
                }),
            },
            None,
            None,
        );
        assert!(spinner.contains("spinner or video"), "{spinner}");
        assert!(spinner.contains("region 600,300 32x32"), "{spinner}");
        assert!(spinner.contains("[screen 20]"), "{spinner}");

        let still = format_wait_reply(
            WaitResult {
                outcome: WaitOutcome::Unchanged,
                counter: 20,
                changes: 0,
                elapsed: Duration::from_secs(2),
                region: None,
            },
            None,
            None,
        );
        assert!(still.contains("did not change"), "{still}");
        assert!(still.contains("[screen 20]"), "{still}");
    }
}
