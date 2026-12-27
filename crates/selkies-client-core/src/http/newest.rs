/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Asks which release of Selkies is the newest, with one request that says nothing of who asks: it
//! names neither the version nor the system, and brings no cookie. GitHub answers the address of the
//! latest release with the way to the release itself, whose end is the version.

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, header};
use http_body_util::Full;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use url::Url;

use crate::tls::build_rustls_client_config;
use crate::types::{ClientCoreError, Result, TlsPolicy};

/// Where the project's releases are.
pub const RELEASES: &str = "https://github.com/selkies-project/selkies/releases";

/// How long an answer may take.
const PATIENCE: Duration = Duration::from_secs(20);

/// The version of a release, or of a build that is to become one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    numbers: [u32; 3],
    /// It came before the release of these numbers.
    early: bool,
}

impl Version {
    /// Reads `2.4.0`, and what a version is called before it (`2.4.0-rc.1`) or after it
    /// (`2.4.0.post1`).
    #[must_use]
    pub fn read(word: &str) -> Option<Self> {
        let digits = word.find(|c: char| !c.is_ascii_digit() && c != '.');
        let (numbers, rest) = word.split_at(digits.unwrap_or(word.len()));
        let mut parts = numbers.trim_end_matches('.').split('.').map(str::parse);
        let numbers = [
            parts.next()?.ok()?,
            parts.next()?.ok()?,
            parts.next()?.ok()?,
        ];
        let after = rest.is_empty() || rest.trim_start_matches('-').starts_with("post");
        parts.next().is_none().then_some(Self {
            numbers,
            early: !after,
        })
    }

    /// The version of this build, where it has one: a build of the main branch does not.
    #[must_use]
    pub fn own() -> Option<Self> {
        Self::read(env!("CARGO_PKG_VERSION")).filter(|own| own.numbers != [0; 3])
    }

    /// Whether somebody who has `self` is to hear of `other`.
    #[must_use]
    pub fn is_older_than(self, other: Self) -> bool {
        !other.early
            && (self.numbers < other.numbers || (self.early && self.numbers == other.numbers))
    }

    /// The page of the release.
    #[must_use]
    pub fn page(self) -> String {
        format!("{RELEASES}/tag/{self}")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.numbers;
        write!(f, "{major}.{minor}.{patch}")
    }
}

/// The newest release at `releases`, by where its address `latest` leads. Nothing else is asked, and
/// that way is not followed.
///
/// # Errors
///
/// Where nobody answers, or the answer leads to no release.
pub async fn newest_release(releases: &str) -> Result<Version> {
    let url = format!("{releases}/latest");
    let failed = |why: &dyn fmt::Display| ClientCoreError::Http(format!("{url}: {why}"));
    let host = Url::parse(&url).ok();
    let host = host.as_ref().and_then(Url::host_str).unwrap_or_default();
    let tls = build_rustls_client_config(&TlsPolicy::SystemRoots, host)?;
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config((*tls).clone())
        .https_or_http()
        .enable_http1()
        .build();
    let client = Client::builder(TokioExecutor::new()).build::<_, Full<Bytes>>(connector);
    let request = Request::builder()
        .method(Method::HEAD)
        .uri(&url)
        .header(header::USER_AGENT, "selkies-client")
        .body(Full::default())
        .map_err(|e| failed(&e))?;
    let answer = tokio::time::timeout(PATIENCE, client.request(request)).await;
    let answer = answer.map_err(|e| failed(&e))?.map_err(|e| failed(&e))?;
    let leads = answer.headers().get(header::LOCATION);
    let version = leads
        .and_then(|to| to.to_str().ok()?.rsplit_once("/releases/tag/"))
        .and_then(|(_, tag)| Version::read(tag));
    version.ok_or_else(|| failed(&format_args!("{} leads to no release", answer.status())))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    fn version(word: &str) -> Version {
        Version::read(word).expect(word)
    }

    #[test]
    fn a_version_is_older_than_the_releases_after_it_alone() {
        let older = |own: &str, other: &str| version(own).is_older_than(version(other));
        assert!(older("2.4.0", "2.4.1"));
        assert!(older("2.9.0", "2.10.0"));
        assert!(older("2.4.0-rc.1", "2.4.0"));
        assert!(!older("2.4.0", "2.4.0"));
        assert!(!older("2.4.0", "2.3.9"));
        assert!(!older("2.4.0", "2.4.0.post1"), "the client is the same");
        assert!(!older("2.4.0", "2.5.0rc1"), "one that is not out");
        assert!(!older("2.4.0-post.1", "2.4.0"));
    }

    #[test]
    fn what_is_no_version_is_none() {
        for word in [
            "",
            "2.4",
            "2.4.0.1",
            "v2.4.0",
            "2.4.99999999999",
            "../2.4.0",
            "latest",
        ] {
            assert_eq!(Version::read(word), None, "{word}");
        }
        assert_eq!(version("2.4.0rc1").page(), format!("{RELEASES}/tag/2.4.0"));
    }

    async fn asked(answer: &'static str) -> (String, Result<Version>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let at = listener.local_addr().expect("its address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("a request");
            let mut said = vec![0; 4096];
            let length = stream.read(&mut said).await.expect("said");
            stream.write_all(answer.as_bytes()).await.expect("told");
            String::from_utf8_lossy(&said[..length]).into_owned()
        });
        let found = newest_release(&format!("http://{at}/o/r/releases")).await;
        (
            server
                .await
                .expect("served")
                .replace(&at.to_string(), "host"),
            found,
        )
    }

    #[tokio::test]
    async fn the_request_says_nothing_of_who_asks() {
        let (said, found) = asked(
            "HTTP/1.1 302 Found\r\nlocation: https://github.com/o/r/releases/tag/2.5.0\r\ncontent-length: 0\r\n\r\n",
        )
        .await;
        assert_eq!(found.expect("a release"), version("2.5.0"));
        let mut lines: Vec<String> = said.trim().lines().map(str::to_lowercase).collect();
        lines.sort();
        let wanted = [
            "head /o/r/releases/latest http/1.1",
            "host: host",
            "user-agent: selkies-client",
        ];
        assert_eq!(lines, wanted);
    }

    #[tokio::test]
    async fn an_answer_that_leads_to_no_release_is_none() {
        for answer in [
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n",
            "HTTP/1.1 302 Found\r\nlocation: https://github.com/o/r/releases\r\ncontent-length: 0\r\n\r\n",
            "HTTP/1.1 302 Found\r\nlocation: https://x/releases/tag/<b>\r\ncontent-length: 0\r\n\r\n",
        ] {
            assert!(asked(answer).await.1.is_err(), "{answer}");
        }
    }
}
