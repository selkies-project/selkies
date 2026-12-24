//! What a peer can make an association hold with RE-CONFIG requests (RFC 6525 section 5.2.2).

use super::transmit_reset_test::{reconfig_results, reset_config};
use super::*;
use crate::association::reset::{MAX_WAITING_RESET_STREAMS, MAX_WAITING_RESETS};

fn request(a: &Association, sequence: u32, sender_last_tsn: u32, streams: u16) -> ChunkReconfig {
    reset_config(&ParamOutgoingResetRequest {
        reconfig_request_sequence_number: sequence,
        reconfig_response_sequence_number: a.my_next_rsn.wrapping_sub(1),
        sender_last_tsn,
        stream_identifiers: (0..streams).collect(),
    })
}

/// Requests waiting for a TSN that never comes were all kept, and all evaluated again for every
/// DATA chunk. Only so many are taken; one more is neither taken nor answered, so the sender
/// retransmits it, and it is taken once the waiting ones are done.
#[test]
fn waiting_reset_requests_are_bounded() -> Result<()> {
    let now = Instant::now();
    let mut a = timed_test_association();
    a.use_forward_tsn = true;
    let first = a.expected_reset_sequence();
    let last_tsn = a.peer_last_tsn.wrapping_add(1000);
    for k in 0..MAX_WAITING_RESETS as u32 {
        let reply = a.handle_reconfig(now, &request(&a, first + k, last_tsn, 4))?;
        assert_eq!(vec![ReconfigResult::InProgress], reconfig_results(&reply));
    }
    let over = first + MAX_WAITING_RESETS as u32;
    let reply = a.handle_reconfig(now, &request(&a, over, last_tsn, 4))?;
    assert!(reconfig_results(&reply).is_empty(), "not answered");
    assert_eq!(MAX_WAITING_RESETS, a.reconfig_requests.len());
    assert_eq!(over, a.expected_reset_sequence(), "not taken");

    // A FORWARD TSN that reaches their Sender's Last Assigned TSN performs them.
    let reply = a.handle_forward_tsn(&ChunkForwardTsn {
        new_cumulative_tsn: last_tsn,
        streams: vec![],
    })?;
    assert_eq!(
        vec![ReconfigResult::SuccessPerformed; MAX_WAITING_RESETS],
        reconfig_results(&reply)
    );
    assert!(a.reconfig_requests.is_empty());

    let reply = a.handle_reconfig(now, &request(&a, over, last_tsn, 4))?;
    assert_eq!(
        vec![ReconfigResult::SuccessPerformed],
        reconfig_results(&reply)
    );
    Ok(())
}

/// The streams the waiting requests name are bounded in all, one request always fitting.
#[test]
fn streams_named_by_waiting_reset_requests_are_bounded() -> Result<()> {
    let now = Instant::now();
    let mut a = timed_test_association();
    let first = a.expected_reset_sequence();
    let last_tsn = a.peer_last_tsn.wrapping_add(1000);
    let streams = (MAX_WAITING_RESET_STREAMS / 2 - 1) as u16;
    for k in 0..2 {
        let reply = a.handle_reconfig(now, &request(&a, first + k, last_tsn, streams))?;
        assert_eq!(vec![ReconfigResult::InProgress], reconfig_results(&reply));
    }
    let reply = a.handle_reconfig(now, &request(&a, first + 2, last_tsn, streams))?;
    assert!(reconfig_results(&reply).is_empty());
    assert_eq!(2, a.reconfig_requests.len());
    Ok(())
}
