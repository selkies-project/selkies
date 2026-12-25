/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What tower-http serves on Windows for one request: the entry the check pinned, whatever path it
//! is asked for, read through the handle that holds it, since a handle has no path to name it by.

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use selkies_confine::Pinned;
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tower::ServiceExt;
use tower_http::services::ServeDir;
use tower_http::services::fs::{Backend, File};

/// The filesystem of one request.
#[derive(Clone)]
pub(crate) struct PinnedEntry(pub(crate) Arc<Pinned>);

/// A file opened from what a [`Pinned`] holds.
pub(crate) struct PinnedFile(tokio::fs::File);

type Answer<T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send>>;

/// Open what `entry` holds, off the request's own thread. A directory is not found, which
/// `ServeDir` answers with a 404: opened again it may be had as a file no byte is read of.
async fn opened(entry: Arc<Pinned>) -> io::Result<tokio::fs::File> {
    if !entry.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let file = tokio::task::spawn_blocking(move || entry.open()).await;
    Ok(tokio::fs::File::from_std(file.map_err(io::Error::other)??))
}

impl AsyncRead for PinnedFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncSeek for PinnedFile {
    fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        Pin::new(&mut self.0).start_seek(position)
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut self.0).poll_complete(cx)
    }
}

impl File for PinnedFile {
    type Metadata = std::fs::Metadata;
    type MetadataFuture<'a> =
        Pin<Box<dyn Future<Output = io::Result<std::fs::Metadata>> + Send + 'a>>;

    fn metadata(&self) -> Self::MetadataFuture<'_> {
        Box::pin(self.0.metadata())
    }
}

impl Backend for PinnedEntry {
    type File = PinnedFile;
    type Metadata = std::fs::Metadata;
    type OpenFuture = Answer<PinnedFile>;
    type MetadataFuture = Answer<std::fs::Metadata>;

    fn open(&self, _path: PathBuf) -> Self::OpenFuture {
        let entry = self.0.clone();
        Box::pin(async move { Ok(PinnedFile(opened(entry).await?)) })
    }

    fn metadata(&self, _path: PathBuf) -> Self::MetadataFuture {
        let entry = self.0.clone();
        Box::pin(async move { opened(entry).await?.metadata().await })
    }
}

/// The plain file response for `file`: `HEAD`, `Range`, and the conditionals answered from the
/// object it holds, its type guessed from the name the check resolved.
pub(crate) async fn serve(file: &Pinned, mut request: Request<Body>) -> Response {
    let Ok(held) = file.try_clone() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    *request.uri_mut() = Uri::from_static("/entry");
    let service = ServeDir::with_backend("", PinnedEntry(Arc::new(held)))
        .append_index_html_on_directories(false);
    let mut response = match service.oneshot(request).await {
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
