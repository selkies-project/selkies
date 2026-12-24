//! How a DTLS server takes the client's second flight: its certificate flight is verified once per
//! handshake, however many datagrams arrive before the client's Finished, and the Finished is
//! checked against the handshake.

use crypto::default_provider;
use rtc_dtls::{
    cipher_suite::CipherSuiteId,
    config::{ClientAuthType, ConfigBuilder, ExtendedMasterSecretType},
    crypto::Certificate,
    endpoint::{Endpoint, EndpointEvent},
};
use shared::TransportProtocol;
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const RECORD_HEADER: usize = 13;

/// The DTLS records of a datagram.
fn records(datagram: &[u8]) -> Vec<Vec<u8>> {
    let mut records = vec![];
    let mut rest = datagram;
    while rest.len() >= RECORD_HEADER {
        let length = usize::from(u16::from_be_bytes([rest[11], rest[12]]));
        let end = (RECORD_HEADER + length).min(rest.len());
        records.push(rest[..end].to_vec());
        rest = &rest[end..];
    }
    records
}

fn epoch(record: &[u8]) -> u16 {
    u16::from_be_bytes([record[3], record[4]])
}

/// `record` with a record sequence number of its own, as a sender may give a repeat.
fn renumbered(record: &[u8], sequence: u64) -> Vec<u8> {
    let mut record = record.to_vec();
    record[5..11].copy_from_slice(&sequence.to_be_bytes()[2..]);
    record
}

/// RFC 5246 section 7.4.8: one CertificateVerify proves the client holds its key. A client that
/// held back its Finished made the server verify it again, and call `verify_peer_certificate`
/// again, for every datagram it sent.
#[test]
fn client_certificate_flight_is_verified_once() -> TestResult {
    const REPEATS: u64 = 100;

    let provider = default_provider()?;
    let certificate =
        Certificate::generate_self_signed(vec!["localhost".into()], provider.crypto())?;
    let verified = Arc::new(AtomicUsize::new(0));
    let counter = verified.clone();
    let configuration = ConfigBuilder::default()
        .with_crypto_provider(provider)
        .with_certificates(vec![certificate])
        .with_insecure_skip_verify(true)
        .with_client_auth(ClientAuthType::RequireAnyClientCert);
    let server_configuration = configuration
        .clone()
        .with_verify_peer_certificate(Some(Arc::new(move |_, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })));
    let client_addr: SocketAddr = "127.0.0.1:44011".parse()?;
    let server_addr: SocketAddr = "127.0.0.1:44012".parse()?;
    let mut client = Endpoint::new(client_addr, TransportProtocol::UDP, None);
    let mut server = Endpoint::new(
        server_addr,
        TransportProtocol::UDP,
        Some(Arc::new(server_configuration.build(false, None)?)),
    );
    let now = Instant::now();
    client.connect(
        now,
        server_addr,
        Arc::new(configuration.build(true, None)?),
        None,
    )?;

    let mut completed = false;
    let mut held = vec![];
    for _ in 0..8 {
        let mut client_records = vec![];
        while let Some(packet) = client.poll_transmit() {
            client_records.extend(records(&packet.message));
        }
        let flight5 = client_records.iter().any(|record| epoch(record) == 1);
        for record in client_records {
            if flight5 && epoch(&record) == 1 {
                held.push(record);
                continue;
            }
            server.read(now, client_addr, None, record.as_slice().into())?;
            if flight5 {
                held.push(record);
            }
        }
        if flight5 {
            break;
        }
        while let Some(packet) = server.poll_transmit() {
            client.read(now, server_addr, None, packet.message)?;
        }
    }
    assert_eq!(
        1,
        verified.load(Ordering::SeqCst),
        "the client flight was verified"
    );

    // The client's flight again and again, with fresh record sequence numbers, and no Finished.
    let epoch0: Vec<Vec<u8>> = held.iter().filter(|r| epoch(r) == 0).cloned().collect();
    assert!(!epoch0.is_empty());
    let mut sequence = 1_000;
    for _ in 0..REPEATS {
        for record in &epoch0 {
            sequence += 1;
            let _ = server.read(
                now,
                client_addr,
                None,
                renumbered(record, sequence).as_slice().into(),
            );
        }
        while server.poll_transmit().is_some() {}
    }
    assert_eq!(
        1,
        verified.load(Ordering::SeqCst),
        "verified once, not for every datagram"
    );

    // And the handshake still completes.
    for record in held.iter().filter(|r| epoch(r) == 1) {
        completed |= server
            .read(now, client_addr, None, record.as_slice().into())?
            .iter()
            .any(|event| matches!(event, EndpointEvent::HandshakeComplete));
    }
    assert!(completed, "the server completes the handshake");
    assert_eq!(1, verified.load(Ordering::SeqCst));
    Ok(())
}

const HANDSHAKE: u8 = 22;
const CLIENT_HELLO: u8 = 1;
const HANDSHAKE_HEADER: usize = 12;

/// Swaps the first two cipher suites a ClientHello record offers, if `record` is one. No signature
/// covers them, and the server accepts only one of them, so the handshake goes on with the same
/// keys while the server's transcript no longer matches the client's.
fn tamper_client_hello(record: &mut [u8]) -> bool {
    let body = RECORD_HEADER + HANDSHAKE_HEADER;
    if record[0] != HANDSHAKE || epoch(record) != 0 || record[RECORD_HEADER] != CLIENT_HELLO {
        return false;
    }
    let session_id = body + 2 + 32;
    let cookie = session_id + 1 + usize::from(record[session_id]);
    let suites = cookie + 1 + usize::from(record[cookie]);
    let length = usize::from(u16::from_be_bytes([record[suites], record[suites + 1]]));
    let first = suites + 2;
    assert!(length >= 4);
    let (a, b) = record[first..first + 4].split_at_mut(2);
    a.swap_with_slice(b);
    true
}

/// RFC 5246 section 7.4.9: the recipient of a Finished MUST verify its contents. The server never
/// did, so a handshake message changed on its way to it went unnoticed by the server.
#[test]
fn client_finished_is_verified() -> TestResult {
    let provider = default_provider()?;
    let certificate =
        Certificate::generate_self_signed(vec!["localhost".into()], provider.crypto())?;
    // Without the extended master secret the keys do not cover the transcript, so only the
    // Finished can tell that it differs.
    let configuration = ConfigBuilder::default()
        .with_crypto_provider(provider)
        .with_certificates(vec![certificate])
        .with_insecure_skip_verify(true)
        .with_extended_master_secret(ExtendedMasterSecretType::Disable);
    let client_configuration = configuration.clone().with_cipher_suites(vec![
        CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256,
        CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Ccm,
    ]);
    let server_configuration = configuration
        .with_cipher_suites(vec![CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256]);
    let client_addr: SocketAddr = "127.0.0.1:44021".parse()?;
    let server_addr: SocketAddr = "127.0.0.1:44022".parse()?;
    let mut client = Endpoint::new(client_addr, TransportProtocol::UDP, None);
    let mut server = Endpoint::new(
        server_addr,
        TransportProtocol::UDP,
        Some(Arc::new(server_configuration.build(false, None)?)),
    );
    let now = Instant::now();
    client.connect(
        now,
        server_addr,
        Arc::new(client_configuration.build(true, None)?),
        None,
    )?;

    let mut tampered = false;
    let mut server_completed = false;
    let mut server_failed = false;
    for _ in 0..8 {
        while let Some(packet) = client.poll_transmit() {
            let mut datagram = vec![];
            for mut record in records(&packet.message) {
                tampered |= tamper_client_hello(&mut record);
                datagram.extend_from_slice(&record);
            }
            match server.read(now, client_addr, None, datagram.as_slice().into()) {
                Ok(events) => {
                    server_completed |= events
                        .iter()
                        .any(|event| matches!(event, EndpointEvent::HandshakeComplete));
                }
                Err(_) => server_failed = true,
            }
        }
        while let Some(packet) = server.poll_transmit() {
            let _ = client.read(now, server_addr, None, packet.message);
        }
    }
    assert!(tampered, "the ClientHello was changed");
    assert!(
        !server_completed,
        "the server must not complete a handshake whose Finished does not match"
    );
    assert!(server_failed, "the server fails the handshake");
    Ok(())
}
