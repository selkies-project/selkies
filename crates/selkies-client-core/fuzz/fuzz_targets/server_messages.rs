/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a server sends the native client, by its first byte: a binary message, a text message, a
//! gzipped one, a typed message of WebRTC's data channel, a frame of its audio track, and an Opus
//! packet. What a WebRTC message is turned into is read as the WebSocket's message it stands for.
#![no_main]
#![allow(
    dead_code,
    clippy::enum_variant_names,
    reason = "the modules are the client's, compiled here for a part of them"
)]

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use selkies_rtc::rtp::ReceivedFrame;
use selkies_rtc::rtp::codecs::Codec;

#[path = "../../src/chop.rs"]
mod chop;
#[path = "../../src/rtc/messages.rs"]
mod messages;
#[path = "../../src/ws/protocol.rs"]
mod protocol;
#[path = "../../src/types.rs"]
mod types;
/// What `types` names of the client's other parts, of which no message here makes any.
mod input {
    pub mod clipboard {
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct ClipboardPayload;
    }
}
mod decode {
    #[derive(Debug, thiserror::Error)]
    #[error("a format")]
    pub struct StreamFormat;
}
mod ws {
    pub(crate) use super::protocol;
}

use protocol::{AudioRedExtractor, inflate_gzip_payload, parse_binary_frame, parse_server_control};

/// The most a gzipped message may grow to here, so that a run stays small.
const INFLATED: usize = 1 << 20;

/// Whether `valid_display_id` is asked for by `types`.
pub fn valid_display_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
}

fuzz_target!(|data: &[u8]| {
    let Some((what, data)) = data.split_first() else {
        return;
    };
    let text = String::from_utf8_lossy(data);
    match what % 6 {
        0 => {
            let _ = parse_binary_frame(Bytes::copy_from_slice(data), &mut AudioRedExtractor::new());
        }
        1 => {
            let _ = parse_server_control(&text);
        }
        2 => {
            if let Ok(text) = inflate_gzip_payload(data, INFLATED) {
                assert!(text.len() <= INFLATED);
            }
        }
        3 => {
            for verb in messages::verbs(&text) {
                let _ = parse_server_control(&verb);
            }
        }
        4 => {
            for codec in [Codec::Red, Codec::Opus] {
                let frame = ReceivedFrame {
                    codec,
                    data: Bytes::copy_from_slice(data),
                    rtp_timestamp: 0,
                    timestamp: 0,
                    ssrc: 0,
                };
                if let Some(message) = messages::sound(&frame) {
                    let _ = parse_binary_frame(message, &mut AudioRedExtractor::new());
                }
            }
        }
        _ => {
            if let Some(samples) = messages::samples(data) {
                assert!((1..=5760).contains(&samples));
            }
        }
    }
});
