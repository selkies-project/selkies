/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Reads of the protocol's fields from a byte stream. Every length the server states is checked
//! by the caller before it sizes a buffer, and what is of no use here is skipped through a small
//! one, so no field makes the client hold more than its caller allows.

use std::io::{self, Read};

/// The next `N` bytes.
pub fn array<const N: usize>(from: &mut impl Read) -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    fill(from, &mut bytes)?;
    Ok(bytes)
}

/// Fill `bytes` from the stream.
pub fn fill(from: &mut impl Read, bytes: &mut [u8]) -> Result<(), String> {
    from.read_exact(bytes).map_err(|e| describe(&e))
}

/// Read past `count` bytes.
pub fn skip(from: &mut impl Read, count: u64) -> Result<(), String> {
    let skipped = io::copy(&mut from.take(count), &mut io::sink()).map_err(|e| describe(&e))?;
    if skipped == count {
        Ok(())
    } else {
        Err(describe(&io::ErrorKind::UnexpectedEof.into()))
    }
}

pub fn u8(from: &mut impl Read) -> Result<u8, String> {
    array::<1>(from).map(|[byte]| byte)
}

pub fn u16(from: &mut impl Read) -> Result<u16, String> {
    array(from).map(u16::from_be_bytes)
}

pub fn u32(from: &mut impl Read) -> Result<u32, String> {
    array(from).map(u32::from_be_bytes)
}

/// At most `keep` of the `length` bytes of a text the server sent, the rest read past, as one
/// printable line: the text reaches the log and the consumer's error, where a control character
/// or a line break could forge a line of its own. A text longer than `limit` is refused.
pub fn line(from: &mut impl Read, length: u32, keep: u32, limit: u32) -> Result<String, String> {
    if length > limit {
        return Err(format!("the server announced a text of {length} bytes"));
    }
    let mut kept = vec![0; length.min(keep) as usize];
    fill(from, &mut kept)?;
    skip(from, u64::from(length.saturating_sub(keep)))?;
    Ok(printable(&String::from_utf8_lossy(&kept)))
}

/// `text` with every control character as a space, trimmed.
pub fn printable(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    line.trim().to_string()
}

/// Why a read failed, a stream that ended named as the closed connection it is.
fn describe(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::UnexpectedEof => "the server closed the connection".to_string(),
        _ => format!("read: {error}"),
    }
}
