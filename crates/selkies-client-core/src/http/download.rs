/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What is taken from a session in parts, as it comes, so that nothing is too large for the memory.
//!
//! A download ends in one of three ways besides being whole: it is more than its taker allowed, the
//! connection broke, or nothing came for [`STALLED`]. How long the whole takes is no matter, since a
//! slow connection is not a broken one.

use std::time::Duration;

use bytes::Bytes;
use http::{Method, header};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use url::Url;

use super::api::{SelkiesHttpClient, validated_relative_segments};
use crate::types::{ClientCoreError, Result};

/// How long nothing may come before a download counts as cut off.
const STALLED: Duration = Duration::from_secs(60);

/// How long a server may take to pack a folder, of which nothing comes before all of it is packed.
const PACKED: Duration = Duration::from_secs(1_800);

/// What a session has to give.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source<'a> {
    /// A file, by its path in the file manager.
    File(&'a str),
    /// A folder, by its path in the file manager, as a zip archive.
    Folder(&'a str),
    /// A printed document, by its name in the spool, which it leaves once it went out whole.
    Printed(&'a str),
}

/// A download that has begun.
#[derive(Debug)]
pub struct Download {
    body: Incoming,
    /// The route it comes from, for what is said of its failure.
    route: String,
    came: u64,
    most: u64,
}

impl Download {
    /// The next part, or `None` once all has come.
    ///
    /// # Errors
    ///
    /// Where more comes than is taken, the connection breaks, or nothing comes any more: what came by
    /// then is not the whole.
    pub async fn next(&mut self) -> Result<Option<Bytes>> {
        loop {
            let part = tokio::time::timeout(STALLED, self.body.frame()).await;
            let part = part.map_err(|_| self.failed("nothing came any more"))?;
            let Some(part) = part else { return Ok(None) };
            let part = part.map_err(|e| {
                log::info!(target: "http", "{} broke off after {} bytes: {e}", self.route, self.came);
                ClientCoreError::Broken
            })?;
            let Ok(part) = part.into_data() else { continue };
            self.came = self.came.saturating_add(part.len() as u64);
            if self.came > self.most {
                return Err(self.failed(&too_much(self.most)));
            }
            return Ok(Some(part));
        }
    }

    /// How many bytes have come.
    #[must_use]
    pub fn came(&self) -> u64 {
        self.came
    }

    fn failed(&self, why: &str) -> ClientCoreError {
        ClientCoreError::Http(format!("{}: {why}", self.route))
    }
}

fn too_much(most: u64) -> String {
    format!("more than the {most} bytes that are taken")
}

impl SelkiesHttpClient {
    fn source_url(&self, source: Source<'_>) -> Result<Url> {
        let (route, segments) = match source {
            Source::File(path) => ("/api/files", validated_relative_segments(path)?),
            Source::Folder(path) => {
                let mut url = self.api_url("/api/file-manager/zip")?;
                url.query_pairs_mut().append_pair("path", path);
                return Ok(url);
            }
            // One name: a slash in it is escaped, and dots alone would name another route.
            Source::Printed("" | "." | "..") => {
                return Err(ClientCoreError::Http(
                    "a document without a name".to_owned(),
                ));
            }
            Source::Printed(name) => ("/api/print", vec![name]),
        };
        let mut url = self.api_url(route)?;
        url.path_segments_mut()
            .map_err(|()| ClientCoreError::InvalidUrl("cannot modify URL path".to_owned()))?
            .extend(segments);
        Ok(url)
    }

    /// Begins to take what `source` names, at most `most` bytes of it.
    ///
    /// # Errors
    ///
    /// Where the server has no such thing ([`ClientCoreError::NotFound`]), does not give it or does
    /// not answer, or says that it is larger.
    pub async fn download(&self, source: Source<'_>, most: u64) -> Result<Download> {
        let url = self.source_url(source)?;
        let failed = |why: &str| ClientCoreError::Http(format!("{}: {why}", url.path()));
        let patience = match source {
            Source::Folder(_) => PACKED,
            Source::File(_) | Source::Printed(_) => STALLED,
        };
        let response = self.respond(Method::GET, &url, None, Bytes::new(), &[]);
        let response = tokio::time::timeout(patience, response).await;
        let response = response.map_err(|_| failed("no answer"))??;
        let length = response.headers().get(header::CONTENT_LENGTH);
        let length = length.and_then(|length| length.to_str().ok()?.parse::<u64>().ok());
        if length.is_some_and(|length| length > most) {
            return Err(failed(&too_much(most)));
        }
        Ok(Download {
            body: response.into_body(),
            route: url.path().to_owned(),
            came: 0,
            most,
        })
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::types::ClientConfig;

    /// A client of a server that gives one answer and goes, or stays with `stays`, and the first line
    /// it was asked with.
    async fn answered(
        answer: &'static [u8],
        stays: bool,
    ) -> (SelkiesHttpClient, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let address = listener.local_addr().expect("an address");
        let asked = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("a client");
            let mut request = vec![0; 4096];
            let read = stream.read(&mut request).await.expect("a request");
            stream.write_all(answer).await.expect("answered");
            if stays {
                std::future::pending::<()>().await;
            }
            let request = String::from_utf8_lossy(&request[..read]).into_owned();
            request.lines().next().unwrap_or_default().to_owned()
        });
        let config = ClientConfig::new(format!("http://{address}/sub"));
        (SelkiesHttpClient::new(&config).expect("a client"), asked)
    }

    /// All of a download.
    async fn whole(http: &SelkiesHttpClient, source: Source<'_>, most: u64) -> Result<Vec<u8>> {
        let mut download = http.download(source, most).await?;
        let mut all = Vec::new();
        while let Some(part) = download.next().await? {
            all.extend_from_slice(&part);
        }
        assert_eq!(download.came(), all.len() as u64);
        Ok(all)
    }

    #[tokio::test]
    async fn a_file_comes_whole_from_the_route_of_its_kind() {
        let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\nhello file!";
        let routes = [
            (
                Source::File("docs/what is it?.txt"),
                "/api/files/docs/what%20is%20it%3F.txt",
            ),
            (
                Source::Folder("trip/days"),
                "/api/file-manager/zip?path=trip%2Fdays",
            ),
            (Source::Printed("../a.pdf"), "/api/print/..%2Fa.pdf"),
        ];
        for (source, route) in routes {
            let (http, asked) = answered(answer, false).await;
            let came = whole(&http, source, 11).await.expect("whole");
            assert_eq!(came, b"hello file!");
            let line = format!("GET /sub{route} HTTP/1.1");
            assert_eq!(asked.await.expect("asked"), line);
        }
        let (http, _) = answered(answer, false).await;
        for nameless in ["", ".", ".."] {
            assert!(http.source_url(Source::Printed(nameless)).is_err());
        }
        assert!(http.source_url(Source::File("a/../../b")).is_err());
    }

    #[tokio::test]
    async fn what_is_cut_off_too_large_or_gone_is_no_file() {
        let source = Source::Printed("a.pdf");
        let cut = b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\nhello";
        let (http, _) = answered(cut, false).await;
        let why = whole(&http, source, 99).await.expect_err("cut off");
        assert!(matches!(why, ClientCoreError::Broken), "{why}");
        // One that says its size is refused before any of it is taken, and one that does not as
        // soon as it is over.
        let said = b"HTTP/1.1 200 OK\r\ncontent-length: 10737418240\r\n\r\nhello";
        let (http, _) = answered(said, false).await;
        assert!(http.download(source, 1 << 30).await.is_err());
        let endless = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nhello file!";
        let (http, _) = answered(endless, false).await;
        let why = whole(&http, source, 5).await.expect_err("too large");
        assert!(why.to_string().contains("more than the 5 bytes"), "{why}");
        let full = b"HTTP/1.1 400 Bad Request\r\ncontent-length: 46\r\n\r\n\
            {\"message\":\"No space left\\n\",\"status\":\"error\"}";
        let (http, _) = answered(full, false).await;
        let why = http.download(source, 99).await.expect_err("full");
        assert_eq!(why.to_string(), "the server says: No space left");
        let gone = b"HTTP/1.1 404 Not Found\r\ncontent-length: 4\r\n\r\ngone";
        let (http, _) = answered(gone, false).await;
        let why = http.download(source, 99).await.expect_err("gone");
        assert!(matches!(why, ClientCoreError::NotFound(_)), "{why}");
    }

    #[tokio::test]
    async fn a_download_of_which_nothing_comes_any_more_ends() {
        let begun = b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\nhello";
        let (http, _) = answered(begun, true).await;
        let mut download = http.download(Source::File("a"), 99).await.expect("begun");
        let part = download.next().await.expect("a part").expect("a part");
        assert_eq!(part.as_ref(), b"hello");
        tokio::time::pause();
        let begun = tokio::time::Instant::now();
        assert!(download.next().await.is_err());
        assert!(begun.elapsed() >= STALLED);
    }
}
