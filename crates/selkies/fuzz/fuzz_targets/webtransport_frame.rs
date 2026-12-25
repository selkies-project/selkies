/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A stream as a page may send it over WebTransport, through the framing read before anything of
//! it is trusted (`src/wt/frame.rs`): no message is larger than the limit, the messages are the
//! stream's own bytes in order, cutting the stream elsewhere changes none of them, and nothing
//! panics. The input's first byte is where the stream is cut; the rest is the stream.
#![no_main]

use libfuzzer_sys::fuzz_target;

#[allow(
    dead_code,
    reason = "the server writes with what this target only reads"
)]
#[path = "../../src/wt/frame.rs"]
mod frame;

const MAX: usize = 4096;

/// Every message of `stream`, handed over in pieces of `cut`, and whether it was refused.
fn read(stream: &[u8], cut: usize) -> (Vec<(frame::Kind, Vec<u8>)>, bool) {
    let mut reader = frame::Reader::new(MAX);
    let mut got = Vec::new();
    for piece in stream.chunks(cut) {
        reader.push(piece);
        loop {
            match reader.message() {
                Ok(Some(framed)) => got.push((framed.kind, framed.data.to_vec())),
                Ok(None) => break,
                Err(_) => return (got, true),
            }
        }
    }
    (got, false)
}

fuzz_target!(|data: &[u8]| {
    let Some((cut, stream)) = data.split_first() else {
        return;
    };
    let whole = read(stream, stream.len().max(1));
    assert_eq!(whole, read(stream, usize::from(*cut).max(1)));
    let mut at = 0;
    for (kind, message) in &whole.0 {
        assert!(message.len() <= MAX);
        assert_eq!(stream[at], *kind as u8);
        at += frame::HEADER;
        assert_eq!(&stream[at..at + message.len()], message);
        at += message.len();
        if *kind == frame::Kind::Again
            && let Some((_, places)) = frame::again(message)
        {
            assert_eq!(4 + 2 * places.len(), message.len());
        }
    }
});
