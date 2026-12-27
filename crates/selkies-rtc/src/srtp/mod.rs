/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! SRTP and SRTCP keyed from the DTLS handshake (RFC 5764).
//!
//! The negotiated profile fixes the key and salt lengths; the DTLS exporter yields
//! `client_key | server_key | client_salt | server_salt`, and the DTLS server protects with the
//! server half and unprotects with the client half, the client the other way round. The
//! receive contexts run a 1024-packet replay window for RTP and RTCP, wide enough that a burst
//! reordered behind a standing queue is not rejected; the send contexts check no replay, since a
//! retransmission under its original sequence number is a legitimate send. Every SSRC gets its
//! own rollover counter inside the contexts, so one pair of contexts serves every stream the
//! transport bundles.

use std::collections::HashSet;

use bytes::BytesMut;
use rtc_dtls::extension::extension_use_srtp::SrtpProtectionProfile;
use rtc_srtp::config::Config;
use rtc_srtp::context::Context;
use rtc_srtp::option::{srtcp_replay_protection, srtp_replay_protection};
use rtc_srtp::protection_profile::ProtectionProfile;

use crate::ice::stun::crypto;

/// The RFC 5764 exporter label.
pub const KEYING_LABEL: &str = rtc_srtp::config::LABEL_EXTRACTOR_DTLS_SRTP;
/// The replay window of the receive contexts.
pub const RX_REPLAY_WINDOW: usize = 1024;

/// The sources a peer may send from in one session, for RTP and for RTCP each: every one keeps
/// its rollover count and replay window until the session ends.
pub const MAX_SOURCES: usize = 1024;

/// What SRTP fails on.
#[derive(Debug, thiserror::Error)]
pub enum SrtpError {
    #[error("SRTP keying: {0}")]
    Keying(String),
    #[error("SRTP protect failed: {0}")]
    Protect(String),
    #[error("SRTP unprotect failed: {0}")]
    Unprotect(String),
}

/// The protection profiles this transport negotiates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SrtpProfile {
    AeadAes256Gcm,
    AeadAes128Gcm,
    Aes128CmHmacSha1_80,
}

impl SrtpProfile {
    /// The profile DTLS negotiated, or `None` for one this transport does not run.
    pub fn from_dtls(profile: SrtpProtectionProfile) -> Option<SrtpProfile> {
        match profile {
            SrtpProtectionProfile::Srtp_Aead_Aes_256_Gcm => Some(SrtpProfile::AeadAes256Gcm),
            SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm => Some(SrtpProfile::AeadAes128Gcm),
            SrtpProtectionProfile::Srtp_Aes128_Cm_Hmac_Sha1_80 => {
                Some(SrtpProfile::Aes128CmHmacSha1_80)
            }
            _ => None,
        }
    }

    fn rtc(self) -> ProtectionProfile {
        match self {
            SrtpProfile::AeadAes256Gcm => ProtectionProfile::AeadAes256Gcm,
            SrtpProfile::AeadAes128Gcm => ProtectionProfile::AeadAes128Gcm,
            SrtpProfile::Aes128CmHmacSha1_80 => ProtectionProfile::Aes128CmHmacSha1_80,
        }
    }

    /// The profile's name as `use_srtp` spells it.
    pub fn name(self) -> &'static str {
        match self {
            SrtpProfile::AeadAes256Gcm => "SRTP_AEAD_AES_256_GCM",
            SrtpProfile::AeadAes128Gcm => "SRTP_AEAD_AES_128_GCM",
            SrtpProfile::Aes128CmHmacSha1_80 => "SRTP_AES128_CM_SHA1_80",
        }
    }

    /// The master key length.
    pub fn key_len(self) -> usize {
        self.rtc().key_len()
    }

    /// The master salt length.
    pub fn salt_len(self) -> usize {
        self.rtc().salt_len()
    }

    /// The exporter bytes the profile needs: two keys and two salts.
    pub fn keying_material_len(self) -> usize {
        2 * (self.key_len() + self.salt_len())
    }

    /// The bytes a protected RTP packet grows by.
    pub fn rtp_tag_len(self) -> usize {
        let profile = self.rtc();
        profile.rtp_auth_tag_len() + profile.aead_auth_tag_len()
    }
}

/// Whether `data`, known to be RTP or RTCP, is RTCP: its packet type is in 192-223.
pub fn is_rtcp(data: &[u8]) -> bool {
    rtc_shared::util::is_rtcp(data)
}

/// One direction's contexts: protect and unprotect are never mixed on one context.
pub struct SrtpContext {
    inner: Context,
    /// The sources authenticated RTP and RTCP came from.
    rtp_sources: HashSet<u32>,
    rtcp_sources: HashSet<u32>,
}

/// Unprotect a packet of the source named at `at`, a new one within `MAX_SOURCES`.
fn unprotect(
    sources: &mut HashSet<u32>,
    packet: &[u8],
    at: usize,
    decrypt: impl FnOnce(&[u8]) -> Result<BytesMut, rtc_shared::error::Error>,
) -> Result<BytesMut, SrtpError> {
    let ssrc = packet
        .get(at..at + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| SrtpError::Unprotect("too short to name a source".into()))?;
    let known = sources.contains(&ssrc);
    if !known && sources.len() >= MAX_SOURCES {
        return Err(SrtpError::Unprotect(format!(
            "source {ssrc} past the {MAX_SOURCES} a session takes"
        )));
    }
    let clear = decrypt(packet).map_err(|e| SrtpError::Unprotect(e.to_string()))?;
    if !known {
        sources.insert(ssrc);
    }
    Ok(clear)
}

impl SrtpContext {
    fn new(inner: Context) -> SrtpContext {
        SrtpContext {
            inner,
            rtp_sources: HashSet::new(),
            rtcp_sources: HashSet::new(),
        }
    }

    /// Protect one RTP packet; the result is the packet plus its tag.
    pub fn protect_rtp(&mut self, packet: &[u8]) -> Result<BytesMut, SrtpError> {
        self.inner
            .encrypt_rtp(packet)
            .map_err(|e| SrtpError::Protect(e.to_string()))
    }

    /// Protect one RTP packet where it lies; it grows by its tag, in place when its capacity has
    /// room for it.
    pub fn protect_rtp_in_place(&mut self, packet: &mut BytesMut) -> Result<(), SrtpError> {
        self.inner
            .encrypt_rtp_in_place(packet)
            .map_err(|e| SrtpError::Protect(e.to_string()))
    }

    /// Protect one RTCP packet.
    pub fn protect_rtcp(&mut self, packet: &[u8]) -> Result<BytesMut, SrtpError> {
        self.inner
            .encrypt_rtcp(packet)
            .map_err(|e| SrtpError::Protect(e.to_string()))
    }

    /// Unprotect one SRTP packet.
    pub fn unprotect_rtp(&mut self, packet: &[u8]) -> Result<BytesMut, SrtpError> {
        unprotect(&mut self.rtp_sources, packet, 8, |p| {
            self.inner.decrypt_rtp(p)
        })
    }

    /// Unprotect one SRTCP packet.
    pub fn unprotect_rtcp(&mut self, packet: &[u8]) -> Result<BytesMut, SrtpError> {
        unprotect(&mut self.rtcp_sources, packet, 4, |p| {
            self.inner.decrypt_rtcp(p)
        })
    }
}

/// The two directions of one DTLS-SRTP session.
pub struct SrtpSession {
    pub profile: SrtpProfile,
    pub rx: SrtpContext,
    pub tx: SrtpContext,
}

impl SrtpSession {
    /// Key both directions from the DTLS exporter output, which side this is deciding which
    /// half protects.
    ///
    /// # Errors
    /// The material has the wrong length for `profile`, or the crypto provider lacks the
    /// profile.
    pub fn from_keying_material(
        profile: SrtpProfile,
        material: &[u8],
        is_client: bool,
    ) -> Result<SrtpSession, SrtpError> {
        let mut config = Config {
            profile: profile.rtc(),
            ..Config::default()
        };
        config
            .set_session_keys_from_keying_material(material, is_client)
            .map_err(|e| SrtpError::Keying(e.to_string()))?;
        let provider = crypto();
        let tx = Context::new(
            &config.keys.local_master_key,
            &config.keys.local_master_salt,
            profile.rtc(),
            None,
            None,
            provider.crypto(),
        )
        .map_err(|e| SrtpError::Keying(e.to_string()))?;
        let rx = Context::new(
            &config.keys.remote_master_key,
            &config.keys.remote_master_salt,
            profile.rtc(),
            Some(srtp_replay_protection(RX_REPLAY_WINDOW)),
            Some(srtcp_replay_protection(RX_REPLAY_WINDOW)),
            provider.crypto(),
        )
        .map_err(|e| SrtpError::Keying(e.to_string()))?;
        Ok(SrtpSession {
            profile,
            rx: SrtpContext::new(rx),
            tx: SrtpContext::new(tx),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp_packet(seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80, 96, 0, 0, 0, 0, 0, 1, 0x12, 0x34, 0x56, 0x78];
        p[2..4].copy_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(payload);
        p
    }

    /// What one send costs in `rtc_srtp`: sealing a copy of the packet, and sealing it where it
    /// lies as a media send does.
    #[test]
    #[ignore = "prints a measurement to quote; run with --release"]
    fn bench_protect_rtp() {
        for profile in [
            SrtpProfile::AeadAes256Gcm,
            SrtpProfile::AeadAes128Gcm,
            SrtpProfile::Aes128CmHmacSha1_80,
        ] {
            let material: Vec<u8> = (0..profile.keying_material_len())
                .map(|i| i as u8)
                .collect();
            let mut session = SrtpSession::from_keying_material(profile, &material, false).unwrap();
            for size in [200usize, 1200] {
                let mut packet = rtp_packet(0, &vec![0xA5; size]);
                let count: u32 = 200_000;
                // A send before: the marshal into a buffer of its own, then rtc_srtp's copy.
                let started = std::time::Instant::now();
                for seq in 0..count {
                    packet[2..4].copy_from_slice(&(seq as u16).to_be_bytes());
                    let marshaled = packet.clone();
                    std::hint::black_box(session.tx.protect_rtp(&marshaled).unwrap());
                }
                let copying = started.elapsed() / count;
                // A send now: the marshal with room for the tag, sealed where it lies.
                let started = std::time::Instant::now();
                for seq in 0..count {
                    packet[2..4].copy_from_slice(&(seq as u16).to_be_bytes());
                    let mut marshaled = BytesMut::with_capacity(packet.len() + 16);
                    marshaled.extend_from_slice(&packet);
                    session.tx.protect_rtp_in_place(&mut marshaled).unwrap();
                    std::hint::black_box(marshaled);
                }
                let in_place = started.elapsed() / count;
                println!(
                    "{} {size} bytes: {copying:?} marshaled then copied, {in_place:?} sealed in place",
                    profile.name()
                );
            }
        }
    }

    /// A packet marshaled with room for its tag and handed through the pacer as `Bytes` is
    /// sealed where it lies, to the bytes the copying path produces.
    #[test]
    fn a_packet_with_room_is_sealed_where_it_lies_in_every_profile() {
        for profile in [
            SrtpProfile::AeadAes256Gcm,
            SrtpProfile::AeadAes128Gcm,
            SrtpProfile::Aes128CmHmacSha1_80,
        ] {
            let material: Vec<u8> = (0..profile.keying_material_len())
                .map(|i| i as u8)
                .collect();
            let mut copying = SrtpSession::from_keying_material(profile, &material, false).unwrap();
            let mut in_place =
                SrtpSession::from_keying_material(profile, &material, false).unwrap();
            let mut client = SrtpSession::from_keying_material(profile, &material, true).unwrap();
            for seq in 0..3u16 {
                let packet = rtp_packet(seq, &[0xA5; 1200]);
                let mut room = BytesMut::with_capacity(packet.len() + 16);
                room.extend_from_slice(&packet);
                let handed = room.freeze().try_into_mut().expect("the only handle");
                let at = handed.as_ptr();
                let mut sealed = handed;
                in_place.tx.protect_rtp_in_place(&mut sealed).unwrap();
                assert_eq!(
                    sealed.as_ptr(),
                    at,
                    "{}: sealed without moving",
                    profile.name()
                );
                let copied = copying.tx.protect_rtp(&packet).unwrap();
                assert_eq!(sealed, copied, "{}", profile.name());
                assert_eq!(
                    client.rx.unprotect_rtp(&sealed).unwrap().as_ref(),
                    &packet[..]
                );
            }
        }
    }

    /// Each source keeps a replay window for the life of the session, so a peer gets so many.
    #[test]
    fn a_peer_s_sources_are_bounded() {
        let material = vec![7; SrtpProfile::AeadAes128Gcm.keying_material_len()];
        let session = |client| {
            SrtpSession::from_keying_material(SrtpProfile::AeadAes128Gcm, &material, client)
                .unwrap()
        };
        let (mut client, mut server) = (session(true), session(false));
        let (mut rtp, mut rtcp) = (0, 0);
        for ssrc in 0..2 * MAX_SOURCES as u32 {
            let mut packet = rtp_packet(1, b"x");
            packet[8..12].copy_from_slice(&ssrc.to_be_bytes());
            let sealed = client.tx.protect_rtp(&packet).unwrap();
            rtp += usize::from(server.rx.unprotect_rtp(&sealed).is_ok());
            let mut report = vec![0x80, 201, 0, 1];
            report.extend_from_slice(&ssrc.to_be_bytes());
            let sealed = client.tx.protect_rtcp(&report).unwrap();
            rtcp += usize::from(server.rx.unprotect_rtcp(&sealed).is_ok());
        }
        assert_eq!((rtp, rtcp), (MAX_SOURCES, MAX_SOURCES));
        let sealed = client.tx.protect_rtp(&rtp_packet(2, b"x")).unwrap();
        assert!(
            server.rx.unprotect_rtp(&sealed).is_err(),
            "a source too many"
        );
        let mut known = rtp_packet(2, b"x");
        known[8..12].copy_from_slice(&0u32.to_be_bytes());
        let sealed = client.tx.protect_rtp(&known).unwrap();
        assert!(server.rx.unprotect_rtp(&sealed).is_ok(), "a known source");
    }

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }

    /// SRTP_AES128_CM_HMAC_SHA1_80, the profile a client without AES-GCM takes, seals to the
    /// bytes libsrtp 2 produces from the same keying material: the key derivation, the AES-CM
    /// keystream, and the HMAC-SHA1 tag of RTP and of RTCP all have to agree for that.
    #[test]
    fn aes_cm_packets_are_the_ones_libsrtp_seals() {
        let material: Vec<u8> = (0..60).collect();
        let mut client =
            SrtpSession::from_keying_material(SrtpProfile::Aes128CmHmacSha1_80, &material, true)
                .unwrap();
        let mut server =
            SrtpSession::from_keying_material(SrtpProfile::Aes128CmHmacSha1_80, &material, false)
                .unwrap();
        for (seq, sealed) in [
            (
                1,
                "806000010000000112345678f0d01107026d2a03463257a5dec59a1d0e7e0665785d9d18a6f0\
                 320ad9c8756305afc8ca8bb536087db6c08ee6a180",
            ),
            (
                2,
                "806000020000000112345678b57638a188a9f96f131bffebf20aef72022504367db7e3d3bed8\
                 27efcf748e61913ec16db53868fda2f734f0952903",
            ),
        ] {
            let packet = rtp_packet(seq, &[0xA5; 37]);
            let protected = client.tx.protect_rtp(&packet).unwrap();
            assert_eq!(protected.as_ref(), hex(sealed));
            assert_eq!(
                server.rx.unprotect_rtp(&protected).unwrap().as_ref(),
                &packet[..]
            );
        }
        let mut rtcp = vec![0x80, 200, 0, 6, 0x12, 0x34, 0x56, 0x78];
        rtcp.extend(0..20u8);
        let protected = client.tx.protect_rtcp(&rtcp).unwrap();
        assert_eq!(
            protected.as_ref(),
            hex(
                "80c8000612345678c188d70f0c95fefb6dd6d1e78429825659444825800000018c26946358144906a55a"
            )
        );
        assert_eq!(
            server.rx.unprotect_rtcp(&protected).unwrap().as_ref(),
            &rtcp[..]
        );
    }

    #[test]
    fn both_directions_derive_from_one_export_in_every_profile() {
        for profile in [
            SrtpProfile::AeadAes256Gcm,
            SrtpProfile::AeadAes128Gcm,
            SrtpProfile::Aes128CmHmacSha1_80,
        ] {
            let material: Vec<u8> = (0..profile.keying_material_len())
                .map(|i| i as u8)
                .collect();
            let mut server = SrtpSession::from_keying_material(profile, &material, false).unwrap();
            let mut client = SrtpSession::from_keying_material(profile, &material, true).unwrap();
            let packet = rtp_packet(7, b"frame");
            let protected = server.tx.protect_rtp(&packet).unwrap();
            assert_eq!(protected.len(), packet.len() + profile.rtp_tag_len());
            assert_eq!(
                client.rx.unprotect_rtp(&protected).unwrap().as_ref(),
                &packet[..]
            );
            assert!(
                client.rx.unprotect_rtp(&protected).is_err(),
                "a replay is refused"
            );
            let rtcp = vec![0x80, 200, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0];
            assert!(is_rtcp(&rtcp) && !is_rtcp(&packet));
            let protected = client.tx.protect_rtcp(&rtcp).unwrap();
            assert_eq!(
                server.rx.unprotect_rtcp(&protected).unwrap().as_ref(),
                &rtcp[..]
            );
            assert!(server.rx.unprotect_rtp(&packet).is_err());
        }
        assert!(
            SrtpSession::from_keying_material(SrtpProfile::AeadAes128Gcm, &[0u8; 10], true)
                .is_err()
        );
    }
}
