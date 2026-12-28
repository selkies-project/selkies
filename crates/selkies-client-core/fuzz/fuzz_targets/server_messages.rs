/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a server sends the native client, by its first byte: a binary message, a text message, a
//! gzipped one, a typed message of WebRTC's data channel, a frame of its audio track, and an Opus
//! packet. What a WebRTC message is turned into is read as the WebSocket's message it stands for.
//! Then the pieces of a message, the windows of seamless mode, and a session of WebTransport.
#![no_main]
#![allow(
    dead_code,
    clippy::enum_variant_names,
    reason = "the modules are the client's, compiled here for a part of them"
)]

use std::time::{Duration, Instant};

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use selkies_rtc::rtp::ReceivedFrame;
use selkies_rtc::rtp::codecs::Codec;
use selkies_wt::frame::{self, Kind};
use selkies_wt::join::{Joiner, Whole};
use selkies_wt::order::Order;
use selkies_wt::repair::OPCODE_SHARD;

#[path = "../../src/chop.rs"]
mod chop;
#[path = "../../src/rtc/messages.rs"]
mod messages;
#[path = "../../src/ws/protocol.rs"]
mod protocol;
#[path = "../../src/seamless.rs"]
mod seamless;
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
mod reach {
    #[derive(Clone, Copy, Debug, Default)]
    pub enum Reach {
        #[default]
        Anywhere,
    }
}
mod ws {
    pub(crate) use super::protocol;
}

use protocol::{
    AudioRedExtractor, PieceReassembler, inflate_gzip_payload, parse_binary_frame,
    parse_server_control,
};

/// The most a gzipped message may grow to here, so that a run stays small.
const INFLATED: usize = 1 << 20;

/// Whether `valid_display_id` is asked for by `types`.
pub fn valid_display_id(id: &str) -> bool {
    id != "__agent__" && (1..=32).contains(&id.len())
}

/// The parts of `data`, each behind a byte that says what it is and one that says how long.
fn parts(mut data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || {
        let (&[what, length], rest) = data.split_first_chunk()?;
        let (part, rest) = rest.split_at(rest.len().min(length.into()));
        data = rest;
        Some((what, part))
    })
}

/// What a server sends on a WebTransport session, as the client's reader puts it in order: shards,
/// the control stream, and messages on streams of their own. `None` once the session is broken.
fn session(data: &[u8]) -> Option<()> {
    let mut now = Instant::now();
    let (mut shards, mut order) = (Joiner::default(), Order::default());
    let mut framed = frame::Reader::new(INFLATED);
    for (what, part) in parts(data) {
        now += Duration::from_millis((what >> 2).into());
        let whole = match what % 4 {
            0 => {
                while let Some(message) = framed.message().ok()? {
                    match message.kind {
                        Kind::Quiet => shards.sent(message.mark, now).ok()?,
                        Kind::Close => order.flush(),
                        kind => order.control(kind, message.mark, message.data).ok()?,
                    }
                }
                framed.push(part);
                None
            }
            1 => {
                let (head, data) = part.split_first_chunk::<2>()?;
                let whole = Whole {
                    number: head[0].into(),
                    controls: head[1].into(),
                    data: Bytes::copy_from_slice(data),
                };
                shards.done(whole.number, now).ok()?;
                Some(whole)
            }
            _ => {
                let shard = Bytes::from([&[OPCODE_SHARD], part].concat());
                shards.push(&shard, now).ok()?
            }
        };
        if let Some(whole) = whole.filter(|whole| !order.has(whole.number)) {
            order.bulk(whole.number, whole.controls, whole.data).ok()?;
        }
        while order.turn().is_some() {}
        let _ = shards.missing(now);
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let Some((what, data)) = data.split_first() else {
        return;
    };
    let text = String::from_utf8_lossy(data);
    match what % 9 {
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
        5 => {
            if let Some(samples) = messages::samples(data) {
                assert!((1..=5760).contains(&samples));
            }
        }
        6 => {
            let mut pieces = PieceReassembler::with_max_bytes(1024);
            for (flags, part) in parts(data) {
                let piece = Bytes::from([&[protocol::OPCODE_PIECE, flags], part].concat());
                let _ = pieces.push(&piece);
                assert!(pieces.buffered_len() <= 1024);
            }
        }
        7 => {
            if let Ok(mask) = chop::ChopMask::decode(data) {
                assert!(mask.iter_rects().count() == mask.rect_count());
                let again = mask.encode().expect("what was read");
                assert_eq!(chop::ChopMask::decode(&again), Ok(mask));
            }
            let _ = seamless::late_mask(&text);
            let _ = seamless::answer(&text);
        }
        _ => {
            let _ = session(data);
        }
    }
});
