/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What arrives on a session's media path under SRTP: `rtc-srtp` reads a packet's header, for its
//! source and sequence, before the tag says whether the peer made it.
//!
//! The first byte picks the profile and what becomes of the packets, which are the rest of the
//! input (`datagrams`): handed over as they are, or protected by the peer and handed over whole or
//! with a byte of them changed. RTP and RTCP are told apart as the transport does. Nothing panics,
//! and a packet changed on the way is never taken.
#![no_main]

mod datagrams;

use libfuzzer_sys::fuzz_target;
use selkies_rtc::srtp::{SrtpProfile, SrtpSession, is_rtcp};

const PROFILES: [SrtpProfile; 3] = [
    SrtpProfile::AeadAes128Gcm,
    SrtpProfile::AeadAes256Gcm,
    SrtpProfile::Aes128CmHmacSha1_80,
];

fuzz_target!(|data: &[u8]| {
    let Some((&mode, data)) = data.split_first() else {
        return;
    };
    let profile = PROFILES[usize::from(mode >> 2) % PROFILES.len()];
    let material = vec![7; profile.keying_material_len()];
    let session =
        |client| SrtpSession::from_keying_material(profile, &material, client).expect("keys");
    let (mut peer, mut server) = (session(true), session(false));
    for (n, clear) in datagrams::split(data).enumerate() {
        let rtcp = is_rtcp(clear);
        let sealed = match (mode & 3, rtcp) {
            (0, _) => Ok(clear.into()),
            (_, true) => peer.tx.protect_rtcp(clear),
            (_, false) => peer.tx.protect_rtp(clear),
        };
        let Ok(mut sealed) = sealed else { continue };
        let changed = mode & 3 == 1 && !sealed.is_empty();
        if changed {
            let at = (usize::from(mode >> 4) * 7 + n) % sealed.len();
            sealed[at] ^= 1 << (n % 8);
        }
        let taken = if is_rtcp(&sealed) {
            server.rx.unprotect_rtcp(&sealed)
        } else {
            server.rx.unprotect_rtp(&sealed)
        };
        assert!(!(changed && taken.is_ok()), "a changed packet was taken");
    }
});
