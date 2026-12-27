/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a TURN server, or whoever can write to the socket to it, sends the client a relay
//! candidate is allocated with (`ice::turn`). The input's first byte has its low bit answer the
//! allocation as a server does, so that the rest meets one that stands; the rest is a run of
//! steps (`datagrams`), the first byte of each naming what is done with the others: read as they
//! are, read with the transaction of the client's last request, read as the attributes of an
//! answer to it, a success or an error, signed or not, read as ChannelData, or sent to a peer,
//! which asks for a permission and a channel. A last kind runs the client's timer.
//!
//! Nothing may panic, a step is answered with a bounded number of messages, and an answer nobody
//! signed allocates nothing.
#![no_main]

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use rtc_shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtc_stun::integrity::MessageIntegrity;
use rtc_stun::message::{Message, Setter as _};
use rtc_turn::client::{Client, ClientConfig, Event};
use sansio::Protocol as _;
use selkies_rtc::ice::stun;

#[path = "datagrams.rs"]
mod datagrams;

const COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
/// The answer to an Allocate request without credentials: 401, a realm and a nonce.
const CHALLENGE: &[u8] = &[
    0, 9, 0, 4, 0, 0, 4, 1, 0, 0x14, 0, 5, b'r', b'e', b'a', b'l', b'm', 0, 0, 0, 0, 0x15, 0, 5,
    b'n', b'o', b'n', b'c', b'e', 0, 0, 0,
];
/// The attributes of a granted one: 203.0.113.9:40000 relayed, for 600 s.
const GRANT: &[u8] = &[
    0, 0x16, 0, 8, 0, 1, 0xBD, 0x52, 0xEA, 0x12, 0xD5, 0x4B, 0, 0x0D, 0, 4, 0, 0, 2, 0x58,
];

struct Relay {
    client: Client,
    now: Instant,
    server: SocketAddr,
    /// The type and the transaction of the last request it sent.
    asked: ([u8; 2], [u8; 12]),
    relayed: Option<SocketAddr>,
}

impl Relay {
    fn read(&mut self, message: &[u8]) {
        let _ = self.client.handle_read(TaggedBytesMut {
            now: self.now,
            transport: TransportContext {
                local_addr: "192.0.2.1:50000".parse().expect("an address"),
                peer_addr: self.server,
                transport_protocol: TransportProtocol::UDP,
                ecn: None,
            },
            message: BytesMut::from(message),
        });
        self.settle();
    }

    /// Take what the client sends and tells; whether it told of an allocation.
    fn settle(&mut self) -> bool {
        let mut sent = 0;
        while let Some(message) = self.client.poll_write() {
            let raw = &message.message;
            if raw.len() >= 20 && raw[0] & 0xC0 == 0 {
                self.asked.0.copy_from_slice(&raw[..2]);
                self.asked.1.copy_from_slice(&raw[8..20]);
            }
            sent += 1;
            assert!(sent < 1000, "one step sends without end");
        }
        let mut allocated = false;
        while let Some(event) = self.client.poll_event() {
            if let Event::AllocateResponse(_, relayed) = event {
                self.relayed = Some(relayed);
                allocated = true;
            }
        }
        allocated
    }

    /// An answer of `class` to the last request, with `attributes`.
    fn answer(&self, class: [u8; 2], attributes: &[u8], signed: bool) -> Vec<u8> {
        let len = attributes.len() - attributes.len() % 4;
        let kind = [self.asked.0[0] | class[0], self.asked.0[1] | class[1]];
        let mut raw = Vec::with_capacity(20 + len);
        raw.extend_from_slice(&kind);
        raw.extend_from_slice(&(len as u16).to_be_bytes());
        raw.extend_from_slice(&COOKIE);
        raw.extend_from_slice(&self.asked.1);
        raw.extend_from_slice(&attributes[..len]);
        if !signed {
            return raw;
        }
        let mut message = Message::new();
        message.raw = raw;
        if message.decode().is_err() {
            return message.raw;
        }
        let provider = stun::crypto();
        let integrity = MessageIntegrity::new_long_term_integrity_with_provider(
            "user".to_owned(),
            "realm".to_owned(),
            "pass".to_owned(),
            provider.crypto(),
        )
        .expect("a key");
        let _ = integrity.add_to(&mut message);
        message.raw
    }
}

const SUCCESS: [u8; 2] = [1, 0];
const ERROR: [u8; 2] = [1, 0x10];

fuzz_target!(|data: &[u8]| {
    let Some((&mode, steps)) = data.split_first() else {
        return;
    };
    let now = Instant::now();
    let config = ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: "198.51.100.1:3478".to_owned(),
        local_addr: "192.0.2.1:50000".parse().expect("an address"),
        transport_protocol: TransportProtocol::UDP,
        username: "user".to_owned(),
        password: "pass".to_owned(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        allocation_refresh_interval_cap: None,
    };
    let mut relay = Relay {
        client: Client::new(config, stun::crypto()).expect("a client"),
        now,
        server: "198.51.100.1:3478".parse().expect("an address"),
        asked: ([0; 2], [0; 12]),
        relayed: None,
    };
    relay.client.allocate(now).expect("a request");
    relay.settle();
    if mode & 1 != 0 {
        relay.read(&relay.answer(ERROR, CHALLENGE, false));
        relay.read(&relay.answer(SUCCESS, GRANT, true));
        assert!(relay.relayed.is_some(), "a server's grant allocates");
    }
    let mut signed = mode & 1 != 0;
    for step in datagrams::split(steps) {
        let Some((&kind, bytes)) = step.split_first() else {
            continue;
        };
        match kind & 7 {
            0 => relay.read(bytes),
            1 if bytes.len() >= 20 => {
                let mut message = bytes.to_vec();
                message[4..8].copy_from_slice(&COOKIE);
                message[8..20].copy_from_slice(&relay.asked.1);
                relay.read(&message);
            }
            2..=4 => {
                signed |= kind & 7 == 4;
                let class = if kind & 8 != 0 { ERROR } else { SUCCESS };
                relay.read(&relay.answer(class, bytes, kind & 7 == 4));
            }
            5 => {
                let mut message = vec![0x40, kind >> 3];
                message.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                message.extend_from_slice(bytes);
                relay.read(&message);
            }
            6 => {
                let now = relay.now;
                let peer = SocketAddr::from(([203, 0, 113, kind >> 3], 6000));
                if let Some(relayed) = relay.relayed
                    && let Ok(mut allocation) = relay.client.relay(relayed)
                {
                    let _ = allocation.create_permission(now, peer);
                    let _ = allocation.send_to(now, bytes, peer);
                }
                relay.settle();
            }
            _ => {
                relay.now += Duration::from_secs(1 << (kind >> 4));
                if relay
                    .client
                    .poll_timeout()
                    .is_some_and(|at| at <= relay.now)
                {
                    let _ = relay.client.handle_timeout(relay.now);
                }
                relay.settle();
            }
        }
        assert!(signed || relay.relayed.is_none(), "an unsigned allocation");
    }
});
