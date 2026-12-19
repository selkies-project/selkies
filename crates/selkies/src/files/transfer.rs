/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Download streaming: a file paced onto the link by the shared cap and the downloads'
//! adaptive allowance fed [`UplinkGauge`] verdicts, or handed to a plain
//! file response that negotiates `HEAD`, `Range`, and the conditional headers when nothing is
//! paced.
//!
//! Pacing applies to plain GETs only: `HEAD` must answer instantly, a `Range` request is a
//! resume or a seek that pacing a partial stream buys nothing for while the file response
//! negotiates the 206, and a conditional request exists to be answered with 304 or 412 from
//! validators only the file response computes. The operator's static cap is the shared
//! `transfer_cap` bucket, and congestion control is `download_pacer` fed one gauge verdict per
//! chunk over the downloader's own session socket, so the transfer takes whatever the downlink
//! has spare and backs off the moment the session's delay inflates; the gauge is end to end,
//! so a reverse proxy or a fat modem buffer absorbing this host's writes still shows as the
//! round trip it costs the session. Chunks are sized to the current rate
//! ([`gauged_chunk_size`]): each lands on the link as a burst, and a
//! fixed 256 KiB would read as congestion on any link that cannot swallow it inside the
//! gauge's delay budget. A file below `TRANSFER_MIN_GAUGED_BYTES` skips the gauge, as does a
//! request with no gauge-able session socket; with no cap either, nothing is paced.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
use serde_json::json;
use tokio::io::AsyncReadExt;
#[cfg(not(target_os = "windows"))]
use tower::ServiceExt;
#[cfg(not(target_os = "windows"))]
use tower_http::services::ServeFile;

use super::confine::Pinned;
use super::pacing::{
    TRANSFER_MIN_GAUGED_BYTES, TransferPacer, UplinkGauge, gauged_chunk_size, pace_gauged,
};
use super::{AuditSink, FilesState, RequestAuth};

/// A path's percent-encoding: `/` and the unreserved characters pass, everything else is
/// percent-encoded.
pub const QUOTE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'_')
    .remove(b'.')
    .remove(b'-')
    .remove(b'~');

/// The headers that make a request conditional.
const CONDITIONAL: [HeaderName; 4] = [
    header::IF_MODIFIED_SINCE,
    header::IF_NONE_MATCH,
    header::IF_RANGE,
    header::IF_UNMODIFIED_SINCE,
];

/// Whether `headers` carry a conditional header.
pub fn is_conditional(headers: &HeaderMap) -> bool {
    CONDITIONAL.iter().any(|h| headers.contains_key(h))
}

/// The `Content-Disposition` of an attachment named by the bytes `name`: the quoted-string
/// fallback takes printable ASCII alone (a control character, a legal Linux filename byte,
/// would break the header, and a quote or backslash would end or escape the string), and
/// `filename*` carries the name percent-encoded as UTF-8.
pub fn attachment_disposition(name: &[u8]) -> (String, HeaderValue) {
    let filename: String = String::from_utf8_lossy(name)
        .chars()
        .map(|c| {
            if (' '..='~').contains(&c) && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let quoted = percent_encode(name, QUOTE).to_string();
    let value = format!("attachment; filename=\"{filename}\"; filename*=UTF-8''{quoted}");
    (
        filename,
        HeaderValue::from_str(&value).unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    )
}

/// A file to hand to the page.
pub struct Download {
    /// The file on disk the plain file response serves a request the paced stream cannot
    /// answer; `None` for a file that exists only for the length of the transfer, where such a
    /// request is refused with 405.
    pub fallback: Option<Pinned>,
    /// The file already open, for the paced stream.
    pub file: std::fs::File,
    pub size: u64,
    /// The name the audit trail records.
    pub audit_name: String,
    /// The name the attachment is offered under, as the filesystem spells it.
    pub download_name: Vec<u8>,
}

/// Stream `download` to the page as an attachment with the download pacing, or answer with
/// the plain audited file response when nothing is paced and there is a `fallback`.
pub async fn serve_paced_download(
    state: &Arc<FilesState>,
    auth: &RequestAuth,
    method: &Method,
    headers: &HeaderMap,
    download: Download,
) -> Response {
    let (filename, disposition) = attachment_disposition(&download.download_name);
    let cap = state
        .transfer_cap
        .active()
        .then(|| state.transfer_cap.clone());
    let gauge = if download.size >= TRANSFER_MIN_GAUGED_BYTES {
        state.session_gauge(auth).map(UplinkGauge::beside_stream)
    } else {
        None
    };
    let paced = (cap.is_some() || gauge.is_some() || download.fallback.is_none())
        && method == Method::GET
        && !headers.contains_key(header::RANGE)
        && !is_conditional(headers);
    if !paced {
        let Some(path) = &download.fallback else {
            return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")]).into_response();
        };
        let serve = FileServe {
            path,
            served_name: &download.audit_name,
            event: "file.download",
            remove: false,
            extra: vec![(header::CONTENT_DISPOSITION, disposition)],
        };
        return audited_file_response(state, method, headers, serve).await;
    }
    log::info!(
        target: "server",
        "Download '{filename}' ({} bytes): {}{}",
        download.size,
        if gauge.is_some() { "gauged" } else { "ungauged" },
        cap.as_ref().map(|c| format!(", capped at {:.1} Mbit/s", c.static_bps() as f64 / 125_000.0)).unwrap_or_default()
    );
    let content_type = mime_guess::from_path(Path::new(
        &String::from_utf8_lossy(&download.download_name).into_owned(),
    ))
    .first_raw()
    .unwrap_or("application/octet-stream");
    let stream = Streaming {
        file: tokio::fs::File::from_std(download.file),
        sent: 0,
        size: download.size,
        filename,
        audit_name: download.audit_name,
        cap,
        gauge,
        pacer: state.download_pacer.clone(),
        audit: state.hooks.lock().audit.clone(),
        done: false,
    };
    let body = Body::from_stream(futures::stream::unfold(stream, |mut s| async move {
        match s.step().await {
            Ok(Some(chunk)) => Some((Ok(chunk), s)),
            Ok(None) => None,
            Err(e) => Some((Err(e), s)),
        }
    }));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, download.size)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// One paced download in flight; dropped before the end, it logs the client's stop.
struct Streaming {
    file: tokio::fs::File,
    sent: u64,
    size: u64,
    filename: String,
    audit_name: String,
    cap: Option<Arc<TransferPacer>>,
    gauge: Option<UplinkGauge>,
    pacer: Arc<TransferPacer>,
    audit: Option<Arc<dyn AuditSink>>,
    done: bool,
}

impl Streaming {
    /// The next chunk, paced; `None` at the end, which records the download.
    async fn step(&mut self) -> std::io::Result<Option<Bytes>> {
        let chunk_size = if self.gauge.is_some() {
            gauged_chunk_size(&self.pacer)
        } else {
            1 << 20
        };
        let mut buf = vec![0u8; chunk_size];
        let n = self.file.read(&mut buf).await?;
        if n == 0 {
            self.done = true;
            if let Some(audit) = &self.audit
                && let serde_json::Value::Object(fields) =
                    json!({"filename": self.audit_name, "size_bytes": self.size, "partial": false})
            {
                audit.emit("file.download", fields);
            }
            return Ok(None);
        }
        buf.truncate(n);
        if let Some(cap) = &self.cap {
            cap.pace(n).await;
        }
        if let Some(gauge) = &mut self.gauge
            && !pace_gauged(&self.pacer, gauge, n).await
        {
            self.gauge = None;
        }
        self.sent += n as u64;
        Ok(Some(Bytes::from(buf)))
    }
}

impl Drop for Streaming {
    fn drop(&mut self) {
        if !self.done {
            log::info!(
                target: "server",
                "Download '{}' stopped by the client after {} of {} bytes: the connection closed",
                self.filename, self.sent, self.size
            );
        }
    }
}

/// A file the plain file response serves (`audited_file_response`).
pub struct FileServe<'a> {
    /// The file pinned when its name was checked.
    pub path: &'a Pinned,
    /// The name the audit trail records.
    pub served_name: &'a str,
    /// The audit event: `file.download`, or `print.document`.
    pub event: &'a str,
    /// Delete the file once it went out whole.
    pub remove: bool,
    /// Headers added to the response, the `Content-Disposition` among them.
    pub extra: Vec<(HeaderName, HeaderValue)>,
}

/// An HTTP date at whole-second precision, as conditional file validators require.
#[cfg(target_os = "windows")]
fn http_date(seconds: i64) -> String {
    jiff::Timestamp::from_second(seconds)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .strftime("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}

/// A standard IMF-fixdate header's timestamp; an unsupported header is ignored.
#[cfg(target_os = "windows")]
fn http_date_value(headers: &HeaderMap, name: HeaderName) -> Option<i64> {
    let text = headers.get(name)?.to_str().ok()?.trim();
    let fixdate = text.strip_suffix("GMT").map_or_else(
        || text.to_string(),
        |prefix| format!("{}+0000", prefix.trim_end()),
    );
    jiff::fmt::rfc2822::parse(&fixdate)
        .ok()
        .map(|date| date.timestamp().as_second())
}

/// Evaluate validation headers on a held file before any range is selected.
#[cfg(target_os = "windows")]
fn unavailable_condition(headers: &HeaderMap, stamp: (i64, i64), etag: &str) -> Option<StatusCode> {
    let matches = |name: HeaderName| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(',')
                    .any(|tag| tag.trim() == etag || tag.trim() == "*")
            })
            .unwrap_or(true)
    };
    if !matches(header::IF_MATCH) {
        return Some(StatusCode::PRECONDITION_FAILED);
    }
    if let Some(date) = http_date_value(headers, header::IF_UNMODIFIED_SINCE)
        && stamp.0 > date
    {
        return Some(StatusCode::PRECONDITION_FAILED);
    }
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|tag| {
                let tag = tag.trim();
                tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag
            })
        });
    if unchanged
        || (!headers.contains_key(header::IF_NONE_MATCH)
            && http_date_value(headers, header::IF_MODIFIED_SINCE)
                .is_some_and(|date| stamp.0 <= date))
    {
        return Some(StatusCode::NOT_MODIFIED);
    }
    None
}

/// One inclusive byte range. An unsupported multiple-range request falls back to the whole
/// entity; 416 is reserved for a range the file cannot satisfy.
#[cfg(target_os = "windows")]
fn single_range(headers: &HeaderMap, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(value) = headers.get(header::RANGE) else {
        return Ok(None);
    };
    if size == 0 {
        return Err(());
    }
    let text = value.to_str().map_err(|_| ())?.trim();
    let Some(spec) = text.strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let (first, last) = spec.split_once('-').ok_or(())?;
    let start = if first.trim().is_empty() {
        let suffix = last.trim().parse::<u64>().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        size.saturating_sub(suffix)
    } else {
        let start = first.trim().parse::<u64>().map_err(|_| ())?;
        if start >= size {
            return Err(());
        }
        start
    };
    let end = if last.trim().is_empty() || first.trim().is_empty() {
        size - 1
    } else {
        last.trim().parse::<u64>().map_err(|_| ())?.min(size - 1)
    };
    (start < size && start <= end)
        .then_some((start, end))
        .ok_or(())
        .map(Some)
}

/// Serve a plain file response from a pinned native Windows handle and its same-handle metadata.
/// `pinned` supplies only the MIME name here; no path is opened to produce the response.
#[cfg(target_os = "windows")]
async fn serve_open_handle(
    pinned: &Pinned,
    method: &Method,
    headers: &HeaderMap,
    file: std::fs::File,
    metadata: std::fs::Metadata,
) -> Response {
    use tokio::io::AsyncSeekExt;
    use tokio_util::io::ReaderStream;

    let stamp = super::confine::mtime_pair(&metadata);
    let size = metadata.len();
    let etag = format!("\"{:x}-{:x}-{:x}\"", stamp.0, stamp.1, size);
    let mut status = StatusCode::OK;
    if let Some(refusal) = unavailable_condition(headers, stamp, &etag) {
        status = refusal;
    }
    let allowed_range = headers.get(header::IF_RANGE).is_none_or(|value| {
        value.to_str().ok().is_some_and(|text| {
            text.trim() == etag
                || http_date_value(headers, header::IF_RANGE).is_some_and(|date| stamp.0 <= date)
        })
    });
    let range = if status == StatusCode::OK && allowed_range {
        match single_range(headers, size) {
            Ok(selected) => selected,
            Err(()) => {
                status = StatusCode::RANGE_NOT_SATISFIABLE;
                None
            }
        }
    } else {
        None
    };
    if range.is_some() {
        status = StatusCode::PARTIAL_CONTENT;
    }
    let (offset, length) = range.map_or((0, size), |(start, end)| (start, end - start + 1));
    let mut builder = Response::builder()
        .status(status)
        .header(
            header::CONTENT_LENGTH,
            if matches!(
                status,
                StatusCode::RANGE_NOT_SATISFIABLE
                    | StatusCode::NOT_MODIFIED
                    | StatusCode::PRECONDITION_FAILED
            ) {
                0
            } else {
                length
            },
        )
        .header(
            header::CONTENT_TYPE,
            mime_guess::from_path(pinned.as_path())
                .first_raw()
                .unwrap_or("application/octet-stream"),
        )
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, etag)
        .header(header::LAST_MODIFIED, http_date(stamp.0));
    if let Some((start, end)) = range {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    } else if status == StatusCode::RANGE_NOT_SATISFIABLE {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes */{size}"));
    }
    let response = if method == Method::HEAD
        || !matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT)
    {
        builder.body(Body::empty())
    } else {
        let mut file = tokio::fs::File::from_std(file);
        match file.seek(std::io::SeekFrom::Start(offset)).await {
            Ok(_) => builder.body(Body::from_stream(ReaderStream::with_capacity(
                file.take(length),
                64 * 1024,
            ))),
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    };
    response.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The plain file response for `file`, serving only the object its pin holds. Linux lets
/// `ServeFile` negotiate `HEAD`, `Range`, and conditional requests on `/proc/self/fd`; Windows
/// gives its native handle to the matching response implementation rather than naming it again.
pub async fn serve_pinned(file: &Pinned, request: Request<Body>) -> Response {
    #[cfg(not(target_os = "windows"))]
    {
        let mut response = match ServeFile::new(file.proc_path()).oneshot(request).await {
            Ok(response) => response.map(Body::new),
            Err(e) => match e {},
        };
        if let Some(content_type) = response.headers_mut().get_mut(header::CONTENT_TYPE) {
            *content_type = mime_guess::from_path(file.as_path())
                .first_raw()
                .map(HeaderValue::from_static)
                .unwrap_or_else(|| HeaderValue::from_static("application/octet-stream"));
        }
        response
    }

    #[cfg(target_os = "windows")]
    {
        let (parts, _) = request.into_parts();
        let failure = |error: &std::io::Error| {
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::PermissionDenied
            ) {
                StatusCode::NOT_FOUND.into_response()
            } else {
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        };
        let opened = match file.open_file() {
            Ok(file) => file,
            Err(error) => return failure(&error),
        };
        let metadata = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => return failure(&error),
        };
        serve_open_handle(file, &parts.method, &parts.headers, opened, metadata).await
    }
}

/// A file served whole or in part by the plain file response, recorded for the audit as
/// `event` once it goes out: the whole file or the range asked for, with the bytes served. A
/// `HEAD` serves headers alone and records nothing. With `remove`, a file that went out whole
/// is deleted; the response holds the open file, so the deletion takes nothing from it.
pub async fn audited_file_response(
    state: &Arc<FilesState>,
    method: &Method,
    headers: &HeaderMap,
    serve: FileServe<'_>,
) -> Response {
    let mut builder = Request::builder().method(method.clone()).uri("/");
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let Ok(request) = builder.body(Body::empty()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = serve_pinned(serve.path, request).await;
    for (name, value) in serve.extra {
        response.headers_mut().insert(name, value);
    }
    let status = response.status();
    if method == Method::GET && matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
        let size = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        state.audit(
            serve.event,
            json!({"filename": serve.served_name, "size_bytes": size, "partial": status == StatusCode::PARTIAL_CONTENT}),
        );
        if serve.remove && status == StatusCode::OK {
            let _ = serve.path.remove_file();
        }
    }
    response
}
