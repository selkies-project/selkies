/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The clipboard's text both ways, in the protocol's own messages (RFC 6143, sections 7.5.6 and
//! 7.6.4) and in the community's Extended Clipboard, which are the same two message types with a
//! negative length.
//!
//! The protocol's messages carry Latin-1 alone, so a server that has only those gets every other
//! character as a question mark. Some that have no extension send UTF-8 all the same, which is
//! told from Latin-1 by being valid ([`plain_text`]). TightVNC has messages of its own for UTF-8,
//! shaped as the protocol's under another type ([`UTF8_TEXT`]), and names them in the handshake.
//!
//! An extended message carries UTF-8 in a zlib stream, and its sender may ask before it sends:
//! each side says which formats and how large a text it takes unasked (*caps*), a text within that
//! goes at once (*provide*), and a larger one is announced (*notify*) for the other side to ask for
//! (*request*) when somebody pastes. This client takes text up to [`MAX_TEXT`] bytes and nothing
//! else, keeps the last text it gave ([`Clipboard`]) until the server copies something itself, and
//! answers a request with it.
//!
//! An extended message states its length, so one this client has no use for, or whose stream is
//! broken, is read past. Only the text's stated size is inflated, and never more than the bound,
//! so a few bytes that inflate to gigabytes cost neither memory nor time.

use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

use super::wire;

/// The longest text taken from or given to the server's clipboard, in bytes on the wire.
pub const MAX_TEXT: u32 = 1 << 20;
/// The longest message read past; a longer one ends the connection.
const MAX_SKIPPED: u32 = 1 << 26;

/// TightVNC's types have four bytes: the one of a text in UTF-8 either way, and the one of a client that
/// takes it.
pub const UTF8_TEXT: [u8; 4] = [0xfc, 0, 2, 0];
pub const TAKES_UTF8: [u8; 4] = [0xfc, 0, 2, 1];

/// The bits of an extended message: the one format used here, and the actions.
const TEXT: u32 = 1 << 0;
const FORMATS: u32 = 0xffff;
const CAPS: u32 = 1 << 24;
const REQUEST: u32 = 1 << 25;
const PEEK: u32 = 1 << 26;
const NOTIFY: u32 = 1 << 27;
const PROVIDE: u32 = 1 << 28;

/// What a server takes in extended messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// The bits of the formats and the actions.
    takes: u32,
    /// The largest text it takes unasked, in bytes.
    text: u32,
}

/// What a server's message about its clipboard says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Told {
    /// A text was copied.
    Text(String),
    /// Something the other direction answers ([`Clipboard::answer`]).
    Word(Word),
}

/// An extended message that carries no text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    /// What the server takes.
    Caps(Caps),
    /// The server wants this client's text.
    Request,
    /// The server wants to know whether this client has one.
    Peek,
    /// The server's clipboard changed; whether it holds a text.
    Notify { text: bool },
}

/// Read a ServerCutText past its type and padding; None for one of no use here, or with a text
/// too long to hand on. `extension` is whether the server said that it has the extended messages.
pub fn read(from: &mut impl Read, extension: bool) -> Result<Option<Told>, String> {
    let length = i32::from_be_bytes(wire::array(from)?);
    let size = length.unsigned_abs();
    if size > MAX_SKIPPED {
        return Err(format!("the server copied a text of {size} bytes"));
    }
    if length < 0 {
        return extended(from, size);
    }
    if size > MAX_TEXT {
        wire::skip(from, u64::from(size))?;
        return Ok(None);
    }
    let mut bytes = vec![0; size as usize];
    wire::fill(from, &mut bytes)?;
    Ok(Some(Told::Text(plain_text(bytes, extension))))
}

/// The text of a message of the protocol's own, which is Latin-1. A server without the extension
/// may hand on its desktop's UTF-8 as it is: a text that is valid UTF-8 is read as that, since
/// Latin-1 that happens to be takes an accented capital followed by a sign or a control character
/// at every letter outside ASCII. One with the extension has it for such a text, and means
/// Latin-1 here.
fn plain_text(bytes: Vec<u8>, extension: bool) -> String {
    let latin = |bytes: Vec<u8>| bytes.into_iter().map(char::from).collect();
    if extension {
        return latin(bytes);
    }
    String::from_utf8(bytes).unwrap_or_else(|e| latin(e.into_bytes()))
}

/// Read an extended message of `size` bytes.
fn extended(from: &mut impl Read, size: u32) -> Result<Option<Told>, String> {
    let left = size
        .checked_sub(4)
        .ok_or_else(|| format!("the server sent {size} bytes of an extended clipboard"))?;
    let flags = wire::u32(from)?;
    let mut body = from.take(u64::from(left));
    let has_text = flags & TEXT != 0;
    let told = if flags & CAPS != 0 {
        // The sizes come in the order of the formats' bits, of which the text's is the first.
        let text = if has_text {
            wire::u32(&mut body)
        } else {
            Ok(0)
        };
        Some(Told::Word(Word::Caps(Caps {
            takes: flags,
            text: text.unwrap_or(0),
        })))
    } else if flags & PROVIDE != 0 {
        has_text
            .then(|| inflated(&mut body))
            .flatten()
            .map(Told::Text)
    } else if flags & NOTIFY != 0 {
        Some(Told::Word(Word::Notify { text: has_text }))
    } else if flags & REQUEST != 0 {
        has_text.then_some(Told::Word(Word::Request))
    } else {
        (flags & PEEK != 0).then_some(Told::Word(Word::Peek))
    };
    let unread = body.limit();
    wire::skip(from, unread)?;
    Ok(told)
}

/// The text a provided stream begins with, its newlines bare; None where the stream is broken or
/// the text too long.
fn inflated(packed: &mut impl Read) -> Option<String> {
    let mut stream = ZlibDecoder::new(packed);
    let size = wire::u32(&mut stream).ok()?;
    if size > MAX_TEXT {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    wire::fill(&mut stream, &mut bytes).ok()?;
    let end = bytes.iter().position(|byte| *byte == 0);
    bytes.truncate(end.unwrap_or(bytes.len()));
    Some(String::from_utf8_lossy(&bytes).replace("\r\n", "\n"))
}

/// This client's clipboard as the server is told of it.
#[derive(Default)]
pub struct Clipboard {
    /// What the server takes in extended messages, once it said so.
    server: Option<Caps>,
    /// The server takes [`UTF8_TEXT`].
    pub utf8: bool,
    /// The last text given, for as long as the server has not copied anything since.
    held: Option<String>,
}

impl Clipboard {
    /// The message that gives the server `text`, whole where it takes that and announced where
    /// it does not.
    pub fn give(&mut self, text: String) -> Vec<u8> {
        let message = self.offer(&text);
        self.held = Some(text);
        message
    }

    /// The message that answers `word`, if one does.
    pub fn answer(&mut self, word: Word) -> Option<Vec<u8>> {
        match word {
            Word::Caps(caps) => {
                let first = self.server.replace(caps).is_none();
                let mut answer = message(CAPS | REQUEST | PEEK | NOTIFY | PROVIDE | TEXT, |body| {
                    body.extend(MAX_TEXT.to_be_bytes());
                });
                // The text went out before the server said that it takes more than Latin-1.
                let lossy = |text: &&String| text.chars().any(|c| c > '\u{ff}');
                if first && let Some(text) = self.held.as_ref().filter(lossy) {
                    answer.extend(self.offer(text));
                }
                Some(answer)
            }
            Word::Request => Some(match &self.held {
                Some(text) => provide(&plain(text)),
                None => notify(false),
            }),
            Word::Peek => Some(notify(self.held.is_some())),
            Word::Notify { text } => {
                self.forget();
                text.then(|| message(REQUEST | TEXT, |_| {}))
            }
        }
    }

    /// The server copied something, so the text given is no longer on its clipboard.
    pub fn forget(&mut self) {
        self.held = None;
    }

    fn offer(&self, text: &str) -> Vec<u8> {
        let takes = |bits: u32| {
            let caps = self.server.filter(|caps| caps.takes & bits == bits);
            caps.map(|caps| caps.text)
        };
        if let Some(most) = takes(TEXT | PROVIDE) {
            let plain = plain(text);
            if plain.len() <= most as usize {
                return provide(&plain);
            }
        }
        if takes(TEXT | NOTIFY).is_some() {
            return notify(true);
        }
        if self.utf8 { utf8(text) } else { latin(text) }
    }
}

/// As much of `text` as either message below can carry: what is past it is not kept. A newline of
/// two characters becomes one, so that is twice [`MAX_TEXT`] characters.
pub fn start_of(text: &str) -> String {
    text.chars().take(2 * MAX_TEXT as usize).collect()
}

/// ClientCutText as the protocol has it, which carries Latin-1 with bare newlines: a character
/// outside it goes as a question mark, and a text past [`MAX_TEXT`] is cut there.
fn latin(text: &str) -> Vec<u8> {
    let latin: Vec<u8> = text
        .replace("\r\n", "\n")
        .chars()
        .take(MAX_TEXT as usize)
        .map(|c| match c {
            '\r' => b'\n',
            _ => u8::try_from(u32::from(c)).unwrap_or(b'?'),
        })
        .collect();
    let mut message = vec![6, 0, 0, 0];
    message.extend((latin.len() as u32).to_be_bytes());
    message.extend(latin);
    message
}

/// [`UTF8_TEXT`] with bare newlines, since the server makes a pair of each, and cut at the last
/// character that fits [`MAX_TEXT`].
fn utf8(text: &str) -> Vec<u8> {
    let mut size = 0;
    let utf8: String = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .take_while(|c| {
            size += c.len_utf8();
            size <= MAX_TEXT as usize
        })
        .collect();
    let mut message = UTF8_TEXT.to_vec();
    message.extend((utf8.len() as u32).to_be_bytes());
    message.extend(utf8.into_bytes());
    message
}

/// An extended ClientCutText of `flags` and what `write` puts behind them.
fn message(flags: u32, write: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut body = flags.to_be_bytes().to_vec();
    write(&mut body);
    let mut message = vec![6, 0, 0, 0];
    message.extend((-(body.len() as i32)).to_be_bytes());
    message.extend(body);
    message
}

fn notify(text: bool) -> Vec<u8> {
    message(NOTIFY | if text { TEXT } else { 0 }, |_| {})
}

/// The message that carries `plain`, a text as [`plain()`] gives it.
fn provide(plain: &[u8]) -> Vec<u8> {
    message(PROVIDE | TEXT, |body| {
        let mut stream = ZlibEncoder::new(body, Compression::fast());
        // A vector takes every write.
        let _ = stream.write_all(&(plain.len() as u32).to_be_bytes());
        let _ = stream.write_all(plain);
        let _ = stream.finish();
    })
}

/// `text` as an extended message has it: UTF-8 with every newline a pair, ended by a zero byte,
/// and cut at the last character that fits [`MAX_TEXT`].
fn plain(text: &str) -> Vec<u8> {
    let mut plain = String::with_capacity(text.len() + 1);
    let mut after_return = false;
    for c in text.chars().filter(|c| *c != '\0') {
        let newline = c == '\n' || c == '\r';
        let paired = c == '\n' && after_return;
        after_return = c == '\r';
        if paired {
            continue;
        }
        if plain.len() + c.len_utf8().max(2) >= MAX_TEXT as usize {
            break;
        }
        if newline {
            plain.push_str("\r\n");
        } else {
            plain.push(c);
        }
    }
    plain.push('\0');
    plain.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: u32 = CAPS | REQUEST | PEEK | NOTIFY | PROVIDE | TEXT;

    /// Read every message of `wire`, which is a ServerCutText past its type and padding.
    fn told(length: i32, body: &[u8]) -> Result<Option<Told>, String> {
        let wire = [&length.to_be_bytes()[..], body, b"!"].concat();
        let mut from = &wire[..];
        let told = read(&mut from, true)?;
        assert_eq!(from, b"!", "the next message begins where this one ended");
        Ok(told)
    }

    fn told_extended(flags: u32, rest: &[u8]) -> Result<Option<Told>, String> {
        let body = [&flags.to_be_bytes()[..], rest].concat();
        told(-(body.len() as i32), &body)
    }

    fn packed(plain: &[u8]) -> Vec<u8> {
        let mut stream = ZlibEncoder::new(Vec::new(), Compression::best());
        stream.write_all(plain).unwrap();
        stream.finish().unwrap()
    }

    /// The flags of an extended client message and what follows them.
    fn sent(message: &[u8]) -> (u32, &[u8]) {
        let word = |at: usize| *message[at..].first_chunk::<4>().unwrap();
        assert_eq!(word(0), [6, 0, 0, 0]);
        let length = i32::from_be_bytes(word(4));
        assert_eq!(length, -(message.len() as i32 - 8));
        (u32::from_be_bytes(word(8)), &message[12..])
    }

    fn server(takes: u32, text: u32) -> Clipboard {
        let mut clipboard = Clipboard::default();
        let word = Word::Caps(Caps { takes, text });
        let answer = clipboard.answer(word).unwrap();
        let (flags, sizes) = sent(&answer);
        assert_eq!((flags, sizes), (ALL, &MAX_TEXT.to_be_bytes()[..]));
        clipboard
    }

    #[test]
    fn a_text_is_kept_as_far_as_it_can_be_sent() {
        for text in ["\r\n".repeat(3 << 20), "\u{d55c}".repeat(3 << 20)] {
            let start = start_of(&text);
            assert!(start.len() <= 8 << 20);
            assert!(latin(&start) == latin(&text) && plain(&start) == plain(&text));
        }
    }

    #[test]
    fn utf_8_from_a_server_without_the_extension_is_read_as_that() {
        let plain = |bytes: &[u8], extension: bool| {
            let wire = [&(bytes.len() as u32).to_be_bytes()[..], bytes].concat();
            match read(&mut &wire[..], extension).unwrap() {
                Some(Told::Text(text)) => text,
                other => panic!("{other:?}"),
            }
        };
        for text in ["tab\n", "\u{fc}ber", "\u{d55c}\u{ae00} \u{1f600}", ""] {
            assert_eq!(plain(text.as_bytes(), false), text);
        }
        // Latin-1 is seldom valid UTF-8, and stays what it is.
        for (latin, text) in [
            (&b"\xfcber"[..], "\u{fc}ber"),
            (b"\xe9t\xe9", "\u{e9}t\u{e9}"),
            (b"\xc4\xd6\xdc \xdf", "\u{c4}\u{d6}\u{dc} \u{df}"),
        ] {
            assert_eq!(plain(latin, false), text);
        }
        assert_eq!(plain("\u{fc}".as_bytes(), true), "\u{c3}\u{bc}");
    }

    #[test]
    fn a_text_of_any_script_arrives_with_bare_newlines() {
        let plain = "\u{d55c}\u{ae00}\r\nb\0rest".as_bytes();
        let stream = packed(&[&(plain.len() as u32).to_be_bytes()[..], plain].concat());
        assert_eq!(
            told_extended(PROVIDE | TEXT, &stream).unwrap(),
            Some(Told::Text("\u{d55c}\u{ae00}\nb".into()))
        );
        assert_eq!(told(3, b"t\xe9t"), Ok(Some(Told::Text("t\u{e9}t".into()))));
    }

    #[test]
    fn a_stream_that_is_broken_or_bursts_is_read_past() {
        let mut bomb = (MAX_TEXT + 1).to_be_bytes().to_vec();
        bomb.resize(1 << 24, 0);
        let short = 10u32.to_be_bytes();
        for stream in [
            packed(&bomb),
            packed(&u32::MAX.to_be_bytes()),
            packed(&short),
            b"no zlib stream".to_vec(),
            Vec::new(),
        ] {
            assert_eq!(told_extended(PROVIDE | TEXT, &stream), Ok(None));
        }
        assert_eq!(told_extended(PROVIDE | 2, b"rtf"), Ok(None));
    }

    #[test]
    fn a_length_past_the_bound_or_short_of_its_flags_ends_the_connection() {
        for length in [i32::MIN, -3, -1, i32::MAX, MAX_SKIPPED as i32 + 1] {
            assert!(told(length, &[0; 8]).is_err(), "{length}");
        }
        assert!(
            read(&mut &(-100i32).to_be_bytes()[..], true).is_err(),
            "cut"
        );
    }

    #[test]
    fn each_word_of_a_server_is_told() {
        let word = |flags, rest: &[u8]| told_extended(flags, rest).unwrap();
        let caps = word(CAPS | PROVIDE | 0b101, &[0, 0, 1, 0, 9, 9, 9, 9]);
        let takes = CAPS | PROVIDE | 0b101;
        let is = |word| Some(Told::Word(word));
        assert_eq!(caps, is(Word::Caps(Caps { takes, text: 256 })));
        let none = Caps {
            takes: CAPS,
            text: 0,
        };
        assert_eq!(word(CAPS, &[]), is(Word::Caps(none)));
        assert_eq!(word(NOTIFY | TEXT, &[]), is(Word::Notify { text: true }));
        assert_eq!(word(NOTIFY | 4, &[]), is(Word::Notify { text: false }));
        assert_eq!(word(REQUEST | TEXT, &[]), is(Word::Request));
        assert_eq!(word(REQUEST | 4, &[]), None);
        assert_eq!(word(PEEK, &[]), is(Word::Peek));
        assert_eq!(word(TEXT, &[]), None);
    }

    #[test]
    fn a_text_goes_out_whole_where_the_server_takes_it_and_is_announced_where_not() {
        let text = "\u{d55c}\n";
        let mut takes = server(ALL, 6);
        let given = takes.give(text.into());
        let (flags, stream) = sent(&given);
        assert_eq!(flags, PROVIDE | TEXT);
        assert_eq!(inflated(&mut &stream[..]).unwrap(), text);

        let mut asks = server(ALL, 5);
        assert_eq!(sent(&asks.give(text.into())), (NOTIFY | TEXT, &[][..]));
        let peeked = asks.answer(Word::Peek).unwrap();
        assert_eq!(sent(&peeked).0, NOTIFY | TEXT);
        assert_eq!(asks.answer(Word::Request).unwrap(), given);
    }

    #[test]
    fn the_servers_own_copy_ends_ours_and_is_asked_for() {
        let mut clipboard = server(ALL, 0);
        clipboard.give("a".into());
        let asked = clipboard.answer(Word::Notify { text: true }).unwrap();
        assert_eq!(sent(&asked), (REQUEST | TEXT, &[][..]));
        for word in [Word::Peek, Word::Request] {
            assert_eq!(sent(&clipboard.answer(word).unwrap()).0, NOTIFY);
        }
        assert_eq!(clipboard.answer(Word::Notify { text: false }), None);
    }

    #[test]
    fn a_server_without_the_extension_gets_latin_1_with_bare_newlines() {
        let text = "a\r\nb\rc\u{e9}\u{d55c}";
        let latin = [0, 0, 0, 7, b'a', b'\n', b'b', b'\n', b'c', 0xe9, b'?'];
        assert_eq!(Clipboard::default().give(text.into())[4..], latin);
        // One whose extension takes no text, or no word of it, is no better.
        for takes in [CAPS | PROVIDE | NOTIFY | 4, CAPS | REQUEST | TEXT] {
            assert_eq!(server(takes, 99).give(text.into())[4..], latin);
        }
    }

    #[test]
    fn a_text_given_too_early_goes_again_once_the_server_takes_it_whole() {
        let caps = Word::Caps(Caps {
            takes: ALL,
            text: 100,
        });
        for (text, again) in [("\u{d55c}", true), ("t\u{e9}t", false)] {
            let mut clipboard = Clipboard::default();
            clipboard.give(text.into());
            let answer = clipboard.answer(caps).unwrap();
            assert_eq!(answer.len() > 16, again, "{text}");
            if again {
                assert_eq!(sent(&answer[16..]).0, PROVIDE | TEXT);
            }
            assert_eq!(clipboard.answer(caps).unwrap().len(), 16, "said again");
        }
    }

    #[test]
    fn tightvnc_gets_utf_8_with_bare_newlines_cut_between_characters() {
        let mut clipboard = Clipboard {
            utf8: true,
            ..Clipboard::default()
        };
        let given = clipboard.give("a\r\nb\rc\u{d55c}".into());
        assert_eq!(given, *b"\xfc\0\x02\0\0\0\0\x08a\nb\nc\xed\x95\x9c");
        let most = MAX_TEXT as usize / 3;
        assert_eq!(utf8(&"\u{d55c}".repeat(most + 1)).len(), 8 + 3 * most);
    }

    #[test]
    fn a_text_past_the_bound_is_cut_between_characters() {
        let plain = plain(&"\u{d55c}\r".repeat(MAX_TEXT as usize / 4));
        assert!(plain.len() <= MAX_TEXT as usize && plain.len() > MAX_TEXT as usize - 8);
        let text = std::str::from_utf8(&plain).unwrap();
        assert!(text.ends_with('\0'));
        assert_eq!(text.matches('\0').count(), 1);
    }
}
