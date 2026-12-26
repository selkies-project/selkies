/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a server may send the native client over WebTransport, through the joining of shards and the
//! ordering of messages (`selkies-wt`, `src/join.rs` and `src/order.rs`): no message is longer than
//! the limit, a message is whole once at most, and nothing panics whatever the headers say. The input
//! is a run of records: a byte for what comes next, a byte for its length, then its bytes.
#![no_main]

use std::collections::HashSet;
use std::time::{Duration, Instant};

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use selkies_wt::frame::Kind;
use selkies_wt::join::{Joiner, MESSAGE_MAX};
use selkies_wt::order::Order;
use selkies_wt::repair::OPCODE_SHARD;

fuzz_target!(|data: &[u8]| {
    let mut now = Instant::now();
    let (mut joiner, mut order) = (Joiner::default(), Order::default());
    let mut whole = HashSet::new();
    let mut rest = data;
    while let Some(([what, len], after)) = rest.split_first_chunk::<2>() {
        let (record, after) = after.split_at(usize::from(*len).min(after.len()));
        rest = after;
        let word = record
            .first_chunk::<4>()
            .map_or(0, |b| u32::from_be_bytes(*b));
        let went = match what % 6 {
            0..=2 => {
                let mut shard = record.to_vec();
                if let Some(first) = shard.first_mut() {
                    *first = OPCODE_SHARD;
                }
                match joiner.push(&shard.into(), now) {
                    Ok(Some(got)) => {
                        assert!(got.data.len() <= MESSAGE_MAX);
                        assert!(whole.insert(got.number), "whole twice");
                        order.bulk(got.number, got.controls, got.data).is_ok()
                    }
                    Ok(None) => true,
                    Err(_) => false,
                }
            }
            3 => joiner.sent(word, now).is_ok(),
            4 => {
                let kind = if what & 64 == 0 {
                    Kind::Text
                } else {
                    Kind::Ping
                };
                order
                    .control(kind, word, Bytes::copy_from_slice(record))
                    .is_ok()
            }
            _ => {
                now += Duration::from_millis(u64::from(*len));
                for missing in joiner.missing(now) {
                    assert!(!whole.contains(&missing.number));
                }
                true
            }
        };
        if !went {
            return;
        }
        while order.turn().is_some() {}
    }
});
