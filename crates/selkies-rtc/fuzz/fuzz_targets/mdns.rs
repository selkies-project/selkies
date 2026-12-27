/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a host on the local network answers a lookup of a peer's `<uuid>.local` name with
//! (`ice::mdns::resolve`): the input is a run of datagrams (`datagrams`), each read by the
//! `rtc_mdns` client while the query stands, with its timer run between them.
//!
//! Nothing may panic, a datagram answers with a bounded number of its own, and the query is
//! answered once at most.
#![no_main]

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use rtc_mdns::{Mdns, MdnsConfig, MdnsEvent};
use rtc_shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use sansio::Protocol as _;

#[path = "datagrams.rs"]
mod datagrams;

const NAME: &str = "3b241101-e2bb-4255-8caf-4136c566a962.local";

fuzz_target!(|data: &[u8]| {
    let mut now = Instant::now();
    let local: SocketAddr = "0.0.0.0:5353".parse().expect("an address");
    let peer: SocketAddr = "192.0.2.7:5353".parse().expect("an address");
    let mut mdns = Mdns::new(
        now,
        MdnsConfig::default()
            .with_query_interval(Duration::from_millis(300))
            .with_query_timeout(Duration::from_secs(1)),
    );
    mdns.query_now(now, NAME);
    let mut answered = 0;
    for datagram in datagrams::split(data) {
        let _ = mdns.handle_read(TaggedBytesMut {
            now,
            transport: TransportContext {
                local_addr: local,
                peer_addr: peer,
                transport_protocol: TransportProtocol::UDP,
                ecn: None,
            },
            message: BytesMut::from(datagram),
        });
        let mut sent = 0;
        while mdns.poll_write().is_some() {
            sent += 1;
            assert!(sent < 100, "one datagram is answered without end");
        }
        while let Some(event) = mdns.poll_event() {
            answered += usize::from(matches!(event, MdnsEvent::QueryAnswered(..)));
        }
        now += Duration::from_millis(50);
        if mdns.poll_timeout().is_some_and(|at| at <= now) {
            let _ = mdns.handle_timeout(now);
        }
    }
    assert!(answered <= 1, "one query, {answered} answers");
});
