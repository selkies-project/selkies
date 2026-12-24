use super::*;

fn data(
    tsn: u32,
    ssn: u16,
    unordered: bool,
    begin: bool,
    end: bool,
    payload: &'static [u8],
) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: 1,
        stream_sequence_number: ssn,
        unordered,
        beginning_fragment: begin,
        ending_fragment: end,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(payload),
        ..Default::default()
    }
}

fn read(a: &mut Association) -> Result<Option<Vec<u8>>> {
    let Some(message) = a.stream(1)?.read_sctp()? else {
        return Ok(None);
    };
    let mut buf = vec![0; 64];
    let n = message.read(&mut buf)?;
    buf.truncate(n);
    Ok(Some(buf))
}

// The order of DATA is chosen by the peer per message. How this side sends
// on the stream must not decide which abandoned DATA is skipped.

#[test]
fn test_forward_tsn_skips_ordered_messages_whatever_this_side_sends() -> Result<()> {
    for local_unordered in [false, true] {
        let mut a = timed_test_association();
        a.open_stream(1, PayloadProtocolIdentifier::Binary)?
            .set_reliability_params(local_unordered, ReliabilityType::Reliable, 0)?;
        let first = a.peer_last_tsn.wrapping_add(1);
        // SSN 0 was abandoned by the peer; SSN 1 waits behind it.
        a.handle_data(&data(
            first.wrapping_add(1),
            1,
            false,
            true,
            true,
            b"second",
        ))?;
        assert_eq!(None, read(&mut a)?, "local_unordered={local_unordered}");
        a.handle_forward_tsn(&ChunkForwardTsn {
            new_cumulative_tsn: first,
            streams: vec![ChunkForwardTsnStream {
                identifier: 1,
                sequence: 0,
            }],
        })?;
        assert_eq!(
            Some(b"second".to_vec()),
            read(&mut a)?,
            "local_unordered={local_unordered}"
        );
    }
    Ok(())
}

#[test]
fn test_forward_tsn_drops_unordered_fragments_whatever_this_side_sends() -> Result<()> {
    for local_unordered in [false, true] {
        let mut a = timed_test_association();
        a.open_stream(1, PayloadProtocolIdentifier::Binary)?
            .set_reliability_params(local_unordered, ReliabilityType::Reliable, 0)?;
        let first = a.peer_last_tsn.wrapping_add(1);
        let full = a.get_my_receiver_window_credit();
        // The first fragment of an unordered message was abandoned.
        a.handle_data(&data(
            first.wrapping_add(1),
            0,
            true,
            false,
            true,
            b"orphaned tail",
        ))?;
        assert!(a.get_my_receiver_window_credit() < full);
        a.handle_forward_tsn(&ChunkForwardTsn {
            new_cumulative_tsn: first.wrapping_add(1),
            streams: vec![],
        })?;
        assert_eq!(
            full,
            a.get_my_receiver_window_credit(),
            "local_unordered={local_unordered}"
        );
        a.handle_data(&data(first.wrapping_add(2), 0, true, true, true, b"next"))?;
        assert_eq!(Some(b"next".to_vec()), read(&mut a)?);
        assert_eq!(None, read(&mut a)?);
    }
    Ok(())
}
