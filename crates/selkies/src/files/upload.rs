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
//! A server that is killed leaves its staging files behind. An upload that begins in their folder
//! removes them once they are a day old and no server has them open ([`sweep`]).
//!
//! The write lands in a directory descriptor the confinement walked and verified
//! ([`FileRoot::open_dir_fd`](super::FileRoot::open_dir_fd)): every component down to it was
//! opened relative to the one before and verified from the descriptor it opened to, so a
//! symlink planted over an intermediate name after the request's path was validated cannot
//! redirect the body or the final rename outside the root, and following no link at the staging
//! leaf does the same for the file itself. Both shapes carry the mode of a file of this user's
//! they replace onto the replacement ([`dir::replace_file`]) and are refused for
//! view-only credentials. Where the uploads are for the guest of a virtual machine
//! ([`super::Recipient`]), one is refused before it is read while the guest takes none, and is a
//! success once the guest has it. One that takes a while is answered with 202 and a `delivery`,
//! and the page asks how that goes with an empty `POST` whose `X-Upload-Delivery` names it
//! ([`super::delivery`]). A chunked transfer is tracked by its destination, so a slice
//! for a path whose staging file another slice is still writing is refused rather than
//! interleaved.
//!
//! A page's own larger uploads take [`crate::files::upload_socket`] where an answer says so
//! (`X-Upload-Credit`). Behind a proxy that is from the first on: the receive window here is the
//! proxy's to fill, whose kernel takes in megabytes from the page whatever this end holds it to
//! and opens its own window in bursts, which read as a queue. The page asks before its first
//! larger file, with an empty `POST` that has an `X-Upload-Ask`, since that comes the way the
//! upload would. With no proxy in front it is once one posted here wanted a window past what the
//! kernel sizes, unless the kernel does not count the segments out of order (before Linux 5.4),
//! by which a path that loses packets is told while a file is under way.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use selkies_confine::{Handle, dir};
use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::Recipient;
use super::confine::FileRoot;
use super::confine::WalkError;
use super::delivery::{self, Delivery};
use super::pacing::{
    RawFd, SmallUploads, TRANSFER_MIN_GAUGED_BYTES, UplinkGauge, monotonic, pace_gauged, segments,
};
use super::{ChunkState, FilesState, RequestAuth, json_error, strerror};
use crate::http::auth::Grant;
use crate::http::listen::ConnInfo;

/// Idle chunked transfers older than this are reaped; generous relative to one 64 MiB slice,
/// so only a transfer whose client is truly gone expires.
pub const UPLOAD_PART_TTL_SECONDS: f64 = 3600.0;
/// A staging file last written longer ago than this, in seconds, is one a server left that was killed
/// ([`sweep`]): no upload goes a day without a byte, and a chunked one between two slices is reaped
/// long before.
const LEFT_SECONDS: i64 = 24 * 3600;
/// How long a folder is not looked through again for those, in seconds.
const SWEPT_SECONDS: f64 = 3600.0;
/// Hidden staging sibling an upload is renamed from, so a destination is only ever replaced by
/// a complete file.
pub const UPLOAD_STAGING_PREFIX: &str = ".selkies-upload-";

/// A staging file name for an upload: fixed length and random rather than appended to the
/// destination basename, so a filename that is legal but sits close to the filesystem's
/// `NAME_MAX` still uploads, and another account sharing the directory cannot put a file or a
/// FIFO where the upload will open it.
pub fn staging_leaf_name() -> String {
    format!("{UPLOAD_STAGING_PREFIX}{:016x}.part", rand::random::<u64>())
}

/// Whether `name` is one [`staging_leaf_name`] gives.
fn is_staging_leaf(name: &str) -> bool {
    let random = name
        .strip_prefix(UPLOAD_STAGING_PREFIX)
        .and_then(|rest| rest.strip_suffix(".part"));
    random.is_some_and(|random| {
        random.len() == 16
            && random
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Remove the staging files in `dir` that a killed server left, seen at `now` (seconds since the
/// Unix epoch): last written over [`LEFT_SECONDS`] ago, and locked by none, as each server's are
/// while it writes them ([`open_staging`]), another's of the same folder too.
fn sweep(dir: &Handle, now: i64) {
    let Ok(entries) = dir::entries(dir) else {
        return;
    };
    let left = |status: &dir::Status| {
        status.kind == dir::Kind::File && now - status.mtime.0 > LEFT_SECONDS
    };
    for (name, status) in entries {
        let Some(leaf) = name.to_str().filter(|name| is_staging_leaf(name)) else {
            continue;
        };
        if !left(&status) {
            continue;
        }
        // Asked again of the file itself, which is what the lock is on.
        let unused = dir::open_file(dir, &name)
            .is_ok_and(|(file, status)| left(&status) && file.try_lock().is_ok());
        if unused {
            remove_quietly(dir, leaf);
            log::debug!(target: "server", "Removed {leaf}, which an earlier upload left");
        }
    }
}

/// [`sweep`] the folder an upload to `dest` goes in, held as `dir`, beside the upload and once in
/// [`SWEPT_SECONDS`].
pub(super) fn sweep_beside(state: &FilesState, dest: &Path, dir: &Arc<Handle>) {
    let (Some(folder), now) = (dest.parent(), monotonic()) else {
        return;
    };
    {
        let mut swept = state.swept.lock();
        swept.retain(|_, at| now - *at < SWEPT_SECONDS);
        if swept.contains_key(folder) {
            return;
        }
        swept.insert(folder.to_path_buf(), now);
    }
    let dir = dir.clone();
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    if let Some(now) = since.ok().and_then(|s| i64::try_from(s.as_secs()).ok()) {
        tokio::task::spawn_blocking(move || sweep(&dir, now));
    }
}

/// Rename the complete staged upload `staging` onto `dest`, both relative to `dir_fd`, the
/// held descriptor of the directory they live in, carrying its mode over ([`dir::replace_file`]):
/// the rename moves the object the confinement opened rather than re-walking a path that could
/// have been swapped.
pub fn finalize_upload(dir_fd: &Handle, staging: &str, dest: &str) -> std::io::Result<()> {
    dir::replace_file(dir_fd, staging, dest)
}

/// Remove `leaf` under `dir_fd`, ignoring a file that is already gone or cannot go.
fn remove_quietly(dir_fd: &Handle, leaf: &str) {
    let _ = dir::remove_file(dir_fd, leaf);
}

/// What a request that is dropped before it settles (its connection closed mid-body) leaves to
/// clean: its staging file and, for a chunked slice, the entry it holds busy. Dropped, it removes
/// the staging file, and a chunked entry only while that entry is still busy on this file; the
/// paths that settle leave nothing for it (a staging file finalized under its new name, an entry
/// released, discarded or done), so it does nothing after them.
pub(super) struct Unsettled<'a> {
    pub state: &'a FilesState,
    pub dir_fd: &'a Handle,
    pub leaf: &'a str,
    pub chunked: Option<&'a Path>,
}

impl Drop for Unsettled<'_> {
    fn drop(&mut self) {
        if let Some(dest) = self.chunked {
            let mut table = self.state.chunked.lock();
            if !table
                .get(dest)
                .is_some_and(|s| s.busy && s.part == self.leaf)
            {
                return;
            }
            table.remove(dest);
        }
        remove_quietly(self.dir_fd, self.leaf);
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
        Ok(Target {
            dest,
            dirs,
            leaf,
            name,
        })
    }

    /// Open the directory the target is in, making what is missing of it.
    pub async fn open(&self, root: &FileRoot) -> Result<Arc<Handle>, (StatusCode, String)> {
        let (root, dirs) = (root.clone(), self.dirs.clone());
        match tokio::task::spawn_blocking(move || root.open_dir_fd(&dirs, true)).await {
            Ok(Ok(fd)) => Ok(Arc::new(fd)),
            Ok(Err(WalkError::Escape(_))) => {
                Err((StatusCode::BAD_REQUEST, "path escape rejected".to_string()))
            }
            Ok(Err(WalkError::Io(e))) => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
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
pub(super) async fn settle(dir_fd: &Arc<Handle>, staging: &str, leaf: &str) -> Result<(), String> {
    let (fd, staging, leaf) = (dir_fd.clone(), staging.to_string(), leaf.to_string());
    let settled = tokio::task::spawn_blocking(move || {
        finalize_upload(&fd, &staging, &leaf).inspect_err(|_| remove_quietly(&fd, &staging))
    })
    .await;
    match settled {
        Ok(Err(e)) => Err(format!("finalize failed: {}", strerror(&e))),
        _ => Ok(()),
    }
}

/// Whom uploads under `root` are for, where not this machine's user; a file dialog's folder is.
fn recipient(state: &FilesState, root: &FileRoot) -> Option<Arc<dyn Recipient>> {
    let recipient = state.hooks.lock().recipient.clone();
    recipient.filter(|_| root.base() == state.root.base())
}

/// Refuse an upload under `root` that whom it is for would not take now.
pub(super) fn takes(state: &FilesState, root: &FileRoot) -> Result<(), (StatusCode, String)> {
    recipient(state, root)
        .map_or(Ok(()), |recipient| recipient.ready())
        .map_err(|refusal| (StatusCode::SERVICE_UNAVAILABLE, refusal))
}

/// Start to hand a finished upload under `root` to whom it is for; where it stays here it has
/// ended, and is recorded.
pub(super) fn finished(
    state: &Arc<FilesState>,
    root: &FileRoot,
    name: &str,
    bytes: u64,
) -> Option<Delivery> {
    let Some(recipient) = recipient(state, root) else {
        uploaded(state, name, bytes);
        return None;
    };
    Some(delivery::start(state, recipient, name, bytes))
}

/// Record an upload that is where it belongs.
pub(super) fn uploaded(state: &FilesState, name: &str, bytes: u64) {
    state.audit(
        "file.upload.end",
        json!({"filename": name, "size_bytes": bytes}),
    );
    let uploaded = state.hooks.lock().uploaded.clone();
    if let Some(uploaded) = uploaded {
        uploaded(name);
    }
}

/// The answer to an upload that is `ended`, or goes on to whom it is for.
async fn delivered(
    state: &Arc<FilesState>,
    delivery: Option<Delivery>,
    ended: serde_json::Value,
    short: bool,
) -> Response {
    let Some(mut delivery) = delivery else {
        return answered(ended, short);
    };
    match delivery.within(delivery::SOON).await {
        Some(Ok(())) => answered(ended, short),
        Some(Err(refusal)) => json_error(StatusCode::BAD_GATEWAY, &refusal),
        None => {
            let mut response = answered(delivery::goes_on(&delivery), short);
            *response.status_mut() = StatusCode::ACCEPTED;
            delivery::keep(state, delivery);
            response
        }
    }
}

/// The answer to a page that asks how the delivery `id` goes.
async fn asked(state: &FilesState, id: &str) -> Response {
    let Some(mut delivery) = state.deliveries.get(id) else {
        return json_error(StatusCode::NOT_FOUND, "no such delivery");
    };
    match delivery.within(delivery::ASK).await {
        Some(Ok(())) => {
            axum::Json(json!({"status": "success", "bytes": delivery.bytes})).into_response()
        }
        Some(Err(refusal)) => json_error(StatusCode::BAD_GATEWAY, &refusal),
        None => (
            StatusCode::ACCEPTED,
            axum::Json(delivery::goes_on(&delivery)),
        )
            .into_response(),
    }
}

/// The handler (module docs).
pub async fn handle_upload(
    State(state): State<Arc<FilesState>>,
    _grant: Grant,
    request: Request,
) -> Response {
    let id = request.headers().get("x-upload-delivery");
    if let Some(id) = id.and_then(|id| id.to_str().ok()) {
        return asked(&state, id).await;
    }
    if request.headers().contains_key("x-upload-ask") {
        return answered(json!({}), proxied(request.headers()));
    }
    let enabled = state.config.uploads && !state.config.file_manager_path.is_empty();
    let root = state.root.clone();
    upload_into(&state, &root, enabled, request).await
}

/// Whether a proxy says it passed the request on.
pub(super) fn proxied(headers: &HeaderMap) -> bool {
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

/// The answer to an upload that is through, or to a page that asks before its first: `credit`
/// tells it to send the next one on credit, as the receive window cannot hold it.
fn answered(body: serde_json::Value, credit: bool) -> Response {
    let mut response = axum::Json(body).into_response();
    if credit {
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
    let socket = request
        .extensions()
        .get::<ConnInfo>()
        .and_then(|conn| conn.fd);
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
    if let Err((status, message)) = takes(state, root) {
        return failed(state, &rel, &message, status);
    }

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

    let parent_fd = match target.open(root).await {
        Ok(fd) => fd,
        Err((status, message)) => return failed(state, &rel, &message, status),
    };
    sweep_beside(state, &target.dest, &parent_fd);
    let Target {
        dest,
        dirs,
        leaf,
        name,
    } = target;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let body = request.into_body();

    let Some(upload_id) = upload_id else {
        let staging = staging_leaf_name();
        let _unsettled = Unsettled {
            state,
            dir_fd: &parent_fd,
            leaf: &staging,
            chunked: None,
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
                return failed(state, &rel, &e, StatusCode::BAD_REQUEST);
            }
        };
        if let Err(message) = settle(&parent_fd, &staging, &leaf).await {
            return failed(state, &rel, &message, StatusCode::INTERNAL_SERVER_ERROR);
        }
        log::info!(target: "server", "HTTP upload finished: {} ({written} bytes)", dest.display());
        return delivered(
            state,
            finished(state, root, &name, written),
            json!({"status": "success", "bytes": written}),
            short && takes_credit,
        )
        .await;
    };

    expire_stale_chunked_uploads(state);
    let final_slice = headers
        .get("x-upload-final")
        .map(|v| v.as_bytes() == b"1")
        .unwrap_or(false);
    let part_leaf = {
        let mut table = state.chunked.lock();
        if offset == 0 {
            if let Some(existing) = table.get(&dest) {
                if existing.busy {
                    return in_flight();
                }
                let part = existing.part.clone();
                table.remove(&dest);
                remove_quietly(&parent_fd, &part);
            }
            let part = staging_leaf_name();
            table.insert(
                dest.clone(),
                ChunkState {
                    id: upload_id.clone(),
                    offset: 0,
                    ts: monotonic(),
                    dirs,
                    part: part.clone(),
                    busy: true,
                },
            );
            part
        } else {
            let existing = table.get(&dest);
            if existing.is_some_and(|s| s.busy) {
                return in_flight();
            }
            let staged = existing.map(|s| dir::size(&parent_fd, &s.part).ok());
            let continues = matches!(existing, Some(s) if s.id == upload_id && s.offset == offset)
                && staged.flatten() == Some(offset);
            if !continues {
                if let Some(s) = table.remove(&dest) {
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
            let entry = table.get_mut(&dest).expect("checked above");
            entry.busy = true;
            entry.part.clone()
        }
    };

    let _unsettled = Unsettled {
        state,
        dir_fd: &parent_fd,
        leaf: &part_leaf,
        chunked: Some(&dest),
    };
    let (written, short) = match stream_upload_body(
        state,
        &auth,
        socket,
        small,
        declared,
        body,
        &part_leaf,
        &parent_fd,
        offset > 0,
    )
    .await
    {
        Ok(received) => received,
        Err(e) => {
            discard_chunked_upload(state, &dest, &parent_fd, &part_leaf);
            return failed(state, &rel, &e, StatusCode::BAD_REQUEST);
        }
    };
    let received = {
        let mut table = state.chunked.lock();
        let Some(entry) = table.get_mut(&dest) else {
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
        discard_chunked_upload(state, &dest, &parent_fd, &part_leaf);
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
    let (fd, staging_leaf, dest_leaf) = (parent_fd.clone(), part_leaf.clone(), leaf.clone());
    if let Ok(Err(e)) =
        tokio::task::spawn_blocking(move || finalize_upload(&fd, &staging_leaf, &dest_leaf)).await
    {
        discard_chunked_upload(state, &dest, &parent_fd, &part_leaf);
        return failed(
            state,
            &rel,
            &format!("finalize failed: {}", strerror(&e)),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }
    state.chunked.lock().remove(&dest);
    log::info!(target: "server", "HTTP chunked upload finished: {} ({received} bytes)", dest.display());
    delivered(
        state,
        finished(state, root, &name, received),
        json!({"status": "success", "bytes": received, "complete": true}),
        short && takes_credit,
    )
    .await
}

/// Drop a chunked transfer's tracking entry and its `.part` file in `dir_fd` together.
fn discard_chunked_upload(state: &FilesState, dest: &Path, dir_fd: &Handle, part: &str) {
    state.chunked.lock().remove(dest);
    remove_quietly(dir_fd, part);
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
        if let Some(s) = table.remove(&key)
            && let Ok(dir_fd) = state.root.open_dir_fd(&s.dirs, false)
        {
            remove_quietly(&dir_fd, &s.part);
        }
        log::debug!(target: "server", "Expired stale chunked upload: {}", key.display());
    }
}

/// Open the staging file `leaf` in `dir_fd`: a new one, or to `append` to the one there. It is
/// locked while it is open, where its file system has locks, so that no server takes it for left
/// ([`sweep`]).
pub(super) async fn open_staging(
    dir_fd: &Arc<Handle>,
    leaf: &str,
    append: bool,
) -> Result<tokio::fs::File, String> {
    let (fd, leaf_name) = (dir_fd.clone(), leaf.to_string());
    let file = tokio::task::spawn_blocking(move || {
        let file = if append {
            dir::append_file(&fd, &leaf_name)
        } else {
            dir::create_file(&fd, &leaf_name)
        }?;
        let _ = file.try_lock();
        Ok::<_, std::io::Error>(file)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    Ok(tokio::fs::File::from_std(file))
}

/// Stream a request body into the file `leaf` names in the open directory `dir_fd`.
///
/// Creates the file when `append` is false, refusing one that already exists, and appends when
/// true. `O_NOFOLLOW` blocks a symlink planted over the leaf's name, and no component above it
/// is re-walked by name. Enforces the declared `Content-Length`. Reads pace against two
/// allowances: a paused read fills the server's flow-control buffer, the TCP window closes,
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
    dir_fd: &Arc<Handle>,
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
    //! What an upload leaves of the socket it was paced on, and whether it is offered credit.

    use super::super::window::{SO_BUF_LOCK, SOCK_RCVBUF_LOCK, clamped, socket_option};
    use super::*;

    /// Whether the process sized the socket's receive buffer (`SO_BUF_LOCK`'s receive bit).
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
        let dir_fd = Arc::new(Handle::from(std::fs::File::open(&root).unwrap()));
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
        assert!(clamped(fd, clamp.expect("a TCP socket")));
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
        let dir_fd = Arc::new(Handle::from(std::fs::File::open(&root).unwrap()));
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

    /// Takes the uploads as a guest does, or refuses them.
    #[derive(Default)]
    struct Guest {
        away: std::sync::atomic::AtomicBool,
        full: std::sync::atomic::AtomicBool,
        /// How long it takes for each.
        slow: std::time::Duration,
        got: parking_lot::Mutex<Vec<String>>,
    }

    impl Recipient for Guest {
        fn ready(&self) -> Result<(), String> {
            let away = self.away.load(std::sync::atomic::Ordering::Relaxed);
            (!away).then_some(()).ok_or("away".to_string())
        }

        fn deliver<'a>(
            &'a self,
            name: &'a str,
            begun: tokio::sync::oneshot::Sender<()>,
        ) -> futures::future::BoxFuture<'a, Result<(), String>> {
            let full = self.full.load(std::sync::atomic::Ordering::Relaxed);
            self.got.lock().push(name.to_string());
            Box::pin(async move {
                tokio::time::sleep(self.slow / 2).await;
                let _ = begun.send(());
                tokio::time::sleep(self.slow / 2).await;
                (!full).then_some(()).ok_or("full".to_string())
            })
        }
    }

    #[tokio::test]
    async fn an_upload_for_a_guest_ends_as_the_guest_says() {
        use super::super::testing::{Recorder, Who, call, json, scratch, state};
        use std::sync::atomic::Ordering;
        let root = scratch("selkies-upload-recipient");
        let recorder = Arc::new(Recorder::default());
        let state = state(&root, recorder);
        let guest = Arc::new(Guest::default());
        state.set_hooks(super::super::Hooks {
            recipient: Some(guest.clone()),
            ..super::super::Hooks::default()
        });
        let upload = |who, more: &[(&'static str, &'static str)]| {
            let headers = [&[("x-upload-path", "dir/a.txt")], more].concat();
            let state = state.clone();
            async move {
                let post = axum::http::Method::POST;
                let (status, _, body) = call(&state, who, post, "/upload", &headers, "data").await;
                (status.as_u16(), json(&body)["message"].clone())
            }
        };
        let chunk = [
            ("x-upload-id", "1"),
            ("x-upload-offset", "0"),
            ("x-upload-total", "4"),
            ("x-upload-final", "1"),
        ];
        for shape in [&[][..], &chunk] {
            assert_eq!(upload(Who::Controller, shape).await.0, 200);
            guest.full.store(true, Ordering::Relaxed);
            assert_eq!(upload(Who::Controller, shape).await, (502, json!("full")));
            guest.full.store(false, Ordering::Relaxed);
        }
        assert_eq!(*guest.got.lock(), ["dir/a.txt"; 4]);
        // Nothing of one that would not be taken, or of a viewer's, is written.
        std::fs::remove_dir_all(root.join("dir")).unwrap();
        assert_eq!(upload(Who::Viewer, &[]).await.0, 403);
        guest.away.store(true, Ordering::Relaxed);
        assert_eq!(upload(Who::Controller, &[]).await, (503, json!("away")));
        assert!(!root.join("dir").exists());
        assert_eq!(guest.got.lock().len(), 4);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn what_a_killed_server_left_goes_and_nothing_else() {
        use super::super::testing::{Recorder, Who, call, scratch, state};
        use std::time::{Duration, SystemTime};
        let root = scratch("selkies-upload-left");
        let folder = root.join("sub");
        std::fs::create_dir(&folder).unwrap();
        let hours = |hours: u64| SystemTime::now() - Duration::from_secs(hours * 3600);
        let put = |name: &str, at| {
            let file = std::fs::File::create(folder.join(name)).unwrap();
            file.set_modified(at).unwrap();
            file
        };
        put(".selkies-upload-00112233445566aa.part", hours(25));
        put(".selkies-upload-00112233445566bb.part", hours(23));
        let used = put(".selkies-upload-00112233445566cc.part", hours(25));
        used.try_lock().unwrap();
        put(".selkies-upload-notes.part", hours(25));
        put("old.txt", hours(25));
        let state = state(&root, Arc::new(Recorder::default()));
        let upload = async |name: &'static str| {
            let post = axum::http::Method::POST;
            let headers = [("x-upload-path", name)];
            let (status, ..) = call(&state, Who::Controller, post, "/upload", &headers, "a").await;
            assert_eq!(status.as_u16(), 200);
        };
        let names = || {
            let entries = std::fs::read_dir(&folder).unwrap();
            let mut names: Vec<_> = entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let kept = [
            ".selkies-upload-00112233445566bb.part",
            ".selkies-upload-00112233445566cc.part",
            ".selkies-upload-notes.part",
            "new.txt",
            "old.txt",
        ];
        upload("sub/new.txt").await;
        for _ in 0..200 {
            if names() == kept {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(names(), kept);
        // The folder is not looked through at every file.
        drop(used);
        upload("sub/new.txt").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(names(), kept);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn an_upload_under_way_is_locked() {
        use super::super::testing::scratch;
        let root = scratch("selkies-upload-locked");
        let files = FileRoot::new(root.clone());
        let dir = Arc::new(files.open_dir_fd(&[], false).unwrap());
        let leaf = staging_leaf_name();
        assert!(is_staging_leaf(&leaf));
        for append in [false, true] {
            let writing = open_staging(&dir, &leaf, append).await.unwrap();
            let later = i64::MAX / 2;
            sweep(&dir, later);
            assert!(root.join(&leaf).exists(), "it is being written");
            drop(writing);
            if append {
                sweep(&dir, later);
                assert!(!root.join(&leaf).exists());
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_page_that_asks_hears_of_credit_behind_a_proxy_alone() {
        use super::super::testing::{Recorder, Who, call, scratch, state};
        let root = scratch("selkies-upload-ask");
        let state = state(&root, Arc::new(Recorder::default()));
        let ask = async |who, proxy: &[_]| {
            let headers = [&[("x-upload-ask", "credit")], proxy].concat();
            let post = axum::http::Method::POST;
            let (status, headers, _) = call(&state, who, post, "/upload", &headers, "").await;
            (status.as_u16(), headers.contains_key("x-upload-credit"))
        };
        let proxy = [("x-forwarded-for", "192.0.2.7")];
        assert_eq!(ask(Who::Controller, &[]).await, (200, false));
        assert_eq!(ask(Who::Controller, &proxy).await, (200, true));
        assert_eq!(ask(Who::Viewer, &proxy).await, (403, false));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_a_guest_takes_its_time_for_is_no_success_before() {
        use super::super::testing::{Recorder, Who, call, json, scratch, state};
        use std::sync::atomic::Ordering;
        let root = scratch("selkies-upload-slow-recipient");
        let recorder = Arc::new(Recorder::default());
        let state = state(&root, recorder.clone());
        let guest = Arc::new(Guest {
            slow: std::time::Duration::from_secs(300),
            ..Guest::default()
        });
        state.set_hooks(super::super::Hooks {
            audit: Some(recorder.clone()),
            recipient: Some(guest.clone()),
            ..super::super::Hooks::default()
        });
        let post = |headers: Vec<(&'static str, &'static str)>, who| {
            let state = state.clone();
            async move {
                let post = axum::http::Method::POST;
                let (status, _, body) = call(&state, who, post, "/upload", &headers, "").await;
                (status.as_u16(), json(&body))
            }
        };
        for (full, status) in [(false, 200), (true, 502)] {
            guest.full.store(full, Ordering::Relaxed);
            let begun = tokio::time::Instant::now();
            let (told, body) = post(vec![("x-upload-path", "a.txt")], Who::Controller).await;
            assert_eq!((told, &body["status"]), (202, &json!("delivering")));
            assert_eq!(body["waits"], true);
            let id: &'static str = body["delivery"].as_str().unwrap().to_string().leak();
            assert_eq!(
                post(vec![("x-upload-delivery", id)], Who::Viewer).await.0,
                403
            );
            let mut answers = 0;
            let (ended, body) = loop {
                let asked = tokio::time::Instant::now();
                let answer = post(vec![("x-upload-delivery", id)], Who::Controller).await;
                assert!(asked.elapsed() < std::time::Duration::from_secs(25));
                if answer.0 != 202 {
                    break answer;
                }
                assert_eq!(answer.1["waits"], begun.elapsed().as_secs() < 150);
                answers += 1;
            };
            assert!(begun.elapsed().as_secs() >= 300 && answers > 10);
            assert_eq!(ended, status, "{body}");
            assert_eq!(full, body["message"] == "full");
            // The answer can be asked for again, and not for ever.
            let again = || post(vec![("x-upload-delivery", id)], Who::Controller);
            assert_eq!(again().await.0, status);
            tokio::time::sleep(std::time::Duration::from_secs(601)).await;
            assert_eq!(again().await.0, 404);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
