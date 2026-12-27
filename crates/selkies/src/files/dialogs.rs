/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's file dialogs, answered from the browser (`file_dialogs`).
//!
//! Applications that open or save files through the desktop portal's
//! `org.freedesktop.portal.FileChooser` (Chromium and Firefox by default; GTK 3, GTK 4 and KDE
//! applications where told to) get their dialog from the page of whoever controls the session.
//! [`Chooser`] serves that interface at [`VERSION`] on the portal's connection: the window
//! manager's ([`portal_hook`]), or one of its own where no window manager or desktop keeps the
//! portal ([`serve_alone`]). Each call answers through a `Request` object as the portal defines
//! it: the call returns the object's path at once, and the object's `Response` signal carries the
//! outcome.
//!
//! The pages hear of a dialog through `file_dialog` announcements, each with an `event`: `ask`
//! to the primary display's controller pages, and to a page that connects while it waits
//! ([`pending_announcements`]), `saved`, and `closed`. The page answers through the routes under
//! `/api/file-dialog/{id}`:
//!
//! - An open: the page uploads what was picked on the client into the dialog's private folder
//!   (`POST .../upload`, the upload route's own shapes, [`super::upload::upload_into`]), then
//!   names it (`POST .../answer`, `{"action": "open", "paths": [...]}`), and the application gets
//!   their `file://` URIs. It takes the upload direction of `file_transfers`.
//! - A save: the page accepts (`{"action": "save"}`), the application gets a path in the private
//!   folder under the name it proposed, and once the file written there lands whole, as the
//!   print spool tells ([`SpoolWatcher`]), the page is told (`saved`) and takes it
//!   (`GET .../file`), into the file picked in the browser's save picker or as a download. An
//!   empty one waits for its content first ([`await_content`]). It takes the download direction.
//! - Either takes a session file instead, under `file_manager_path` as the file manager lists it:
//!   `{"action": "open", "session": [...]}` hands the application those files themselves, and
//!   `{"action": "save", "session": folder, "name": name}` the path it names there, which nothing
//!   brings to the browser.
//!
//! An application whose dialog the portal took shows none of its own, so a dialog nobody can
//! answer is cancelled rather than left waiting: transfers off in its direction, no controller
//! page told, every one declining it (`{"action": "decline"}`, from a page with no prompt to show
//! it), none connected for [`NO_PAGE_GRACE`], no answer within [`ANSWER_TIMEOUT`], or the
//! application closing the request. An answer or a cancel withdraws
//! the prompt from every page (`closed`). The private folders sit under the runtime
//! directory, else the user's state directory, a folder per dialog readable by this user alone.
//! A cancelled dialog's folder goes at once, a save's once the page has taken its file or
//! [`ANSWER_TIMEOUT`] after it was accepted and last written to, and an open's, which its
//! application may read at any time, when the next run starts ([`clear_earlier_runs`]).

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use log::{debug, info, warn};
use parking_lot::Mutex;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
use selkies_draw::appearance::portal::{FileChooserHook, PATH, Portal};
use serde_json::{Value as Json, json};
use tokio::sync::oneshot;
use zbus::message::Header;
use zbus::names::{BusName, UniqueName};
use zbus::object_server::SignalEmitter;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

use super::confine::{FileRoot, Pinned};
use super::printing::SpoolWatcher;
use super::transfer::{FileServe, attachment_disposition, audited_file_response};
use super::{FilesState, RequestAuth, SessionDirectory, file_parts, json_error};
use crate::http::auth::Grant;
use crate::settings::settings;

/// The FileChooser version served: the one Chromium sends its dialogs to a portal at and above.
const VERSION: u32 = 4;
/// How long a dialog waits for a page's answer.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a dialog waits with no controller page connected, which outlasts a page's reload.
pub const NO_PAGE_GRACE: Duration = Duration::from_secs(20);
/// How long an empty file that is alone in a save's folder waits for its content. Firefox leaves one
/// so for up to 15 s, while it asks a service about a small download. It makes none before the
/// server's answer comes in, however slow that is.
const EMPTY_GRACE: Duration = Duration::from_secs(60);
/// What a `file://` URI escapes of a path: all but the unreserved characters and the slashes.
const URI_PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// What the application asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Files or a folder to open.
    Open,
    /// A path to save one file under.
    Save,
}

/// The outcome a dialog's `Response` carries: the portal's 0, 1, and 2.
#[derive(Debug)]
enum Answer {
    /// The paths the application gets.
    Picked(Vec<PathBuf>),
    /// The user, or the lack of one, cancelled.
    Cancelled,
    /// The dialog cannot be served.
    Failed,
}

/// A dialog waiting for a page.
struct Waiting {
    mode: Mode,
    /// The announcement, told again to a page that connects.
    payload: Json,
    /// The dialog's private folder.
    folder: PathBuf,
    /// The file name a save proposes.
    name: String,
    /// Whether an open takes more than one file.
    multiple: bool,
    /// How many pages said they have no prompt to show it.
    declined: usize,
    answer: oneshot::Sender<Answer>,
}

/// A save whose file the page has yet to take.
struct Saving {
    folder: PathBuf,
    name: String,
    /// Whether the file landed whole.
    landed: bool,
    /// Watches the folder until it does.
    watcher: Option<SpoolWatcher>,
}

/// The dialogs and what serves them.
#[derive(Default)]
struct Broker {
    /// The routes' state, once the server built it.
    files: Option<Weak<FilesState>>,
    /// The runtime the answers and timers run on.
    runtime: Option<tokio::runtime::Handle>,
    waiting: HashMap<String, Waiting>,
    saving: HashMap<String, Saving>,
}

static BROKER: LazyLock<Mutex<Broker>> = LazyLock::new(Mutex::default);
/// The portal [`serve_alone`] holds the name with.
static ALONE: OnceLock<Portal> = OnceLock::new();

/// The FileChooser the window manager's portal serves where `file_dialogs` is on; `None` leaves
/// it the version-only one.
pub fn portal_hook() -> Option<FileChooserHook> {
    settings().file_dialogs().on.then(chooser_hook)
}

/// Serves [`Chooser`] on the portal's connection.
fn chooser_hook() -> FileChooserHook {
    Box::new(|connection: Connection| {
        Box::pin(async move {
            connection.object_server().at(PATH, Chooser).await?;
            info!(target: "files", "The session's file dialogs are answered from the browser");
            Ok(())
        })
    })
}

/// Serve the portal with the FileChooser alone, where `file_dialogs` is on and no window manager
/// or desktop keeps one.
pub fn serve_alone() {
    let Some(hook) = portal_hook() else {
        return;
    };
    match Portal::file_chooser_only(None, hook) {
        Ok(portal) => {
            let _ = ALONE.set(portal);
        }
        Err(e) => {
            warn!(target: "files", "The session's file dialogs are not answered from the browser: {e}")
        }
    }
}

/// Hand the dialogs the routes' state and the runtime their answers run on; a dialog asked
/// before is cancelled at once.
pub fn attach(files: &Arc<FilesState>) {
    let mut broker = BROKER.lock();
    broker.files = Some(Arc::downgrade(files));
    broker.runtime = tokio::runtime::Handle::try_current().ok();
}

/// The dialogs waiting, `("file_dialog", payload)` each, for a controller page that connects.
pub fn pending_announcements() -> Vec<(String, Json)> {
    BROKER
        .lock()
        .waiting
        .values()
        .map(|w| ("file_dialog".to_string(), w.payload.clone()))
        .collect()
}

/// `org.freedesktop.portal.FileChooser` at [`VERSION`].
struct Chooser;

#[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
impl Chooser {
    /// The interface version.
    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }

    /// Ask for files or a folder to open.
    async fn open_file(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
        _parent_window: &str,
        title: &str,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        request(connection, &header, Some(Mode::Open), title, &options).await
    }

    /// Ask for a path to save a file under.
    async fn save_file(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
        _parent_window: &str,
        title: &str,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        request(connection, &header, Some(Mode::Save), title, &options).await
    }

    /// Ask for a folder to save several files in, which a page cannot answer: it fails.
    async fn save_files(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
        _parent_window: &str,
        title: &str,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        request(connection, &header, None, title, &options).await
    }
}

/// `org.freedesktop.portal.Request`: closing it cancels its dialog.
struct DialogRequest {
    id: String,
}

#[zbus::interface(name = "org.freedesktop.portal.Request")]
impl DialogRequest {
    /// The application no longer wants the answer.
    fn close(&self) {
        settle(&self.id, Answer::Cancelled);
    }

    /// The dialog's outcome.
    #[zbus(signal)]
    async fn response(
        emitter: &SignalEmitter<'_>,
        response: u32,
        results: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<()>;
}

/// Serve one call: the request object's path, its `Response` sent once the dialog settles, at
/// once where it cannot be asked (`mode` `None`).
async fn request(
    connection: &Connection,
    header: &Header<'_>,
    mode: Option<Mode>,
    title: &str,
    options: &HashMap<String, OwnedVariant>,
) -> zbus::fdo::Result<OwnedObjectPath> {
    let sender = header.sender().map(UniqueName::to_owned);
    let token = option_str(options, "handle_token")
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .map_or_else(|| format!("selkies{}", new_id()), str::to_string);
    let path = request_path(sender.as_deref().unwrap_or_default(), &token)
        .map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;
    let asked = match mode {
        Some(mode) => ask(mode, title, options),
        None => Err(Answer::Failed),
    };
    let (id, answer, runtime) = match asked {
        Ok(asked) => asked,
        Err(answer) => {
            respond(connection, sender.as_ref(), &path, answer).await;
            return Ok(path);
        }
    };
    connection
        .object_server()
        .at(&path, DialogRequest { id })
        .await?;
    let (connection, reply) = (connection.clone(), path.clone());
    runtime.spawn(async move {
        let answer = answer.await.unwrap_or(Answer::Cancelled);
        respond(&connection, sender.as_ref(), &reply, answer).await;
        let _ = connection
            .object_server()
            .remove::<DialogRequest, _>(&reply)
            .await;
    });
    Ok(path)
}

/// The request object's path the portal derives from the caller's unique name and token.
fn request_path(sender: &str, token: &str) -> zbus::Result<OwnedObjectPath> {
    let sender = sender.trim_start_matches(':').replace('.', "_");
    OwnedObjectPath::try_from(format!("{PATH}/request/{sender}/{token}"))
}

/// Send a dialog's `Response` to the application that asked, as the portal does: GTK listens for
/// it with no match rule, so a broadcast never reaches it. Its `uris` are there on every outcome,
/// empty where nothing was picked, as the portal sends them: GTK 3 reads them unchecked.
async fn respond(
    connection: &Connection,
    caller: Option<&UniqueName<'_>>,
    path: &OwnedObjectPath,
    answer: Answer,
) {
    let (code, paths) = match answer {
        Answer::Picked(paths) => (0u32, paths),
        Answer::Cancelled => (1, Vec::new()),
        Answer::Failed => (2, Vec::new()),
    };
    let uris: Vec<String> = paths.iter().map(|p| file_uri(p)).collect();
    let results = HashMap::from([("uris", Variant::from(uris))]);
    let sent = match SignalEmitter::new(connection, path.as_ref()) {
        Ok(emitter) => {
            let emitter = match caller {
                Some(caller) => emitter.set_destination(BusName::from(caller.as_ref())),
                None => emitter,
            };
            DialogRequest::response(&emitter, code, results).await
        }
        Err(e) => Err(e),
    };
    if let Err(e) = sent {
        debug!(target: "files", "A file dialog's answer did not reach its application: {e}");
    }
}

/// The `file://` URI of an absolute path.
fn file_uri(path: &Path) -> String {
    format!(
        "file://{}",
        percent_encode(path.as_os_str().as_bytes(), URI_PATH)
    )
}

/// An option's string value.
fn option_str<'a>(options: &'a HashMap<String, OwnedVariant>, key: &str) -> Option<&'a str> {
    options.get(key).and_then(|v| <&str>::try_from(&**v).ok())
}

/// An option's boolean value, `false` where absent.
fn option_bool(options: &HashMap<String, OwnedVariant>, key: &str) -> bool {
    options
        .get(key)
        .and_then(|v| bool::try_from(&**v).ok())
        .unwrap_or(false)
}

/// A file path option (`ay`, NUL-terminated) as a string.
fn option_path(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    let bytes = <Vec<u8>>::try_from(options.get(key)?.try_clone().ok()?).ok()?;
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// What a file input may `accept` for the dialog's filters: each glob's extension (`*.txt`,
/// `*.[tT][xX][tT]`) and each MIME type; empty where any filter takes every file.
fn accept(options: &HashMap<String, OwnedVariant>) -> Vec<String> {
    type Filter = (String, Vec<(u32, String)>);
    let Some(filters) = options
        .get("filters")
        .and_then(|v| <Vec<Filter>>::try_from(v.try_clone().ok()?).ok())
    else {
        return Vec::new();
    };
    let mut accept = Vec::new();
    for (_, patterns) in filters {
        for (kind, pattern) in patterns {
            let entry = match kind {
                1 => pattern,
                _ => match glob_extension(&pattern) {
                    Some(ext) => ext,
                    None => return Vec::new(),
                },
            };
            if !accept.contains(&entry) {
                accept.push(entry);
            }
        }
    }
    accept
}

/// The extension a `*.ext` glob matches, its `[xX]` classes folded; `None` for one that
/// matches every name or names no extension.
fn glob_extension(glob: &str) -> Option<String> {
    let rest = glob.strip_prefix("*.")?;
    let mut ext = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '[' => {
                let class: String = chars.by_ref().take_while(|&c| c != ']').collect();
                ext.push(class.chars().next()?.to_ascii_lowercase());
            }
            c if c.is_alphanumeric() || "._-+".contains(c) => ext.push(c.to_ascii_lowercase()),
            _ => return None,
        }
    }
    (!ext.is_empty()).then(|| format!(".{ext}"))
}

/// The name a save proposes, as a file name of the private folder.
fn save_name(options: &HashMap<String, OwnedVariant>) -> String {
    let proposed = option_str(options, "current_name")
        .map(str::to_string)
        .or_else(|| {
            option_path(options, "current_file").and_then(|p| {
                Path::new(&p)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
        })
        .unwrap_or_default();
    let name = proposed.rsplit('/').next().unwrap_or("").replace('\0', "");
    if name.is_empty() || name == "." || name == ".." {
        "untitled".to_string()
    } else {
        name
    }
}

/// A fresh dialog id.
fn new_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Where the dialogs' private folders go: under the runtime directory, else under the user's
/// state directory, never a directory other users share.
fn dialogs_root() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(runtime) => PathBuf::from(runtime).join("selkies-file-dialogs"),
        None => selkies_draw::dirs::state_home().join("selkies/file-dialogs"),
    }
}

/// Remove the folders an earlier run left: the files its dialogs opened, which no page can reach.
pub fn clear_earlier_runs() {
    remove_folder(&dialogs_root());
}

/// Drop a save that was never finished or never fetched: its watcher, entry, and folder.
fn expire_save(id: &str) {
    if let Some(saving) = BROKER.lock().saving.remove(id) {
        remove_folder(&saving.folder);
    }
}

/// How much longer a save's folder is kept: [`ANSWER_TIMEOUT`] from the last write to a file in it,
/// so that a download may take as long as it does. No longer where nothing is there. A time ahead of
/// the clock counts as one as far behind it: a file may bring a date of its own.
fn kept(folder: &Path) -> Duration {
    let files = folder.read_dir().into_iter().flatten().flatten();
    let written = files.filter_map(|file| file.metadata().ok()?.modified().ok());
    let since = written.map(|at| at.elapsed().unwrap_or_else(|ahead| ahead.duration()));
    since
        .min()
        .map_or(Duration::ZERO, |since| ANSWER_TIMEOUT.saturating_sub(since))
}

/// Announce a dialog: its id, the receiver its answer arrives on, and the runtime that waits for
/// it; the answer at once where none can come.
#[expect(
    clippy::disallowed_methods,
    reason = "the dialogs' own folders, never a path a request names"
)]
fn ask(
    mode: Mode,
    title: &str,
    options: &HashMap<String, OwnedVariant>,
) -> Result<(String, oneshot::Receiver<Answer>, tokio::runtime::Handle), Answer> {
    let mut broker = BROKER.lock();
    let files = broker.files.as_ref().and_then(Weak::upgrade);
    let (Some(files), Some(runtime)) = (files, broker.runtime.clone()) else {
        debug!(target: "files", "A file dialog was cancelled: the server is still starting");
        return Err(Answer::Cancelled);
    };
    let allowed = match mode {
        Mode::Open => files.config.uploads,
        Mode::Save => files.config.downloads,
    };
    let Some(sessions) = files.hooks().sessions.filter(|_| allowed) else {
        info!(target: "files", "A file dialog was cancelled: file transfers are off in its direction");
        return Err(Answer::Cancelled);
    };
    let id = new_id();
    let folder = dialogs_root().join(&id);
    if let Err(e) = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
    {
        warn!(target: "files", "A file dialog failed: its folder {} was not made: {e}", folder.display());
        return Err(Answer::Failed);
    }
    let multiple = option_bool(options, "multiple");
    let name = save_name(options);
    let payload = json!({
        "event": "ask",
        "id": id,
        "mode": if mode == Mode::Open { "open" } else { "save" },
        "title": title,
        "accept_label": option_str(options, "accept_label").unwrap_or(""),
        "multiple": multiple,
        "directory": option_bool(options, "directory"),
        "accept": accept(options),
        "name": if mode == Mode::Save { name.as_str() } else { "" },
    });
    if sessions.announce("file_dialog", payload.clone()) == 0 {
        remove_folder(&folder);
        info!(target: "files", "A file dialog was cancelled: no controlling page is connected");
        return Err(Answer::Cancelled);
    }
    let (tx, rx) = oneshot::channel();
    broker.waiting.insert(
        id.clone(),
        Waiting {
            mode,
            payload,
            folder,
            name,
            multiple,
            declined: 0,
            answer: tx,
        },
    );
    runtime.spawn(watch(id.clone(), sessions));
    Ok((id, rx, runtime))
}

/// Cancel a waiting dialog once its answer is overdue or no controller page stays connected.
async fn watch(id: String, sessions: Arc<dyn SessionDirectory>) {
    let asked = Instant::now();
    let mut alone_since = None;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if !BROKER.lock().waiting.contains_key(&id) {
            return;
        }
        let now = Instant::now();
        alone_since = if sessions.controller_pages() == 0 {
            alone_since.or(Some(now))
        } else {
            None
        };
        if let Some(why) = given_up(asked, alone_since, now) {
            info!(target: "files", "A file dialog was cancelled: {why}");
            settle(&id, Answer::Cancelled);
            return;
        }
    }
}

/// Why a dialog asked at `asked` is given up at `now`, if it is: no answer within
/// [`ANSWER_TIMEOUT`], or no controlling page since `alone_since` for [`NO_PAGE_GRACE`].
fn given_up(asked: Instant, alone_since: Option<Instant>, now: Instant) -> Option<&'static str> {
    if now.duration_since(asked) >= ANSWER_TIMEOUT {
        Some("no page answered in time")
    } else if alone_since.is_some_and(|since| now.duration_since(since) >= NO_PAGE_GRACE) {
        Some("no controlling page is connected")
    } else {
        None
    }
}

/// End a waiting dialog with `answer` and withdraw its prompt from every page; the dialog, or
/// `None` where it no longer waits.
fn settle(id: &str, answer: Answer) -> Option<(Mode, PathBuf, String)> {
    let (waiting, sessions) = {
        let mut broker = BROKER.lock();
        let waiting = broker.waiting.remove(id)?;
        let sessions = broker
            .files
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|files| files.hooks().sessions);
        (waiting, sessions)
    };
    if matches!(answer, Answer::Cancelled | Answer::Failed) {
        remove_folder(&waiting.folder);
    }
    let _ = waiting.answer.send(answer);
    if let Some(sessions) = sessions {
        sessions.announce("file_dialog", json!({"event": "closed", "id": id}));
    }
    Some((waiting.mode, waiting.folder, waiting.name))
}

/// The dialog `id` waits in `mode`: its folder, name, whether it takes several files, and whether
/// it takes folders.
fn waiting(id: &str, mode: Mode) -> Option<(PathBuf, String, bool, bool)> {
    let broker = BROKER.lock();
    let w = broker.waiting.get(id).filter(|w| w.mode == mode)?;
    let directory = w.payload["directory"].as_bool().unwrap_or(false);
    Some((w.folder.clone(), w.name.clone(), w.multiple, directory))
}

/// The refusals before a dialog route reads its request: file dialogs off, then another site's
/// page.
fn refused(state: &FilesState, request: &Request) -> Option<Response> {
    if !state.config.file_dialogs {
        return Some(json_error(StatusCode::FORBIDDEN, "File dialogs are off"));
    }
    if RequestAuth::of(request.extensions()).fetched_cross_site(request.headers()) {
        warn!(target: "files", "Refused a file dialog answer from another site's page");
        return Some(json_error(StatusCode::FORBIDDEN, "Forbidden origin"));
    }
    None
}

/// `POST /api/file-dialog/{id}/upload`: a file picked for an open, into the dialog's folder.
pub async fn handle_upload(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
    UrlPath(id): UrlPath<String>,
    request: Request,
) -> Response {
    if let Some(refusal) = refused(&state, &request) {
        return refusal;
    }
    let Some((folder, ..)) = waiting(&id, Mode::Open) else {
        return json_error(StatusCode::NOT_FOUND, "No such file dialog");
    };
    let root = FileRoot::new(folder);
    super::upload::upload_into(&state, &root, state.config.uploads, request).await
}

/// `POST /api/file-dialog/{id}/answer`: `{"action": "open", "paths": [...]}`, `{"action":
/// "save"}`, or `{"action": "cancel"}`.
pub async fn handle_answer(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
    UrlPath(id): UrlPath<String>,
    request: Request,
) -> Response {
    if let Some(refusal) = refused(&state, &request) {
        return refusal;
    }
    let Ok(body) = axum::body::to_bytes(request.into_body(), 64 * 1024).await else {
        return json_error(StatusCode::BAD_REQUEST, "Unreadable answer");
    };
    let Ok(body) = serde_json::from_slice::<Json>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "The answer is not JSON");
    };
    let done = match body.get("action").and_then(Json::as_str) {
        Some("cancel") => settle(&id, Answer::Cancelled).is_some(),
        Some("decline") => {
            let pages = state.hooks().sessions.map_or(0, |s| s.controller_pages());
            let everyone = match BROKER.lock().waiting.get_mut(&id) {
                Some(waiting) => {
                    waiting.declined += 1;
                    waiting.declined >= pages
                }
                None => return json_error(StatusCode::NOT_FOUND, "No such file dialog"),
            };
            if everyone {
                info!(target: "files", "A file dialog was cancelled: no page connected can show it");
                settle(&id, Answer::Cancelled);
            }
            true
        }
        Some("open") => {
            let Some((folder, _, multiple, directory)) = waiting(&id, Mode::Open) else {
                return json_error(StatusCode::NOT_FOUND, "No such file dialog");
            };
            let session = body.get("session");
            let (root, picks) = match session {
                Some(picks) => (state.root.clone(), picks),
                None => (FileRoot::new(folder.clone()), &body["paths"]),
            };
            let mut paths = Vec::new();
            for rel in picks.as_array().into_iter().flatten() {
                let picked = rel
                    .as_str()
                    .and_then(|rel| root.resolve_file_path(rel))
                    .filter(|p| {
                        p.as_path()
                            .metadata()
                            .is_ok_and(|m| m.is_dir() == directory)
                    });
                let Some(picked) = picked else {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "A picked file is not there to open",
                    );
                };
                paths.push(picked.as_path().to_path_buf());
            }
            if paths.is_empty() || (paths.len() > 1 && !multiple) {
                return json_error(StatusCode::BAD_REQUEST, "The answer names no files to open");
            }
            if session.is_some() {
                remove_folder(&folder);
            }
            settle(&id, Answer::Picked(paths)).is_some()
        }
        Some("save") if body.get("session").is_some() => {
            let Some((folder, ..)) = waiting(&id, Mode::Save) else {
                return json_error(StatusCode::NOT_FOUND, "No such file dialog");
            };
            let target = body["name"]
                .as_str()
                .filter(|name| file_parts(name).is_some_and(|parts| parts.len() == 1))
                .zip(body["session"].as_str())
                .and_then(|(name, dir)| state.root.resolve_file_path(&format!("{dir}/{name}")))
                .filter(|t| t.as_path().parent().is_some_and(Path::is_dir));
            let Some(target) = target else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "The answer names no folder to save in",
                );
            };
            remove_folder(&folder);
            settle(&id, Answer::Picked(vec![target.as_path().to_path_buf()])).is_some()
        }
        Some("save") => {
            if !state.config.downloads {
                return json_error(StatusCode::FORBIDDEN, "Downloads are off");
            }
            let Some((folder, name, ..)) = waiting(&id, Mode::Save) else {
                return json_error(StatusCode::NOT_FOUND, "No such file dialog");
            };
            watch_save(&id, &folder, &name);
            settle(&id, Answer::Picked(vec![folder.join(&name)])).is_some()
        }
        _ => return json_error(StatusCode::BAD_REQUEST, "Unknown action"),
    };
    if done {
        axum::Json(json!({"status": "ok"})).into_response()
    } else {
        json_error(StatusCode::NOT_FOUND, "No such file dialog")
    }
}

/// Watch a save's folder until the file named lands whole there, then tell the pages.
fn watch_save(id: &str, folder: &Path, name: &str) {
    let (id_seen, file) = (id.to_string(), folder.join(name));
    let expected = name.to_string();
    let on_document = Arc::new(move |seen: &str, size: u64| {
        if seen != expected {
            return;
        }
        if size > 0 {
            landed(&id_seen, seen, size);
            return;
        }
        let (id, name, file) = (id_seen.clone(), expected.clone(), file.clone());
        tokio::spawn(async move { await_content(&id, &name, &file, EMPTY_GRACE).await });
    });
    let watcher = SpoolWatcher::start(
        folder.to_path_buf(),
        |name| !name.starts_with('.'),
        on_document,
    )
    .inspect_err(|e| warn!(target: "files", "A saved file will not reach the page: {e}"))
    .ok();
    BROKER.lock().saving.insert(
        id.to_string(),
        Saving {
            folder: folder.to_path_buf(),
            name: name.to_string(),
            landed: false,
            watcher,
        },
    );
    if let Some(runtime) = BROKER.lock().runtime.clone() {
        let (id, folder) = (id.to_string(), folder.to_path_buf());
        runtime.spawn(async move {
            let mut left = ANSWER_TIMEOUT;
            while !left.is_zero() {
                tokio::time::sleep(left).await;
                left = kept(&folder);
            }
            expire_save(&id);
        });
    }
}

/// Tell the pages of a save whose file is empty, once it has been for `grace` and nothing lies
/// beside it. Browsers make a file under its final name first and write to another beside it, which
/// they move over it at the end: Firefox a download (`.part`), Chromium what a page saves through
/// its picker (`.crswap`). What lands under the name meanwhile is told of by itself.
async fn await_content(id: &str, name: &str, file: &Path, grace: Duration) {
    loop {
        tokio::time::sleep(grace).await;
        let file = file.to_owned();
        let looked = tokio::task::spawn_blocking(move || {
            let folder = file.parent().and_then(|folder| folder.read_dir().ok());
            let alone = folder.is_some_and(|files| files.count() == 1);
            // Read last, or a file moved over this one between the two looks is told of as empty.
            let empty = std::fs::metadata(&file).is_ok_and(|m| m.len() == 0);
            (empty, alone)
        });
        let Ok((true, alone)) = looked.await else {
            return;
        };
        if alone {
            landed(id, name, 0);
            return;
        }
    }
}

/// A save's file is there whole: watch its folder no more and tell the pages, once.
fn landed(id: &str, name: &str, size: u64) {
    let (sessions, watcher) = {
        let mut broker = BROKER.lock();
        let sessions = broker
            .files
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|files| files.hooks().sessions);
        let Some(saving) = broker.saving.get_mut(id).filter(|saving| !saving.landed) else {
            return;
        };
        saving.landed = true;
        (sessions, saving.watcher.take())
    };
    if let Some(sessions) = sessions {
        sessions.announce(
            "file_dialog",
            json!({"event": "saved", "id": id, "name": name, "size_bytes": size}),
        );
    }
    drop(watcher);
}

/// `GET /api/file-dialog/{id}/file`: the file a save wrote, once, as a download, its folder
/// removed once the response holds the file open.
pub async fn handle_file(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
    UrlPath(id): UrlPath<String>,
    request: Request,
) -> Response {
    if let Some(refusal) = refused(&state, &request) {
        return refusal;
    }
    if !state.config.downloads {
        return json_error(StatusCode::FORBIDDEN, "Downloads are off");
    }
    let saved = {
        let mut broker = BROKER.lock();
        match broker.saving.get(&id) {
            Some(saving) if saving.landed => broker.saving.remove(&id),
            _ => None,
        }
    };
    let Some(saving) = saved else {
        return json_error(StatusCode::NOT_FOUND, "No saved file");
    };
    let root = FileRoot::new(saving.folder.clone());
    let Some(pinned) = root
        .resolve_name(&saving.name)
        .and_then(|full| root.pin(&full).ok())
        .filter(Pinned::is_file)
    else {
        return json_error(StatusCode::NOT_FOUND, "No saved file");
    };
    let (_, disposition) = attachment_disposition(saving.name.as_bytes());
    let serve = FileServe {
        path: &pinned,
        served_name: &saving.name,
        event: "file.download",
        remove: false,
        extra: vec![(header::CONTENT_DISPOSITION, disposition)],
    };
    let response = audited_file_response(&state, request.method(), request.headers(), serve).await;
    remove_folder(&saving.folder);
    response
}

/// Remove a dialog's folder, or the dialogs' root, with what it holds.
#[expect(
    clippy::disallowed_methods,
    reason = "the dialogs' own folders, never a path a request names"
)]
fn remove_folder(folder: &Path) {
    let _ = std::fs::remove_dir_all(folder);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(pairs: Vec<(&str, Variant<'static>)>) -> HashMap<String, OwnedVariant> {
        pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), OwnedVariant::try_from(v).unwrap()))
            .collect()
    }

    #[test]
    fn filters_become_what_a_file_input_accepts() {
        let filters = vec![
            (
                "Text".to_string(),
                vec![
                    (0u32, "*.[tT][xX][tT]".to_string()),
                    (0, "*.md".to_string()),
                ],
            ),
            ("Images".to_string(), vec![(1u32, "image/png".to_string())]),
        ];
        let opts = options(vec![("filters", Variant::from(filters))]);
        assert_eq!(accept(&opts), [".txt", ".md", "image/png"]);
    }

    #[test]
    fn a_filter_that_takes_every_file_takes_every_file() {
        for every in ["*", "*.*"] {
            let filters = vec![
                ("Text".to_string(), vec![(0u32, "*.txt".to_string())]),
                ("All Files".to_string(), vec![(0u32, every.to_string())]),
            ];
            let opts = options(vec![("filters", Variant::from(filters))]);
            assert!(accept(&opts).is_empty(), "{every}");
        }
        assert!(accept(&HashMap::new()).is_empty());
    }

    #[test]
    fn a_save_proposes_a_file_name_of_the_folder() {
        let named = |name: &str| {
            save_name(&options(vec![(
                "current_name",
                Variant::from(name.to_string()),
            )]))
        };
        assert_eq!(named("report.pdf"), "report.pdf");
        assert_eq!(named("../../etc/passwd"), "passwd");
        assert_eq!(named(".."), "untitled");
        assert_eq!(named(""), "untitled");
        let current_file = b"/home/u/notes.txt\0".to_vec();
        assert_eq!(
            save_name(&options(vec![(
                "current_file",
                Variant::from(current_file)
            )])),
            "notes.txt"
        );
        assert_eq!(save_name(&HashMap::new()), "untitled");
    }

    #[test]
    fn a_request_path_follows_the_caller_and_its_token() {
        assert_eq!(
            request_path(":1.42", "tok_9").unwrap().as_str(),
            "/org/freedesktop/portal/desktop/request/1_42/tok_9"
        );
    }

    #[test]
    fn a_dialog_is_given_up_when_nobody_can_answer_it() {
        let asked = Instant::now();
        let second = Duration::from_secs(1);
        assert_eq!(given_up(asked, None, asked + ANSWER_TIMEOUT - second), None);
        assert!(given_up(asked, None, asked + ANSWER_TIMEOUT).is_some());
        let left = asked + Duration::from_secs(5);
        assert_eq!(
            given_up(asked, Some(left), left + NO_PAGE_GRACE - second),
            None,
            "a page may come back"
        );
        assert!(given_up(asked, Some(left), left + NO_PAGE_GRACE).is_some());
    }

    #[test]
    fn a_save_is_kept_for_as_long_as_something_is_written_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        assert_eq!(kept(folder), Duration::ZERO, "nothing was written");
        let minutes = |n: u64| Duration::from_secs(n * 60);
        let write = |name: &str, when: std::time::SystemTime| {
            let file = std::fs::File::create(folder.join(name)).unwrap();
            file.set_modified(when).unwrap();
        };
        let now = std::time::SystemTime::now();
        write("film.mkv", now - minutes(20));
        assert_eq!(kept(folder), Duration::ZERO, "nor in the last minutes");
        write("film.mkv", now + minutes(20));
        assert_eq!(kept(folder), Duration::ZERO, "its date is its own");
        for (part, when) in [("behind", now - minutes(5)), ("ahead", now + minutes(5))] {
            write("film.mkv.part", when);
            let left = kept(folder);
            assert!(
                left <= minutes(11) && left > minutes(9),
                "a download goes on beside the empty file, its clock {part}: {left:?}"
            );
        }
        assert_eq!(kept(&folder.join("taken")), Duration::ZERO);
    }

    #[test]
    fn uris_escape_what_a_path_may_hold() {
        assert_eq!(
            file_uri(Path::new("/run/u/d/a b%#?é.txt")),
            "file:///run/u/d/a%20b%25%23%3F%C3%A9.txt"
        );
    }

    /// The controller pages a dialog is told to: what they were told, and how many there are.
    #[derive(Default)]
    struct Pages {
        told: Mutex<Vec<(String, Json)>>,
        count: std::sync::atomic::AtomicUsize,
    }

    impl Pages {
        /// The last `file_dialog` announcement of `event`.
        fn last(&self, event: &str) -> Option<Json> {
            self.told
                .lock()
                .iter()
                .rev()
                .find(|(kind, p)| kind == "file_dialog" && p["event"] == event)
                .map(|(_, p)| p.clone())
        }
    }

    impl SessionDirectory for Pages {
        fn uplink_sessions(&self) -> Vec<super::super::UplinkSession> {
            Vec::new()
        }

        fn announce(&self, kind: &str, payload: Json) -> usize {
            self.told.lock().push((kind.to_string(), payload));
            self.controller_pages()
        }

        fn controller_pages(&self) -> usize {
            self.count.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    /// A private session bus that activates nothing, so no installed portal answers instead.
    struct Bus {
        daemon: std::process::Child,
        address: String,
        _dir: tempfile::TempDir,
    }

    impl Bus {
        fn start() -> Option<Bus> {
            use std::io::BufRead;
            let dir = tempfile::tempdir().ok()?;
            let config = dir.path().join("session.conf");
            std::fs::write(
                &config,
                format!(
                    "<busconfig><type>session</type><listen>unix:tmpdir={}</listen>\
                     <policy context=\"default\"><allow send_destination=\"*\"/>\
                     <allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
                    dir.path().display()
                ),
            )
            .ok()?;
            let mut daemon = std::process::Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .ok()?;
            let mut address = String::new();
            std::io::BufReader::new(daemon.stdout.take()?)
                .read_line(&mut address)
                .ok()?;
            Some(Bus {
                daemon,
                address: address.trim().to_string(),
                _dir: dir,
            })
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// An application's side: calls the portal and reads the `Response` of its request as GTK
    /// does, off its own connection with no match rule, so only a `Response` sent to it arrives.
    struct App {
        connection: Connection,
        responses: zbus::MessageStream,
    }

    impl App {
        async fn connect(address: &str) -> App {
            let connection = zbus::connection::Builder::address(address)
                .build()
                .await
                .unwrap();
            let responses = zbus::MessageStream::from(&connection);
            App {
                connection,
                responses,
            }
        }

        /// Call `method` with `token` and `options`; the request path it answered.
        async fn ask(
            &self,
            method: &str,
            token: &str,
            mut options: HashMap<&str, Variant<'_>>,
        ) -> String {
            options.insert("handle_token", Variant::from(token));
            let reply = self
                .connection
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    PATH,
                    Some("org.freedesktop.portal.FileChooser"),
                    method,
                    &("", "A dialog", options),
                )
                .await
                .unwrap();
            let path: OwnedObjectPath = reply.body().deserialize().unwrap();
            assert_eq!(
                path.as_str(),
                request_path(self.connection.unique_name().unwrap().as_str(), token)
                    .unwrap()
                    .as_str(),
                "the request sits where the portal derives it from the caller and token"
            );
            path.as_str().to_string()
        }

        /// The next `Response` on `path`: its code and URIs, which every `Response` carries.
        async fn response(&mut self, path: &str) -> (u32, Vec<String>) {
            use futures::StreamExt;
            loop {
                let message = tokio::time::timeout(Duration::from_secs(10), self.responses.next())
                    .await
                    .expect("a response within 10 s")
                    .unwrap()
                    .unwrap();
                let header = message.header();
                if header.path().map(|p| p.as_str()) != Some(path)
                    || header.member().map(|m| m.as_str()) != Some("Response")
                {
                    continue;
                }
                let (code, results): (u32, HashMap<String, OwnedVariant>) =
                    message.body().deserialize().unwrap();
                let uris = results.get("uris").expect("a response carries its URIs");
                let uris = <Vec<String>>::try_from(uris.try_clone().unwrap()).unwrap();
                return (code, uris);
            }
        }
    }

    /// The id a page was last told a dialog under.
    fn dialog_id(pages: &Pages) -> String {
        pages.last("ask").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn post(
        files: &Arc<FilesState>,
        who: Who,
        uri: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> StatusCode {
        call(
            files,
            who,
            axum::http::Method::POST,
            uri,
            headers,
            body.to_string(),
        )
        .await
        .0
    }

    use super::super::testing::{Recorder, Who, call, get, scratch};

    /// The whole round trip on a private bus, in one test since the dialogs are the process's:
    /// a dialog before the server is up, an open answered through the routes, a save whose
    /// file the page takes once, not the empty one made before it, a save that stays empty, a
    /// request the application closes, a page refused as a viewer, a several-file save, and a
    /// dialog with no page to tell.
    #[tokio::test(flavor = "multi_thread")]
    async fn dialogs_are_answered_through_the_routes_over_the_portal() {
        assert!(
            matches!(
                ask(Mode::Open, "Open", &HashMap::new()),
                Err(Answer::Cancelled)
            ),
            "a dialog before the server is up is cancelled at once"
        );
        let Some(bus) = Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let root = scratch("selkies-file-dialogs");
        let pages = Arc::new(Pages::default());
        pages.count.store(1, std::sync::atomic::Ordering::Relaxed);
        let files = Arc::new(FilesState::new(
            super::super::FilesConfig {
                file_manager_path: root.to_string_lossy().into_owned(),
                uploads: true,
                downloads: true,
                file_dialogs: true,
                ..super::super::FilesConfig::default()
            },
            super::super::Hooks {
                sessions: Some(pages.clone()),
                audit: Some(Arc::new(Recorder::default())),
                ..super::super::Hooks::default()
            },
        ));
        attach(&files);
        let address = bus.address.clone();
        let _portal = tokio::task::spawn_blocking(move || {
            Portal::file_chooser_only(Some(&address), chooser_hook())
        })
        .await
        .unwrap()
        .unwrap();
        let mut app = App::connect(&bus.address).await;

        let request = app
            .ask(
                "OpenFile",
                "open1",
                HashMap::from([("multiple", Variant::from(true))]),
            )
            .await;
        let id = dialog_id(&pages);
        let told = pages.last("ask").unwrap();
        assert_eq!(
            (told["mode"].as_str(), told["multiple"].as_bool()),
            (Some("open"), Some(true))
        );
        let upload = format!("/file-dialog/{id}/upload");
        assert_eq!(
            post(
                &files,
                Who::Controller,
                &upload,
                &[("x-upload-path", "a%20b.txt")],
                "hello"
            )
            .await,
            StatusCode::OK
        );
        let answer = format!("/file-dialog/{id}/answer");
        let json = [("content-type", "application/json")];
        assert_eq!(
            post(
                &files,
                Who::Viewer,
                &answer,
                &json,
                r#"{"action":"cancel"}"#
            )
            .await,
            StatusCode::FORBIDDEN,
            "a viewer cannot answer"
        );
        assert_eq!(
            post(
                &files,
                Who::Controller,
                &answer,
                &json,
                r#"{"action":"open","paths":["missing.txt"]}"#
            )
            .await,
            StatusCode::BAD_REQUEST,
            "only what was uploaded can be opened"
        );
        let outside = dialogs_root().join(format!("{id}-outside.txt"));
        std::fs::write(&outside, b"not the page's").unwrap();
        let escape = format!(r#"{{"action":"open","paths":["../{id}-outside.txt"]}}"#);
        assert_eq!(
            post(&files, Who::Controller, &answer, &json, &escape).await,
            StatusCode::BAD_REQUEST,
            "nothing outside the dialog's folder can be opened"
        );
        std::fs::remove_file(&outside).unwrap();
        assert_eq!(
            post(
                &files,
                Who::Controller,
                &answer,
                &json,
                r#"{"action":"open","paths":["a b.txt"]}"#
            )
            .await,
            StatusCode::OK
        );
        let (code, uris) = app.response(&request).await;
        let folder = dialogs_root().join(&id);
        assert_eq!((code, uris), (0, vec![file_uri(&folder.join("a b.txt"))]));
        assert_eq!(std::fs::read(folder.join("a b.txt")).unwrap(), b"hello");
        assert_eq!(pages.last("closed").unwrap()["id"], id.as_str());
        assert_eq!(
            post(
                &files,
                Who::Controller,
                &answer,
                &json,
                r#"{"action":"cancel"}"#
            )
            .await,
            StatusCode::NOT_FOUND,
            "an answered dialog takes no second answer"
        );

        let request = app
            .ask(
                "SaveFile",
                "save1",
                HashMap::from([("current_name", Variant::from("out.txt"))]),
            )
            .await;
        let id = dialog_id(&pages);
        assert_eq!(pages.last("ask").unwrap()["name"], "out.txt");
        assert_eq!(
            post(
                &files,
                Who::Controller,
                &format!("/file-dialog/{id}/answer"),
                &json,
                r#"{"action":"save"}"#
            )
            .await,
            StatusCode::OK
        );
        let target = dialogs_root().join(&id).join("out.txt");
        assert_eq!(app.response(&request).await, (0, vec![file_uri(&target)]));
        let file = format!("/file-dialog/{id}/file");
        assert_eq!(
            get(&files, Who::Controller, &file, &[]).await.0,
            StatusCode::NOT_FOUND,
            "nothing saved yet"
        );
        let staged = target.with_file_name(".out.txt.part");
        std::fs::write(&target, b"").unwrap();
        std::fs::write(&staged, b"saved bytes").unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            pages.last("saved").is_none(),
            "an empty file waits for its content"
        );
        std::fs::rename(&staged, &target).unwrap();
        for _ in 0..100 {
            if pages.last("saved").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let saved = pages
            .last("saved")
            .expect("the page is told the file landed");
        assert_eq!(
            (saved["id"].as_str(), saved["size_bytes"].as_u64()),
            (Some(id.as_str()), Some(11))
        );
        assert_eq!(
            get(&files, Who::Viewer, &file, &[]).await.0,
            StatusCode::FORBIDDEN
        );
        let (status, headers, body) = get(&files, Who::Controller, &file, &[]).await;
        assert_eq!(
            (status, body.as_slice()),
            (StatusCode::OK, &b"saved bytes"[..])
        );
        assert!(
            headers[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .starts_with("attachment")
        );
        assert_eq!(
            get(&files, Who::Controller, &file, &[]).await.0,
            StatusCode::NOT_FOUND,
            "taken once"
        );
        assert!(
            !dialogs_root().join(&id).exists(),
            "and its folder goes with it"
        );

        let request = app
            .ask(
                "SaveFile",
                "empty1",
                HashMap::from([("current_name", Variant::from("empty.txt"))]),
            )
            .await;
        let id = dialog_id(&pages);
        post(
            &files,
            Who::Controller,
            &format!("/file-dialog/{id}/answer"),
            &json,
            r#"{"action":"save"}"#,
        )
        .await;
        assert_eq!(app.response(&request).await.0, 0);
        let empty = dialogs_root().join(&id).join("empty.txt");
        let beside = empty.with_file_name("empty.txt.part");
        std::fs::write(&beside, b"").unwrap();
        std::fs::write(&empty, b"").unwrap();
        let soon = Duration::from_millis(20);
        let told = await_content(&id, "empty.txt", &empty, soon);
        assert!(
            tokio::time::timeout(soon * 20, told).await.is_err(),
            "an empty file waits for as long as another lies beside it"
        );
        std::fs::remove_file(&beside).unwrap();
        await_content(&id, "empty.txt", &empty, soon).await;
        let saved = pages.last("saved").unwrap();
        assert_eq!(
            (saved["id"].as_str(), saved["size_bytes"].as_u64()),
            (Some(id.as_str()), Some(0)),
            "one that stays empty and alone is what was saved"
        );
        expire_save(&id);

        let request = app
            .ask(
                "SaveFile",
                "unwritten1",
                HashMap::from([("current_name", Variant::from("never.txt"))]),
            )
            .await;
        let id = dialog_id(&pages);
        post(
            &files,
            Who::Controller,
            &format!("/file-dialog/{id}/answer"),
            &json,
            r#"{"action":"save"}"#,
        )
        .await;
        assert_eq!(app.response(&request).await.0, 0);
        expire_save(&id);
        assert!(
            !dialogs_root().join(&id).exists(),
            "a save never written goes when it expires"
        );
        assert_eq!(
            get(
                &files,
                Who::Controller,
                &format!("/file-dialog/{id}/file"),
                &[]
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );

        let request = app.ask("OpenFile", "closed1", HashMap::new()).await;
        let id = dialog_id(&pages);
        app.connection
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                request.as_str(),
                Some("org.freedesktop.portal.Request"),
                "Close",
                &(),
            )
            .await
            .unwrap();
        assert_eq!(app.response(&request).await, (1, Vec::new()));
        assert!(
            !dialogs_root().join(&id).exists(),
            "a cancelled dialog's folder goes"
        );

        let in_session = root.canonicalize().unwrap().join("in session.txt");
        std::fs::write(&in_session, b"session bytes").unwrap();
        let request = app.ask("OpenFile", "session1", HashMap::new()).await;
        let id = dialog_id(&pages);
        let answer = format!("/file-dialog/{id}/answer");
        let beside = in_session.parent().unwrap().with_extension("beside.txt");
        std::fs::write(&beside, b"outside the folder").unwrap();
        let escape = format!(
            r#"{{"action":"open","session":["../{}"]}}"#,
            beside.file_name().unwrap().to_string_lossy()
        );
        assert_eq!(
            post(&files, Who::Controller, &answer, &json, &escape).await,
            StatusCode::BAD_REQUEST,
            "a session file is one under the file manager's folder"
        );
        std::fs::remove_file(&beside).unwrap();
        assert_eq!(
            post(
                &files,
                Who::Controller,
                &answer,
                &json,
                r#"{"action":"open","session":["in session.txt"]}"#
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            app.response(&request).await,
            (0, vec![file_uri(&in_session)]),
            "an open hands the application the session's file itself"
        );
        assert!(
            !dialogs_root().join(&id).exists(),
            "and needs no folder of its own"
        );

        let request = app
            .ask(
                "SaveFile",
                "session2",
                HashMap::from([("current_name", Variant::from("proposed.txt"))]),
            )
            .await;
        let id = dialog_id(&pages);
        let answer = format!("/file-dialog/{id}/answer");
        assert_eq!(
            post(
                &files,
                Who::Controller,
                &answer,
                &json,
                r#"{"action":"save","session":"","name":"a/b.txt"}"#
            )
            .await,
            StatusCode::BAD_REQUEST,
            "a save names one file"
        );
        assert_eq!(
            post(
                &files,
                Who::Controller,
                &answer,
                &json,
                r#"{"action":"save","session":"","name":"kept.txt"}"#
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            app.response(&request).await,
            (0, vec![file_uri(&in_session.with_file_name("kept.txt"))]),
            "a save into the session gets the path picked there"
        );
        assert!(
            !BROKER.lock().saving.contains_key(&id),
            "which nothing brings to the browser"
        );

        let request = app.ask("SaveFiles", "many1", HashMap::new()).await;
        assert_eq!(app.response(&request).await, (2, Vec::new()));

        pages.count.store(2, std::sync::atomic::Ordering::Relaxed);
        let request = app.ask("OpenFile", "declined1", HashMap::new()).await;
        let id = dialog_id(&pages);
        assert!(
            pending_announcements()
                .iter()
                .any(|(kind, payload)| kind == "file_dialog" && payload["id"] == id.as_str()),
            "a page that connects is told of a waiting dialog"
        );
        let version: OwnedVariant = app
            .connection
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.portal.FileChooser", "version"),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(u32::try_from(&*version).unwrap(), VERSION);
        let decline = format!("/file-dialog/{id}/answer");
        let declined = r#"{"action":"decline"}"#;
        assert_eq!(
            post(&files, Who::Controller, &decline, &json, declined).await,
            StatusCode::OK
        );
        assert!(
            BROKER.lock().waiting.contains_key(&id),
            "one page declining leaves the dialog to the other"
        );
        assert_eq!(
            post(&files, Who::Controller, &decline, &json, declined).await,
            StatusCode::OK
        );
        assert_eq!(
            app.response(&request).await,
            (1, Vec::new()),
            "every page declining cancels it"
        );

        pages.count.store(0, std::sync::atomic::Ordering::Relaxed);
        let request = app.ask("OpenFile", "nopage1", HashMap::new()).await;
        assert_eq!(
            app.response(&request).await,
            (1, Vec::new()),
            "no page to tell"
        );
    }
}
