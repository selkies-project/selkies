//! An INIT in COOKIE-ECHOED, and DATA before it (RFC 9260 sections 5.2.1 and 5.2.4).

use super::*;

fn data(tsn: u32, ssn: u16) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: 1,
        stream_sequence_number: ssn,
        beginning_fragment: true,
        ending_fragment: true,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(b"x"),
        ..Default::default()
    }
}

fn packet(chunks: Vec<Box<dyn Chunk>>) -> Packet {
    Packet {
        common_header: CommonHeader {
            verification_tag: 0,
            source_port: 5000,
            destination_port: 5000,
        },
        chunks,
    }
}

fn init(tag: u32, initial_tsn: u32) -> ChunkInit {
    ChunkInit {
        initiate_tag: tag,
        initial_tsn,
        num_outbound_streams: 1024,
        num_inbound_streams: 1024,
        advertised_receiver_window_credit: 65536,
        ..Default::default()
    }
}

/// An endpoint waiting for its COOKIE ACK, with DATA from the peer queued above a gap.
fn cookie_echoed() -> Association {
    let mut a = timed_test_association();
    a.set_state(AssociationState::CookieEchoed);
    a.peer_verification_tag = 0x1111;
    a.peer_last_tsn = 1_000_000;
    for i in 2..=101u32 {
        a.handle_data(&data(1_000_000 + i, (i - 2) as u16)).unwrap();
        while let Ok(Some(_)) = a.stream(1).unwrap().read_sctp() {}
    }
    a
}

/// RFC 9260 section 5.2.1: an INIT in COOKIE-ECHOED is answered with the original parameters,
/// and changes nothing. An INIT naming a TSN far behind used to strand what DATA had queued.
#[test]
fn an_init_in_cookie_echoed_changes_nothing() {
    for tag in [0x1111, 0x2222] {
        let mut a = cookie_echoed();
        let before = (
            a.peer_last_tsn,
            a.payload_queue.len(),
            a.peer_verification_tag,
        );
        let reply = a
            .handle_init(&packet(vec![]), &init(tag, 1_000_000 - (1 << 17)))
            .unwrap();
        assert_eq!(
            before,
            (
                a.peer_last_tsn,
                a.payload_queue.len(),
                a.peer_verification_tag
            ),
            "tag {tag:#x}"
        );
        assert_eq!(AssociationState::CookieEchoed, a.state());
        let init_ack = reply[0].chunks[0]
            .as_any()
            .downcast_ref::<ChunkInit>()
            .expect("INIT ACK");
        assert!(init_ack.is_ack);
        assert_eq!(a.my_verification_tag, init_ack.initiate_tag);
    }
}

/// RFC 9260 section 5.2.4: the INIT's parameters are taken when its COOKIE ECHO returns the
/// cookie, and nothing received under the old initial TSN stays.
#[test]
fn a_new_peer_completes_with_its_cookie_echo() {
    let mut a = cookie_echoed();
    a.handle_init(&packet(vec![]), &init(0x2222, 5_000))
        .unwrap();
    let cookie = a.my_cookie.clone().unwrap().cookie;
    a.handle_cookie_echo(&ChunkCookieEcho { cookie }).unwrap();
    assert_eq!(AssociationState::Established, a.state());
    assert_eq!(0x2222, a.peer_verification_tag);
    assert_eq!(4_999, a.peer_last_tsn);
    assert_eq!(0, a.payload_queue.len());
}

/// Before COOKIE-ECHOED the peer's initial TSN is not known, so DATA is not taken.
#[test]
fn data_before_cookie_echoed_is_not_taken() {
    for state in [AssociationState::Closed, AssociationState::CookieWait] {
        let mut a = timed_test_association();
        a.set_state(state);
        let p = packet(vec![Box::new(data(a.peer_last_tsn.wrapping_add(1), 0))]);
        a.handle_chunk(&p, &p.chunks[0], Instant::now()).unwrap();
        assert_eq!(0, a.payload_queue.len(), "{state}");
        assert!(a.streams.is_empty(), "{state}");
    }
}
