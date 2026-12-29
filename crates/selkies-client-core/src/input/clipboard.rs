/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What is copied, on its way between this device and the session.
//!
//! The server announces a copy as `clipboard,<b64>` or `clipboard_binary,<mime>,<b64>`, and a large
//! one as `clipboard_start,<mime>,<size>`, `clipboard_data,<b64>` for each part, and
//! `clipboard_finish`. A `clipboard_secret` ahead of either says that it is one, a
//! `clipboard_reply,<verb>` that it answers a fetch. [`ClipboardReceiver`] puts them together. A
//! newer copy cuts an older one short without a word, and what is refused is refused by its size,
//! before memory is taken for it.
//!
//! This device's copies go up as `cw,<b64>` or `cb,<mime>,<b64>`, a large one as `cws`, `cwd`, `cwe`
//! or `cbs`, `cbd`, `cbe` ([`ClipboardEncoder`]), as [`super::copies`] sends them.
//!
//! Formatted text travels with its plain text in one envelope, a JSON object of type to content
//! ([`FLAVORS_MIME`]).

use std::borrow::Cow;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::types::{ClientCoreError, Result};

/// The largest copy that crosses in either direction, which is the server's own limit.
pub const CLIPBOARD_MAX_BYTES: usize = 64 * 1024 * 1024;

/// What a part of a large copy holds: a multiple of three, so that its base64 needs no padding.
pub const CLIPBOARD_CHUNK_BYTES: usize = (16 * 1024 / 3) * 3;

/// The type of the envelope formatted text travels in.
pub const FLAVORS_MIME: &str = "application/x-selkies-clipboard-flavours";

/// The type of plain text.
const TEXT_MIME: &str = "text/plain";

/// A copy as it crosses the wire.
#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardPayload {
    /// Its type, `text/plain`, a picture's, or [`FLAVORS_MIME`].
    pub mime: String,
    /// Its bytes.
    pub data: Bytes,
    /// Whether the application that copied it marked it a secret.
    pub secret: bool,
    /// The verb it answers, where it is no news but was asked for.
    pub reply_to: Option<String>,
}

impl std::fmt::Debug for ClipboardPayload {
    /// Shows neither what was copied nor how long a secret is.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.secret {
            return f.write_str("ClipboardPayload(<hidden>)");
        }
        let (mime, bytes) = (&self.mime, self.data.len());
        write!(f, "ClipboardPayload({mime}, {bytes} bytes)")
    }
}

/// What a copy is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardContent {
    /// Plain text.
    Text(String),
    /// Markup, and the text under it, which may be empty.
    Formatted {
        /// The markup.
        html: String,
        /// The text.
        text: String,
    },
    /// A picture in the file format `mime` names.
    Picture {
        /// Its type.
        mime: String,
        /// The file.
        data: Bytes,
    },
}

/// What is read of the envelope. The rest is passed over without memory for it, since a tree of a
/// large one's values takes many times its size.
#[derive(Deserialize)]
struct Flavors<'a> {
    #[serde(borrow, default, rename = "text/html")]
    html: Cow<'a, str>,
    #[serde(borrow, default, rename = "text/plain")]
    text: Cow<'a, str>,
}

impl ClipboardPayload {
    fn new(mime: &str, data: impl Into<Bytes>) -> Self {
        Self {
            mime: mime.to_owned(),
            data: data.into(),
            secret: false,
            reply_to: None,
        }
    }

    /// Plain text.
    #[must_use]
    pub fn text(text: String) -> Self {
        Self::new(TEXT_MIME, text)
    }

    /// Markup with the text under it.
    #[must_use]
    pub fn formatted(html: &str, text: &str) -> Self {
        let mut flavors = json!({ "text/html": html });
        if !text.is_empty() {
            flavors[TEXT_MIME] = Value::from(text);
        }
        Self::new(FLAVORS_MIME, flavors.to_string())
    }

    /// A PNG.
    #[must_use]
    pub fn png(data: Vec<u8>) -> Self {
        Self::new("image/png", data)
    }

    /// Whether it is plain text.
    #[must_use]
    pub fn is_text(&self) -> bool {
        self.mime == TEXT_MIME
    }

    /// What it is; an error for an envelope that is none, or a type nobody pastes.
    pub fn content(&self) -> Result<ClipboardContent> {
        if self.is_text() {
            let text = String::from_utf8_lossy(&self.data).into_owned();
            return Ok(ClipboardContent::Text(text));
        }
        if self.mime == FLAVORS_MIME {
            let Flavors { html, text } = serde_json::from_slice(&self.data).map_err(|e| {
                ClientCoreError::Protocol(format!("formatted text is not read: {e}"))
            })?;
            let (html, text) = (html.into_owned(), text.into_owned());
            return Ok(if html.is_empty() {
                ClipboardContent::Text(text)
            } else {
                ClipboardContent::Formatted { html, text }
            });
        }
        if self.mime.starts_with("image/") {
            return Ok(ClipboardContent::Picture {
                mime: self.mime.clone(),
                data: self.data.clone(),
            });
        }
        Err(ClientCoreError::Protocol(format!(
            "nothing to paste in {:?}",
            self.mime
        )))
    }
}

/// Holds a type to what the verbs can carry, which are split at their commas.
fn validate_mime(mime: &str) -> Result<()> {
    let odd = |b: u8| b == b',' || b.is_ascii_control() || b.is_ascii_whitespace();
    if mime.is_empty() || mime.len() > 128 || mime.bytes().any(odd) {
        return Err(ClientCoreError::Protocol(format!(
            "invalid clipboard MIME type: {mime:?}"
        )));
    }
    Ok(())
}

/// Turns this device's copies into the verbs the server takes.
#[derive(Clone, Debug)]
pub struct ClipboardEncoder {
    /// What every transfer's id begins with: the server receives one at a time, whoever sends it, and
    /// tells the parts of two clients' transfers apart by their ids alone.
    prefix: u32,
    next: u64,
    chunk_bytes: usize,
    max_bytes: usize,
}

impl Default for ClipboardEncoder {
    fn default() -> Self {
        Self::new(CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES)
    }
}

impl ClipboardEncoder {
    /// An encoder with parts of at most `chunk_bytes`, for copies of at most `max_bytes`.
    #[must_use]
    pub fn new(chunk_bytes: usize, max_bytes: usize) -> Self {
        let mut prefix = [0; 4];
        let _ = aws_lc_rs::rand::fill(&mut prefix);
        Self {
            prefix: u32::from_ne_bytes(prefix),
            next: 1,
            chunk_bytes: (chunk_bytes.max(3) / 3) * 3,
            max_bytes,
        }
    }

    /// The verbs that carry `copy`, each made as it is asked for.
    pub fn verbs(&mut self, copy: &ClipboardPayload) -> Result<Verbs> {
        validate_mime(&copy.mime)?;
        let size = copy.data.len();
        if size > self.max_bytes {
            return Err(ClientCoreError::Protocol(format!(
                "a copy of {size} bytes is over the limit of {}",
                self.max_bytes
            )));
        }
        let id = format!("{:08x}{}", self.prefix, self.next);
        self.next += 1;
        Ok(Verbs {
            copy: copy.clone(),
            id,
            mark: copy.secret,
            chunk_bytes: self.chunk_bytes,
            next: if size < self.chunk_bytes {
                Next::Whole
            } else {
                Next::Start
            },
        })
    }
}

#[derive(Debug)]
enum Next {
    Whole,
    Start,
    Part(usize),
    Nothing,
}

/// The verbs that carry one copy.
#[derive(Debug)]
pub struct Verbs {
    copy: ClipboardPayload,
    id: String,
    /// It is still to be said that the copy is a secret.
    mark: bool,
    chunk_bytes: usize,
    next: Next,
}

impl Iterator for Verbs {
    type Item = String;

    fn next(&mut self) -> Option<String> {
        if std::mem::take(&mut self.mark) {
            return Some("clipboard_secret".to_owned());
        }
        let (text, id, data) = (self.copy.is_text(), &self.id, &self.copy.data);
        let mime = &self.copy.mime;
        let kind = if text { "cw" } else { "cb" };
        let (verb, next) = match self.next {
            Next::Nothing => return None,
            Next::Whole if text => (format!("cw,{}", BASE64.encode(data)), Next::Nothing),
            Next::Whole => (format!("cb,{mime},{}", BASE64.encode(data)), Next::Nothing),
            Next::Start if text => (format!("cws,{id},{}", data.len()), Next::Part(0)),
            Next::Start => (format!("cbs,{id},{mime},{}", data.len()), Next::Part(0)),
            Next::Part(from) if from < data.len() => {
                let to = (from + self.chunk_bytes).min(data.len());
                let part = BASE64.encode(&data[from..to]);
                (format!("{kind}d,{id},{part}"), Next::Part(to))
            }
            Next::Part(_) => (format!("{kind}e,{id}"), Next::Nothing),
        };
        self.next = next;
        Some(verb)
    }
}

/// A large copy on its way here.
#[derive(Debug)]
struct Arriving {
    mime: String,
    size: usize,
    data: Vec<u8>,
    secret: bool,
    reply_to: Option<String>,
    held: OwnedSemaphorePermit,
}

/// Bytes that count against what may wait here for as long as somebody has them.
struct Counted {
    data: Vec<u8>,
    _held: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Counted {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Puts the server's copies together.
#[derive(Debug)]
pub struct ClipboardReceiver {
    max_bytes: usize,
    /// What may be here at a time, taken by the application or not: twice the largest copy.
    room: Arc<Semaphore>,
    arriving: Option<Arriving>,
    secret: bool,
    reply_to: Option<String>,
}

impl Default for ClipboardReceiver {
    fn default() -> Self {
        Self::new(CLIPBOARD_MAX_BYTES)
    }
}

impl ClipboardReceiver {
    /// A receiver of copies of at most `max_bytes`.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            room: Arc::new(Semaphore::new(2 * max_bytes)),
            arriving: None,
            secret: false,
            reply_to: None,
        }
    }

    /// Whether a large copy is on its way.
    #[must_use]
    pub const fn in_progress(&self) -> bool {
        self.arriving.is_some()
    }

    /// Takes one `clipboard` message, and returns the copy it completes. The parts of a copy that was
    /// refused, which the server sends to the end, are passed over.
    pub fn feed_verb(&mut self, message: &str) -> Result<Option<ClipboardPayload>> {
        let (verb, rest) = message.split_once(',').unwrap_or((message, ""));
        match verb {
            "clipboard_secret" => {
                self.secret = true;
                Ok(None)
            }
            "clipboard_reply" => {
                self.reply_to = Some(rest.to_owned());
                Ok(None)
            }
            // The user made the copy that comes next just now; what is done with it is the same.
            "clipboard_copied" => Ok(None),
            "clipboard" => self.whole(TEXT_MIME, rest).map(Some),
            "clipboard_binary" => {
                let (mime, content) = rest.split_once(',').unwrap_or((rest, ""));
                self.whole(mime, content).map(Some)
            }
            "clipboard_start" => {
                let (mime, size) = rest.rsplit_once(',').unwrap_or((rest, ""));
                self.start(mime, size)?;
                Ok(None)
            }
            "clipboard_data" => {
                let Some(mut arriving) = self.arriving.take() else {
                    return Ok(None);
                };
                let left = arriving.size - arriving.data.len();
                arriving.data.extend_from_slice(&decode(rest, left)?);
                self.arriving = Some(arriving);
                Ok(None)
            }
            "clipboard_finish" => {
                let Some(arrived) = self.arriving.take() else {
                    return Ok(None);
                };
                let (size, came) = (arrived.size, arrived.data.len());
                if came != size {
                    return Err(ClientCoreError::Protocol(format!(
                        "{came} bytes came of a copy of {size}"
                    )));
                }
                Ok(Some(ClipboardPayload {
                    mime: arrived.mime,
                    data: Bytes::from_owner(Counted {
                        data: arrived.data,
                        _held: arrived.held,
                    }),
                    secret: arrived.secret,
                    reply_to: arrived.reply_to,
                }))
            }
            _ => Err(ClientCoreError::Protocol(format!(
                "no clipboard message: {verb:?}"
            ))),
        }
    }

    /// Room for `size` bytes, where that many may come and wait here now.
    fn room(&self, size: usize) -> Result<OwnedSemaphorePermit> {
        let permits = u32::try_from(size)
            .ok()
            .filter(|_| size <= self.max_bytes)
            .and_then(|size| Arc::clone(&self.room).try_acquire_many_owned(size).ok());
        permits.ok_or_else(|| {
            ClientCoreError::Protocol(format!("a copy of {size} bytes is more than fits"))
        })
    }

    /// Begins a copy, for which the marks that came ahead of it are, even where it is refused.
    fn start(&mut self, mime: &str, size: &str) -> Result<()> {
        self.arriving = None;
        let (secret, reply_to) = (std::mem::take(&mut self.secret), self.reply_to.take());
        validate_mime(mime)?;
        let size = size
            .parse()
            .map_err(|_| ClientCoreError::Protocol("a copy without its size".to_owned()))?;
        let held = self.room(size)?;
        self.arriving = Some(Arriving {
            mime: mime.to_owned(),
            size,
            data: Vec::with_capacity(size.min(CLIPBOARD_CHUNK_BYTES * 4)),
            secret,
            reply_to,
            held,
        });
        Ok(())
    }

    /// A copy in one message.
    fn whole(&mut self, mime: &str, content: &str) -> Result<ClipboardPayload> {
        self.arriving = None;
        let (secret, reply_to) = (std::mem::take(&mut self.secret), self.reply_to.take());
        validate_mime(mime)?;
        let held = self.room(content.len() / 4 * 3)?;
        let data = decode(content, self.max_bytes)?;
        Ok(ClipboardPayload {
            mime: mime.to_owned(),
            data: Bytes::from_owner(Counted { data, _held: held }),
            secret,
            reply_to,
        })
    }
}

/// Decodes base64 of at most `most` bytes, looked at before memory is taken.
fn decode(content: &str, most: usize) -> Result<Vec<u8>> {
    let over = || ClientCoreError::Protocol(format!("more than the {most} bytes a copy has left"));
    if content.len() / 4 * 3 > most.saturating_add(2) {
        return Err(over());
    }
    let data = BASE64
        .decode(content)
        .map_err(|e| ClientCoreError::Protocol(format!("a copy that is no base64: {e}")))?;
    if data.len() > most {
        return Err(over());
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verbs(encoder: &mut ClipboardEncoder, copy: &ClipboardPayload) -> Vec<String> {
        encoder.verbs(copy).expect("verbs").collect()
    }

    #[test]
    fn a_copy_goes_up_in_the_verbs_the_server_reads() {
        let mut encoder = ClipboardEncoder::new(12, 1024);
        let small = verbs(&mut encoder, &ClipboardPayload::text("hello".into()));
        assert_eq!(small, ["cw,aGVsbG8="]);
        let small = verbs(&mut encoder, &ClipboardPayload::png(vec![1, 2, 3]));
        assert_eq!(small, ["cb,image/png,AQID"]);

        let text = "a text of more than one part";
        let parts = verbs(&mut encoder, &ClipboardPayload::text(text.into()));
        let id = parts[0].split(',').nth(1).expect("an id").to_owned();
        assert_eq!(parts[0], format!("cws,{id},28"));
        assert_eq!(parts[4], format!("cwe,{id}"));
        let sent: Vec<u8> = parts[1..4]
            .iter()
            .flat_map(|part| {
                let content = part.strip_prefix(&format!("cwd,{id},")).expect("a part");
                BASE64.decode(content).expect("base64")
            })
            .collect();
        assert_eq!(sent, text.as_bytes());

        let parts = verbs(&mut encoder, &ClipboardPayload::png(vec![7; 12]));
        let other = parts[0].split(',').nth(1).expect("an id").to_owned();
        assert_ne!(id, other);
        let part = format!("cbd,{other},{}", BASE64.encode([7; 12]));
        let whole = [
            format!("cbs,{other},image/png,12"),
            part,
            format!("cbe,{other}"),
        ];
        assert_eq!(parts, whole);

        let large = ClipboardPayload::text("x".repeat(1025));
        assert!(encoder.verbs(&large).is_err());
        let mut marked = ClipboardPayload::png(vec![1, 2, 3]);
        marked.secret = true;
        assert_eq!(
            super::ClipboardEncoder::verbs(&mut encoder, &marked)
                .expect("verbs")
                .collect::<Vec<_>>(),
            ["clipboard_secret", "cb,image/png,AQID"]
        );
    }

    #[test]
    fn a_large_copy_is_put_together_from_its_parts() {
        let mut receiver = ClipboardReceiver::new(64);
        for part in ["clipboard_start,image/png,5", "clipboard_data,AQID"] {
            assert_eq!(receiver.feed_verb(part).expect("read"), None);
        }
        assert!(receiver.in_progress());
        assert_eq!(
            receiver.feed_verb("clipboard_data,BAU=").expect("read"),
            None
        );
        let copy = receiver.feed_verb("clipboard_finish").expect("read");
        let picture = ClipboardContent::Picture {
            mime: "image/png".to_owned(),
            data: Bytes::from_static(&[1, 2, 3, 4, 5]),
        };
        assert_eq!(copy.expect("a copy").content().expect("known"), picture);
    }

    #[test]
    fn a_mark_is_for_the_copy_behind_it_and_no_other() {
        let mut receiver = ClipboardReceiver::new(64);
        let mut feed = |message: &str| receiver.feed_verb(message);
        assert_eq!(feed("clipboard_reply,cr").expect("read"), None);
        assert_eq!(feed("clipboard_secret").expect("read"), None);
        assert_eq!(feed("clipboard_copied").expect("read"), None);
        let secret = feed("clipboard,aHVudGVyMg==")
            .expect("read")
            .expect("a copy");
        assert!(secret.secret && secret.reply_to.as_deref() == Some("cr"));
        assert!(!format!("{secret:?}").contains("text"));

        // Refused for its size: its mark goes with it, and its parts are passed over.
        assert_eq!(feed("clipboard_secret").expect("read"), None);
        assert!(feed("clipboard_start,text/plain,65").is_err());
        assert_eq!(feed("clipboard_data,AQID").expect("read"), None);
        assert_eq!(feed("clipboard_finish").expect("read"), None);
        let next = feed("clipboard,aGk=").expect("read").expect("a copy");
        assert!(!next.secret);
    }

    #[test]
    fn a_newer_copy_ends_the_one_on_its_way() {
        let mut receiver = ClipboardReceiver::new(64);
        for part in ["clipboard_start,image/png,9", "clipboard_data,AQID"] {
            receiver.feed_verb(part).expect("read");
        }
        let newer = receiver.feed_verb("clipboard,aGk=").expect("read");
        assert!(newer.is_some_and(|copy| copy.is_text()));
        assert!(!receiver.in_progress());
    }

    #[test]
    fn a_server_that_lies_about_a_size_gets_nothing_in() {
        let mut receiver = ClipboardReceiver::new(64);
        receiver
            .feed_verb("clipboard_start,text/plain,4")
            .expect("read");
        assert!(receiver.feed_verb("clipboard_data,MTIzNDU=").is_err());
        assert!(!receiver.in_progress());
        receiver
            .feed_verb("clipboard_start,text/plain,4")
            .expect("read");
        receiver.feed_verb("clipboard_data,MTIz").expect("read");
        assert!(receiver.feed_verb("clipboard_finish").is_err());
        for odd in [
            "clipboard_start,a b,4",
            "clipboard_start,x",
            "clipboard_binary,,",
        ] {
            assert!(receiver.feed_verb(odd).is_err(), "{odd}");
        }
    }

    #[test]
    fn copies_nobody_takes_do_not_pile_up() {
        let mut receiver = ClipboardReceiver::new(6);
        let two: Vec<_> = (0..2)
            .map(|_| receiver.feed_verb("clipboard,MTIzNDU2").expect("read"))
            .collect();
        assert!(receiver.feed_verb("clipboard,MTIzNDU2").is_err());
        drop(two);
        assert!(receiver.feed_verb("clipboard,MTIzNDU2").is_ok());
    }

    #[test]
    fn formatted_text_travels_with_its_plain_text() {
        let copy = ClipboardPayload::formatted("<b>one</b>", "one");
        let content = ClipboardContent::Formatted {
            html: "<b>one</b>".to_owned(),
            text: "one".to_owned(),
        };
        assert_eq!(copy.content().expect("known"), content);
        let broken = ClipboardPayload::new(FLAVORS_MIME, "{");
        assert!(broken.content().is_err());
        let odd = ClipboardPayload::new("application/x-sh", "echo");
        assert!(odd.content().is_err());
    }
}
