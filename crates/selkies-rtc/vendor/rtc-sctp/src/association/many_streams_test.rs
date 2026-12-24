//! With many streams open, a DATA or FORWARD TSN chunk must not visit them all.

use super::*;

fn chunk(
    tsn: u32,
    stream: StreamId,
    unordered: bool,
    beginning: bool,
    ending: bool,
) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier: stream,
        unordered,
        beginning_fragment: beginning,
        ending_fragment: ending,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(b"x"),
        ..Default::default()
    }
}

fn charge_sum(a: &Association) -> usize {
    a.streams
        .values()
        .map(|s| s.get_num_bytes_in_reassembly_queue())
        .sum()
}

/// The receive window is what all reassembly queues hold, kept as they change rather than added
/// up for each DATA chunk; and a FORWARD TSN visits only the streams that hold unordered
/// fragments, which it must still release.
#[test]
fn many_streams_are_not_visited_per_chunk() -> Result<()> {
    let now = Instant::now();
    let mut a = timed_test_association();
    a.use_forward_tsn = true;
    let full = a.get_my_receiver_window_credit();
    let mut tsn = a.peer_last_tsn;
    for stream in 0..1000 {
        tsn = tsn.wrapping_add(1);
        a.handle_data(&chunk(tsn, stream, false, true, true))?;
    }
    assert_eq!(charge_sum(&a), a.reassembly_charge);
    assert!(a.get_my_receiver_window_credit() < full);
    for stream in 0..1000 {
        assert!(a.stream(stream)?.read_sctp()?.is_some());
    }
    assert_eq!(0, a.reassembly_charge);
    assert!(a.unordered_fragment_streams.is_empty());

    // Unordered fragments on two streams, never completed.
    for stream in [7, 9] {
        tsn = tsn.wrapping_add(1);
        a.handle_data(&chunk(tsn, stream, true, true, false))?;
    }
    assert_eq!(2, a.unordered_fragment_streams.len());
    assert_eq!(charge_sum(&a), a.reassembly_charge);
    assert!(a.get_my_receiver_window_credit() < full);

    a.handle_forward_tsn(&ChunkForwardTsn {
        new_cumulative_tsn: tsn.wrapping_add(1),
        streams: vec![],
    })?;
    assert_eq!(
        full,
        a.get_my_receiver_window_credit(),
        "fragments released"
    );
    assert!(a.unordered_fragment_streams.is_empty());

    // What a stopped or reset stream held is no longer counted.
    for stream in [3, 4] {
        tsn = tsn.wrapping_add(2);
        a.handle_data(&ChunkPayloadData {
            stream_sequence_number: 1,
            ..chunk(tsn, stream, false, true, true)
        })?;
    }
    assert!(a.reassembly_charge > 0);
    a.stream(3)?.stop(now)?;
    assert_eq!(charge_sum(&a), a.reassembly_charge);
    a.unregister_stream(4, AssociationError::Reset);
    assert_eq!(charge_sum(&a), a.reassembly_charge);
    assert_eq!(0, a.reassembly_charge);
    Ok(())
}
