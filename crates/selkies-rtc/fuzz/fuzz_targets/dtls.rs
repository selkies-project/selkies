/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A DTLS peer's datagrams, in either role: the record layer, the handshake messages and their
//! fragments, and what arrives once connected.
//!
//! Random bytes never get past the first flight, so two ends run a real handshake and the input
//! says what becomes of each datagram toward the one under test. A step is a command byte and its
//! arguments: hand the peer's next datagram on whole, hand it on with bytes of it changed, cut it
//! short, repeat the last, drop it, send bytes of the input's own, or let a second pass. The
//! first byte picks the roles. Nothing panics, and only a peer with the expected certificate
//! connects.
#![no_main]

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use selkies_rtc::dtls::{Certificate, Dtls, DtlsState};

static CERTIFICATES: LazyLock<[Arc<Certificate>; 2]> =
    LazyLock::new(|| std::array::from_fn(|_| Arc::new(Certificate::generate().unwrap())));

/// The next `n` bytes of the input, or what is left of it.
fn take<'a>(data: &mut &'a [u8], n: usize) -> &'a [u8] {
    let (head, tail) = data.split_at(n.min(data.len()));
    *data = tail;
    head
}

fuzz_target!(|data: &[u8]| {
    let Some((&roles, mut data)) = data.split_first() else {
        return;
    };
    let is_client = roles & 1 == 1;
    let trusted = roles & 2 == 0;
    let [ours, theirs] = &*CERTIFICATES;
    let mut now = Instant::now();
    let mut end = Dtls::new(ours.clone());
    let mut peer = Dtls::new(theirs.clone());
    let expected = if trusted { &peer } else { &end }.local_parameters();
    end.start(now, is_client, &expected).unwrap();
    peer.start(now, !is_client, &end.local_parameters())
        .unwrap();
    let mut last = BytesMut::new();
    for _ in 0..64 {
        while let Some(out) = end.poll_transmit() {
            peer.handle_datagram(now, out);
        }
        let Some(&step) = take(&mut data, 1).first() else {
            break;
        };
        let genuine = |peer: &mut Dtls| peer.poll_transmit().unwrap_or_default();
        let sent = match step % 8 {
            0 | 1 => genuine(&mut peer),
            2 => {
                let mut out = genuine(&mut peer);
                for edit in take(&mut data, 3 * usize::from(step >> 3) + 3)
                    .as_chunks::<3>()
                    .0
                {
                    let at = usize::from(u16::from_be_bytes([edit[0], edit[1]]));
                    if !out.is_empty() {
                        let len = out.len();
                        out[at % len] ^= edit[2];
                    }
                }
                out
            }
            3 => {
                let mut out = genuine(&mut peer);
                let at = take(&mut data, 1).first().map_or(0, |b| usize::from(*b));
                out.truncate(at * 4);
                out
            }
            4 => last.clone(),
            5 => {
                genuine(&mut peer);
                BytesMut::new()
            }
            6 => {
                let len = take(&mut data, 1).first().map_or(0, |b| usize::from(*b));
                BytesMut::from(take(&mut data, len))
            }
            _ => {
                now += Duration::from_secs(1);
                end.handle_timeout(now);
                peer.handle_timeout(now);
                continue;
            }
        };
        if !sent.is_empty() {
            last.clone_from(&sent);
            end.handle_datagram(now, sent);
        }
        if peer.state() == DtlsState::Connected {
            let _ = peer.write(now, &[step; 32]);
        }
        while end.poll_event().is_some() {}
        while peer.poll_event().is_some() {}
    }
    assert!(trusted || end.state() != DtlsState::Connected);
});
