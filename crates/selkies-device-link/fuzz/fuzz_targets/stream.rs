/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Arbitrary operation and URB bytes through the incremental Device Link
//! stream decoder, split into changing tunnel-sized pieces by fuzz input.
//!
//! Every push checks the retained-input ceiling, including poisoned streams
//! and a coalesced import that pauses for its phase decision. No input may
//! panic, read outside its chunks, or grow the retained suffix without bound.
#![no_main]

use libfuzzer_sys::fuzz_target;
use selkies_device_link::stream::{ClientMessage, MAX_BUFFERED, StreamDecoder};
use selkies_usb::usbip::{CMD_SUBMIT, OpRequest, encode_request};

/// Drives one decoder and models accepting any decoded import so both phases
/// and a phase change inside coalesced data receive arbitrary following bytes.
fn drive(decoder: &mut StreamDecoder, split: u8, bytes: &[u8]) {
    let split = usize::from(split) + 1;
    for chunk in bytes.chunks(split) {
        let messages = match decoder.push(chunk) {
            Ok(messages) => messages,
            Err(_) => {
                assert!(decoder.buffered_len() <= MAX_BUFFERED);
                return;
            }
        };
        assert!(decoder.buffered_len() <= MAX_BUFFERED);
        if messages
            .iter()
            .any(|message| matches!(message, ClientMessage::Operation(OpRequest::Import { .. })))
        {
            let _ = decoder.enter_urb_phase();
            if decoder.push(&[]).is_err() {
                assert!(decoder.buffered_len() <= MAX_BUFFERED);
                return;
            }
            assert!(decoder.buffered_len() <= MAX_BUFFERED);
        }
    }
}

fuzz_target!(|input: &[u8]| {
    if input.is_empty() {
        return;
    }
    let bytes = &input[1..];
    drive(&mut StreamDecoder::new(), input[0], bytes);

    let mut decoder = StreamDecoder::new();
    let import = encode_request(&OpRequest::Import {
        busid: "3-2".to_owned(),
    })
    .expect("the fixed fuzz import is valid");
    decoder.push(&import).expect("the fixed import decodes");
    decoder.enter_urb_phase().expect("the import permits URBs");
    let mut urbs = Vec::with_capacity(bytes.len() + 4);
    urbs.extend_from_slice(&CMD_SUBMIT.to_be_bytes());
    urbs.extend_from_slice(bytes);
    drive(&mut decoder, input[0], &urbs);
});
