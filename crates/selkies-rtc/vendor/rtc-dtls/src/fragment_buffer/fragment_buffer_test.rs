use super::*;

#[test]
fn test_fragment_buffer() -> Result<()> {
    let tests = vec![
        (
            "Single Fragment",
            vec![vec![
                0x16, 0xfe, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x03,
                0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xfe, 0xff, 0x00,
            ]],
            vec![vec![
                0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xfe, 0xff,
                0x00,
            ]],
            0,
        ),
        (
            "Single Fragment Epoch 3",
            vec![vec![
                0x16, 0xfe, 0xff, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x03,
                0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xfe, 0xff, 0x00,
            ]],
            vec![vec![
                0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xfe, 0xff,
                0x00,
            ]],
            3,
        ),
        (
            "Multiple Fragments",
            vec![
                vec![
                    0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x81,
                    0x0b, 0x00, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00,
                    0x01, 0x02, 0x03, 0x04,
                ],
                vec![
                    0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x81,
                    0x0b, 0x00, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x05, 0x05,
                    0x06, 0x07, 0x08, 0x09,
                ],
                vec![
                    0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x81,
                    0x0b, 0x00, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x0A, 0x00, 0x00, 0x05, 0x0A,
                    0x0B, 0x0C, 0x0D, 0x0E,
                ],
            ],
            vec![vec![
                0x0b, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x00, 0x01,
                0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
            ]],
            0,
        ),
        (
            "Multiple Unordered Fragments",
            vec![
                vec![
                    0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x81,
                    0x0b, 0x00, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00,
                    0x01, 0x02, 0x03, 0x04,
                ],
                vec![
                    0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x81,
                    0x0b, 0x00, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x0A, 0x00, 0x00, 0x05, 0x0A,
                    0x0B, 0x0C, 0x0D, 0x0E,
                ],
                vec![
                    0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x81,
                    0x0b, 0x00, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x05, 0x05,
                    0x06, 0x07, 0x08, 0x09,
                ],
            ],
            vec![vec![
                0x0b, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x00, 0x01,
                0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
            ]],
            0,
        ),
        (
            "Multiple Handshakes in Signle Fragment",
            vec![vec![
                0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
                0x30, /* record header */
                0x03, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0xfe, 0xff,
                0x01, 0x01, /*handshake msg 1*/
                0x03, 0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0xfe, 0xff,
                0x01, 0x01, /*handshake msg 2*/
                0x03, 0x00, 0x00, 0x04, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0xfe, 0xff,
                0x01, 0x01, /*handshake msg 3*/
            ]],
            vec![
                vec![
                    0x03, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0xfe,
                    0xff, 0x01, 0x01,
                ],
                vec![
                    0x03, 0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0xfe,
                    0xff, 0x01, 0x01,
                ],
                vec![
                    0x03, 0x00, 0x00, 0x04, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0xfe,
                    0xff, 0x01, 0x01,
                ],
            ],
            0,
        ),
        (
            "Zero length message",
            vec![vec![
                0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x0e,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]],
            vec![vec![
                0x0e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]],
            0,
        ),
    ];

    for (name, inputs, expects, expected_epoch) in tests {
        let mut fragment_buffer = FragmentBuffer::new();
        for frag in inputs {
            let status = fragment_buffer.push(&frag)?;
            assert!(
                status,
                "fragment_buffer didn't accept fragments for '{name}'"
            );
        }

        for expected in expects {
            let (out, epoch) = fragment_buffer.pop()?;
            assert_eq!(
                out, expected,
                "fragment_buffer '{name}' push/pop: got {out:?}, want {expected:?}"
            );

            assert_eq!(
                epoch, expected_epoch,
                "fragment_buffer returned wrong epoch: got {epoch}, want {expected_epoch}"
            );
        }

        let result = fragment_buffer.pop();
        assert!(
            result.is_err(),
            "fragment_buffer popped single buffer multiple times for '{name}'"
        );
    }

    Ok(())
}

/// One fragment: `(message_sequence, length, offset, data)`.
type TestFragment<'a> = (u16, usize, usize, &'a [u8]);

/// A handshake record carrying `fragments` of Certificate messages.
fn record_at_epoch(epoch: u16, fragments: &[TestFragment<'_>]) -> Vec<u8> {
    let mut body = vec![];
    for (message_sequence, length, offset, data) in fragments {
        HandshakeHeader {
            handshake_type: HandshakeType::Certificate,
            length: *length as u32,
            message_sequence: *message_sequence,
            fragment_offset: *offset as u32,
            fragment_length: data.len() as u32,
        }
        .marshal(&mut body)
        .unwrap();
        body.extend_from_slice(data);
    }
    let mut record = vec![];
    RecordLayerHeader {
        content_type: ContentType::Handshake,
        protocol_version: PROTOCOL_VERSION1_2,
        epoch,
        sequence_number: 0,
        content_len: body.len() as u16,
    }
    .marshal(&mut record)
    .unwrap();
    record.extend_from_slice(&body);
    record
}

fn record(fragments: &[TestFragment<'_>]) -> Vec<u8> {
    record_at_epoch(0, fragments)
}

/// The accounted size always matches what is held.
fn assert_size(f: &FragmentBuffer) {
    let held: usize = f.cache.values().map(FragmentedMessage::size).sum();
    assert_eq!(f.size, held);
}

#[test]
fn test_fragment_buffer_overflow() -> Result<()> {
    let mut f = FragmentBuffer::new();
    let data = vec![0; 60_000];
    let mut result = Ok(true);
    for sequence in 0..MAX_HANDSHAKE_MESSAGES {
        for offset in [0, 60_000] {
            result = result.and(f.push(&record(&[(sequence, 125_000, offset, &data)])));
        }
    }
    assert!(matches!(
        result,
        Err(Error::ErrFragmentBufferOverflow { .. })
    ));
    assert!(f.size < FRAGMENT_BUFFER_MAX_SIZE);
    assert_size(&f);

    // A full buffer must not affect records that aren't buffered.
    let mut application_data = record(&[(0, 1, 0, &[0])]);
    application_data[0] = 0x17;
    assert!(!f.push(&application_data)?);
    Ok(())
}

/// Reassembly used to recurse once per fragment, so enough of them overflowed the stack.
#[test]
fn test_fragment_buffer_caps_fragments_per_message() -> Result<()> {
    const LENGTH: usize = 100_000;
    let mut f = FragmentBuffer::new();
    for offset in 0..LENGTH {
        assert!(f.push(&record(&[(0, LENGTH, offset, &[0xaa])]))?);
        assert!(f.pop().is_err());
    }
    assert_eq!(f.cache[&0].fragments.len(), MAX_FRAGMENTS_PER_MESSAGE);
    assert_size(&f);

    // The junk doesn't keep the message out: larger fragments replace what they cover.
    let body = vec![0xbb; LENGTH];
    for (i, data) in body.chunks(1200).enumerate() {
        f.push(&record(&[(0, LENGTH, i * 1200, data)]))?;
    }
    let (message, _) = f.pop()?;
    assert_eq!(message[HANDSHAKE_HEADER_LENGTH..], body);
    assert_eq!(f.size, 0);
    Ok(())
}

#[test]
fn test_fragment_buffer_reassembles_at_the_fragment_cap() -> Result<()> {
    let body: Vec<u8> = (0..MAX_FRAGMENTS_PER_MESSAGE).map(|i| i as u8).collect();
    let mut f = FragmentBuffer::new();
    for offset in (0..body.len()).rev() {
        assert!(f.pop().is_err());
        let fragment = record(&[(0, body.len(), offset, &body[offset..offset + 1])]);
        // Duplicates don't count towards the cap.
        f.push(&fragment)?;
        f.push(&fragment)?;
    }
    assert_eq!(f.pop()?.0[HANDSHAKE_HEADER_LENGTH..], body);
    Ok(())
}

/// Junk under sequence numbers no handshake reaches is not held, and can't displace the messages
/// that are due.
#[test]
fn test_fragment_buffer_bounds_message_sequences() -> Result<()> {
    let mut f = FragmentBuffer::new();
    for sequence in (0..=u16::MAX).rev() {
        assert!(f.push(&record(&[(sequence, 2, 0, &[1])]))?);
    }
    assert_eq!(f.cache.len(), MAX_HANDSHAKE_MESSAGES as usize);

    for sequence in 0..MAX_HANDSHAKE_MESSAGES {
        f.push(&record(&[(sequence, 2, 1, &[2])]))?;
        assert_eq!(f.pop()?.0[HANDSHAKE_HEADER_LENGTH..], [1, 2]);
    }
    assert!(f.pop().is_err());

    // Nothing is due any more, and the sequence number must not run on and overflow.
    for sequence in 0..=u16::MAX {
        assert!(f.push(&record(&[(sequence, 1, 0, &[1])]))?);
        assert!(f.pop().is_err());
    }
    assert!(f.cache.is_empty());
    assert_eq!(f.size, 0);
    Ok(())
}

/// A retransmission of a message that was already popped used to be held forever.
#[test]
fn test_fragment_buffer_drops_stale_messages() -> Result<()> {
    let mut f = FragmentBuffer::new();
    let first = record(&[(0, 1, 0, &[1])]);
    f.push(&first)?;
    f.pop()?;
    assert!(f.push(&first)?, "still reported as a handshake record");
    assert!(f.cache.is_empty());
    Ok(())
}

/// Fragments may overlap when a peer retransmits with another MTU [RFC6347 Section-4.2.3].
#[test]
fn test_fragment_buffer_overlapping_fragments() -> Result<()> {
    let body = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
    let cases: &[&[(usize, usize)]] = &[
        &[(0, 5), (3, 8), (6, 10)],
        &[(6, 10), (3, 8), (0, 5)],
        &[(0, 5), (1, 3), (6, 10), (7, 8), (4, 7)],
        &[(0, 5), (0, 3), (3, 6), (6, 9), (9, 10)],
        &[(2, 4), (4, 6), (1, 9), (0, 2), (8, 10)],
        &[(0, 2), (2, 4), (8, 10), (0, 10)],
    ];
    for ranges in cases {
        let mut f = FragmentBuffer::new();
        for (i, (start, end)) in ranges.iter().enumerate() {
            assert!(f.pop().is_err(), "{ranges:?} complete before {i}");
            f.push(&record(&[(0, body.len(), *start, &body[*start..*end])]))?;
            assert_size(&f);
        }
        assert_eq!(f.pop()?.0[HANDSHAKE_HEADER_LENGTH..], body, "{ranges:?}");
    }
    Ok(())
}

/// A fragment ends after its own fragment_length, not after the length of its message.
#[test]
fn test_fragment_buffer_several_fragments_in_one_record() -> Result<()> {
    let mut f = FragmentBuffer::new();
    f.push(&record(&[
        (0, 4, 0, &[1, 2]),
        (0, 4, 2, &[3, 4]),
        (1, 1, 0, &[5]),
    ]))?;
    assert_eq!(f.pop()?.0[HANDSHAKE_HEADER_LENGTH..], [1, 2, 3, 4]);
    assert_eq!(f.pop()?.0[HANDSHAKE_HEADER_LENGTH..], [5]);
    Ok(())
}

#[test]
fn test_fragment_buffer_rejects_malformed_fragments() {
    let mut past_the_record = record(&[(1, 4, 0, &[1, 2, 3, 4])]);
    past_the_record.pop();
    let mut trailing_byte = record(&[(1, 4, 0, &[1, 2, 3, 4])]);
    trailing_byte.push(0);
    for (name, malformed) in [
        ("past the record", past_the_record),
        ("trailing byte", trailing_byte),
        (
            "past the message",
            record(&[(0, 1, 0, &[1]), (1, 2, 1, &[1, 2])]),
        ),
        (
            "too long a message",
            record(&[
                (0, 1, 0, &[1]),
                (1, MAX_HANDSHAKE_MESSAGE_LENGTH + 1, 0, &[1]),
            ]),
        ),
    ] {
        let mut f = FragmentBuffer::new();
        assert!(f.push(&malformed).is_err(), "{name}");
        assert!(f.cache.is_empty(), "{name}: partly buffered");
    }
}

#[test]
fn test_fragment_buffer_ignores_inconsistent_fragments() -> Result<()> {
    let mut f = FragmentBuffer::new();
    f.push(&record_at_epoch(1, &[(0, 2, 0, &[1])]))?;

    let mut other_type = record_at_epoch(1, &[(0, 2, 1, &[9])]);
    other_type[RECORD_LAYER_HEADER_SIZE] = HandshakeType::Finished as u8;
    for inconsistent in [
        other_type,
        record_at_epoch(1, &[(0, 3, 1, &[9, 9])]),
        record_at_epoch(0, &[(0, 2, 1, &[9])]),
        record_at_epoch(1, &[(0, 2, 1, &[])]),
    ] {
        assert!(f.push(&inconsistent)?);
        assert!(f.pop().is_err());
    }

    f.push(&record_at_epoch(1, &[(0, 2, 1, &[2])]))?;
    let (message, epoch) = f.pop()?;
    assert_eq!(message[HANDSHAKE_HEADER_LENGTH..], [1, 2]);
    assert_eq!(epoch, 1);
    Ok(())
}

/// A zero length fragment of a message that isn't empty carries nothing. It must neither complete
/// the message, nor send reassembly into a loop.
#[test]
fn test_fragment_buffer_ignores_zero_length_fragments() -> Result<()> {
    let mut f = FragmentBuffer::new();
    f.push(&record(&[(0, 1, 0, &[]), (0, 1, 1, &[])]))?;
    assert!(f.cache.is_empty());
    assert!(f.pop().is_err());
    f.push(&record(&[(0, 1, 0, &[7])]))?;
    assert_eq!(f.pop()?.0[HANDSHAKE_HEADER_LENGTH..], [7]);
    Ok(())
}
