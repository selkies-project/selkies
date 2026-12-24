/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `POST /api/upload`: a client file streamed to the file-manager directory over HTTP.
//!
//! Available in every streaming mode and not bounded by the data-channel or WebSocket
//! per-message size, so it saturates the link where the per-chunk SCTP path cannot. The
//! destination, relative to the file-manager root, arrives URL-encoded in `X-Upload-Path`.
//! Two request shapes share the route:
//!
//! - Plain: one POST carrying the whole file, no chunk headers, staged in a hidden sibling of
//!   the destination and renamed onto it when the body is complete.
//! - Chunked (the client slices files above its 64 MiB threshold so no single request body
//!   exceeds a fronting proxy's per-request cap): sequential POSTs for the same
//!   `X-Upload-Path`, each also carrying `X-Upload-Id` (an opaque client-chosen transfer id),
//!   `X-Upload-Offset` (the absolute byte offset of the slice), `X-Upload-Total` (the final
//!   size), and `X-Upload-Final: 1` on the last slice. Slices accumulate in a staging sibling
//!   that offset 0 creates and the transfer's tracking entry names; offset 0 also removes the
//!   one an abandoned transfer to the same path left, and a non-zero offset must exactly
//!   continue the tracked transfer (same id, offset equal to the bytes banked, matching staged
//!   size) or the transfer is discarded with 409. The final slice validates the accumulated
//!   size against `X-Upload-Total` and renames the staged file onto the destination
//!   atomically. Transfers idle past [`UPLOAD_PART_TTL_SECONDS`] are expired on the next
//!   chunked request.
//!
//! The write lands in a directory the confinement walked and verified
//! ([`FileRoot::open_dir_fd`](super::FileRoot::open_dir_fd)): every component down to it was
//! opened relative to the one before and verified from the descriptor it opened to, so a
//! symlink planted over an intermediate name after the request's path was validated cannot
//! redirect the body or the final rename outside the root, and `O_NOFOLLOW` on the staging
//! leaf does the same for the file itself. Windows keeps the same discipline through native
//! directory handles, handle-relative names, and no-follow opens. Other native backends without
//! one use the resolved path the string confinement verified. Both descriptor shapes carry the
//! mode of a file of this user's they replace onto the replacement
//! ([`carry_destination_mode`]) and are refused for view-only credentials. A chunked transfer
//! is tracked by its destination, so a slice for a path whose staging file another slice is
//! still writing is refused rather than interleaved.
//!
//! A page's own larger uploads take [`crate::files::upload_socket`] once one posted here wanted a
//! window past what the kernel sizes and no proxy says it is in front: its answer says so for the
//! next (`X-Upload-Credit`), unless the kernel does not count the segments out of order (before
//! Linux 5.4), by which a path that loses packets is told while a file is under way.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::confine::FileRoot;
use super::confine::WalkError;
#[cfg(target_os = "linux")]
use nix::fcntl::{AtFlags, OFlag, openat, renameat};
#[cfg(target_os = "linux")]
use nix::sys::stat::{FchmodatFlags, Mode, SFlag, fchmodat, fstatat};
#[cfg(target_os = "linux")]
use nix::unistd::{UnlinkatFlags, unlinkat};
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, OwnedFd, RawFd};
#[cfg(not(target_os = "linux"))]
type RawFd = ();

use super::confine::DirFd;
use super::pacing::{
    SmallUploads, TRANSFER_MIN_GAUGED_BYTES, UplinkGauge, monotonic, pace_gauged, segments,
};
use super::{ChunkState, FilesState, RequestAuth, json_error, strerror};
use crate::http::auth::Grant;
#[cfg(target_os = "linux")]
use crate::http::listen::ConnInfo;

/// Idle chunked transfers older than this are reaped; generous relative to one 64 MiB slice,
/// so only a transfer whose client is truly gone expires.
pub const UPLOAD_PART_TTL_SECONDS: f64 = 3600.0;
/// Hidden staging sibling an upload is renamed from, so a destination is only ever replaced by
/// a complete file.
pub const UPLOAD_STAGING_PREFIX: &str = ".selkies-upload-";
/// At most this many chunked transfers can retain directory handles on Windows.
#[cfg(target_os = "windows")]
pub const MAX_CHUNKED_UPLOADS: usize = 64;

/// A staging file name for an upload: fixed length and random rather than appended to the
/// destination basename, so a filename that is legal but sits close to the filesystem's
/// `NAME_MAX` still uploads, and another account sharing the directory cannot put a file or a
/// FIFO where the upload will open it.
pub fn staging_leaf_name() -> String {
    format!("{UPLOAD_STAGING_PREFIX}{:016x}.part", rand::random::<u64>())
}

/// Give the staged upload `staging` the permission bits of `dest`, the file it is about to
/// replace, both named relative to `dir_fd`, so re-uploading over an existing file keeps its
/// mode: an executable script stays executable and a private file stays private. A new
/// destination, one that is not a regular file, or one another account (not `euid`) owns keeps
/// the staging file's creation mode, and the set-ID and sticky bits are never carried: a file
/// another account planted under the name must not leave the upload writable by it, or a
/// set-ID program of this user's that it can run.
#[cfg(target_os = "linux")]
pub fn carry_destination_mode(dir_fd: &OwnedFd, staging: &str, dest: &str, euid: u32) {
    let Ok(st) = fstatat(dir_fd.as_fd(), dest, AtFlags::AT_SYMLINK_NOFOLLOW) else {
        return;
    };
    if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG || st.st_uid != euid
    {
        return;
    }
    let mode = Mode::from_bits_truncate(st.st_mode & 0o777);
    if let Err(e) = fchmodat(dir_fd.as_fd(), staging, mode, FchmodatFlags::FollowSymlink) {
        log::debug!(target: "server", "Could not carry the mode of {dest} onto the staged upload: {e}");
    }
}

/// Rename the complete staged upload `staging` onto `dest`, both relative to `dir_fd`, the
/// held descriptor of the directory they live in, carrying its mode over: the rename moves the
/// object the confinement opened rather than re-walking a path that could have been swapped.
#[cfg(target_os = "linux")]
pub fn finalize_upload(dir_fd: &DirFd, staging: &str, dest: &str) -> std::io::Result<()> {
    carry_destination_mode(dir_fd, staging, dest, nix::unistd::geteuid().as_raw());
    renameat(dir_fd.as_fd(), staging, dir_fd.as_fd(), dest)?;
    Ok(())
}

/// Rename the staging file through the pinned Windows parent and its native target name.
#[cfg(target_os = "windows")]
pub fn finalize_upload(dir: &DirFd, staging: &str, dest: &str) -> std::io::Result<()> {
    super::windows::finalize_upload(
        dir,
        std::ffi::OsStr::new(staging),
        std::ffi::OsStr::new(dest),
    )
}

/// Rename a staged upload by resolved path where no native directory backend exists.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn finalize_upload(dir: &DirFd, staging: &str, dest: &str) -> std::io::Result<()> {
    std::fs::rename(dir.join(staging), dir.join(dest))
}

/// Remove `leaf` under `dir_fd`, ignoring a file that is already gone or cannot go.
#[cfg(target_os = "linux")]
fn remove_quietly(dir_fd: &DirFd, leaf: &str) {
    let _ = unlinkat(dir_fd.as_fd(), leaf, UnlinkatFlags::NoRemoveDir);
}

/// Remove `leaf` from its pinned Windows parent handle.
#[cfg(target_os = "windows")]
fn remove_quietly(dir: &DirFd, leaf: &str) {
    super::windows::remove_file(dir, std::ffi::OsStr::new(leaf));
}

/// Remove `leaf` by resolved path where no native directory backend exists.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn remove_quietly(dir: &DirFd, leaf: &str) {
    let _ = std::fs::remove_file(dir.join(leaf));
}

/// Clean a Windows chunked staging file through its retained parent, off the Tokio worker.
#[cfg(target_os = "windows")]
fn discard_staging(parent: Arc<DirFd>, part: String) {
    tokio::task::spawn_blocking(move || {
        super::windows::remove_file(&parent, std::ffi::OsStr::new(&part));
    });
}

/// The staged length measured relative to the upload's held parent, or `None` when the staging
/// entry no longer has the continuation the tracking table describes.
#[cfg(target_os = "linux")]
fn staged_size(dir_fd: &DirFd, part: &str) -> Option<u64> {
    fstatat(dir_fd.as_fd(), part, AtFlags::AT_SYMLINK_NOFOLLOW)
        .ok()
        .map(|st| st.st_size as u64)
}

/// The staged length measured by opening the no-follow child through its retained Windows parent.
#[cfg(target_os = "windows")]
fn staged_size(dir: &DirFd, part: &str) -> Option<u64> {
    let file = super::windows::open_staged_file(dir, std::ffi::OsStr::new(part), true).ok()?;
    let metadata = file.metadata().ok()?;
    metadata.is_file().then_some(metadata.len())
}

/// The staged length where no native directory backend exists.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn staged_size(dir: &DirFd, part: &str) -> Option<u64> {
    std::fs::metadata(dir.join(part))
        .ok()
        .map(|metadata| metadata.len())
}

/// What a request that is dropped before it settles (its connection closed mid-body) leaves to
/// clean: its staging file and, for a chunked slice, the entry it holds busy. Dropped, it removes
/// the staging file, and a chunked entry only while that entry is still busy on this file; the
/// paths that settle leave nothing for it (a staging file finalized under its new name, an entry
/// released, discarded or done), so it does nothing after them.
pub(super) struct Unsettled<'a> {
    pub state: &'a FilesState,
    pub parent: Arc<DirFd>,
    pub leaf: String,
    pub chunked: Option<PathBuf>,
    pub armed: bool,
}

impl Unsettled<'_> {
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Unsettled<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(dest) = &self.chunked {
            let mut table = self.state.chunked.lock();
            if !table
                .get(dest)
                .is_some_and(|s| s.busy && s.part == self.leaf)
            {
                return;
            }
            table.remove(dest);
        }
        #[cfg(target_os = "windows")]
        discard_staging(self.parent.clone(), self.leaf.clone());
        #[cfg(not(target_os = "windows"))]
        remove_quietly(&self.parent, &self.leaf);
    }
}

/// Record an upload that failed or was refused, and why.
pub(super) fn record_failure(state: &FilesState, rel: &str, message: &str) {
    state.audit(
        "file.upload.error",
        json!({"filename": rel, "error": message}),
    );
}

/// Refuse the transfer, recording the attempt and why it was refused.
fn failed(state: &FilesState, rel: &str, message: &str, status: StatusCode) -> Response {
    record_failure(state, rel, message);
    json_error(status, message)
}

/// `409` for a slice that reaches a path whose staging file another slice is writing.
fn in_flight() -> Response {
    json_error(
        StatusCode::CONFLICT,
        "another chunk for this path is in flight",
    )
}

/// What a viewer's upload is answered: refused before a byte is read, and recorded as a
/// failed upload of the path it names.
pub async fn refuse_viewer(
    State(state): State<Arc<FilesState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let rel = headers.get("x-upload-path").map(|v| {
        percent_encoding::percent_decode(v.as_bytes())
            .decode_utf8_lossy()
            .into_owned()
    });
    let message = "View-only credentials cannot upload files";
    failed(
        &state,
        &rel.unwrap_or_default(),
        message,
        StatusCode::FORBIDDEN,
    )
}

/// Where an upload goes: its destination under a root, and that split into the directories down
/// to it, its leaf, and the name it is recorded by.
pub(super) struct Target {
    pub dest: PathBuf,
    dirs: Vec<String>,
    pub leaf: String,
    pub name: String,
}

impl Target {
    /// The target `rel` names under `root`, or the refusal.
    pub fn of(
        root: &FileRoot,
        enabled: bool,
        rel: &str,
    ) -> Result<Target, (StatusCode, &'static str)> {
        const INVALID: (StatusCode, &str) = (StatusCode::BAD_REQUEST, "invalid upload path");
        if !enabled {
            return Err((StatusCode::FORBIDDEN, "uploads disabled"));
        }
        let mut dirs = super::file_parts(rel).ok_or(INVALID)?;
        let mut dest = root.base().to_path_buf();
        dest.extend(&dirs);
        let name = dirs.join("/");
        let leaf = dirs.pop().ok_or(INVALID)?;
        if !root.within(&dest) || root.at_file_root(&dest) {
            return Err(INVALID);
        }
        #[cfg(target_os = "windows")]
        if super::windows::validate_leaf(std::ffi::OsStr::new(&leaf)).is_err() {
            return Err((StatusCode::BAD_REQUEST, "invalid file name"));
        }
        Ok(Target {
            dest,
            dirs,
            leaf,
            name,
        })
    }

    /// Open the directory the target is in, making what is missing of it.
    pub async fn open(&self, root: &FileRoot) -> Result<Arc<DirFd>, (StatusCode, String)> {
        let (root, dirs) = (root.clone(), self.dirs.clone());
        match tokio::task::spawn_blocking(move || root.open_dir_fd(&dirs, true)).await {
            Ok(Ok(fd)) => Ok(Arc::new(fd)),
            Ok(Err(WalkError::Escape(_))) => {
                Err((StatusCode::BAD_REQUEST, "path escape rejected".to_string()))
            }
            Ok(Err(WalkError::Io(e))) => Err((
                if cfg!(target_os = "windows") && e.kind() == std::io::ErrorKind::InvalidInput {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                format!("mkdir failed: {}", strerror(&e)),
            )),
            Err(_) => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "mkdir failed".to_string(),
            )),
        }
    }
}

/// Rename a whole upload's staging file onto its destination, or remove it and say why not.
pub(super) async fn settle(
    dir_fd: &Arc<DirFd>,
    staging: &str,
    leaf: &str,
) -> Result<(), (StatusCode, String)> {
    let (fd, staging_name, leaf_name) = (dir_fd.clone(), staging.to_string(), leaf.to_string());
    let cleanup = fd.clone();
    let cleanup_name = staging_name.clone();
    let settled = tokio::task::spawn_blocking(move || {
        finalize_upload(&fd, &staging_name, &leaf_name).inspect_err(|_| {
            remove_quietly(&fd, &staging_name);
        })
    })
    .await;
    match settled {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            let status =
                if cfg!(target_os = "windows") && e.kind() == std::io::ErrorKind::InvalidInput {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
            Err((status, format!("finalize failed: {}", strerror(&e))))
        }
        Err(e) => {
            let _ =
                tokio::task::spawn_blocking(move || remove_quietly(&cleanup, &cleanup_name)).await;
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("finalize failed: {e}"),
            ))
        }
    }
}

/// Record a finished upload.
pub(super) fn finished(state: &FilesState, name: &str, bytes: u64) {
    state.audit(
        "file.upload.end",
        json!({"filename": name, "size_bytes": bytes}),
    );
}

/// The handler (module docs).
pub async fn handle_upload(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
    request: Request,
) -> Response {
    let enabled = state.config.uploads && !state.config.file_manager_path.is_empty();
    let root = state.root.clone();
    upload_into(&state, &root, enabled, request).await
}

/// Whether a proxy says it passed the request on.
fn proxied(headers: &HeaderMap) -> bool {
    ["forwarded", "via", "x-forwarded-for", "x-real-ip"]
        .iter()
        .any(|name| headers.contains_key(*name))
}

/// Whether an upload over a connection like `socket`, opened with `headers`, may go on credit: no
/// proxy is in front, and the kernel tells the path that loses packets, where credit is let go
/// ([`Losses`](super::credit::Losses)).
fn takes_credit(headers: &HeaderMap, socket: Option<RawFd>) -> bool {
    !proxied(headers) && socket.is_some_and(|fd| segments(fd).is_some())
}

/// The answer to an upload that is through: where the receive window was `short` of what its
/// path carries, it tells the page to send the next one on credit.
fn answered(body: serde_json::Value, short: bool) -> Response {
    let mut response = axum::Json(body).into_response();
    if short {
        response
            .headers_mut()
            .insert("x-upload-credit", HeaderValue::from_static("1"));
    }
    response
}

/// An upload of either shape (module docs) under `root`, which `X-Upload-Path` is relative to;
/// refused where not `enabled`.
pub async fn upload_into(
    state: &Arc<FilesState>,
    root: &FileRoot,
    enabled: bool,
    request: Request,
) -> Response {
    let auth = RequestAuth::of(request.extensions());
    #[cfg(target_os = "linux")]
    let socket = request
        .extensions()
        .get::<ConnInfo>()
        .and_then(|conn| conn.fd);
    #[cfg(not(target_os = "linux"))]
    let socket: Option<RawFd> = None;
    let headers = request.headers().clone();
    // A proxy's connection is not its clients' path, nor one client's alone.
    let proxied = proxied(&headers);
    let takes_credit = takes_credit(&headers, socket);
    let small = request
        .extensions()
        .get::<Arc<SmallUploads>>()
        .filter(|_| !proxied)
        .cloned();
    let small = small.as_deref();
    let rel = headers
        .get("x-upload-path")
        .map(|v| {
            percent_encoding::percent_decode(v.as_bytes())
                .decode_utf8_lossy()
                .into_owned()
        })
        .unwrap_or_default();
    let target = match Target::of(root, enabled, &rel) {
        Ok(target) => target,
        Err((status, message)) => return failed(state, &rel, message, status),
    };

    let upload_id = headers
        .get("x-upload-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let offset_header = headers.get("x-upload-offset").and_then(|v| v.to_str().ok());
    if upload_id.is_some() != offset_header.is_some() {
        return failed(
            state,
            &rel,
            "X-Upload-Id and X-Upload-Offset must be sent together",
            StatusCode::BAD_REQUEST,
        );
    }
    let mut offset = 0u64;
    let mut total: Option<u64> = None;
    if upload_id.is_some() {
        let total_header = headers
            .get("x-upload-total")
            .map(|v| v.to_str().unwrap_or("x"));
        match (
            offset_header.and_then(|o| o.trim().parse::<u64>().ok()),
            total_header,
        ) {
            (Some(o), None) => offset = o,
            (Some(o), Some(t)) => match t.trim().parse::<u64>() {
                Ok(t) => {
                    offset = o;
                    total = Some(t);
                }
                Err(_) => {
                    return failed(
                        state,
                        &rel,
                        "malformed chunk headers",
                        StatusCode::BAD_REQUEST,
                    );
                }
            },
            (None, _) => {
                return failed(
                    state,
                    &rel,
                    "malformed chunk headers",
                    StatusCode::BAD_REQUEST,
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    expire_stale_chunked_uploads(state);
    // A valid Windows continuation never needs its destination walked again: the first chunk's
    // native parent remains authoritative even after the directory is renamed or replaced.
    #[cfg(target_os = "windows")]
    let retained_parent = if offset == 0 {
        None
    } else {
        state
            .chunked
            .lock()
            .get(&target.dest)
            .map(|s| s.parent.clone())
    };
    #[cfg(not(target_os = "windows"))]
    let retained_parent: Option<Arc<DirFd>> = None;
    let parent_fd = match retained_parent {
        Some(parent) => parent,
        None => match target.open(root).await {
            Ok(fd) => fd,
            Err((status, message)) => return failed(state, &rel, &message, status),
        },
    };
    let Target {
        dest,
        dirs,
        leaf,
        name,
    } = target;
    #[cfg(target_os = "windows")]
    let _ = dirs;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let body = request.into_body();

    let Some(upload_id) = upload_id else {
        let staging = staging_leaf_name();
        let mut unsettled = Unsettled {
            state,
            parent: parent_fd.clone(),
            leaf: staging.clone(),
            chunked: None,
            armed: true,
        };
        let (written, short) = match stream_upload_body(
            state, &auth, socket, small, declared, body, &staging, &parent_fd, false,
        )
        .await
        {
            Ok(received) => received,
            Err(e) => {
                let (fd, leaf) = (parent_fd.clone(), staging.clone());
                let _ = tokio::task::spawn_blocking(move || remove_quietly(&fd, &leaf)).await;
                unsettled.disarm();
                return failed(state, &rel, &e, StatusCode::BAD_REQUEST);
            }
        };
        if let Err((status, message)) = settle(&parent_fd, &staging, &leaf).await {
            unsettled.disarm();
            return failed(state, &rel, &message, status);
        }
        unsettled.disarm();
        log::info!(target: "server", "HTTP upload finished: {} ({written} bytes)", dest.display());
        finished(state, &name, written);
        return answered(
            json!({"status": "success", "bytes": written}),
            short && takes_credit,
        );
    };

    expire_stale_chunked_uploads(state);
    let final_slice = headers
        .get("x-upload-final")
        .map(|v| v.as_bytes() == b"1")
        .unwrap_or(false);
    let (part_leaf, active_parent_fd) = {
        let mut table = state.chunked.lock();
        if offset == 0 {
            #[cfg(target_os = "windows")]
            if !table.contains_key(&dest) && table.len() >= MAX_CHUNKED_UPLOADS {
                drop(table);
                return failed(
                    state,
                    &rel,
                    "too many chunked uploads in progress",
                    StatusCode::TOO_MANY_REQUESTS,
                );
            }
            if table.get(&dest).is_some_and(|existing| existing.busy) {
                return in_flight();
            }
            if let Some(existing) = table.remove(&dest) {
                #[cfg(target_os = "windows")]
                discard_staging(existing.parent.clone(), existing.part);
                #[cfg(not(target_os = "windows"))]
                remove_quietly(&parent_fd, &existing.part);
            }
            let part = staging_leaf_name();
            table.insert(
                dest.clone(),
                ChunkState {
                    id: upload_id.clone(),
                    offset: 0,
                    ts: monotonic(),
                    #[cfg(not(target_os = "windows"))]
                    dirs,
                    part: part.clone(),
                    #[cfg(target_os = "windows")]
                    parent: parent_fd.clone(),
                    busy: true,
                },
            );
            (part, parent_fd.clone())
        } else {
            let existing = table.get(&dest);
            if existing.is_some_and(|s| s.busy) {
                return in_flight();
            }
            #[cfg(target_os = "windows")]
            let active_parent = existing.map(|s| s.parent.clone());
            #[cfg(not(target_os = "windows"))]
            let active_parent = parent_fd.clone();
            let staged = existing.and_then(|state| {
                #[cfg(target_os = "windows")]
                let parent = active_parent.as_ref()?;
                #[cfg(not(target_os = "windows"))]
                let parent = &active_parent;
                staged_size(parent, &state.part)
            });
            let continues = matches!(existing, Some(s) if s.id == upload_id && s.offset == offset)
                && staged == Some(offset);
            if !continues {
                if let Some(s) = table.remove(&dest) {
                    #[cfg(target_os = "windows")]
                    discard_staging(s.parent.clone(), s.part);
                    #[cfg(not(target_os = "windows"))]
                    remove_quietly(&parent_fd, &s.part);
                }
                drop(table);
                return failed(
                    state,
                    &rel,
                    &format!("chunk sequence mismatch at offset {offset}; transfer discarded"),
                    StatusCode::CONFLICT,
                );
            }
            #[cfg(target_os = "windows")]
            let active_parent = active_parent.expect("a continuing transfer has a parent");
            let entry = table.get_mut(&dest).expect("checked above");
            entry.busy = true;
            (entry.part.clone(), active_parent)
        }
    };

    let mut unsettled = Unsettled {
        state,
        parent: parent_fd.clone(),
        leaf: part_leaf.clone(),
        chunked: Some(dest.clone()),
        armed: true,
    };
    let (written, short) = match stream_upload_body(
        state,
        &auth,
        socket,
        small,
        declared,
        body,
        &part_leaf,
        &active_parent_fd,
        offset > 0,
    )
    .await
    {
        Ok(received) => received,
        Err(e) => {
            discard_chunked_upload(state, &dest, &active_parent_fd, &part_leaf);
            unsettled.disarm();
            return failed(state, &rel, &e, StatusCode::BAD_REQUEST);
        }
    };
    let received = {
        let mut table = state.chunked.lock();
        let Some(entry) = table.get_mut(&dest) else {
            unsettled.disarm();
            return failed(state, &rel, "transfer discarded", StatusCode::CONFLICT);
        };
        entry.offset = offset + written;
        entry.ts = monotonic();
        if !final_slice {
            entry.busy = false;
        }
        entry.offset
    };
    if !final_slice {
        return answered(
            json!({"status": "success", "bytes": received, "complete": false}),
            short && takes_credit,
        );
    }
    if total.is_some_and(|t| t != received) {
        discard_chunked_upload(state, &dest, &active_parent_fd, &part_leaf);
        unsettled.disarm();
        return failed(
            state,
            &rel,
            &format!(
                "size mismatch: received {received}, expected {}",
                total.unwrap_or(0)
            ),
            StatusCode::BAD_REQUEST,
        );
    }
    if let Err((status, message)) = settle(&active_parent_fd, &part_leaf, &leaf).await {
        discard_chunked_upload(state, &dest, &active_parent_fd, &part_leaf);
        unsettled.disarm();
        return failed(state, &rel, &message, status);
    }
    state.chunked.lock().remove(&dest);
    unsettled.disarm();
    log::info!(target: "server", "HTTP chunked upload finished: {} ({received} bytes)", dest.display());
    finished(state, &name, received);
    answered(
        json!({"status": "success", "bytes": received, "complete": true}),
        short && takes_credit,
    )
}

/// Drop a chunked transfer's tracking entry and its staging file. Windows uses the parent
/// retained by that entry, so cleanup still lands beside the original file after a parent rename.
fn discard_chunked_upload(state: &FilesState, dest: &Path, dir_fd: &DirFd, part: &str) {
    let discarded = state.chunked.lock().remove(dest);
    #[cfg(target_os = "windows")]
    {
        let _ = (dir_fd, part);
        if let Some(discarded) = discarded {
            discard_staging(discarded.parent.clone(), discarded.part);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = discarded;
        remove_quietly(dir_fd, part);
    }
}

/// Reap transfers idle past [`UPLOAD_PART_TTL_SECONDS`] (entry and `.part` file).
fn expire_stale_chunked_uploads(state: &FilesState) {
    let now = monotonic();
    let mut table = state.chunked.lock();
    let stale: Vec<PathBuf> = table
        .iter()
        .filter(|(_, s)| now - s.ts > UPLOAD_PART_TTL_SECONDS && !s.busy)
        .map(|(k, _)| k.clone())
        .collect();
    for key in stale {
        if let Some(s) = table.remove(&key) {
            #[cfg(target_os = "windows")]
            discard_staging(s.parent.clone(), s.part);
            #[cfg(not(target_os = "windows"))]
            if let Ok(dir_fd) = state.root.open_dir_fd(&s.dirs, false) {
                remove_quietly(&dir_fd, &s.part);
            }
        }
        log::debug!(target: "server", "Expired stale chunked upload: {}", key.display());
    }
}

/// Open the staging file `leaf` names in the upload's directory: created refusing one that
/// already exists, or appended to. On Linux it is opened `O_NOFOLLOW` relative to the held
/// descriptor, and on Windows through a native no-follow open, so a planted link is refused.
/// Where no native directory backend exists it uses the path the confinement resolved.
#[cfg(target_os = "linux")]
fn open_staged_file(dir: &Arc<DirFd>, leaf: &str, append: bool) -> std::io::Result<std::fs::File> {
    let mut flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    flags |= if append {
        OFlag::O_APPEND
    } else {
        OFlag::O_EXCL
    };
    let fd = openat(dir.as_fd(), leaf, flags, Mode::from_bits_truncate(0o644))?;
    Ok(std::fs::File::from(fd))
}

/// Create or append the staging file through the pinned Windows parent handle.
#[cfg(target_os = "windows")]
fn open_staged_file(dir: &Arc<DirFd>, leaf: &str, append: bool) -> std::io::Result<std::fs::File> {
    super::windows::open_staged_file(dir, std::ffi::OsStr::new(leaf), append)
}

/// Open a staging file by resolved path where no native directory backend exists.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn open_staged_file(dir: &Arc<DirFd>, leaf: &str, append: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if append {
        options.append(true);
    } else {
        options.create_new(true);
    }
    options.open(dir.join(leaf))
}

/// Open the staging file `leaf` in `dir_fd`: a new one, or to `append` to the one there.
pub(super) async fn open_staging(
    dir_fd: &Arc<DirFd>,
    leaf: &str,
    append: bool,
) -> Result<tokio::fs::File, String> {
    let (dir, leaf_name) = (dir_fd.clone(), leaf.to_string());
    let staged = tokio::task::spawn_blocking(move || open_staged_file(&dir, &leaf_name, append))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(tokio::fs::File::from_std(staged))
}

/// Stream a request body into the file `leaf` names in the open directory `dir_fd`.
///
/// Creates the file when `append` is false, refusing one that already exists, and appends when
/// true; the leaf is opened through the directory the confinement walked, so no component
/// above it is re-walked by name. Enforces the declared `Content-Length`. Reads pace against
/// two allowances: a paused read fills the server's flow-control buffer, the TCP window closes,
/// and the client's uplink is freed for the input and feedback traffic the stream depends on.
/// The operator's static cap is the shared `transfer_cap` bucket; congestion control is
/// `upload_pacer` fed one gauge verdict per chunk, so the transfer takes whatever the uplink
/// has spare and backs off the moment the session's own delay inflates. That buffer is the
/// request's `socket`'s, where the connection is TCP, and a gauged upload holds it to the
/// window its allowance warrants (`UplinkGauge::windowed`): left to the kernel it is
/// megabytes, all of them the sender's to fill the client's first hop with. A transfer below
/// `TRANSFER_MIN_GAUGED_BYTES` skips the gauge unless the connection's earlier ones found a slow
/// path (`SmallUploads`, none behind a proxy), as does one with no gauge-able session socket;
/// a gauge whose sockets all vanish mid-transfer stops pacing, since the session it protected
/// is gone. The chunks arrive as the HTTP stack delivers them, often hundreds of KiB at once,
/// so a gauged chunk is paced in pieces with a verdict for each ([`pace_gauged`]).
///
/// Returns the byte count written and whether the window fell short of the path, or the
/// failure's message; the caller owns removal of the
/// target file.
#[allow(clippy::too_many_arguments)]
async fn stream_upload_body(
    state: &Arc<FilesState>,
    auth: &RequestAuth,
    socket: Option<RawFd>,
    small: Option<&SmallUploads>,
    declared: Option<u64>,
    body: Body,
    leaf: &str,
    dir_fd: &Arc<DirFd>,
    append: bool,
) -> Result<(u64, bool), String> {
    let cap = state
        .transfer_cap
        .active()
        .then(|| state.transfer_cap.clone());
    let mut file = open_staging(dir_fd, leaf, append).await?;
    // Past everything that can fail before the body: an upload that takes the connection's
    // held window reaches the end below, where it is given back or kept.
    let large = declared.is_some_and(|d| d >= TRANSFER_MIN_GAUGED_BYTES);
    let mut path = small.and_then(|s| s.begin(&auth.session_tokens, declared.is_some() && !large));
    let session = || state.session_gauge(auth).map(UplinkGauge::for_upload);
    let (mut gauge, mut watch) = match (&mut path, declared) {
        _ if large => (session().map(|gauge| gauge.windowed(socket)), None),
        (Some(path), Some(declared)) => path.start(session(), socket, declared),
        _ => (None, None),
    };
    let pacer = path
        .as_ref()
        .map_or_else(|| state.upload_pacer.clone(), |path| path.pacer.clone());
    let mut written = 0u64;
    let mut stream = body.into_data_stream();
    let streamed = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            if chunk.is_empty() {
                continue;
            }
            if declared.is_some_and(|d| written + chunk.len() as u64 > d) {
                return Err("body exceeds declared Content-Length".to_string());
            }
            if let Some(cap) = &cap {
                cap.pace(chunk.len()).await;
            }
            if let Some(g) = &mut gauge
                && !pace_gauged(&pacer, g, chunk.len()).await
            {
                gauge = None;
            }
            if let Some(watch) = &mut watch {
                watch.moved(chunk.len());
            }
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
            written += chunk.len() as u64;
        }
        Ok(())
    }
    .await;
    // The connection outlives an upload that failed as it does one that finished, and takes
    // its window back either way, unless the next small upload is to be held to it.
    if let (Some(small), Some(mut path)) = (small, path) {
        if streamed.is_ok() {
            path.finish(gauge.take(), watch, socket);
        }
        small.keep(path);
    }
    let short = gauge.as_ref().is_some_and(UplinkGauge::window_short);
    if let Some(gauge) = &mut gauge {
        gauge.release_window();
    }
    streamed?;
    file.flush().await.map_err(|e| e.to_string())?;
    Ok((written, short))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    //! The upload's mode carry is a property of the Unix file mode; `tests/unit/test_upload_mode.py`.
    //!
    //! An upload carries the mode of a file it replaces only from this user's own file, never its
    //! set-ID or sticky bits.

    #[cfg(target_os = "linux")]
    use super::super::pacing::{SO_BUF_LOCK, SOCK_RCVBUF_LOCK, socket_option};
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn carried(dest_mode: u32, foreign: bool) -> u32 {
        let root = super::super::testing::scratch("selkies-upload-mode");
        let dest = root.join("dest");
        let staging = root.join("staging");
        std::fs::write(&dest, b"").unwrap();
        std::fs::write(&staging, b"").unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(dest_mode)).unwrap();
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o644)).unwrap();
        let dir_fd = std::fs::File::open(&root).unwrap();
        let dir_fd = OwnedFd::from(dir_fd);
        let euid = nix::unistd::geteuid().as_raw() + u32::from(foreign);
        carry_destination_mode(&dir_fd, "staging", "dest", euid);
        let mode = std::fs::metadata(&staging).unwrap().permissions().mode() & 0o7777;
        std::fs::remove_dir_all(&root).unwrap();
        mode
    }

    /// Whether the process sized the socket's receive buffer (`SO_BUF_LOCK`'s receive bit).
    #[cfg(target_os = "linux")]
    fn sized(fd: RawFd) -> bool {
        socket_option(fd, libc::SOL_SOCKET, SO_BUF_LOCK).expect("a socket") & SOCK_RCVBUF_LOCK != 0
    }

    #[test]
    fn credit_is_offered_to_a_page_of_its_own_connection_alone() {
        use std::os::fd::AsRawFd;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (far, _) = listener.accept().unwrap();
        let (local, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut headers = HeaderMap::new();
        let counts = segments(far.as_raw_fd()).is_some();
        assert_eq!(takes_credit(&headers, Some(far.as_raw_fd())), counts);
        assert!(!takes_credit(&headers, Some(local.as_raw_fd())));
        assert!(!takes_credit(&headers, None));
        headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.7"));
        assert!(!takes_credit(&headers, Some(far.as_raw_fd())));
        let offers = |short| {
            answered(json!({}), short)
                .headers()
                .contains_key("x-upload-credit")
        };
        assert!(offers(true) && !offers(false));
    }

    #[tokio::test]
    async fn a_failed_upload_gives_its_socket_window_back() {
        use std::os::fd::AsRawFd;
        let root = super::super::testing::scratch("selkies-upload-window");
        let state = super::super::testing::state(&root, Arc::default());
        let sessions = super::super::testing::AnsweringSessions::new();
        state.set_hooks(super::super::Hooks {
            sessions: Some(sessions.clone()),
            ..super::super::Hooks::default()
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (far, _) = listener.accept().unwrap();
        let fd = far.as_raw_fd();
        let clamp = socket_option(fd, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP);
        assert!(!sized(fd));
        // A body declared at the gauged size that carries more: its first piece is paced
        // under the window, and the next is refused.
        let first = bytes::Bytes::from(vec![0u8; 64 * 1024]);
        let over = bytes::Bytes::from(vec![0u8; TRANSFER_MIN_GAUGED_BYTES as usize]);
        let pieces = futures::stream::iter([Ok::<_, std::io::Error>(first)]).chain(
            futures::stream::once(async move {
                assert!(sized(fd), "the window is held while the upload runs");
                Ok(over)
            }),
        );
        let auth = RequestAuth {
            origin_allowed: true,
            session_tokens: Vec::new(),
            remote: None,
        };
        let dir_fd = Arc::new(OwnedFd::from(std::fs::File::open(&root).unwrap()));
        let streamed = stream_upload_body(
            &state,
            &auth,
            Some(fd),
            None,
            Some(TRANSFER_MIN_GAUGED_BYTES),
            Body::from_stream(pieces),
            "big.bin",
            &dir_fd,
            false,
        )
        .await;
        assert_eq!(
            streamed,
            Err("body exceeds declared Content-Length".to_string())
        );
        assert!(sessions.pinged(), "the upload was gauged");
        assert!(!sized(fd), "the buffer's sizing is the kernel's again");
        assert_eq!(
            socket_option(fd, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP),
            clamp
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A window held for a connection's next small upload outlives one whose file cannot be
    /// opened, and is given back after one that fails in its body.
    #[tokio::test]
    async fn a_failed_small_upload_loses_no_held_window() {
        use std::os::fd::AsRawFd;
        let root = super::super::testing::scratch("selkies-upload-small-window");
        let state = super::super::testing::state(&root, Arc::default());
        state.set_hooks(super::super::Hooks {
            sessions: Some(super::super::testing::AnsweringSessions::new()),
            ..super::super::Hooks::default()
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (far, _) = listener.accept().unwrap();
        let fd = far.as_raw_fd();
        let uploads = SmallUploads::held(fd);
        let auth = RequestAuth {
            origin_allowed: true,
            session_tokens: Vec::new(),
            remote: None,
        };
        let dir_fd = Arc::new(OwnedFd::from(std::fs::File::open(&root).unwrap()));
        let upload = |leaf: &'static str, declared: u64| {
            let body = Body::from(vec![0u8; 64 * 1024]);
            let (state, auth, dir_fd, uploads) = (&state, &auth, &dir_fd, &uploads);
            async move {
                stream_upload_body(
                    state,
                    auth,
                    Some(fd),
                    Some(uploads),
                    Some(declared),
                    body,
                    leaf,
                    dir_fd,
                    false,
                )
                .await
            }
        };
        std::fs::write(root.join("taken.bin"), b"").unwrap();
        assert!(upload("taken.bin", 64 * 1024).await.is_err());
        assert!(sized(fd), "the window is still held for the next upload");
        uploads.release();
        assert!(!sized(fd), "and the connection can still give it back");

        let uploads = SmallUploads::held(fd);
        let streamed = stream_upload_body(
            &state,
            &auth,
            Some(fd),
            Some(&uploads),
            Some(1024),
            Body::from(vec![0u8; 64 * 1024]),
            "over.bin",
            &dir_fd,
            false,
        )
        .await;
        assert!(streamed.is_err());
        assert!(!sized(fd), "a failed upload gives it back");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn modes_carry_from_this_users_own_file_alone() {
        assert_eq!(
            carried(0o700, false),
            0o700,
            "this user's own file passes its permission bits on"
        );
        assert_eq!(carried(0o4755, false), 0o755, "set-UID is not carried");
        assert_eq!(carried(0o2775, false), 0o775, "set-GID is not carried");
        assert_eq!(
            carried(0o777, true),
            0o644,
            "another account's world-writable file passes nothing on"
        );
        assert_eq!(
            carried(0o4755, true),
            0o644,
            "another account's set-UID file passes nothing on"
        );
    }
}

/// Native chunk continuations keep the first slice's parent through renames and cleanup.
#[cfg(all(test, target_os = "windows"))]
mod windows_chunk_tests {
    use super::*;
    use crate::files::{FilesConfig, Hooks};
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use std::time::{Duration, Instant};
    use tower::ServiceExt;

    async fn slice(
        state: &Arc<FilesState>,
        id: &str,
        offset: u64,
        total: u64,
        final_slice: bool,
        body: &'static [u8],
    ) -> StatusCode {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/api/upload")
            .header("x-upload-path", "dir/report.bin")
            .header("x-upload-id", id)
            .header("x-upload-offset", offset.to_string())
            .header("x-upload-total", total.to_string())
            .body(Body::from(body))
            .unwrap();
        if final_slice {
            request
                .headers_mut()
                .insert("x-upload-final", axum::http::HeaderValue::from_static("1"));
        }
        request.extensions_mut().insert(RequestAuth {
            origin_allowed: true,
            session_tokens: Vec::new(),
            remote: None,
        });
        request
            .extensions_mut()
            .insert(crate::http::auth::principal_for_tests(
                crate::core::Role::Controller,
            ));
        let response = crate::files::routes()
            .with_state(state.clone())
            .into_router()
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let _ = response.into_body().collect().await.unwrap().to_bytes();
        status
    }

    #[tokio::test]
    async fn continuations_and_cleanup_use_the_first_chunks_parent() {
        let scratch = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(scratch.path()).unwrap();
        let state = Arc::new(FilesState::new(
            FilesConfig {
                file_manager_path: base.to_string_lossy().into_owned(),
                uploads: true,
                ..FilesConfig::default()
            },
            Hooks::default(),
        ));
        assert_eq!(
            slice(&state, "take", 0, 11, false, b"hello ").await,
            StatusCode::OK
        );
        std::fs::rename(base.join("dir"), base.join("moved")).unwrap();
        assert_eq!(
            slice(&state, "take", 6, 11, true, b"world").await,
            StatusCode::OK
        );
        assert_eq!(
            std::fs::read(base.join("moved/report.bin")).unwrap(),
            b"hello world"
        );

        std::fs::rename(base.join("moved"), base.join("dir")).unwrap();
        assert_eq!(
            slice(&state, "discard", 0, 3, false, b"x").await,
            StatusCode::OK
        );
        std::fs::rename(base.join("dir"), base.join("moved-again")).unwrap();
        assert_eq!(
            slice(&state, "wrong", 1, 3, true, b"y").await,
            StatusCode::CONFLICT
        );
        let root = state.root.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let clean = {
                let root = root.clone();
                tokio::task::spawn_blocking(move || {
                    let parent = root
                        .open_dir_fd(&["moved-again".into()], false)
                        .map_err(|error| std::io::Error::other(error.to_string()))?;
                    for entry in crate::files::windows::read_directory(&parent) {
                        if entry?
                            .name
                            .to_string_lossy()
                            .starts_with(UPLOAD_STAGING_PREFIX)
                        {
                            return Ok::<_, std::io::Error>(false);
                        }
                    }
                    Ok::<_, std::io::Error>(true)
                })
                .await
                .unwrap()
                .unwrap()
            };
            if clean {
                break;
            }
            assert!(Instant::now() < deadline, "staged upload was not discarded");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            std::fs::read(base.join("moved-again/report.bin")).unwrap(),
            b"hello world"
        );
    }
}
