/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! How a room is entered: from a link to what its page tells of it.
//!
//! The server has one way in, the page a browser opens, and answers in HTML. An invite is no
//! person's: its page sends on to another with a token of the guest's own, who is somebody new in the
//! room each time the invite is opened. So [`Ticket::link`] holds the link by which the same person
//! comes back, and an invite is opened once.
//!
//! The page carries what it knows as JSON in an attribute of its script, and before that was so, in
//! the script itself. Nothing else of it is read.

use bytes::Bytes;
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Full, Limited};
use selkies_client_core::reach::Reach;
use selkies_client_core::{AuthConfig, ClientConfig, TlsPolicy};
use serde_json::Value;
use thiserror::Error;
use url::Url;

use super::words::{Permission, Rules};
use crate::client::https_client;
use crate::error::SealSkinError;

/// The most of a room's page that is read.
const MOST_PAGE: usize = 1024 * 1024;
/// How long the server has for the page. One that has to tell a session's container of a new guest
/// waits a second for each of its two doors.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);
/// What stands before the JSON in the page, now and on servers before 0.5.3.
const IN_ATTRIBUTE: &str = "data-collab=\"";
const IN_SCRIPT: &str = "window.COLLAB_DATA = ";

/// The address of a room with a token in it, which lets in whoever has it.
#[derive(Clone, PartialEq, Eq)]
pub struct RoomLink {
    /// `https://host:port/`, and nothing else.
    origin: Url,
    session: String,
    token: String,
}

impl std::fmt::Debug for RoomLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RoomLink").field(&self.address()).finish()
    }
}

/// Whether `text` is the id of a session, which is a UUID.
fn is_session(text: &str) -> bool {
    let mut parts = text.split('-');
    let long = |part: &str| part.len();
    let lengths: Vec<usize> = parts.by_ref().map(long).collect();
    lengths == [8, 4, 4, 4, 12] && text.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
}

impl RoomLink {
    /// Reads an address as a room's (`https://host/room/<session>?token=...`), `None` where it is not
    /// one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut url = Url::parse(text.trim()).ok()?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return None;
        }
        let session = url.path().strip_prefix("/room/")?.trim_end_matches('/');
        let session = is_session(session).then(|| session.to_ascii_lowercase())?;
        let mut pairs = url.query_pairs();
        let token = pairs.find(|(name, _)| name == "token")?.1.into_owned();
        if token.is_empty() {
            return None;
        }
        url.set_path("/");
        url.set_query(None);
        url.set_fragment(None);
        let _ = url.set_username("");
        let _ = url.set_password(None);
        Some(Self {
            origin: url,
            session,
            token,
        })
    }

    /// The session the room is around.
    #[must_use]
    pub fn session(&self) -> &str {
        &self.session
    }

    /// The token that lets in.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The server's `https://host:port/`.
    #[must_use]
    pub const fn origin(&self) -> &Url {
        &self.origin
    }

    /// The address without what lets in, as it may be shown.
    #[must_use]
    pub fn address(&self) -> String {
        format!("{}room/{}", self.origin, self.session)
    }

    /// The whole address, for somebody who is to come in by it.
    #[must_use]
    pub fn to_url(&self) -> String {
        let mut url = self.origin.clone();
        url.set_path(&format!("/room/{}", self.session));
        url.query_pairs_mut().append_pair("token", &self.token);
        url.into()
    }

    /// The same room by another token.
    fn with_token(&self, token: String) -> Self {
        Self {
            token,
            ..self.clone()
        }
    }

    /// The link of this room that the server names as a path of its own.
    fn beside(&self, path: &str) -> Option<Self> {
        let link = Self::parse(self.origin.join(path).ok()?.as_str())?;
        (link.origin == self.origin && link.session == self.session).then_some(link)
    }
}

/// Why a room was not entered.
#[derive(Debug, Error)]
pub enum DoorError {
    /// The token lets nobody in, or no longer.
    #[error("the link is not valid any more")]
    Refused,
    /// The session is over, or there never was one.
    #[error("there is no such room")]
    Gone,
    #[error("the room is full")]
    Full,
    /// The server lets this client in nowhere, in its own words.
    #[error("{0}")]
    NotHere(String),
    /// It did not come to an answer, or to none that is a room's.
    #[error(transparent)]
    Failed(#[from] SealSkinError),
}

/// What somebody is given at the door.
#[derive(Clone)]
pub struct Ticket {
    /// By which the same person comes in again.
    pub link: RoomLink,
    /// What they are in the room; it is theirs for as long as the room is there.
    pub permission: Permission,
    pub rules: Rules,
    /// The links by which others come in, as far as this person may hand them out.
    pub invites: Invites,
    /// What the proxy before the session wants to see.
    cookies: String,
    tls: TlsPolicy,
    reach: Reach,
}

impl std::fmt::Debug for Ticket {
    /// Without the cookies, which let in as the token does.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ticket")
            .field("link", &self.link)
            .field("permission", &self.permission)
            .field("rules", &self.rules)
            .finish_non_exhaustive()
    }
}

/// The links a room is shared by.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Invites {
    /// For somebody who takes part.
    pub participant: Option<RoomLink>,
    /// For somebody who watches.
    pub viewer: Option<RoomLink>,
}

impl Ticket {
    /// Who this is to the room.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.link.token
    }

    /// The stream of the room's session. The proxy before it and the server in it each ask who this
    /// is: the one by the cookie, the other by the token.
    #[must_use]
    pub fn stream(&self) -> ClientConfig {
        let mut config = self.config(&format!("/{}/", self.link.session));
        config.auth = AuthConfig::Token {
            token: self.link.token.clone(),
        };
        config.cookie.clone_from(&self.cookies);
        config
    }

    /// A connection to the room's server itself.
    pub(super) fn config(&self, path: &str) -> ClientConfig {
        let mut url = self.link.origin.clone();
        url.set_path(path);
        let mut config = ClientConfig::new(url);
        config.tls_policy = self.tls.clone();
        config.reach = self.reach;
        config
    }
}

/// Goes in by `link`, with the certificates of `tls` and as far as `reach`. An invite makes somebody
/// new of whoever comes by it.
///
/// # Errors
///
/// Why the room is not entered, [`SealSkinError::untrusted`] among it where its user is to be asked
/// about the certificate first; nothing was sent then.
pub async fn enter(link: &RoomLink, tls: &TlsPolicy, reach: Reach) -> Result<Ticket, DoorError> {
    let mut link = link.clone();
    let mut answer = ask(&link, tls, reach).await?;
    if answer.status().is_redirection() {
        let to = answer.headers().get(header::LOCATION);
        let to = to.and_then(|to| to.to_str().ok());
        link = to
            .and_then(|to| link.beside(to))
            .ok_or_else(|| odd("it sends on to somewhere else"))?;
        answer = ask(&link, tls, reach).await?;
    }
    let status = answer.status();
    let cookies = cookies(answer.headers(), &link);
    let page = Limited::new(answer.into_body(), MOST_PAGE).collect();
    let page = tokio::time::timeout(PATIENCE, page)
        .await
        .map_err(|_| odd("its page does not end"))?
        .map_err(|e| odd(&format!("its page was not read: {e}")))?
        .to_bytes();
    let page = String::from_utf8_lossy(&page);
    match status {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED => return Err(DoorError::Refused),
        StatusCode::NOT_FOUND => return Err(DoorError::Gone),
        // The one refusal that is a page.
        StatusCode::FORBIDDEN => {
            let said: Option<Value> = serde_json::from_str(&page).ok();
            return Err(
                match said.as_ref().and_then(|said| said["detail"].as_str()) {
                    Some(why) => DoorError::NotHere(why.chars().take(400).collect()),
                    None => DoorError::Full,
                },
            );
        }
        status => {
            return Err(DoorError::Failed(SealSkinError::HttpStatus {
                status: status.as_u16(),
                path: format!("/room/{}", link.session),
                body: page.chars().take(200).collect(),
            }));
        }
    }
    let told = told(&page).ok_or_else(|| odd("its page is not a room's"))?;
    let word = |name: &str| told.get(name).and_then(Value::as_str);
    // Whoever comes in by the session's own token is told the one of the room.
    let token = word("userToken").filter(|token| !token.is_empty());
    let token = token.ok_or_else(|| odd("its page does not say who this is"))?;
    let link = link.with_token(token.to_owned());
    let permission = match (word("userRole"), word("userPermission")) {
        (Some("controller"), _) => Permission::Controller,
        (_, Some("participant")) => Permission::Participant,
        _ => Permission::ReadOnly,
    };
    let invite = |name: &str| word(name).and_then(|path| link.beside(path));
    Ok(Ticket {
        permission,
        rules: Rules::read(told.get("rules")),
        invites: Invites {
            participant: invite("participantJoinUrl"),
            viewer: invite("readonlyJoinUrl"),
        },
        cookies,
        tls: tls.clone(),
        reach,
        link,
    })
}

fn odd(why: &str) -> DoorError {
    DoorError::Failed(SealSkinError::Protocol(format!("the room: {why}")))
}

async fn ask(
    link: &RoomLink,
    tls: &TlsPolicy,
    reach: Reach,
) -> Result<http::Response<hyper::body::Incoming>, DoorError> {
    let host = link.origin.host_str().unwrap_or_default();
    let port = link.origin.port_or_known_default().unwrap_or(443);
    let http = https_client(tls, &format!("{host}:{port}"), reach)?;
    let request = Request::builder()
        .method(Method::GET)
        .uri(link.to_url())
        .body(Full::new(Bytes::new()))
        .map_err(|e| odd(&e.to_string()))?;
    let answer = tokio::time::timeout(PATIENCE, http.request(request)).await;
    let answer = answer.map_err(|_| odd("the server does not answer"))?;
    answer.map_err(|e| {
        let untrusted = SealSkinError::of_certificate(&e);
        // What the library says of a request names its address, and that lets in.
        let of =
            std::error::Error::source(&e).map_or_else(|| "no connection".into(), |e| e.to_string());
        DoorError::Failed(untrusted.unwrap_or(SealSkinError::Http(of)))
    })
}

/// The cookies of the room that the server sets, the one it reads the token from among them.
fn cookies(headers: &http::HeaderMap, link: &RoomLink) -> String {
    let set = headers.get_all(header::SET_COOKIE).iter();
    let pairs = set.filter_map(|set| set.to_str().ok()?.split(';').next());
    let own = format!("collab_token_{}", link.session);
    let others = pairs.map(str::trim).filter(|pair| {
        let name = pair.split('=').next().unwrap_or_default();
        name.ends_with(&link.session) && name != own && pair.len() < 4_096
    });
    let own = format!("{own}={}", link.token);
    let all: Vec<&str> = std::iter::once(own.as_str())
        .chain(others.take(8))
        .collect();
    all.join("; ")
}

/// What a room's page tells its script.
fn told(page: &str) -> Option<Value> {
    if let Some(at) = page.find(IN_ATTRIBUTE) {
        let rest = &page[at + IN_ATTRIBUTE.len()..];
        return serde_json::from_str(&unescaped(&rest[..rest.find('"')?])).ok();
    }
    let rest = &page[page.find(IN_SCRIPT)? + IN_SCRIPT.len()..];
    let mut values = serde_json::Deserializer::from_str(rest).into_iter();
    values.next()?.ok()
}

/// Text as it was before it was made an attribute of HTML.
fn unescaped(text: &str) -> String {
    let marks = [
        ("&quot;", "\""),
        ("&#34;", "\""),
        ("&#x27;", "'"),
        ("&#39;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        // Last, so that what it gives begins no other.
        ("&amp;", "&"),
    ];
    marks.iter().fold(text.to_owned(), |text, (mark, letter)| {
        text.replace(mark, letter)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: &str = "0c000000-0000-4000-8000-000000000007";

    #[test]
    fn nothing_that_lets_in_is_printed() {
        let link = "https://seal.example/room/0c000000-0000-4000-8000-00000000000a?token=secret";
        let ticket = Ticket {
            link: RoomLink::parse(link).expect("a link"),
            permission: Permission::Participant,
            rules: Rules::default(),
            invites: Invites::default(),
            cookies: "collab_token_x=secret".to_owned(),
            tls: TlsPolicy::SystemRoots,
            reach: Reach::Anywhere,
        };
        let printed = format!("{ticket:?}");
        assert!(!printed.contains("secret"), "{printed}");
    }

    #[test]
    fn a_rooms_address_is_told_from_every_other() {
        let link = RoomLink::parse(&format!(
            " https://Seal.example:8443/room/{}?token=abc%2Bd#x ",
            ROOM.to_uppercase()
        ));
        let link = link.expect("a room");
        assert_eq!((link.session(), link.token()), (ROOM, "abc+d"));
        assert_eq!(
            link.address(),
            format!("https://seal.example:8443/room/{ROOM}")
        );
        assert_eq!(
            link.to_url(),
            format!("https://seal.example:8443/room/{ROOM}?token=abc%2Bd")
        );
        assert!(!format!("{link:?}").contains("abc"), "the log has no token");
        for other in [
            format!("https://seal.example/room/{ROOM}"),
            format!("https://seal.example/room/{ROOM}?token="),
            format!("https://seal.example/{ROOM}/?token=abc"),
            format!("https://seal.example/x/room/{ROOM}?token=abc"),
            format!("wss://seal.example/room/{ROOM}?token=abc"),
            "https://seal.example/room/lobby?token=abc".to_owned(),
            "https://seal.example/room/0c000000-0000-4000-8000-00000000000?token=abc".to_owned(),
            "seal.example".to_owned(),
        ] {
            assert_eq!(RoomLink::parse(&other), None, "{other}");
        }
    }

    #[test]
    fn a_page_tells_of_the_room_now_and_as_older_servers_did() {
        let now = r#"<p>x</p><script data-collab="{&quot;userToken&quot;: &quot;a&amp;quot;&lt;b&#x27;&quot;}">window.COLLAB_DATA = JSON.parse(x);</script>"#;
        assert_eq!(told(now).expect("told")["userToken"], "a&quot;<b'");
        let before = r#"<script>window.COLLAB_DATA = {"userToken": "a;</b"};</script>"#;
        assert_eq!(told(before).expect("told")["userToken"], "a;</b");
        for page in [
            "",
            "data-collab=\"{",
            "data-collab=\"x\"",
            "window.COLLAB_DATA = ",
        ] {
            assert_eq!(told(page), None, "{page}");
        }
    }

    #[test]
    fn an_invite_leads_to_its_own_room_alone() {
        let link = RoomLink::parse(&format!("https://seal.example/room/{ROOM}?token=abc"));
        let link = link.expect("a room");
        let beside = link.beside(&format!("/room/{ROOM}?token=new"));
        assert_eq!(beside.expect("the same room").token(), "new");
        for other in [
            format!("https://else.example/room/{ROOM}?token=new"),
            format!("//else.example/room/{ROOM}?token=new"),
            "/room/0c000000-0000-4000-8000-000000000001?token=new".to_owned(),
            "/login".to_owned(),
        ] {
            assert_eq!(link.beside(&other), None, "{other}");
        }
    }
}
