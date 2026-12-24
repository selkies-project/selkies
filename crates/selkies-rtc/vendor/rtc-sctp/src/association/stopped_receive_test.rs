use super::transmit_reset_test::{
    receive_reset_response, reconfig_results, reset_config, reset_requests,
};
use super::*;

fn data(
    tsn: u32,
    si: u16,
    ssn: u16,
    begin: bool,
    end: bool,
    payload: &'static [u8],
) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: si,
        stream_sequence_number: ssn,
        beginning_fragment: begin,
        ending_fragment: end,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(payload),
        ..Default::default()
    }
}

fn readable_ids(a: &mut Association) -> Vec<u16> {
    let mut ids = vec![];
    while let Some(event) = a.poll() {
        if let Event::Stream(StreamEvent::Readable { id }) = event {
            ids.push(id);
        }
    }
    ids
}

#[test]
fn test_stop_releases_unread_messages_and_their_window() -> Result<()> {
    for close in [false, true] {
        let mut a = timed_test_association();
        let now = Instant::now();
        a.open_stream(1, PayloadProtocolIdentifier::Binary)?;
        let first = a.peer_last_tsn.wrapping_add(1);
        let full = a.get_my_receiver_window_credit();
        a.handle_data(&data(first, 1, 0, true, true, b"complete"))?;
        a.handle_data(&data(
            first.wrapping_add(1),
            1,
            1,
            true,
            false,
            b"first fragment",
        ))?;
        assert!(a.get_my_receiver_window_credit() < full);
        if close {
            a.stream(1)?.close(now)?;
        } else {
            a.stream(1)?.stop(now)?;
        }
        assert_eq!(full, a.get_my_receiver_window_credit());
        assert!(matches!(
            a.stream(1)?.read_sctp(),
            Err(Error::ErrStreamClosed)
        ));
        readable_ids(&mut a);
        // The rest of the message is acknowledged but never delivered.
        a.handle_data(&data(
            first.wrapping_add(2),
            1,
            1,
            false,
            true,
            b"last fragment",
        ))?;
        assert_eq!(first.wrapping_add(2), a.peer_last_tsn);
        assert_eq!(full, a.get_my_receiver_window_credit());
        assert!(readable_ids(&mut a).is_empty());
    }
    Ok(())
}

#[test]
fn test_data_for_a_stopped_stream_is_acknowledged_without_readable_events() -> Result<()> {
    let mut a = timed_test_association();
    let now = Instant::now();
    a.open_stream(1, PayloadProtocolIdentifier::Binary)?;
    a.open_stream(2, PayloadProtocolIdentifier::Binary)?;
    a.stream(1)?.close(now)?;
    let first = a.peer_last_tsn.wrapping_add(1);
    let full = a.get_my_receiver_window_credit();
    a.handle_data(&data(first, 2, 0, true, true, b"open 0"))?;
    a.handle_data(&data(first.wrapping_add(1), 1, 0, true, true, b"closed 0"))?;
    // A gap: the closed stream's DATA is still tracked for the SACK.
    a.handle_data(&data(first.wrapping_add(4), 1, 2, true, true, b"closed 2"))?;
    assert_eq!(first.wrapping_add(1), a.peer_last_tsn);
    assert!(
        !a.payload_queue
            .get_gap_ack_blocks(a.peer_last_tsn)
            .is_empty()
    );
    a.handle_data(&data(first.wrapping_add(3), 1, 1, true, true, b"closed 1"))?;
    a.handle_data(&data(first.wrapping_add(2), 2, 1, true, true, b"open 1"))?;
    assert_eq!(first.wrapping_add(4), a.peer_last_tsn);
    assert!(
        a.payload_queue
            .get_gap_ack_blocks(a.peer_last_tsn)
            .is_empty()
    );
    assert_eq!(vec![2, 2], readable_ids(&mut a));
    for expected in [&b"open 0"[..], b"open 1"] {
        let message = a.stream(2)?.read_sctp()?.unwrap();
        let mut buf = vec![0; 64];
        let n = message.read(&mut buf)?;
        assert_eq!(expected, &buf[..n]);
    }
    assert!(a.stream(2)?.read_sctp()?.is_none());
    assert_eq!(full, a.get_my_receiver_window_credit());
    Ok(())
}

#[test]
fn test_peer_reset_completes_for_a_stopped_stream_with_unread_data() -> Result<()> {
    for close in [false, true] {
        let mut a = timed_test_association();
        let now = Instant::now();
        a.open_stream(1, PayloadProtocolIdentifier::Binary)?;
        let first = a.peer_last_tsn.wrapping_add(1);
        a.handle_data(&data(first, 1, 0, true, true, b"never read"))?;
        if close {
            a.stream(1)?.close(now)?;
        } else {
            a.stream(1)?.stop(now)?;
        }
        let ours = reset_requests(&a.gather_outbound(now).0).remove(0);
        receive_reset_response(&mut a, now, &ours, ReconfigResult::SuccessPerformed)?;
        while a.poll().is_some() {}
        let reciprocal = ParamOutgoingResetRequest {
            reconfig_request_sequence_number: a.expected_reset_sequence(),
            reconfig_response_sequence_number: ours.reconfig_request_sequence_number,
            sender_last_tsn: a.peer_last_tsn,
            stream_identifiers: vec![1],
        };
        // Unread data of a stopped stream cannot keep the reset In progress.
        let reply = a.handle_reconfig(now, &reset_config(&reciprocal))?;
        assert_eq!(
            vec![ReconfigResult::SuccessPerformed],
            reconfig_results(&reply)
        );
        assert!(!a.streams.contains_key(&1));
        assert!(matches!(
            a.poll(),
            Some(Event::AssociationLost {
                id: 1,
                reason: AssociationError::Reset
            })
        ));
        assert!(a.poll().is_none(), "the stream is retired once");
        // stop() already reset this direction.
        assert!(reset_requests(&a.gather_outbound(now).0).is_empty());
        // The peer may now use the SID again.
        a.handle_data(&data(
            first.wrapping_add(1),
            1,
            0,
            true,
            true,
            b"next channel",
        ))?;
        assert!(a.stream(1)?.read_sctp()?.is_some());
    }
    Ok(())
}

#[test]
fn test_a_stopped_stream_cannot_exhaust_the_receive_window() -> Result<()> {
    for data_before_stop in [true, false] {
        let mut a = timed_test_association();
        let now = Instant::now();
        a.max_receive_buffer_size = 10;
        a.open_stream(1, PayloadProtocolIdentifier::Binary)?;
        a.open_stream(2, PayloadProtocolIdentifier::Binary)?;
        let first = a.peer_last_tsn.wrapping_add(1);
        let fill = data(first, 1, 0, true, true, b"ten bytes!");
        if data_before_stop {
            a.handle_data(&fill)?;
            a.stream(1)?.stop(now)?;
        } else {
            a.stream(1)?.stop(now)?;
            a.handle_data(&fill)?;
        }
        // Another stream's fragmented message still fits once the stopped
        // stream holds nothing.
        a.handle_data(&data(first.wrapping_add(1), 2, 0, true, false, b"abcd"))?;
        a.handle_data(&data(first.wrapping_add(2), 2, 0, false, false, b"efgh"))?;
        a.handle_data(&data(first.wrapping_add(3), 2, 0, false, true, b"ijkl"))?;
        assert_eq!(first.wrapping_add(3), a.peer_last_tsn);
        let message = a.stream(2)?.read_sctp()?.unwrap();
        let mut buf = vec![0; 16];
        let n = message.read(&mut buf)?;
        assert_eq!(b"abcdefghijkl", &buf[..n]);
    }
    Ok(())
}

#[test]
fn test_deferred_reset_of_a_stopped_stream_completes_with_its_data() -> Result<()> {
    let mut a = timed_test_association();
    let now = Instant::now();
    a.open_stream(1, PayloadProtocolIdentifier::Binary)?;
    a.stream(1)?.stop(now)?;
    let ours = reset_requests(&a.gather_outbound(now).0).remove(0);
    receive_reset_response(&mut a, now, &ours, ReconfigResult::SuccessPerformed)?;
    let first = a.peer_last_tsn.wrapping_add(1);
    // E2: the peer's reset waits for two DATA, which arrive out of order.
    let reset = ParamOutgoingResetRequest {
        reconfig_request_sequence_number: a.expected_reset_sequence(),
        reconfig_response_sequence_number: ours.reconfig_request_sequence_number,
        sender_last_tsn: first.wrapping_add(1),
        stream_identifiers: vec![1],
    };
    let reply = a.handle_reconfig(now, &reset_config(&reset))?;
    assert_eq!(vec![ReconfigResult::InProgress], reconfig_results(&reply));
    let reply = a.handle_data(&data(first.wrapping_add(1), 1, 1, true, true, b"old 1"))?;
    assert!(reconfig_results(&reply).is_empty());
    let reply = a.handle_data(&data(first, 1, 0, true, true, b"old 0"))?;
    assert_eq!(
        vec![ReconfigResult::SuccessPerformed],
        reconfig_results(&reply)
    );
    assert!(!a.streams.contains_key(&1));
    a.handle_data(&data(first.wrapping_add(2), 1, 0, true, true, b"new 0"))?;
    let message = a.stream(1)?.read_sctp()?.unwrap();
    let mut buf = vec![0; 16];
    let n = message.read(&mut buf)?;
    assert_eq!(b"new 0", &buf[..n]);
    Ok(())
}

#[test]
fn test_closing_completes_a_peer_reset_waiting_for_unread_data() -> Result<()> {
    for close in [false, true] {
        let mut a = timed_test_association();
        let now = Instant::now();
        a.open_stream(1, PayloadProtocolIdentifier::Binary)?;
        let first = a.peer_last_tsn.wrapping_add(1);
        a.handle_data(&data(first, 1, 0, true, true, b"unread"))?;
        let reset = ParamOutgoingResetRequest {
            reconfig_request_sequence_number: a.expected_reset_sequence(),
            reconfig_response_sequence_number: a.my_next_rsn.wrapping_sub(1),
            sender_last_tsn: first,
            stream_identifiers: vec![1],
        };
        // The peer closes first: its reset waits for the unread message.
        let reply = a.handle_reconfig(now, &reset_config(&reset))?;
        assert_eq!(vec![ReconfigResult::InProgress], reconfig_results(&reply));
        while a.poll().is_some() {}
        if close {
            a.stream(1)?.close(now)?;
        } else {
            a.stream(1)?.stop(now)?;
        }
        assert!(!a.streams.contains_key(&1));
        assert!(matches!(
            a.poll(),
            Some(Event::AssociationLost {
                id: 1,
                reason: AssociationError::Reset
            })
        ));
        assert!(a.poll().is_none());
        let packets = a.gather_outbound(now).0;
        let parsed: Vec<Packet> = packets
            .iter()
            .map(|raw| Packet::unmarshal(raw).unwrap())
            .collect();
        assert_eq!(
            vec![ReconfigResult::SuccessPerformed],
            reconfig_results(&parsed)
        );
        // The local close resets this direction once.
        let requests = reset_requests(&packets);
        assert_eq!(1, requests.len());
        assert_eq!(vec![1], requests[0].stream_identifiers);
    }
    Ok(())
}
