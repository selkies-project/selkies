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
//! On Windows a printer on the driver Windows brings writes into the spool, which is looked at in
//! turns ([`super::spool`]). An administrator makes it once (`selkies printer install`), and no
//! scheduler of Selkies' own runs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;

use super::confine::{FileRoot, Pinned};
pub use super::spool::{PrintQueue, SpoolWatcher};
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

/// The print spool: `configured` when set (`~` expanded), else `print` in the state directory
/// ([`crate::core::state_dir`]), which is an empty path where there is none and nothing is spooled.
#[cfg(windows)]
pub fn spool_path(configured: &str) -> PathBuf {
    if !configured.is_empty() {
        return crate::core::expand_user(configured);
    }
    crate::core::state_dir().map_or_else(PathBuf::new, |state| state.join("print"))
}

/// The print spool: `configured` when set (`~` expanded), else `selkies/print` under the XDG
/// state directory, as the server's other state is.
#[cfg(target_os = "linux")]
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

/// `spool_path` against an explicit `XDG_STATE_HOME` and `HOME`.
#[cfg(target_os = "linux")]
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
/// file, or anything that is not a PDF is refused.
pub fn document_name(name: &str) -> Option<&str> {
    if name.is_empty()
        || name.contains(std::path::is_separator)
        || name.starts_with('.')
        || name.contains('\0')
    {
        return None;
    }
    name.to_lowercase().ends_with(".pdf").then_some(name)
}

/// Every document still in the spool with its size, oldest first.
pub fn pending(spool: &Path) -> Vec<(String, u64)> {
    let Ok(listing) = std::fs::read_dir(spool) else {
        return Vec::new();
    };
    let mut entries: Vec<(Option<std::time::SystemTime>, String, u64)> = listing
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            document_name(&name)?;
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let mtime = meta.modified().ok();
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    //! Names, the spool's place, the paper, and pending documents.

    use std::time::Duration;

    use super::super::spool::{PPD, escape_cups_conf_value};
    use super::*;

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
}
