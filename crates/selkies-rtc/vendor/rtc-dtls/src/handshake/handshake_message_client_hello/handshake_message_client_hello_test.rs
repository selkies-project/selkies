use super::*;
use crate::curve::named_curve::*;
use crate::extension::extension_supported_elliptic_curves::*;

use std::io::{BufReader, BufWriter};
use std::time::{Duration, SystemTime};

#[test]
fn test_handshake_message_client_hello() -> Result<()> {
    let raw_client_hello = vec![
        0xfe, 0xfd, 0xb6, 0x2f, 0xce, 0x5c, 0x42, 0x54, 0xff, 0x86, 0xe1, 0x24, 0x41, 0x91, 0x42,
        0x62, 0x15, 0xad, 0x16, 0xc9, 0x15, 0x8d, 0x95, 0x71, 0x8a, 0xbb, 0x22, 0xd7, 0x47, 0xec,
        0xd8, 0x3d, 0xdc, 0x4b, 0x00, 0x14, 0xe6, 0x14, 0x3a, 0x1b, 0x04, 0xea, 0x9e, 0x7a, 0x14,
        0xd6, 0x6c, 0x57, 0xd0, 0x0e, 0x32, 0x85, 0x76, 0x18, 0xde, 0xd8, 0x00, 0x04, 0xc0, 0x2b,
        0xc0, 0x0a, 0x01, 0x00, 0x00, 0x08, 0x00, 0x0a, 0x00, 0x04, 0x00, 0x02, 0x00, 0x1d,
    ];

    let gmt_unix_time = if let Some(unix_time) =
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(3056586332u64, 0))
    {
        unix_time
    } else {
        SystemTime::UNIX_EPOCH
    };
    let parsed_client_hello = HandshakeMessageClientHello {
        version: ProtocolVersion {
            major: 0xFE,
            minor: 0xFD,
        },
        random: HandshakeRandom {
            gmt_unix_time,
            random_bytes: [
                0x42, 0x54, 0xff, 0x86, 0xe1, 0x24, 0x41, 0x91, 0x42, 0x62, 0x15, 0xad, 0x16, 0xc9,
                0x15, 0x8d, 0x95, 0x71, 0x8a, 0xbb, 0x22, 0xd7, 0x47, 0xec, 0xd8, 0x3d, 0xdc, 0x4b,
            ],
        },
        cookie: vec![
            0xe6, 0x14, 0x3a, 0x1b, 0x04, 0xea, 0x9e, 0x7a, 0x14, 0xd6, 0x6c, 0x57, 0xd0, 0x0e,
            0x32, 0x85, 0x76, 0x18, 0xde, 0xd8,
        ],
        cipher_suites: vec![
            CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256,
            CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_256_Cbc_Sha,
            //Box::<CipherSuiteTLSEcdheEcdsaWithAes128GcmSha256>::default(),
            //Box::<CipherSuiteTLSEcdheEcdsaWithAes256CbcSha>::default(),
        ],
        compression_methods: CompressionMethods {
            ids: vec![CompressionMethodId::Null],
        },
        extensions: vec![Extension::SupportedEllipticCurves(
            ExtensionSupportedEllipticCurves {
                elliptic_curves: vec![NamedCurve::X25519],
            },
        )],
    };

    let mut reader = BufReader::new(raw_client_hello.as_slice());
    let c = HandshakeMessageClientHello::unmarshal(&mut reader)?;
    assert_eq!(
        c, parsed_client_hello,
        "handshakeMessageClientHello unmarshal: got {c:?}, want {parsed_client_hello:?}"
    );

    let mut raw = vec![];
    {
        let mut writer = BufWriter::<&mut Vec<u8>>::new(raw.as_mut());
        c.marshal(&mut writer)?;
    }
    assert_eq!(
        raw, raw_client_hello,
        "handshakeMessageClientHello marshal: got {raw:?}, want {raw_client_hello:?}"
    );

    Ok(())
}

/// A ClientHello with these encoded parts after the version and the random value.
fn client_hello(session_id: &[u8], cipher_suites: &[u8], rest: &[u8]) -> Vec<u8> {
    let mut raw = vec![0xfe, 0xfd];
    raw.extend_from_slice(&[0x11; 32]);
    raw.push(session_id.len() as u8);
    raw.extend_from_slice(session_id);
    raw.push(0); // no cookie
    raw.extend_from_slice(&(cipher_suites.len() as u16).to_be_bytes());
    raw.extend_from_slice(cipher_suites);
    raw.extend_from_slice(&[1, 0]); // null compression
    raw.extend_from_slice(rest);
    raw
}

const SUPPORTED_GROUPS_X25519: [u8; 10] = [0, 8, 0, 10, 0, 4, 0, 2, 0, 0x1d];

#[test]
fn session_id_is_skipped() -> Result<()> {
    for session_id in [&[][..], &[0xc0; 1], &[0xc0; 32]] {
        let raw = client_hello(session_id, &[0xc0, 0x2b], &SUPPORTED_GROUPS_X25519);
        let hello = HandshakeMessageClientHello::unmarshal(&mut raw.as_slice())?;
        assert!(hello.cookie.is_empty());
        assert_eq!(
            hello.cipher_suites,
            [CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256]
        );
        assert_eq!(hello.extensions.len(), 1);
    }

    let raw = client_hello(&[0xc0; 33], &[0xc0, 0x2b], &SUPPORTED_GROUPS_X25519);
    assert!(HandshakeMessageClientHello::unmarshal(&mut raw.as_slice()).is_err());
    Ok(())
}
