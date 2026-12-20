/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Documents printed in the session, on their way to a browser.
//!
//! The session's print queue (named Selkies by default, configurable via `print_queue_name`) is a
//! CUPS scheduler run as this user whose backend writes each job as a PDF into the print spool. The spool is watched, every document that
//! lands whole is announced to the controller pages of the active transport, and a page
//! fetches it once through `GET /api/print/{name}`, which takes it out of the spool. The spool
//! therefore holds what no page has taken yet, and a page connecting later is told about that
//! too ([`pending`]).
//!
//! [`SpoolWatcher`] reads inotify on the spool from a thread of its own: a document renamed
//! into place or closed after being written there is whole at that event; one that only
//! appears is announced once it has sat unopened for [`SETTLE_SECONDS`], which is what tells
//! it apart from a file still being written. [`PrintQueue`] runs `cupsd` with its whole state
//! under the runtime directory, so nothing under `/etc/cups` is touched and no privilege is
//! needed; applications reach it with `CUPS_SERVER` set to its socket. The scheduler is the
//! release bundle's, run in place, where Selkies runs from one ([`crate::commands::bundle`]),
//! else a copy of the host's under the runtime directory. The queue takes PDF, which a document has
//! become by the time it reaches the backend: where the scheduler's tree has `pdftopdf`, from
//! cups-filters, every format it converts arrives through it as the host's CUPS would print
//! it, and where it has none, as in the bundle, a PDF goes to the backend as it was printed
//! ([`pdf_passthrough`]) and any other format is refused. The scheduler is asked to die with
//! this process (`PR_SET_PDEATHSIG`): one killed
//! outright would otherwise leave the scheduler holding the socket and the program for the
//! next start to trip over.
//!
//! Off Linux no CUPS scheduler runs: Windows watches the spool itself with
//! `ReadDirectoryChangesW` (`spool_win`), and elsewhere the watcher's start answers the failure
//! a Linux session that cannot watch the spool does. The queue's start reports the absence a
//! host without CUPS installed does, while the routes still hand over documents that land in
//! the spool by other means.

#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;

#[cfg(target_os = "linux")]
use nix::unistd::AccessFlags;
#[cfg(target_os = "linux")]
use std::ffi::{CString, OsStr};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use super::confine::{FileRoot, Pinned, mtime_pair};
use super::transfer::{FileServe, audited_file_response};
use super::{FilesState, RequestAuth, text};
use crate::http::auth::Grant;

/// How long a file that merely appeared in the spool is left alone before it counts as whole:
/// one moved in from elsewhere is complete at once, one being written in place is opened or
/// modified well within this.
pub const SETTLE_SECONDS: f64 = 0.5;
/// Default CUPS queue identifier when `print_queue_name` is unset or sanitizes to empty.
pub const DEFAULT_QUEUE_NAME: &str = "Selkies";
/// Default CUPS `Info` description for the default `Selkies` queue.
pub const DEFAULT_QUEUE_INFO: &str = "Selkies printer";
/// Maximum queue identifier and description length in bytes (CUPS's `< 128`-byte name check /
/// RFC 8011 `name(127)`).
const MAX_QUEUE_NAME_LEN: usize = 127;

/// The queue's PPD, as shipped (A4). Linux alone: the CUPS queue it names is the Linux
/// spool's own.
#[cfg(target_os = "linux")]
const PPD: &str = include_str!("../../assets/cups/selkies.ppd");
/// The queue's CUPS backend, written into the scheduler's private tree.
#[cfg(target_os = "linux")]
const BACKEND: &[u8] = include_bytes!("../../assets/cups/backend");

/// The print spool: `configured` when set (`~` expanded), else `selkies/print` under the XDG
/// state directory, as the server's other state is.
pub fn spool_path(configured: &str) -> PathBuf {
    let state_home = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty());
    spool_path_in(
        configured,
        state_home.as_deref(),
        &std::env::var("HOME").unwrap_or_default(),
    )
}

/// [`spool_path`] against an explicit `XDG_STATE_HOME` and `HOME`.
pub fn spool_path_in(configured: &str, state_home: Option<&str>, home: &str) -> PathBuf {
    if !configured.is_empty() {
        return crate::core::expand_user(configured);
    }
    match state_home {
        Some(state) => Path::new(state).join("selkies").join("print"),
        None => Path::new(home).join(".local/state/selkies/print"),
    }
}

/// `name` when it names a document in the spool, else `None`: a path, a hidden or partial
/// file, or anything that is not a PDF is refused. Off Linux the backslash is a path
/// separator too, so a name holding one is a path there and refused with the slashes.
pub fn document_name(name: &str) -> Option<&str> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') || name.contains('\0') {
        return None;
    }
    #[cfg(not(target_os = "linux"))]
    if name.contains('\\') {
        return None;
    }
    name.to_lowercase().ends_with(".pdf").then_some(name)
}

/// Every document still in the spool with its size, oldest first.
pub fn pending(spool: &Path) -> Vec<(String, u64)> {
    let Ok(listing) = std::fs::read_dir(spool) else {
        return Vec::new();
    };
    let mut entries: Vec<(i128, String, u64)> = listing
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            document_name(&name)?;
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let (secs, nsec) = mtime_pair(&meta);
            let mtime = i128::from(secs) * 1_000_000_000 + i128::from(nsec);
            Some((mtime, name, meta.len()))
        })
        .collect();
    entries.sort();
    entries
        .into_iter()
        .map(|(_, name, size)| (name, size))
        .collect()
}

/// `ppd` taking a PDF as it was printed, for a scheduler with no `pdftopdf` to turn one into the
/// `application/vnd.cups-pdf` the queue otherwise takes: the line goes beside the queue's own
/// filter line, which CUPS reads as two inputs the printer accepts.
pub fn pdf_passthrough(ppd: &str) -> String {
    const LINE: &str = "*cupsFilter: \"application/pdf 0 -\"";
    if ppd.contains(LINE) {
        return ppd.to_string();
    }
    let mut out = String::with_capacity(ppd.len() + LINE.len() + 1);
    let mut added = false;
    for line in ppd.lines() {
        out.push_str(line);
        out.push('\n');
        if !added && line.starts_with("*cupsFilter:") {
            out.push_str(LINE);
            out.push('\n');
            added = true;
        }
    }
    if !added {
        out.push_str(LINE);
        out.push('\n');
    }
    out
}

/// `ppd` with its default paper set to `requested`, and the size it now defaults to, or
/// `None` where `requested` names no size the PPD offers.
///
/// `requested` is a paper name as libpaper's `PAPERSIZE` gives it (`letter`, `a4`), matched
/// against the PPD's sizes ignoring case. Only that explicit choice moves the default: a
/// host's `/etc/papersize` and locale are left unread, because a container image sets both as
/// an accident of its build rather than for the person printing, so following them would
/// change the page for users nobody asked about.
pub fn default_paper(ppd: &str, requested: &str) -> (String, Option<String>) {
    let sizes = regex::Regex::new(r"(?m)^\*PageSize (\w+)/").expect("static pattern");
    let wanted = requested.trim().to_lowercase();
    let size = sizes
        .captures_iter(ppd)
        .map(|c| c[1].to_string())
        .find(|s| s.to_lowercase() == wanted);
    let Some(size) = size else {
        return (ppd.to_string(), None);
    };
    let defaults = regex::Regex::new(
        r"(?m)^(\*Default(?:PageSize|PageRegion|ImageableArea|PaperDimension):) \S+",
    )
    .expect("static pattern");
    let text = defaults
        .replace_all(ppd, |c: &regex::Captures| format!("{} {size}", &c[1]))
        .into_owned();
    (text, Some(size))
}

/// What the watcher tells its owner: a document landed whole in the spool.
pub type OnDocument = Arc<dyn Fn(&str, u64) + Send + Sync>;

/// Announces each document that lands whole in the spool (module docs).
#[cfg(target_os = "linux")]
pub struct SpoolWatcher {
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    task: tokio::task::JoinHandle<()>,
}

/// The inotify events the watcher reads: a name created, moved in, opened, modified, or
/// closed after writing.
#[cfg(target_os = "linux")]
const WATCH_MASK: u32 =
    libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_OPEN | libc::IN_MODIFY | libc::IN_CLOSE_WRITE;

#[cfg(target_os = "linux")]
impl SpoolWatcher {
    /// Watch `spool`, creating it where missing, and call `on_document` for each whole file
    /// whose name `accepts` takes; fails where inotify cannot watch the directory.
    #[expect(
        clippy::disallowed_methods,
        reason = "the print spool the settings name"
    )]
    pub fn start(
        spool: PathBuf,
        accepts: fn(&str) -> bool,
        on_document: OnDocument,
    ) -> std::io::Result<SpoolWatcher> {
        std::fs::create_dir_all(&spool)?;
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let c_spool = CString::new(spool.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "spool path holds a NUL")
        })?;
        if unsafe { libc::inotify_add_watch(fd, c_spool.as_ptr(), WATCH_MASK) } < 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<(u32, String)>();
        let reader = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("selkies-spool".into())
                .spawn(move || read_events(fd, &stop, &tx))?
        };
        let task = tokio::spawn(announce_loop(rx, spool, accepts, on_document));
        Ok(SpoolWatcher {
            stop,
            reader: Some(reader),
            task,
        })
    }

    /// Stop watching; the reader thread ends within its poll interval.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.task.abort();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for SpoolWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.task.abort();
    }
}

/// The reader thread: poll the inotify descriptor, parse each event into its mask and name,
/// and send them on; closes the descriptor when told to stop or when the receiver is gone.
#[cfg(target_os = "linux")]
fn read_events(fd: i32, stop: &AtomicBool, tx: &tokio::sync::mpsc::UnboundedSender<(u32, String)>) {
    let mut buf = vec![0u8; 64 * 1024];
    while !stop.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 200) };
        if ready <= 0 {
            continue;
        }
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            continue;
        }
        let mut offset = 0usize;
        let header = std::mem::size_of::<libc::inotify_event>();
        while offset + header <= n as usize {
            let event: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
            let name_start = offset + header;
            let name_end = (name_start + event.len as usize).min(n as usize);
            let name_bytes = &buf[name_start..name_end];
            let name = name_bytes
                .iter()
                .position(|b| *b == 0)
                .map_or(name_bytes, |nul| &name_bytes[..nul]);
            let name = String::from_utf8_lossy(name).into_owned();
            if !name.is_empty() && tx.send((event.mask, name)).is_err() {
                unsafe { libc::close(fd) };
                return;
            }
            offset = name_end;
        }
    }
    unsafe { libc::close(fd) };
}

/// The announcing task: a document moved in or closed after writing is announced at once; one
/// merely created is announced after [`SETTLE_SECONDS`] unless it is opened or modified first.
#[cfg(target_os = "linux")]
async fn announce_loop(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<(u32, String)>,
    spool: PathBuf,
    accepts: fn(&str) -> bool,
    on_document: OnDocument,
) {
    let mut settling: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
    while let Some((mask, name)) = rx.recv().await {
        if mask & libc::IN_ISDIR != 0 || !accepts(&name) {
            continue;
        }
        if let Some(timer) = settling.remove(&name) {
            timer.abort();
        }
        if mask & (libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE) != 0 {
            announce(&spool, &name, &on_document);
        } else if mask & libc::IN_CREATE != 0 {
            let (spool, on_document, settled_name) =
                (spool.clone(), on_document.clone(), name.clone());
            let timer = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(SETTLE_SECONDS)).await;
                announce(&spool, &settled_name, &on_document);
            });
            settling.insert(name, timer.abort_handle());
        }
    }
}

/// Announce `name` where it is still in the spool.
#[cfg(target_os = "linux")]
fn announce(spool: &Path, name: &str, on_document: &OnDocument) {
    let Ok(meta) = std::fs::metadata(spool.join(name)) else {
        return;
    };
    on_document(name, meta.len());
}

/// The native Windows spool watcher, with the same whole-document contract as inotify.
#[cfg(target_os = "windows")]
pub struct SpoolWatcher {
    inner: super::spool_win::Watcher,
}

#[cfg(target_os = "windows")]
impl SpoolWatcher {
    /// Watch the spool directory for whole documents a virtual printer wrote there.
    pub fn start(
        spool: PathBuf,
        accepts: fn(&str) -> bool,
        on_document: OnDocument,
    ) -> std::io::Result<SpoolWatcher> {
        let filtered: OnDocument = Arc::new(move |name: &str, size: u64| {
            if accepts(name) {
                on_document(name, size);
            }
        });
        super::spool_win::Watcher::start(spool, filtered).map(|inner| SpoolWatcher { inner })
    }

    /// Stop the watcher and join its reader thread.
    pub fn stop(&mut self) {
        self.inner.stop();
    }
}

/// The watcher where no directory-change events are implemented (module docs).
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub struct SpoolWatcher;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl SpoolWatcher {
    /// Report that this host has no spool watcher.
    pub fn start(
        _spool: PathBuf,
        _accepts: fn(&str) -> bool,
        _on_document: OnDocument,
    ) -> std::io::Result<SpoolWatcher> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no spool watcher is wired for this OS",
        ))
    }

    /// There is no watcher to stop.
    pub fn stop(&mut self) {}
}

/// The refusals every caller meets before its role is read: printing off, then another
/// site's page.
fn refused_before_role(state: &FilesState, request: &Request) -> Option<Response> {
    if !state.config.printing_enabled {
        return Some(text(StatusCode::FORBIDDEN, "Forbidden: printing disabled"));
    }
    if RequestAuth::of(request.extensions()).fetched_cross_site(request.headers()) {
        log::warn!(
            target: "printing",
            "Refused a printed document to another site's page (Origin {:?})",
            request.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("")
        );
        return Some(text(StatusCode::FORBIDDEN, "Forbidden origin"));
    }
    None
}

/// What a viewer is answered: the refusals a controller would meet first, then the viewer's.
pub async fn refuse_viewer(State(state): State<Arc<FilesState>>, request: Request) -> Response {
    refused_before_role(&state, &request).unwrap_or_else(|| {
        text(
            StatusCode::FORBIDDEN,
            "View-only credentials cannot take printed documents",
        )
    })
}

/// `GET /api/print/{name}`: hand a printed document to the page that prints it, and take it
/// out of the spool once it went out whole, both through the descriptor that pinned it.
/// Refused to view-only credentials, since printing is the session owner's act, and to another
/// site's page, which would take the document out of the spool with the session's cached login.
pub async fn handle_print_document(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
    axum::extract::Path(name): axum::extract::Path<String>,
    request: Request,
) -> Response {
    if let Some(refused) = refused_before_role(&state, &request) {
        return refused;
    }
    let spool = FileRoot::new(state.print_spool.clone());
    let Some(full) = document_name(&name)
        .and_then(|name| spool.resolve_name(name))
        .and_then(|full| spool.pin(&full).ok())
        .filter(Pinned::is_file)
    else {
        return text(StatusCode::NOT_FOUND, "No such document");
    };
    let serve = FileServe {
        path: &full,
        served_name: &name,
        event: "print.document",
        remove: true,
        extra: vec![(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("inline"),
        )],
    };
    audited_file_response(&state, request.method(), request.headers(), serve).await
}

/// The first `name` in an absolute directory of the `:`-separated `path` the caller may
/// `access` with `mode`: a file, never a directory ([`crate::core::find_on_search_path`]).
#[cfg(target_os = "linux")]
fn which_in(path: &str, name: &str, mode: AccessFlags) -> Option<PathBuf> {
    crate::core::find_on_search_path(OsStr::new(path), name, |candidate, metadata| {
        metadata.is_file() && nix::unistd::access(candidate, mode).is_ok()
    })
}

/// Truncate `s` to at most `max_bytes` bytes on a UTF-8 character boundary.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Escape a directive value for CUPS `printers.conf` (matching `cupsFilePutConf`: `cupsFileGetConf`
/// treats unescaped `#` as an inline comment to end of line and strips only a `\` immediately
/// before `#`, leaving `\\` and `\n` literal).
#[cfg(target_os = "linux")]
fn escape_cups_conf_value(value: &str) -> String {
    value.replace('#', "\\#")
}

/// Derive `(queue_name, info)` for CUPS `printers.conf` and `ppd/<queue_name>.ppd` from the
/// configured `print_queue_name`.
///
/// The `Info` description strips control characters and collapses whitespace into single spaces so
/// it stays on one directive line while preserving spaces and non-ASCII labels that print dialogs
/// display. The CUPS queue identifier keeps only ASCII letters, digits, `-`, and `_` (turning runs
/// of whitespace or `-` into a single `-` and trimming leading/trailing `-`), capped to CUPS's
/// 127-byte name limit, so it can carry neither spaces nor path/directive metacharacters. An empty
/// description falls back to `("Selkies", "Selkies printer")`, the literal `"Selkies"` keeps
/// `"Selkies printer"` as its description, and a description whose identifier sanitizes to empty
/// falls back to `"Selkies"` for the queue while keeping the cleaned description.
pub fn queue_names(configured: &str) -> (String, String) {
    let cleaned: String = configured
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let info: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let info = truncate_utf8(&info, MAX_QUEUE_NAME_LEN).trim().to_string();
    if info.is_empty() {
        return (DEFAULT_QUEUE_NAME.into(), DEFAULT_QUEUE_INFO.into());
    }

    // `info` is already <= MAX_QUEUE_NAME_LEN bytes and each char pushes at most one ASCII byte.
    let mut queue = String::with_capacity(info.len());
    let mut prev_dash = false;
    for c in info.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            queue.push(c);
            prev_dash = false;
        } else if (c == '-' || c.is_whitespace()) && !queue.is_empty() && !prev_dash {
            queue.push('-');
            prev_dash = true;
        }
    }
    let queue = queue.trim_matches('-').to_string();
    let queue = if queue.is_empty() {
        DEFAULT_QUEUE_NAME.to_string()
    } else {
        queue
    };
    let info = if info == DEFAULT_QUEUE_NAME {
        DEFAULT_QUEUE_INFO.to_string()
    } else {
        info
    };
    (queue, info)
}

/// The session's print queue (module docs).
#[cfg(target_os = "linux")]
pub struct PrintQueue {
    /// The scheduler's state root.
    pub root: PathBuf,
    /// The socket applications print to.
    pub socket: PathBuf,
    /// Where the backend writes finished jobs.
    pub spool: PathBuf,
    /// The CUPS queue identifier (sanitized; no spaces or path separators).
    pub name: String,
    /// The CUPS `Info` description shown in print dialogs.
    pub info: String,
    /// The paper the queue defaults to.
    pub paper: String,
    process: Option<tokio::process::Child>,
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "the scheduler's own tree under the runtime directory, and the scheduler it runs"
)]
impl PrintQueue {
    /// Where the scheduler is looked for, beyond `PATH`: the sbin directories a session's
    /// `PATH` usually leaves out.
    pub const SEARCH_PATH: &'static str = ":/usr/sbin:/usr/local/sbin";

    /// A queue spooling to `spool`, its state under `$XDG_RUNTIME_DIR/selkies-cups`, or
    /// `selkies-cups-<uid>` in the temporary directory without a runtime directory.
    pub fn new(spool: PathBuf) -> Self {
        let runtime = std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|r| !r.is_empty());
        Self::with_root(
            spool,
            Self::state_root(runtime.as_deref(), &std::env::temp_dir()),
        )
    }

    /// The state root for a runtime directory, or for the temporary directory without one.
    pub fn state_root(runtime_dir: Option<&str>, temp_dir: &Path) -> PathBuf {
        match runtime_dir {
            Some(runtime) => Path::new(runtime).join("selkies-cups"),
            None => temp_dir.join(format!("selkies-cups-{}", nix::unistd::getuid().as_raw())),
        }
    }

    /// A queue with its state under `root`.
    pub fn with_root(spool: PathBuf, root: PathBuf) -> Self {
        PrintQueue {
            socket: root.join("cups.sock"),
            root,
            spool,
            name: DEFAULT_QUEUE_NAME.into(),
            info: DEFAULT_QUEUE_INFO.into(),
            paper: "A4".into(),
            process: None,
        }
    }

    /// Set the queue's CUPS name and `Info` description from `configured` ([`queue_names`]).
    pub fn with_name(mut self, configured: &str) -> Self {
        let (name, info) = queue_names(configured);
        self.name = name;
        self.info = info;
        self
    }

    /// `(cupsd, server bin, data dir)` of the release bundle's CUPS, else of the installed
    /// one, or `None`.
    pub fn programs() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let bundled = crate::commands::bundle::Bundle::locate()
            .map(|b| format!("{}:", b.libexec().join("cups/sbin").display()))
            .unwrap_or_default();
        Self::programs_on(&format!(
            "{bundled}{}{}",
            std::env::var("PATH").unwrap_or_default(),
            Self::SEARCH_PATH
        ))
    }

    /// Whether the scheduler at `cupsd` runs where it is: the one under `bundle`, the release
    /// bundle's `libexec`. No distribution confines that path, and the program finds the
    /// libraries the bundle carries only relative to where it stands.
    fn runs_in_place(cupsd: &Path, bundle: Option<&Path>) -> bool {
        bundle.is_some_and(|libexec| cupsd.starts_with(libexec))
    }

    /// [`PrintQueue::programs`] over an explicit search path.
    pub fn programs_on(path: &str) -> Option<(PathBuf, PathBuf, PathBuf)> {
        let cupsd = which_in(path, "cupsd", AccessFlags::X_OK)?;
        let prefix = std::fs::canonicalize(&cupsd)
            .ok()?
            .parent()?
            .parent()?
            .to_path_buf();
        for lib in ["lib", "lib64", "libexec"] {
            let server_bin = prefix.join(lib).join("cups");
            if server_bin.join("daemon/cups-exec").is_file() && server_bin.join("filter").is_dir() {
                return Some((cupsd, server_bin, prefix.join("share/cups")));
            }
        }
        None
    }

    /// `(path, mode)` of a `cupsd` on the search path that this user can neither read nor
    /// run, which [`PrintQueue::programs`] passes over, or `None`. The queue runs a copy of the
    /// program as the session user, so a scheduler installed for root alone cannot serve it
    /// however it is configured.
    pub fn locked_scheduler() -> Option<(PathBuf, u32)> {
        Self::locked_scheduler_on(&format!(
            "{}{}",
            std::env::var("PATH").unwrap_or_default(),
            Self::SEARCH_PATH
        ))
    }

    /// [`PrintQueue::locked_scheduler`] over an explicit search path.
    pub fn locked_scheduler_on(path: &str) -> Option<(PathBuf, u32)> {
        let cupsd = which_in(path, "cupsd", AccessFlags::F_OK)?;
        if nix::unistd::access(&cupsd, AccessFlags::R_OK | AccessFlags::X_OK).is_ok() {
            return None;
        }
        let mode = std::fs::metadata(&cupsd).ok()?.permissions().mode() & 0o7777;
        Some((cupsd, mode))
    }

    /// Make the state root this user's alone, or refuse it: without a runtime directory it
    /// sits in the shared temporary one under a predictable name, where another account could
    /// create it first and plant the programs and configuration the scheduler then runs as
    /// this user.
    pub fn claim_root(&self) -> std::io::Result<()> {
        match nix::unistd::mkdir(&self.root, nix::sys::stat::Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
            Err(e) => return Err(e.into()),
        }
        let st = std::fs::symlink_metadata(&self.root)?;
        if !st.is_dir() || st.uid() != nix::unistd::getuid().as_raw() || st.mode() & 0o022 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} is not a directory this user alone owns and writes",
                    self.root.display()
                ),
            ));
        }
        Ok(())
    }

    /// Lay the scheduler's tree out under the root: its directories, the links to the
    /// installed filters and daemons, the backend, the PPD on the requested paper, and the
    /// configuration naming them.
    fn prepare(&mut self, server_bin: &Path, data_dir: &Path) -> std::io::Result<()> {
        self.claim_root()?;
        for sub in ["ppd", "state", "cache", "spool", "tmp", "bin/backend"] {
            std::fs::create_dir_all(self.root.join(sub))?;
        }
        std::fs::create_dir_all(&self.spool)?;
        for sub in ["filter", "daemon"] {
            let link = self.root.join("bin").join(sub);
            if std::fs::symlink_metadata(&link)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                std::fs::remove_file(&link)?;
            }
            std::os::unix::fs::symlink(server_bin.join(sub), &link)?;
        }
        let backend = self.root.join("bin/backend/selkies");
        std::fs::write(&backend, BACKEND)?;
        std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o755))?;
        let requested = std::env::var("PAPERSIZE").unwrap_or_default();
        let (ppd, size) = default_paper(PPD, &requested);
        let ppd = if server_bin.join("filter/pdftopdf").exists() {
            ppd
        } else {
            pdf_passthrough(&ppd)
        };
        if !requested.is_empty() && size.is_none() {
            log::warn!(target: "printing", "PAPERSIZE={requested} names no size the {} queue offers; it stays on A4", self.name);
        }
        self.paper = size.unwrap_or_else(|| "A4".into());
        let ppd_dir = self.root.join("ppd");
        let ppd_meta = std::fs::symlink_metadata(&ppd_dir)?;
        if !ppd_meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is not a real directory", ppd_dir.display()),
            ));
        }
        if let Ok(entries) = std::fs::read_dir(&ppd_dir) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "ppd")
                    && entry.file_type().is_ok_and(|t| !t.is_dir())
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let staged_ppd = ppd_dir.join(format!(".{}.ppd.new", self.name));
        let target_ppd = ppd_dir.join(format!("{}.ppd", self.name));
        std::fs::write(&staged_ppd, ppd)?;
        std::fs::rename(&staged_ppd, &target_ppd)?;
        let root = self.root.display();
        let files_conf = format!(
            "ServerRoot {root}\nServerBin {root}/bin\nDataDir {}\nStateDir {root}/state\nCacheDir {root}/cache\nRequestRoot {root}/spool\nTempDir {root}/tmp\nLogFileGroup {}\nAccessLog {root}/access.log\nPageLog {root}/page.log\nErrorLog {root}/error.log\n",
            data_dir.display(),
            nix::unistd::getgid().as_raw()
        );
        let cupsd_conf = format!(
            "Listen {}\nLogLevel warn\nBrowsing Off\nWebInterface No\n",
            self.socket.display()
        );
        let printers_conf = format!(
            "<DefaultPrinter {}>\nInfo {}\nLocation In the browser\nDeviceURI selkies:{}\nState Idle\nAccepting Yes\nShared No\nJobSheets none none\nErrorPolicy retry-job\n</DefaultPrinter>\n",
            self.name,
            escape_cups_conf_value(&self.info),
            self.spool.display()
        );
        std::fs::write(self.root.join("cups-files.conf"), files_conf)?;
        std::fs::write(self.root.join("cupsd.conf"), cupsd_conf)?;
        std::fs::write(self.root.join("printers.conf"), printers_conf)?;
        if self.socket.exists() {
            std::fs::remove_file(&self.socket)?;
        }
        Ok(())
    }

    /// Start the scheduler; `false` where CUPS is not installed or the queue did not come up.
    ///
    /// A host's scheduler runs as a copy of the program: a distribution confines the system
    /// scheduler, by its path, to the system's directories and backends, which a queue under
    /// the runtime directory has neither of. The copy is renamed into place, which a scheduler
    /// still running the old copy (left by a server that died without stopping it) never
    /// blocks the way writing over its program would. The bundle's runs in place
    /// ([`PrintQueue::runs_in_place`]).
    pub async fn start(&mut self) -> bool {
        let Some((cupsd, server_bin, data_dir)) = Self::programs() else {
            match Self::locked_scheduler() {
                Some((path, mode)) => log::warn!(
                    target: "printing",
                    "No print queue: {} is mode {mode:o}, which this user can neither read nor run; a Selkies queue needs the scheduler readable (Arch's cups package installs it for root alone)",
                    path.display()
                ),
                None => log::info!(
                    target: "printing",
                    "No CUPS scheduler on this host: documents printed into the spool are still handed over, but there is no Selkies queue to print to (cups-daemon and cups-filters provide one)"
                ),
            }
            return false;
        };
        let bundle = crate::commands::bundle::Bundle::locate().map(|b| b.libexec());
        let in_place = Self::runs_in_place(&cupsd, bundle.as_deref());
        let program = if in_place {
            cupsd.clone()
        } else {
            self.root.join("cupsd")
        };
        let staged = self.root.join("cupsd.new");
        let prepared = async {
            self.prepare(&server_bin, &data_dir)?;
            if !in_place {
                tokio::fs::copy(&cupsd, &staged).await?;
                tokio::fs::rename(&staged, &program).await?;
            }
            Ok::<(), std::io::Error>(())
        }
        .await;
        if let Err(e) = prepared {
            log::warn!(target: "printing", "No print queue: cannot set the scheduler up under {}: {e}", self.root.display());
            return false;
        }
        let args = [
            OsStr::new("-f"),
            OsStr::new("-c"),
            self.root.join("cupsd.conf").as_os_str(),
            OsStr::new("-s"),
            self.root.join("cups-files.conf").as_os_str(),
        ]
        .map(|a| a.to_os_string());
        let spawn = |exe: &Path| {
            let mut command = tokio::process::Command::new(exe);
            command
                .args(&args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            unsafe {
                command.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
                    Ok(())
                });
            }
            command.spawn()
        };
        let child = match spawn(&program) {
            Ok(child) => child,
            Err(_) => match spawn(&cupsd) {
                Ok(child) => child,
                Err(e) => {
                    log::warn!(target: "printing", "No print queue: the scheduler did not start: {e}");
                    return false;
                }
            },
        };
        self.process = Some(child);
        for _ in 0..100 {
            let exited = self
                .process
                .as_mut()
                .is_some_and(|c| matches!(c.try_wait(), Ok(Some(_))));
            if self.socket.exists() || exited {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !self.socket.exists() {
            log::warn!(
                target: "printing",
                "The print queue did not come up; its log is {}",
                self.root.join("error.log").display()
            );
            self.stop().await;
            return false;
        }
        log::info!(
            target: "printing",
            "Print queue {} listening on {}, spooling to {}, on {} paper",
            self.name, self.socket.display(), self.spool.display(), self.paper
        );
        true
    }

    /// End the scheduler: `SIGTERM`, then `SIGKILL` after five seconds.
    pub async fn stop(&mut self) {
        let Some(mut child) = self.process.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Some(pid) = child.id() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        if tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
    }
}

/// The queue where no CUPS scheduler runs (module docs): a start reports the absence a host
/// without CUPS installed does, one line telling the story, and no job is ever scheduled.
#[cfg(not(target_os = "linux"))]
pub struct PrintQueue;

#[cfg(not(target_os = "linux"))]
impl PrintQueue {
    /// A queue spooling to `spool`; nothing runs until a start, and no start starts anything.
    pub fn new(_spool: PathBuf) -> Self {
        PrintQueue
    }

    /// The configured queue name, ignored where no CUPS scheduler runs.
    pub fn with_name(self, _configured: &str) -> Self {
        self
    }

    /// Start; always reports that no scheduler runs, one line telling the story, the answer a
    /// host without CUPS installed gets.
    pub async fn start(&mut self) -> bool {
        log::info!(
            target: "printing",
            "No CUPS scheduler on this OS: documents printed into the spool are still handed over, but there is no Selkies queue to print to"
        );
        false
    }

    /// Nothing was started, so there is nothing to stop.
    pub async fn stop(&mut self) {}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    //! CUPS, its PPD files, and its process protocol are Linux's print path.
    //!
    //! Names, the spool's place, the paper, pending documents, the watcher, the scheduler's
    //! discovery, and the state root's claim.

    use super::*;
    #[cfg(target_os = "linux")]
    use parking_lot::Mutex;

    #[test]
    fn a_scheduler_without_pdftopdf_takes_pdf_as_it_was_printed() {
        let ppd = pdf_passthrough(PPD);
        let filters: Vec<&str> = ppd
            .lines()
            .filter(|l| l.starts_with("*cupsFilter"))
            .collect();
        assert_eq!(
            filters,
            [
                "*cupsFilter: \"application/vnd.cups-pdf 0 -\"",
                "*cupsFilter: \"application/pdf 0 -\""
            ]
        );
        assert_eq!(pdf_passthrough(&ppd), ppd, "the line is added once");
    }

    fn scratch() -> PathBuf {
        super::super::testing::scratch("selkies-printing")
    }

    #[test]
    fn document_names() {
        assert_eq!(document_name("Report (2).pdf"), Some("Report (2).pdf"));
        assert_eq!(
            document_name("scan.PDF"),
            Some("scan.PDF"),
            "case of the suffix does not matter"
        );
        for bad in [
            "../x.pdf",
            "sub/x.pdf",
            ".hidden.pdf",
            ".3.part",
            "notes.txt",
            "x\0.pdf",
            "",
        ] {
            assert_eq!(document_name(bad), None, "{bad:?} is not a document");
        }
    }

    #[test]
    fn the_spool_lives_under_the_state_directory() {
        let root = scratch();
        let state = root.to_str().unwrap();
        assert_eq!(
            spool_path_in("", Some(state), "/home/u"),
            root.join("selkies/print")
        );
        assert_eq!(
            spool_path_in("", None, "/home/u"),
            PathBuf::from("/home/u/.local/state/selkies/print")
        );
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            spool_path_in("~/prints", None, &home),
            PathBuf::from(format!("{home}/prints"))
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn defaults(text: &str) -> Vec<String> {
        regex::Regex::new(
            r"(?m)^\*Default(?:PageSize|PageRegion|ImageableArea|PaperDimension): (\S+)",
        )
        .unwrap()
        .captures_iter(text)
        .map(|c| c[1].to_string())
        .collect()
    }

    #[test]
    fn the_paper_follows_an_explicit_papersize_alone() {
        assert_eq!(
            defaults(PPD),
            vec!["A4"; 4],
            "the shipped queue defaults to A4"
        );
        for requested in ["b5", "letterish"] {
            assert_eq!(default_paper(PPD, requested), (PPD.to_string(), None));
        }
        let (text, size) = default_paper(PPD, "LETTER");
        assert_eq!(size.as_deref(), Some("Letter"));
        assert_eq!(defaults(&text), vec!["Letter"; 4]);
    }

    #[test]
    fn pending_lists_documents_oldest_first() {
        let spool = scratch();
        for (name, delay) in [
            ("second.pdf", 2),
            ("first.pdf", 0),
            ("skip.txt", 0),
            (".part", 0),
        ] {
            let path = spool.join(name);
            std::fs::write(&path, b"%PDF%PDF%PDF").unwrap();
            let when = std::time::SystemTime::now() + Duration::from_secs(delay);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        assert_eq!(
            pending(&spool),
            vec![
                ("first.pdf".to_string(), 12),
                ("second.pdf".to_string(), 12)
            ]
        );
        assert_eq!(
            pending(&spool.join("none")),
            vec![],
            "a missing spool is empty"
        );
        std::fs::remove_dir_all(&spool).unwrap();
    }

    /// The watcher reads inotify; the scheduler cases read the Unix file mode.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_watcher_announces_whole_documents_once() {
        let root = scratch();
        let (spool, elsewhere) = (root.join("spool"), root.join("elsewhere"));
        std::fs::create_dir_all(&elsewhere).unwrap();
        let seen: Arc<Mutex<Vec<(String, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut watcher = SpoolWatcher::start(
            spool.clone(),
            |name| document_name(name).is_some(),
            Arc::new(move |name: &str, size| sink.lock().push((name.into(), size))),
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let settled = |count: usize| {
            let seen = seen.clone();
            async move {
                for _ in 0..60 {
                    if seen.lock().len() >= count {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                tokio::time::sleep(Duration::from_secs_f64(SETTLE_SECONDS + 0.3)).await;
                seen.lock().clone()
            }
        };

        std::fs::write(spool.join(".7.part"), vec![b'x'; 400]).unwrap();
        std::fs::rename(spool.join(".7.part"), spool.join("renamed.pdf")).unwrap();
        assert_eq!(
            settled(1).await,
            vec![("renamed.pdf".to_string(), 400)],
            "renamed into place: once, whole"
        );

        seen.lock().clear();
        {
            use std::io::Write;
            let mut f = std::fs::File::create(spool.join("written.pdf")).unwrap();
            f.write_all(b"%PDF").unwrap();
            f.flush().unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            f.write_all(&vec![b'x'; 1000]).unwrap();
        }
        assert_eq!(
            settled(1).await,
            vec![("written.pdf".to_string(), 1004)],
            "written in place: once, final size"
        );

        seen.lock().clear();
        std::fs::write(elsewhere.join("moved.pdf"), vec![b'x'; 1200]).unwrap();
        std::fs::rename(elsewhere.join("moved.pdf"), spool.join("moved.pdf")).unwrap();
        assert_eq!(
            settled(1).await,
            vec![("moved.pdf".to_string(), 1200)],
            "moved in from another directory"
        );

        seen.lock().clear();
        std::fs::write(spool.join("notes.txt"), b"text").unwrap();
        std::fs::write(spool.join(".hidden.pdf"), b"%PDF").unwrap();
        assert_eq!(
            settled(1).await,
            vec![],
            "other files and hidden ones are not announced"
        );
        watcher.stop();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The bundle's scheduler runs where it stands; a host's is copied, beside a bundle or not.
    #[test]
    fn only_the_bundles_scheduler_runs_in_place() {
        let bundle = Path::new("/opt/selkies-2.4.0/libexec/selkies");
        let bundled = bundle.join("cups/sbin/cupsd");
        let host = Path::new("/usr/sbin/cupsd");
        assert!(PrintQueue::runs_in_place(&bundled, Some(bundle)));
        assert!(!PrintQueue::runs_in_place(host, Some(bundle)));
        assert!(!PrintQueue::runs_in_place(host, None));
        assert!(!PrintQueue::runs_in_place(
            Path::new("/opt/selkies-2.4.0/libexec/selkies-other/cups/sbin/cupsd"),
            Some(bundle)
        ));
    }

    #[test]
    fn a_locked_scheduler_is_named_with_its_mode() {
        let root = scratch();
        let prefix = root.join("usr");
        let cupsd = prefix.join("sbin/cupsd");
        std::fs::create_dir_all(cupsd.parent().unwrap()).unwrap();
        std::fs::write(&cupsd, b"").unwrap();
        std::fs::set_permissions(&cupsd, std::fs::Permissions::from_mode(0o000)).unwrap();
        let path = cupsd.parent().unwrap().to_str().unwrap().to_string();
        assert_eq!(
            PrintQueue::programs_on(&path),
            None,
            "a scheduler this user cannot read serves no queue"
        );
        assert_eq!(
            PrintQueue::locked_scheduler_on(&path),
            Some((cupsd.clone(), 0)),
            "and is named with its mode"
        );
        std::fs::set_permissions(&cupsd, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(prefix.join("lib/cups/daemon")).unwrap();
        std::fs::create_dir_all(prefix.join("lib/cups/filter")).unwrap();
        std::fs::write(prefix.join("lib/cups/daemon/cups-exec"), b"").unwrap();
        assert_eq!(
            PrintQueue::programs_on(&path),
            Some((cupsd, prefix.join("lib/cups"), prefix.join("share/cups"))),
            "a readable one is found with its program and data directories"
        );
        assert_eq!(
            PrintQueue::locked_scheduler_on(&path),
            None,
            "and nothing stands in its way"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_state_root_is_this_users_alone() {
        let tmp = scratch();
        let root = PrintQueue::state_root(None, &tmp);
        assert_eq!(
            root.parent(),
            Some(tmp.as_path()),
            "the state root falls back to the temporary directory"
        );
        let queue = PrintQueue::with_root(tmp.join("spool"), root.clone());
        assert!(
            queue.claim_root().is_ok(),
            "an absent root is created for this user alone"
        );
        assert_eq!(
            std::fs::symlink_metadata(&root).unwrap().mode() & 0o7777,
            0o700
        );
        assert!(
            queue.claim_root().is_ok(),
            "and taken again on the next start"
        );
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            queue.claim_root().is_err(),
            "a root others can write is refused"
        );
        std::fs::remove_dir(&root).unwrap();
        let planted = tmp.join("planted");
        std::fs::create_dir(&planted).unwrap();
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&planted, &root).unwrap();
        assert!(
            queue.claim_root().is_err(),
            "a link planted at its name is refused"
        );
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn queue_names_sanitize_for_cups_while_keeping_display_info() {
        let cases = [
            ("Selkies", "Selkies", "Selkies printer"),
            ("", "Selkies", "Selkies printer"),
            ("   \n\t  ", "Selkies", "Selkies printer"),
            ("Local printer", "Local-printer", "Local printer"),
            ("  Choose   printer  ", "Choose-printer", "Choose printer"),
            ("Office_Printer 2", "Office_Printer-2", "Office_Printer 2"),
            ("selkies", "selkies", "selkies"),
            ("Selkies printer", "Selkies-printer", "Selkies printer"),
            ("Local-printer", "Local-printer", "Local-printer"),
            ("My_Printer", "My_Printer", "My_Printer"),
            ("Foo / Bar", "Foo-Bar", "Foo / Bar"),
            ("A---B", "A-B", "A---B"),
            ("_foo_", "_foo_", "_foo_"),
            ("---", "Selkies", "---"),
            ("___", "___", "___"),
            ("123", "123", "123"),
            ("Printer #1", "Printer-1", "Printer #1"),
            (
                "Local\nDeviceURI file:/tmp/pwn",
                "Local-DeviceURI-filetmppwn",
                "Local DeviceURI file:/tmp/pwn",
            ),
            ("../../../..", "Selkies", "../../../.."),
            ("ローカルプリンター", "Selkies", "ローカルプリンター"),
        ];
        for (input, want_queue, want_info) in cases {
            assert_eq!(
                queue_names(input),
                (want_queue.into(), want_info.into()),
                "input {input:?}"
            );
        }

        for (raw, escaped) in [
            ("Printer #1", r"Printer \#1"),
            ("#1 Printer", r"\#1 Printer"),
            (r"a\#b", r"a\\#b"),
            (r"a\nb", r"a\nb"),
        ] {
            assert_eq!(escape_cups_conf_value(raw), escaped, "raw {raw:?}");
        }

        let (q, info) = queue_names(&"a".repeat(200));
        assert_eq!(
            (q.len(), info.len()),
            (MAX_QUEUE_NAME_LEN, MAX_QUEUE_NAME_LEN)
        );
        let (q_utf8, info_utf8) = queue_names(&"あ".repeat(50));
        assert_eq!((q_utf8.as_str(), info_utf8.len()), ("Selkies", 126));
    }

    #[test]
    fn prepare_writes_custom_queue_name_and_replaces_stale_ppd() {
        let tmp = scratch();
        let server_bin = tmp.join("server-bin");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(server_bin.join("filter")).unwrap();
        std::fs::create_dir_all(server_bin.join("daemon")).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let root = tmp.join("cups");
        let spool = tmp.join("spool");

        let mut default_q = PrintQueue::with_root(spool.clone(), root.clone());
        default_q.prepare(&server_bin, &data_dir).unwrap();
        assert!(root.join("ppd/Selkies.ppd").is_file());
        let conf = std::fs::read_to_string(root.join("printers.conf")).unwrap();
        assert!(conf.contains("<DefaultPrinter Selkies>\nInfo Selkies printer\n"));

        let mut custom_q = PrintQueue::with_root(spool.clone(), root.clone()).with_name("Local #1");
        custom_q.prepare(&server_bin, &data_dir).unwrap();
        assert!(
            !root.join("ppd/Selkies.ppd").exists(),
            "stale PPD from a previous queue name is removed"
        );
        assert!(root.join("ppd/Local-1.ppd").is_file());
        let conf = std::fs::read_to_string(root.join("printers.conf")).unwrap();
        assert!(conf.contains("<DefaultPrinter Local-1>\nInfo Local \\#1\n"));
        assert!(!conf.contains("<DefaultPrinter Selkies>"));

        // A symlinked ppd directory is refused rather than traversed.
        let elsewhere = tmp.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::remove_dir_all(root.join("ppd")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("ppd")).unwrap();
        let mut sym_q = PrintQueue::with_root(spool, root).with_name("Local printer");
        assert!(
            sym_q.prepare(&server_bin, &data_dir).is_err(),
            "a symlinked ppd directory is refused"
        );

        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
