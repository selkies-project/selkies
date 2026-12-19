/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One transport message as a WebSocket or a WebRTC data channel delivers
//! it, through the read the tunnel layer makes of it (`decode_frame` in
//! `tunnel`): the sixteen-byte header checked field by field, the payload
//! held to the exact length its header names and the bounds its kind takes,
//! and the one-byte reason and outcome values turned into their enums.
//!
//! Nothing may panic or read past the message, and every frame that parses
//! encodes back to the very bytes it parsed from (`encode_frame`), since the
//! codec takes only canonical ones.
#![no_main]

use libfuzzer_sys::fuzz_target;
use selkies_usb::tunnel::{decode_frame, encode_frame};

fuzz_target!(|message: &[u8]| {
    let Ok(frame) = decode_frame(message) else {
        return;
    };
    let encoded = encode_frame(&frame).expect("a parsed frame encodes");
    assert_eq!(
        encoded, message,
        "a frame re-encoded differently than it parsed"
    );
});
