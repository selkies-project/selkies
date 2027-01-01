use super::*;
use sansio::Protocol;
use std::collections::HashSet;
use std::net::UdpSocket;

/// Tests may resolve the built-in provider; library code never does.
fn test_crypto_provider() -> std::sync::Arc<dyn crypto::RTCCryptoProvider> {
    crypto::default_provider().expect("a built-in crypto provider must be enabled for tests")
}

/// A key for the run, other than the one the client starts with.
fn fresh_password() -> String {
    let mut bytes = [0u8; 8];
    test_crypto_provider()
        .random()
        .fill(&mut bytes)
        .expect("random bytes");
    hex::encode(bytes)
}

fn create_listening_test_client(rto_in_ms: u64) -> Result<(UdpSocket, Client)> {
    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;

    let client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: String::new(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: String::new(),
            password: String::new(),
            realm: String::new(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms,
            allocation_refresh_interval_cap: None,
        },
        test_crypto_provider(),
    )?;

    Ok((udp_socket, client))
}

fn create_listening_test_client_with_stun_serv(
    stun_serv_addr: SocketAddr,
) -> Result<(UdpSocket, Client)> {
    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;

    let client = Client::new(
        ClientConfig {
            stun_serv_addr: stun_serv_addr.to_string(),
            turn_serv_addr: String::new(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: String::new(),
            password: String::new(),
            realm: String::new(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: None,
        },
        test_crypto_provider(),
    )?;

    Ok((udp_socket, client))
}

/// A STUN server on the loopback interface, so the binding tests reach no server on the Internet.
fn local_stun_server() -> Result<UdpSocket> {
    let server = UdpSocket::bind("127.0.0.1:0")?;
    server.set_read_timeout(Some(Duration::from_secs(5)))?;
    Ok(server)
}

/// Answers `count` Binding requests on `server` as a STUN server does: a success response with the
/// request's transaction id and the sender's address as XOR-MAPPED-ADDRESS.
fn answer_binding_requests(server: &UdpSocket, count: usize) -> Result<()> {
    let mut buffer = vec![0u8; 2048];
    for _ in 0..count {
        let (n, from) = server.recv_from(&mut buffer)?;
        let mut request = Message::new();
        request.unmarshal_binary(&buffer[..n])?;
        let mut response = Message::new();
        response.build(&[
            Box::new(request.transaction_id),
            Box::new(BINDING_SUCCESS),
            Box::new(XorMappedAddress {
                ip: from.ip(),
                port: from.port(),
            }),
        ])?;
        server.send_to(&response.raw, from)?;
    }
    Ok(())
}

/// A host demultiplexing STUN on a socket it shares — a STUN gatherer and this client pointed at
/// one server address — routes a response by transaction id, because nothing else identifies its
/// owner. See webrtc-rs/webrtc#890.
#[test]
fn test_has_transaction_reports_outstanding_requests() -> Result<()> {
    let (_conn, mut client) = create_listening_test_client(0)?;
    let server = "127.0.0.1:3478".parse::<std::net::SocketAddr>().unwrap();

    let unknown = TransactionId::new();
    assert!(
        !client.has_transaction(&unknown),
        "a fresh client is waiting on nothing"
    );

    let tid = client.send_binding_request_to(Instant::now(), server)?;
    assert!(
        client.has_transaction(&tid),
        "the transaction just started is outstanding"
    );
    assert!(
        !client.has_transaction(&unknown),
        "an id this client never sent is not its own"
    );

    Ok(())
}

#[test]
fn test_client_with_stun_send_binding_request() -> Result<()> {
    //env_logger::init();

    let server = local_stun_server()?;
    let (conn, mut client) = create_listening_test_client_with_stun_serv(server.local_addr()?)?;
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let local_addr = conn.local_addr()?;

    let tid = client.send_binding_request(Instant::now())?;

    while let Some(transmit) = client.poll_write() {
        conn.send_to(&transmit.message, transmit.transport.peer_addr)?;
    }
    answer_binding_requests(&server, 1)?;

    let mut buffer = vec![0u8; 2048];
    let (n, peer_addr) = conn.recv_from(&mut buffer)?;
    client.handle_read(TransportMessage {
        now: Instant::now(),
        transport: TransportContext {
            local_addr,
            peer_addr,
            transport_protocol: TransportProtocol::UDP,
            ecn: None,
        },
        message: BytesMut::from(&buffer[..n]),
    })?;

    if let Some(event) = client.poll_event() {
        match event {
            Event::BindingResponse(id, refl_addr) => {
                assert_eq!(tid, id);
                debug!("mapped-addr: {}", refl_addr);
            }
            _ => assert!(false),
        }
    } else {
        assert!(false);
    }

    assert_eq!(0, client.tr_map.size(), "should be no transaction left");

    client.close()
}

#[test]
fn test_client_with_stun_send_binding_request_to_parallel() -> Result<()> {
    //env_logger::init();

    let server = local_stun_server()?;
    let (conn, mut client) = create_listening_test_client(0)?;
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let local_addr = conn.local_addr()?;

    let to = server.local_addr()?;

    let tid1 = client.send_binding_request_to(Instant::now(), to)?;
    let tid2 = client.send_binding_request_to(Instant::now(), to)?;
    while let Some(transmit) = client.poll_write() {
        conn.send_to(&transmit.message, transmit.transport.peer_addr)?;
    }
    answer_binding_requests(&server, 2)?;

    let mut buffer = vec![0u8; 2048];
    for _ in 0..2 {
        let (n, peer_addr) = conn.recv_from(&mut buffer)?;
        client.handle_read(TransportMessage {
            now: Instant::now(),
            transport: TransportContext {
                local_addr,
                peer_addr,
                transport_protocol: TransportProtocol::UDP,
                ecn: None,
            },
            message: BytesMut::from(&buffer[..n]),
        })?;
    }

    let mut tids = HashSet::new();
    while let Some(event) = client.poll_event() {
        match event {
            Event::BindingResponse(tid, refl_addr) => {
                tids.insert(tid);
                debug!("mapped-addr: {}", refl_addr);
            }
            _ => {}
        }
    }

    assert_eq!(2, tids.len());
    assert!(tids.contains(&tid1));
    assert!(tids.contains(&tid2));

    client.close()
}

#[test]
fn test_client_with_stun_send_binding_request_to_timeout() -> Result<()> {
    //env_logger::init();

    let (conn, mut client) = create_listening_test_client(10)?;

    let to = lookup_host(true, "127.0.0.1:9")?;

    let tid = client.send_binding_request_to(Instant::now(), to)?;
    while let Some(transmit) = client.poll_write() {
        conn.send_to(&transmit.message, transmit.transport.peer_addr)?;
    }

    while let Some(to) = client.poll_timeout() {
        client.handle_timeout(to)?;
    }

    if let Some(event) = client.poll_event() {
        match event {
            Event::TransactionTimeout(id) => {
                assert_eq!(tid, id);
            }
            _ => assert!(false),
        }
    } else {
        assert!(false);
    }

    client.close()
}

/// The allocation-refresh timer is seeded from the instant passed to `RelayState::new` and
/// compared against the instant passed to `handle_timeout`, so a refresh can be observed by
/// arithmetic on a base instant with no wall-clock time passing and no sleeping.
#[test]
fn test_relay_refresh_timers_run_on_injected_time() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);

    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: None,
        },
        test_crypto_provider(),
    )?;

    // Stand in for a granted allocation, seeded at t(0) with a 10-minute lifetime.
    let lifetime = Duration::from_secs(600);
    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    client.relays.insert(
        relayed_addr,
        RelayState::new(
            t(0),
            relayed_addr,
            vec![0u8; 16],
            Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            lifetime,
            None,
        ),
    );

    // The allocation is refreshed at half its lifetime; permissions sooner, at 120s.
    assert_eq!(client.relay(relayed_addr)?.poll_timeout(), Some(t(120)));

    // One second before the allocation deadline nothing is sent for it. (The permission
    // refresh at t(120) has already fired by then, so drain whatever it queued first.)
    client.relay(relayed_addr)?.handle_timeout(t(120));
    while client.poll_write().is_some() {}
    client.relay(relayed_addr)?.handle_timeout(t(299));
    assert!(
        client.poll_write().is_none(),
        "no refresh is due one second before the deadline"
    );

    // At the deadline the Refresh request goes out, stamped with the caller's instant.
    client.relay(relayed_addr)?.handle_timeout(t(300));
    let transmit = client
        .poll_write()
        .expect("the allocation must be refreshed at half its lifetime");
    assert_eq!(
        transmit.now,
        t(300),
        "the request carries the instant the caller supplied, not an ambient reading"
    );

    let mut msg = Message::new();
    msg.raw = transmit.message.to_vec();
    msg.decode()?;
    assert_eq!(msg.typ.method, METHOD_REFRESH);

    // The late permission refresh at t(299) is rescheduled from the time it was handled, so its
    // next deadline is t(419). The allocation remains due at t(600).
    assert_eq!(client.relay(relayed_addr)?.poll_timeout(), Some(t(419)));

    client.relay(relayed_addr)?.handle_timeout(t(600));
    let transmit = client
        .poll_write()
        .expect("the allocation must be refreshed again a half-lifetime later");
    assert_eq!(transmit.now, t(600));

    client.close()
}

/// Applications may refresh an otherwise idle allocation more frequently than half its server
/// lifetime so the client-to-server NAT mapping does not sit idle for several minutes.
#[test]
fn test_allocation_refresh_interval_cap_is_applied() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);

    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: Some(Duration::from_secs(30)),
        },
        test_crypto_provider(),
    )?;

    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    let mut response = Message::new();
    response.build(&[
        Box::new(TransactionId::new()),
        Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
        Box::new(RelayedAddress {
            ip: relayed_addr.ip(),
            port: relayed_addr.port(),
        }),
        Box::new(crate::proto::lifetime::Lifetime(Duration::from_secs(600))),
    ])?;
    client.handle_allocate_response(
        base,
        response,
        TransactionType::AllocateRequest {
            nonce: Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            allocation: TransactionId::new(),
        },
    )?;

    for expected_secs in [30, 60, 90, 120, 150, 180] {
        assert_eq!(
            client.relay(relayed_addr)?.poll_timeout(),
            Some(t(expected_secs))
        );
        client.relay(relayed_addr)?.handle_timeout(t(expected_secs));

        let transmit = client
            .poll_write()
            .expect("the configured cadence must emit an allocation Refresh");
        let mut message = Message::new();
        message.raw = transmit.message.to_vec();
        message.decode()?;
        assert_eq!(message.typ.method, METHOD_REFRESH);
    }

    assert_eq!(client.relay(relayed_addr)?.poll_timeout(), Some(t(210)));

    client.close()
}

/// Handling an overdue relay timer once must put every refreshed deadline back in the future.
/// A runtime may be suspended for longer than several refresh intervals on a mobile platform;
/// replaying each missed interval makes a Sans-I/O driver spin through historical deadlines.
#[test]
fn test_overdue_relay_refreshes_are_rescheduled_from_now() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);

    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: None,
        },
        test_crypto_provider(),
    )?;

    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    client.relays.insert(
        relayed_addr,
        RelayState::new(
            t(0),
            relayed_addr,
            vec![0u8; 16],
            Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            Duration::from_secs(600),
            None,
        ),
    );

    let resumed_at = t(1000);
    client.relay(relayed_addr)?.handle_timeout(resumed_at);

    assert_eq!(
        client.relay(relayed_addr)?.poll_timeout(),
        Some(t(1120)),
        "one timeout pass must move the permission and allocation deadlines past now"
    );

    client.close()
}

/// A relay whose lifetime has gone to zero must not hand the caller a deadline that never
/// advances.
///
/// This is the root cause behind [webrtc#862](https://github.com/webrtc-rs/webrtc/issues/862).
/// `Relay::handle_timeout` advances the allocation timer by adding to the timer's **own**
/// previous value rather than to `now`:
///
/// ```ignore
/// relay.refresh_alloc_timer = relay.refresh_alloc_timer.add(relay.lifetime / 2);
/// ```
///
/// so the step size is `lifetime / 2`. `lifetime` is assigned straight from the server's
/// LIFETIME attribute on every refresh response, with no floor — and `Relay::close` refreshes
/// with `LIFETIME=0`, which is how RFC 5766 deallocates. Once the server echoes that back the
/// step becomes zero, the timer is frozen, and because nothing ever removes the entry from
/// `client.relays` the relay keeps reporting it forever.
///
/// The peer-connection driver treats an expired deadline as "handle it and loop again", so a
/// frozen expired deadline is an unbounded hot loop — starving the very `Close` that triggered
/// it. That matches the report: cleanup never completes and the process will not exit.
#[test]
fn test_zero_lifetime_relay_does_not_freeze_its_deadline() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);

    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: None,
        },
        test_crypto_provider(),
    )?;

    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    client.relays.insert(
        relayed_addr,
        RelayState::new(
            t(0),
            relayed_addr,
            vec![0u8; 16],
            Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            Duration::from_secs(600),
            None,
        ),
    );

    // What the server's response to `close()`'s LIFETIME=0 refresh does.
    client.relays.get_mut(&relayed_addr).unwrap().lifetime = Duration::from_secs(0);

    // Drive past both timers, exactly as the driver does: read the deadline, handle it,
    // read again. The deadline must move, or the caller is told to act on the same instant
    // forever.
    let mut previous = client.relay(relayed_addr)?.poll_timeout();
    for iteration in 0..10 {
        let now = t(1000 + iteration);
        client.relay(relayed_addr)?.handle_timeout(now);
        let next = client.relay(relayed_addr)?.poll_timeout();

        assert!(
            next != previous || next.is_none(),
            "iteration {iteration}: deadline did not advance ({previous:?} -> {next:?}) while \
             `now` is {:?} past it. The driver reads this as a zero delay, calls handle_timeout \
             and loops — forever.",
            now.saturating_duration_since(previous.unwrap_or(now)),
        );
        previous = next;
    }

    Ok(())
}

#[test]
fn test_refresh_response_reschedules_shorter_lifetime_from_response_time() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);
    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: None,
        },
        test_crypto_provider(),
    )?;
    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    client.relays.insert(
        relayed_addr,
        RelayState::new(
            t(0),
            relayed_addr,
            vec![0u8; 16],
            Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            Duration::from_secs(600),
            None,
        ),
    );
    assert_eq!(client.relay(relayed_addr)?.poll_timeout(), Some(t(120)));

    let mut response = Message::new();
    response.build(&[
        Box::new(TransactionId::new()),
        Box::new(MessageType::new(METHOD_REFRESH, CLASS_SUCCESS_RESPONSE)),
        Box::new(crate::proto::lifetime::Lifetime(Duration::from_secs(60))),
    ])?;
    client
        .relay(relayed_addr)?
        .handle_refresh_allocation_response(
            t(30),
            response,
            Duration::from_secs(600),
            StaleNonceRetry::first(TransactionId::new()),
        )?;

    assert_eq!(
        client.relay(relayed_addr)?.poll_timeout(),
        Some(t(60)),
        "a shorter server lifetime must move the allocation refresh deadline earlier"
    );
    Ok(())
}

#[test]
fn test_refresh_response_reschedule_applies_interval_cap() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);
    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: Some(Duration::from_secs(20)),
        },
        test_crypto_provider(),
    )?;
    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    client.relays.insert(
        relayed_addr,
        RelayState::new(
            t(0),
            relayed_addr,
            vec![0u8; 16],
            Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            Duration::from_secs(600),
            Some(Duration::from_secs(20)),
        ),
    );

    let mut response = Message::new();
    response.build(&[
        Box::new(TransactionId::new()),
        Box::new(MessageType::new(METHOD_REFRESH, CLASS_SUCCESS_RESPONSE)),
        Box::new(crate::proto::lifetime::Lifetime(Duration::from_secs(60))),
    ])?;
    client
        .relay(relayed_addr)?
        .handle_refresh_allocation_response(
            t(30),
            response,
            Duration::from_secs(600),
            StaleNonceRetry::first(TransactionId::new()),
        )?;

    assert_eq!(client.relay(relayed_addr)?.poll_timeout(), Some(t(50)));
    Ok(())
}

/// A server confirming deallocation must leave no relay behind.
///
/// `close()` refreshes the allocation with `LIFETIME=0`; the server echoes that back to confirm
/// the allocation is gone. Before the fix for
/// [webrtc#862](https://github.com/webrtc-rs/webrtc/issues/862) the response handler stored the
/// zero and nothing else — the entry stayed in `client.relays` forever, still reporting refresh
/// deadlines for an allocation that no longer existed, and still trying to refresh it.
///
/// Flooring the refresh step stops the *hot loop*; only removing the relay stops the dead
/// allocation. Both are needed, and this covers the second.
#[test]
fn test_zero_lifetime_response_drops_the_relay() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);

    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: None,
        },
        test_crypto_provider(),
    )?;

    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    client.relays.insert(
        relayed_addr,
        RelayState::new(
            t(0),
            relayed_addr,
            vec![0u8; 16],
            Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            Duration::from_secs(600),
            None,
        ),
    );
    assert!(client.relay(relayed_addr)?.poll_timeout().is_some());

    // What the TURN server sends back when it honours `close()`'s LIFETIME=0 refresh.
    let mut res = Message::new();
    res.build(&[
        Box::new(TransactionId::new()),
        Box::new(MessageType::new(METHOD_REFRESH, CLASS_SUCCESS_RESPONSE)),
        Box::new(crate::proto::lifetime::Lifetime(Duration::from_secs(0))),
    ])?;

    client
        .relay(relayed_addr)?
        .handle_refresh_allocation_response(
            t(1),
            res,
            Duration::ZERO,
            StaleNonceRetry::first(TransactionId::new()),
        )?;

    assert!(
        !client.relays.contains_key(&relayed_addr),
        "a deallocated allocation must not stay in the relay map — it would keep reporting \
         refresh deadlines and keep trying to refresh something that no longer exists"
    );

    Ok(())
}

/// An Allocate success response carrying `LIFETIME=0` is rejected, not accepted as a
/// degenerate allocation.
///
/// RFC 5766 §6.2 has the server take `min(client proposed, server maximum)` and fall back to
/// the *default* lifetime (600 s) whenever that does not exceed it, so a successful Allocate
/// never returns a lifetime below the default — zero is a protocol violation. Zero is
/// meaningful only on the Refresh path (§7), where it means the allocation was deleted.
///
/// Accepting it would insert a `RelayState` whose `refresh_alloc_timer` is `now.add(0)` —
/// already expired at construction — for an allocation that does not exist. That relay then
/// reports an expired refresh deadline forever, which is the hot loop in
/// [webrtc#862](https://github.com/webrtc-rs/webrtc/issues/862), reached here without any
/// close being involved.
#[test]
fn test_zero_lifetime_allocate_response_is_an_error() -> Result<()> {
    let base = Instant::now();
    let udp_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: udp_socket.local_addr()?,
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: "TEST SOFTWARE".to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: None,
        },
        test_crypto_provider(),
    )?;

    let mut res = Message::new();
    res.build(&[
        Box::new(TransactionId::new()),
        Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
        Box::new(RelayedAddress {
            ip: "127.0.0.1".parse().unwrap(),
            port: 50000,
        }),
        Box::new(crate::proto::lifetime::Lifetime(Duration::from_secs(0))),
    ])?;

    client.handle_allocate_response(
        base,
        res,
        TransactionType::AllocateRequest {
            nonce: Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            allocation: TransactionId::new(),
        },
    )?;

    assert!(
        client.relays.is_empty(),
        "a zero-lifetime Allocate response must not create a relay — the allocation does not \
         exist, and the relay would report an already-expired refresh deadline forever"
    );

    match client.poll_event() {
        Some(Event::AllocateError(_, _)) => Ok(()),
        other => {
            panic!("expected AllocateError for a zero-lifetime Allocate response, got {other:?}")
        }
    }
}

/// Over a TCP connection to the server the relay is still UDP: `REQUESTED-TRANSPORT` names what
/// the allocation relays, not how the client reaches the server (RFC 8656 §7.1). Deriving it from
/// the control transport asks a TCP client's server for an RFC 6062 TCP allocation instead.
#[test]
fn test_allocate_over_tcp_requests_a_udp_relay() -> Result<()> {
    let mut client = Client::new(
        ClientConfig {
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: "127.0.0.1:50000".parse().unwrap(),
            transport_protocol: TransportProtocol::TCP,
            ..Default::default()
        },
        test_crypto_provider(),
    )?;
    client.allocate(Instant::now())?;

    let transmit = client.poll_write().expect("an Allocate request");
    assert_eq!(
        transmit.transport.transport_protocol,
        TransportProtocol::TCP,
        "the request itself still travels over TCP"
    );
    let mut msg = Message::new();
    msg.raw = transmit.message.to_vec();
    msg.decode()?;
    let mut requested = RequestedTransport::default();
    requested.get_from(&msg)?;
    assert_eq!(requested.protocol, PROTO_UDP, "the relay is UDP");
    Ok(())
}

/// Over a reliable transport a request is sent once and answered or timed out as a whole: TCP
/// already retransmits, and repeating the request on top of it only sends the server duplicates
/// (RFC 8489 §6.2.2). The wait is Ti, 39.5 seconds, not the UDP schedule's ~8.
#[test]
fn test_a_request_over_tcp_is_sent_once_and_times_out_at_ti() -> Result<()> {
    let start = Instant::now();
    let mut client = Client::new(
        ClientConfig {
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: "127.0.0.1:50000".parse().unwrap(),
            transport_protocol: TransportProtocol::TCP,
            ..Default::default()
        },
        test_crypto_provider(),
    )?;
    let tid = client.allocate(start)?;
    assert!(client.poll_write().is_some(), "the request goes out once");

    // Walk every deadline the client asks for, up to just short of Ti.
    let ti = Duration::from_millis(39_500);
    let mut sends = 0;
    while let Some(deadline) = client.poll_timeout() {
        if deadline >= start + ti {
            break;
        }
        client.handle_timeout(deadline)?;
        while client.poll_write().is_some() {
            sends += 1;
        }
    }
    assert_eq!(sends, 0, "nothing is retransmitted over TCP");
    assert!(
        client.poll_event().is_none(),
        "no timeout before Ti has passed"
    );

    client.handle_timeout(start + ti)?;
    assert!(client.poll_write().is_none(), "not even at the deadline");
    assert!(
        matches!(client.poll_event(), Some(Event::TransactionTimeout(id)) if id == tid),
        "at Ti the request has timed out, under the id allocate() handed out"
    );
    Ok(())
}

/// UDP keeps its schedule: the first retransmission is due one RTO after the request.
#[test]
fn test_a_request_over_udp_is_still_retransmitted() -> Result<()> {
    let start = Instant::now();
    let mut client = Client::new(
        ClientConfig {
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: "127.0.0.1:50000".parse().unwrap(),
            transport_protocol: TransportProtocol::UDP,
            ..Default::default()
        },
        test_crypto_provider(),
    )?;
    client.allocate(start)?;
    assert!(client.poll_write().is_some());
    let first = client.poll_timeout().expect("a retransmit deadline");
    assert!(
        first < start + Duration::from_secs(1),
        "{:?}",
        first - start
    );
    client.handle_timeout(first)?;
    assert!(client.poll_write().is_some(), "UDP retransmits");
    Ok(())
}

/// A timed-out Allocate is reported under the id [`Client::allocate`] returned — the one the
/// caller has to match it with. An anonymous Allocate goes out under the id before it, so a
/// caller that only knows what `allocate()` told it would never recognise the timeout and
/// could wait on that allocation for ever; the responses already follow this convention.
#[test]
fn test_an_allocate_that_is_never_answered_times_out_under_the_id_allocate_returned() -> Result<()>
{
    for transport_protocol in [TransportProtocol::UDP, TransportProtocol::TCP] {
        let start = Instant::now();
        let mut client = Client::new(
            ClientConfig {
                turn_serv_addr: "127.0.0.1:3478".to_owned(),
                local_addr: "127.0.0.1:50000".parse().unwrap(),
                transport_protocol,
                ..Default::default()
            },
            test_crypto_provider(),
        )?;
        let tid = client.allocate(start)?;
        while client.poll_write().is_some() {}

        // Every deadline the client asks for, until it has nothing left to wait on.
        let mut timeout = None;
        while let Some(deadline) = client.poll_timeout() {
            client.handle_timeout(deadline)?;
            while client.poll_write().is_some() {}
            while let Some(event) = client.poll_event() {
                if let Event::TransactionTimeout(id) = event {
                    timeout = Some((id, deadline));
                }
            }
        }
        let (id, at) = timeout.expect("a server that never answers times the request out");
        assert_eq!(
            id, tid,
            "{transport_protocol:?}: the timeout must name the allocation its caller knows"
        );
        assert!(
            at <= start + Duration::from_millis(39_500),
            "{transport_protocol:?}: timed out at {:?}",
            at - start
        );
    }
    Ok(())
}

/// An error reply to the anonymous Allocate that carries no NONCE, or no REALM — a 400, a 403,
/// a 486, or a server that simply left the attribute out — is reported as an
/// [`Event::AllocateError`], and that too has to name the allocation its caller knows: the id
/// [`Client::allocate`] returned, as a response and now a timeout do. It named the anonymous
/// request instead, so a caller matching on what `allocate()` told it never saw the error,
/// and waited on the allocation for ever.
#[test]
fn test_an_error_reply_without_a_nonce_is_reported_under_the_id_allocate_returned() -> Result<()> {
    use stun::error_code::{CODE_BAD_REQUEST, CODE_UNAUTHORIZED, ErrorCode};

    // Neither attribute, and a 401 that remembered the nonce but not the realm.
    let replies: [(ErrorCode, Option<Nonce>); 2] = [
        (CODE_BAD_REQUEST, None),
        (
            CODE_UNAUTHORIZED,
            Some(Nonce::new(ATTR_NONCE, "nonce".to_owned())),
        ),
    ];
    for (code, nonce) in replies {
        let start = Instant::now();
        let local_addr: SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:3478".parse().unwrap();
        let mut client = Client::new(
            ClientConfig {
                turn_serv_addr: server_addr.to_string(),
                local_addr,
                transport_protocol: TransportProtocol::UDP,
                ..Default::default()
            },
            test_crypto_provider(),
        )?;
        let tid = client.allocate(start)?;
        let request = client
            .poll_write()
            .expect("the anonymous Allocate goes out");
        let mut sent = Message::new();
        sent.raw = request.message.to_vec();
        sent.decode()?;

        let mut attributes: Vec<Box<dyn Setter>> = vec![
            Box::new(sent.transaction_id),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
            Box::new(ErrorCodeAttribute {
                code,
                reason: b"no".to_vec(),
            }),
        ];
        if let Some(nonce) = nonce {
            attributes.push(Box::new(nonce));
        }
        attributes.push(Box::new(FINGERPRINT));
        let mut reply = Message::new();
        reply.build(&attributes)?;

        client.handle_read(TransportMessage {
            now: start,
            transport: TransportContext {
                local_addr,
                peer_addr: server_addr,
                transport_protocol: TransportProtocol::UDP,
                ecn: None,
            },
            message: BytesMut::from(&reply.raw[..]),
        })?;

        let mut error = None;
        while let Some(event) = client.poll_event() {
            if let Event::AllocateError(id, err) = event {
                error = Some((id, err));
            }
        }
        let (id, _) = error.expect("a reply the client cannot authenticate with is an error");
        assert_eq!(
            id, tid,
            "{}: the error must name the allocation its caller knows",
            code.0
        );
    }
    Ok(())
}

// 438 (Stale Nonce) on a live allocation.
//
// A TURN server may expire the nonce it handed out at any time and answer the next request with
// 438 and a new one; RFC 8489 §9.2.5 has the client send that request again with the new nonce.
// Servers that rotate nonces every few minutes hit every allocation that lives longer than that.
// See webrtc-rs/rtc#263, #267 and #334.

use super::relay::MAX_RETRY_ATTEMPTS;
use stun::error_code::{CODE_STALE_NONCE, ErrorCode};

const STALE_NONCE_SERVER: &str = "127.0.0.1:3478";
const STALE_NONCE_LOCAL: &str = "127.0.0.1:50000";
const STALE_NONCE_RELAYED: &str = "127.0.0.1:50001";
const STALE_NONCE_PEER: &str = "127.0.0.1:60000";

/// A client holding one allocation, as `allocate()` leaves it, signed with nonce `"first"`.
fn client_with_allocation(now: Instant) -> Result<(Client, RelayedAddr)> {
    let mut client = Client::new(
        ClientConfig {
            turn_serv_addr: STALE_NONCE_SERVER.to_owned(),
            local_addr: STALE_NONCE_LOCAL.parse().unwrap(),
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            ..Default::default()
        },
        test_crypto_provider(),
    )?;
    let relayed_addr: RelayedAddr = STALE_NONCE_RELAYED.parse().unwrap();
    client.relays.insert(
        relayed_addr,
        RelayState::new(
            now,
            relayed_addr,
            vec![0u8; 16],
            Nonce::new(ATTR_NONCE, "first".to_owned()),
            Duration::from_secs(600),
            None,
        ),
    );
    Ok((client, relayed_addr))
}

/// The next request the client puts on the wire, decoded. Indications are skipped.
fn next_request(client: &mut Client) -> Option<Message> {
    while let Some(transmit) = client.poll_write() {
        let mut msg = Message::new();
        msg.raw = transmit.message.to_vec();
        if msg.decode().is_ok() && msg.typ.class == CLASS_REQUEST {
            return Some(msg);
        }
    }
    None
}

fn nonce_of(msg: &Message) -> String {
    Nonce::get_from_as(msg, ATTR_NONCE)
        .expect("a request on an allocation carries a nonce")
        .text
}

/// Answers `request` from the server: a success, or an error with `code` and a new `nonce`. It is
/// signed with the allocation's key, as the client takes no unsigned success.
fn answer(
    client: &mut Client,
    now: Instant,
    request: &Message,
    error: Option<(ErrorCode, &str)>,
    mut attributes: Vec<Box<dyn Setter>>,
) -> Result<()> {
    let class = if error.is_some() {
        CLASS_ERROR_RESPONSE
    } else {
        CLASS_SUCCESS_RESPONSE
    };
    let mut setters: Vec<Box<dyn Setter>> = vec![
        Box::new(request.transaction_id),
        Box::new(MessageType::new(request.typ.method, class)),
    ];
    if let Some((code, nonce)) = error {
        setters.push(Box::new(ErrorCodeAttribute {
            code,
            reason: b"Stale Nonce".to_vec(),
        }));
        setters.push(Box::new(Nonce::new(ATTR_NONCE, nonce.to_owned())));
    }
    setters.append(&mut attributes);
    let mut reply = Message::new();
    reply.build(&setters)?;
    let provider = test_crypto_provider();
    MessageIntegrity::new_raw_integrity_with_provider(vec![0u8; 16], provider.crypto())
        .add_to(&mut reply)?;
    FINGERPRINT.add_to(&mut reply)?;

    client.handle_read(TransportMessage {
        now,
        transport: TransportContext {
            local_addr: STALE_NONCE_LOCAL.parse().unwrap(),
            peer_addr: STALE_NONCE_SERVER.parse().unwrap(),
            transport_protocol: TransportProtocol::UDP,
            ecn: None,
        },
        message: BytesMut::from(&reply.raw[..]),
    })
}

/// A Refresh rejected with 438 goes out again at once with the new nonce. Waiting for the next
/// scheduled refresh is waiting half a lifetime, which is when the allocation expires: before
/// this, a server that rotated its nonce dropped the allocation at the end of its 600 s and
/// every connection relayed through it with it (#263).
#[test]
fn test_a_refresh_rejected_for_a_stale_nonce_is_sent_again_with_the_new_nonce() -> Result<()> {
    let start = Instant::now();
    let (mut client, relayed_addr) = client_with_allocation(start)?;
    client.refresh_allocations(start)?;
    let refresh = next_request(&mut client).expect("a Refresh");
    assert_eq!(nonce_of(&refresh), "first");

    answer(
        &mut client,
        start,
        &refresh,
        Some((CODE_STALE_NONCE, "second")),
        vec![],
    )?;
    let retry = next_request(&mut client).expect("the Refresh is sent again right away");
    assert_eq!(retry.typ, MessageType::new(METHOD_REFRESH, CLASS_REQUEST));
    assert_ne!(
        retry.transaction_id, refresh.transaction_id,
        "a request with a new nonce is a new transaction (RFC 8489 §5)"
    );
    assert_eq!(nonce_of(&retry), "second");
    let mut lifetime = crate::proto::lifetime::Lifetime::default();
    lifetime.get_from(&retry)?;
    assert_eq!(
        lifetime.0,
        Duration::from_secs(600),
        "for the same lifetime"
    );

    answer(
        &mut client,
        start,
        &retry,
        None,
        vec![Box::new(crate::proto::lifetime::Lifetime(
            Duration::from_secs(600),
        ))],
    )?;
    assert!(next_request(&mut client).is_none(), "nothing left to retry");
    assert_eq!(
        client.relay(relayed_addr)?.poll_timeout(),
        Some(start + Duration::from_secs(120)),
        "the allocation is refreshed and the next refresh is scheduled from it"
    );
    Ok(())
}

/// `close()` is a Refresh with a zero lifetime; sent again after a 438, it is still one.
/// Retrying it with the allocation's lifetime would renew what the caller asked to release.
#[test]
fn test_a_close_rejected_for_a_stale_nonce_is_sent_again_as_a_close() -> Result<()> {
    let start = Instant::now();
    let (mut client, relayed_addr) = client_with_allocation(start)?;
    client.relay(relayed_addr)?.close(start)?;
    let close = next_request(&mut client).expect("the zero-lifetime Refresh");

    answer(
        &mut client,
        start,
        &close,
        Some((CODE_STALE_NONCE, "second")),
        vec![],
    )?;
    let retry = next_request(&mut client).expect("the close is sent again");
    let mut lifetime = crate::proto::lifetime::Lifetime::default();
    lifetime.get_from(&retry)?;
    assert_eq!(lifetime.0, Duration::ZERO);

    answer(
        &mut client,
        start,
        &retry,
        None,
        vec![Box::new(crate::proto::lifetime::Lifetime(Duration::ZERO))],
    )?;
    assert!(
        !client.relays.contains_key(&relayed_addr),
        "the allocation is released"
    );
    Ok(())
}

/// A server that keeps answering 438 is retried `MAX_RETRY_ATTEMPTS` times, not for ever.
#[test]
fn test_a_request_rejected_for_a_stale_nonce_is_retried_a_bounded_number_of_times() -> Result<()> {
    let start = Instant::now();
    let (mut client, _) = client_with_allocation(start)?;
    client.refresh_allocations(start)?;

    let mut sent = 0;
    let mut nonce = 0;
    while let Some(request) = next_request(&mut client) {
        sent += 1;
        nonce += 1;
        answer(
            &mut client,
            start,
            &request,
            Some((CODE_STALE_NONCE, &format!("nonce-{nonce}"))),
            vec![],
        )?;
    }
    assert_eq!(sent, 1 + usize::from(MAX_RETRY_ATTEMPTS));
    Ok(())
}

/// A CreatePermission rejected with 438 is sent again, and its outcome is reported under the id
/// `create_permission()` returned — the only one its caller knows — not under the retry's.
#[test]
fn test_a_permission_rejected_for_a_stale_nonce_is_retried_and_reported_under_its_first_id()
-> Result<()> {
    let start = Instant::now();
    let (mut client, relayed_addr) = client_with_allocation(start)?;
    let peer: SocketAddr = STALE_NONCE_PEER.parse().unwrap();
    let id = client
        .relay(relayed_addr)?
        .create_permission(start, peer)?
        .expect("a new permission is requested");
    let request = next_request(&mut client).expect("a CreatePermission");
    assert_eq!(request.transaction_id, id);

    answer(
        &mut client,
        start,
        &request,
        Some((CODE_STALE_NONCE, "second")),
        vec![],
    )?;
    assert!(
        client.poll_event().is_none(),
        "a rejection that is being retried is not an error yet"
    );
    let retry = next_request(&mut client).expect("the CreatePermission is sent again");
    assert_eq!(nonce_of(&retry), "second");
    let mut retried_peer = crate::proto::peeraddr::PeerAddress::default();
    retried_peer.get_from(&retry)?;
    assert_eq!(SocketAddr::new(retried_peer.ip, retried_peer.port), peer);

    answer(&mut client, start, &retry, None, vec![])?;
    match client.poll_event() {
        Some(Event::CreatePermissionResponse(event_id, event_peer)) => {
            assert_eq!(event_id, id, "named as the caller knows it");
            assert_eq!(event_peer, peer);
        }
        other => panic!("expected CreatePermissionResponse, got {other:?}"),
    }
    Ok(())
}

/// A permission asked for again while the server owes the answer is the same request, under the
/// same id. Each call used to add one of its own, all of them repeated at every retransmission,
/// until OSS-Fuzz had a thousand of them leave in one step.
#[test]
fn test_a_permission_asked_for_again_is_one_request_until_it_is_answered() -> Result<()> {
    let start = Instant::now();
    let (mut client, relayed_addr) = client_with_allocation(start)?;
    let peer: SocketAddr = STALE_NONCE_PEER.parse().unwrap();
    let id = client.relay(relayed_addr)?.create_permission(start, peer)?;
    assert!(id.is_some(), "a new permission is requested");
    for _ in 0..50 {
        let again = client.relay(relayed_addr)?.create_permission(start, peer)?;
        assert_eq!(again, id);
    }
    let requests = |client: &mut Client| std::iter::from_fn(|| next_request(client)).count();
    assert_eq!(requests(&mut client), 1);
    let due = client.poll_timeout().expect("a retransmission is due");
    client.handle_timeout(due)?;
    assert_eq!(requests(&mut client), 1, "and is sent again once");

    // One that ran out of retransmissions makes room for the next.
    while client.tr_map.size() > 0 {
        let due = client.poll_timeout().expect("a retransmission is due");
        client.handle_timeout(due)?;
    }
    while client.poll_write().is_some() {}
    let next = client.relay(relayed_addr)?.create_permission(start, peer)?;
    assert!(next.is_some() && next != id, "asked for anew");
    assert_eq!(requests(&mut client), 1);
    // Another peer's is another request.
    let other = client
        .relay(relayed_addr)?
        .create_permission(start, "203.0.113.77:7000".parse().unwrap())?;
    assert!(other.is_some() && other != next);
    Ok(())
}

/// The periodic permission refresh is retried too. Nobody holds its id, so before this a 438
/// was simply dropped, and the permissions lapsed when their 5 minutes ran out (#334).
#[test]
fn test_a_permission_refresh_rejected_for_a_stale_nonce_is_retried() -> Result<()> {
    let start = Instant::now();
    let (mut client, relayed_addr) = client_with_allocation(start)?;
    let peer: SocketAddr = STALE_NONCE_PEER.parse().unwrap();
    client.relay(relayed_addr)?.create_permission(start, peer)?;
    let create = next_request(&mut client).expect("a CreatePermission");
    answer(&mut client, start, &create, None, vec![])?;
    while client.poll_event().is_some() {}

    let refresh_due = start + Duration::from_secs(120);
    client.relay(relayed_addr)?.handle_timeout(refresh_due);
    let refresh = next_request(&mut client).expect("the periodic permission refresh");
    assert_eq!(
        refresh.typ,
        MessageType::new(METHOD_CREATE_PERMISSION, CLASS_REQUEST)
    );

    answer(
        &mut client,
        refresh_due,
        &refresh,
        Some((CODE_STALE_NONCE, "second")),
        vec![],
    )?;
    let retry = next_request(&mut client).expect("the refresh is sent again right away");
    assert_eq!(nonce_of(&retry), "second");
    let mut retried_peer = crate::proto::peeraddr::PeerAddress::default();
    retried_peer.get_from(&retry)?;
    assert_eq!(SocketAddr::new(retried_peer.ip, retried_peer.port), peer);
    Ok(())
}

/// Binds a channel for `peer` and returns the ChannelBind request.
fn bind_channel(client: &mut Client, relayed_addr: RelayedAddr, now: Instant) -> Result<Message> {
    let peer: SocketAddr = STALE_NONCE_PEER.parse().unwrap();
    client.relay(relayed_addr)?.create_permission(now, peer)?;
    let create = next_request(client).expect("a CreatePermission");
    answer(client, now, &create, None, vec![])?;
    while client.poll_event().is_some() {}

    client.relay(relayed_addr)?.send_to(now, b"hello", peer)?;
    let bind = next_request(client).expect("the first packet to the peer binds a channel");
    assert_eq!(
        bind.typ,
        MessageType::new(METHOD_CHANNEL_BIND, CLASS_REQUEST)
    );
    Ok(bind)
}

fn channel_number_of(msg: &Message) -> Result<u16> {
    let mut number = crate::proto::channum::ChannelNumber::default();
    number.get_from(msg)?;
    Ok(number.0)
}

/// A ChannelBind rejected with 438 is sent again with the new nonce and the same channel number.
///
/// It used to drop the binding instead, and the next packet bound the peer to a new number. A
/// server that already held the first binding refuses that with 400 (RFC 8656 §12: a peer is
/// bound to one channel at a time) for as long as the first one lives, and the ChannelData it
/// kept sending on the first number found no binding at the client (#267).
#[test]
fn test_a_channel_bind_rejected_for_a_stale_nonce_keeps_its_channel_number() -> Result<()> {
    let start = Instant::now();
    let (mut client, relayed_addr) = client_with_allocation(start)?;
    let bind = bind_channel(&mut client, relayed_addr, start)?;
    let number = channel_number_of(&bind)?;

    answer(
        &mut client,
        start,
        &bind,
        Some((CODE_STALE_NONCE, "second")),
        vec![],
    )?;
    let retry = next_request(&mut client).expect("the ChannelBind is sent again right away");
    assert_eq!(nonce_of(&retry), "second");
    assert_eq!(channel_number_of(&retry)?, number, "for the same channel");

    answer(&mut client, start, &retry, None, vec![])?;
    let peer: SocketAddr = STALE_NONCE_PEER.parse().unwrap();
    client.relay(relayed_addr)?.send_to(start, b"again", peer)?;
    let transmit = client.poll_write().expect("data for the peer");
    assert!(
        crate::proto::chandata::ChannelData::is_channel_data(&transmit.message),
        "the channel is bound"
    );
    let mut data = crate::proto::chandata::ChannelData {
        raw: transmit.message.to_vec(),
        ..Default::default()
    };
    data.decode()?;
    assert_eq!(data.number.0, number);
    Ok(())
}

/// When the server keeps answering 438, the binding is still not dropped: it keeps its number
/// and the next packet to the peer binds that number again.
#[test]
fn test_a_channel_bind_still_rejected_after_its_retries_is_bound_again_on_the_same_number()
-> Result<()> {
    let start = Instant::now();
    let (mut client, relayed_addr) = client_with_allocation(start)?;
    let mut request = bind_channel(&mut client, relayed_addr, start)?;
    let number = channel_number_of(&request)?;

    for attempt in 0..=MAX_RETRY_ATTEMPTS {
        answer(
            &mut client,
            start,
            &request,
            Some((CODE_STALE_NONCE, &format!("nonce-{attempt}"))),
            vec![],
        )?;
        match next_request(&mut client) {
            Some(retry) => request = retry,
            None => break,
        }
    }
    assert!(
        next_request(&mut client).is_none(),
        "the retries are used up"
    );

    let peer: SocketAddr = STALE_NONCE_PEER.parse().unwrap();
    client.relay(relayed_addr)?.send_to(start, b"again", peer)?;
    let bind = next_request(&mut client).expect("the next packet binds the channel again");
    assert_eq!(
        channel_number_of(&bind)?,
        number,
        "on the number the server knows"
    );
    Ok(())
}

/// A request sent again after a 438 that is then never answered times out under the id its
/// caller holds, as an Allocate's does, not under the retry's.
#[test]
fn test_a_retried_permission_that_is_never_answered_times_out_under_its_first_id() -> Result<()> {
    let start = Instant::now();
    let (mut client, relayed_addr) = client_with_allocation(start)?;
    let peer: SocketAddr = STALE_NONCE_PEER.parse().unwrap();
    let id = client
        .relay(relayed_addr)?
        .create_permission(start, peer)?
        .expect("a new permission is requested");
    let request = next_request(&mut client).expect("a CreatePermission");
    answer(
        &mut client,
        start,
        &request,
        Some((CODE_STALE_NONCE, "second")),
        vec![],
    )?;
    let retry = next_request(&mut client).expect("the CreatePermission is sent again");
    assert_ne!(retry.transaction_id, id);

    // Every retransmission deadline of the retry, until it is given up. The allocation's own
    // refresh deadlines come later and are not reached.
    let mut timed_out = None;
    while let Some(deadline) = client.poll_timeout() {
        if deadline >= start + Duration::from_secs(60) {
            break;
        }
        client.handle_timeout(deadline)?;
        while client.poll_write().is_some() {}
        while let Some(event) = client.poll_event() {
            if let Event::TransactionTimeout(event_id) = event {
                timed_out = Some(event_id);
            }
        }
    }
    assert_eq!(timed_out, Some(id), "named as the caller knows it");
    Ok(())
}

// Refreshes nobody answers.
//
// A ChannelBind, Refresh or CreatePermission that keeps something alive on the server has to be
// tried again in time when it runs out of retransmissions. See webrtc-rs/rtc#294.

/// A client holding an allocation granted at `at` with a 600 s lifetime, a permitted peer, and a
/// channel to that peer bound at `at`. Nothing is left queued.
fn client_with_bound_channel(at: Instant) -> Result<(Client, RelayedAddr, SocketAddr)> {
    let (mut client, relayed_addr) = client_with_allocation(at)?;
    let bind = bind_channel(&mut client, relayed_addr, at)?;
    answer(&mut client, at, &bind, None, vec![])?;
    while client.poll_write().is_some() {}
    while client.poll_event().is_some() {}
    Ok((client, relayed_addr, STALE_NONCE_PEER.parse().unwrap()))
}

/// Every request the client has queued, decoded. ChannelData and indications are skipped.
fn drain_requests(client: &mut Client) -> Vec<Message> {
    std::iter::from_fn(|| next_request(client)).collect()
}

/// A ChannelBind refresh that times out must be tried again before the server expires the
/// channel.
///
/// A channel binding lasts 10 minutes on the server unless refreshed (RFC 8656 §12). `send`
/// refreshes a `Ready` binding older than 300 s by moving it to `Refresh` and sending a
/// ChannelBind. If that transaction times out, nothing reaches `handle_channel_bind_response`:
/// `TransactionMap::handle_timeout` only removes the transaction. The binding stays in `Refresh`,
/// which `send` treats as usable but never refreshes again, so it keeps sending ChannelData on a
/// channel the server drops 10 minutes after the last successful bind. Relayed data then stops
/// with no error.
#[test]
fn test_timed_out_channel_bind_refresh_is_retried_before_the_channel_expires() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);
    let (mut client, relayed_addr, peer) = client_with_bound_channel(t(0))?;

    // The server expires the channel at t(600) unless a ChannelBind succeeds before then.
    let channel_expires = t(600);

    // Run the client's own timers up to the send, so time never goes backwards.
    let mut now = t(301);
    while let Some(deadline) = client.poll_timeout() {
        if deadline > now {
            break;
        }
        client.handle_timeout(deadline)?;
    }
    drain_requests(&mut client);
    while client.poll_event().is_some() {}

    // A send just past 300 s starts the refresh.
    client.relay(relayed_addr)?.send_to(now, b"frame", peer)?;
    let refresh = drain_requests(&mut client)
        .into_iter()
        .find(|msg| msg.typ.method == METHOD_CHANNEL_BIND)
        .expect("a binding older than 300 s is refreshed on send")
        .transaction_id;

    // The server never answers. Send every 3 s, as ICE consent checks on the pair would, and
    // drive the client's timers in between, until the channel has expired. After the refresh
    // times out, any new ChannelBind counts, whether a send or a timer sent it.
    let mut timed_out = false;
    let mut rebinds = 0;
    let mut count_rebinds = |requests: Vec<Message>, timed_out: bool| {
        if timed_out {
            rebinds += requests
                .iter()
                .filter(|msg| {
                    msg.typ.method == METHOD_CHANNEL_BIND && msg.transaction_id != refresh
                })
                .count();
        }
    };
    while now < channel_expires {
        let next_send = now + Duration::from_secs(3);
        while let Some(deadline) = client.poll_timeout() {
            if deadline > next_send {
                break;
            }
            client.handle_timeout(deadline)?;
            while let Some(event) = client.poll_event() {
                if matches!(event, Event::TransactionTimeout(id) if id == refresh) {
                    timed_out = true;
                }
            }
            count_rebinds(drain_requests(&mut client), timed_out);
        }
        now = next_send;
        client.relay(relayed_addr)?.send_to(now, b"frame", peer)?;
        count_rebinds(drain_requests(&mut client), timed_out);
    }

    assert!(timed_out, "the unanswered ChannelBind refresh times out");
    assert!(
        rebinds > 0,
        "after the refresh timed out, no ChannelBind was sent before the channel expired at \
         600 s; the binding is stuck in {:?} and ChannelData now goes to a dead channel",
        client.binding_mgr.find_by_addr(&peer).unwrap().state(),
    );

    client.close()
}

/// An allocation Refresh that times out must be tried again before the allocation expires.
///
/// The refresh timer moves forward when the request is sent (`Relay::handle_timeout`), not when
/// it is answered. At the default spacing of half the lifetime, the next attempt after a timeout
/// is due at the moment the server expires the allocation, so one lost refresh loses the relay.
#[test]
fn test_timed_out_allocation_refresh_is_retried_before_the_allocation_expires() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);
    // Granted at t(0) with a 600 s lifetime, so the server expires it at t(600) unless a Refresh
    // succeeds before then.
    let (mut client, _relayed_addr, _peer) = client_with_bound_channel(t(0))?;
    let allocation_expires = t(600);

    // Drive every deadline the client reports, answering nothing, until the allocation expires.
    let mut refreshes = vec![];
    let mut timeouts = vec![];
    while let Some(deadline) = client.poll_timeout() {
        if deadline >= allocation_expires {
            break;
        }
        client.handle_timeout(deadline)?;
        for msg in drain_requests(&mut client) {
            // Retransmissions repeat the same id; only a new id is a new attempt.
            let id = msg.transaction_id;
            if msg.typ.method == METHOD_REFRESH && !refreshes.iter().any(|(_, seen)| *seen == id) {
                refreshes.push((deadline, id));
            }
        }
        while let Some(event) = client.poll_event() {
            if let Event::TransactionTimeout(id) = event {
                timeouts.push(id);
            }
        }
    }

    let (first_at, first) = *refreshes
        .first()
        .expect("the allocation is refreshed at half its lifetime");
    assert_eq!(first_at, t(300));
    assert!(
        timeouts.contains(&first),
        "the unanswered Refresh times out"
    );
    assert!(
        refreshes.len() > 1,
        "after the Refresh at 300 s timed out, no new Refresh was sent before the allocation \
         expired at 600 s"
    );

    client.close()
}

/// A keep-alive Refresh that times out is reported as an event carrying its transaction id and
/// the allocation it was refreshing, so a caller can tell which relay is at risk.
#[test]
fn test_timed_out_allocation_refresh_is_reported_with_its_transaction_id() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);
    let (mut client, relayed_addr, _peer) = client_with_bound_channel(t(0))?;

    // Drive the timers through the first Refresh at 300 s and its timeout, answering nothing.
    let mut first_refresh = None;
    let mut failures = vec![];
    while let Some(deadline) = client.poll_timeout() {
        if deadline >= t(320) {
            break;
        }
        client.handle_timeout(deadline)?;
        for msg in drain_requests(&mut client) {
            if msg.typ.method == METHOD_REFRESH && first_refresh.is_none() {
                first_refresh = Some(msg.transaction_id);
            }
        }
        while let Some(event) = client.poll_event() {
            if let Event::RefreshAllocationError(id, relayed, err) = event {
                failures.push((id, relayed, err));
            }
        }
    }

    let first_refresh = first_refresh.expect("the allocation is refreshed at half its lifetime");
    let (id, relayed, err) = failures
        .first()
        .expect("the timed-out Refresh is reported as RefreshAllocationError");
    assert_eq!(*id, first_refresh);
    assert_eq!(*relayed, relayed_addr);
    assert_eq!(*err, Error::ErrTimeout);

    client.close()
}

/// A timer-driven permission refresh that times out is tried again before the next scheduled
/// refresh, and is reported as an event.
///
/// Permissions last 300 s and are refreshed every 120 s. Waiting the full interval after a lost
/// refresh leaves one more chance before the permission expires and the server drops the peer's
/// traffic.
#[test]
fn test_timed_out_permission_refresh_is_retried_and_reported() -> Result<()> {
    let base = Instant::now();
    let t = |secs| base + Duration::from_secs(secs);
    let (mut client, relayed_addr, _peer) = client_with_bound_channel(t(0))?;

    let mut refreshes = vec![];
    let mut failures = vec![];
    while let Some(deadline) = client.poll_timeout() {
        if deadline >= t(240) {
            break;
        }
        client.handle_timeout(deadline)?;
        for msg in drain_requests(&mut client) {
            if msg.typ.method == METHOD_CREATE_PERMISSION
                && !refreshes.iter().any(|(_, id)| *id == msg.transaction_id)
            {
                refreshes.push((deadline, msg.transaction_id));
            }
        }
        while let Some(event) = client.poll_event() {
            if let Event::RefreshPermissionsError(id, relayed, err) = event {
                failures.push((id, relayed, err));
            }
        }
    }

    let (first_at, first) = *refreshes
        .first()
        .expect("permissions are refreshed every 120 s");
    assert_eq!(first_at, t(120));
    assert!(
        refreshes.len() > 1,
        "after the permission refresh at 120 s timed out, it wasn't tried again before 240 s"
    );
    let (id, relayed, err) = failures
        .first()
        .expect("the timed-out refresh is reported as RefreshPermissionsError");
    assert_eq!(*id, first);
    assert_eq!(*relayed, relayed_addr);
    assert_eq!(*err, Error::ErrTimeout);

    client.close()
}

/// The authenticated retry after a 401 is a new transaction, and RFC 8489 §6 wants every new
/// transaction under a fresh, cryptographically random 96-bit id. It used to go out under the
/// anonymous request's id with its last byte bumped — predictable, and the only reason
/// `allocate()` had to foretell its own retry. The retry is random now and the client remembers
/// which allocation it belongs to, so a response, an error and a timeout to the retry still
/// name the id [`Client::allocate`] returned: what a caller matches on never changes.
#[test]
fn test_the_authenticated_retry_carries_a_fresh_id_and_reports_under_the_one_allocate_returned()
-> Result<()> {
    use stun::error_code::{CODE_FORBIDDEN, CODE_UNAUTHORIZED};

    #[derive(Debug, Clone, Copy)]
    enum Answer {
        Success,
        Error,
        Nothing,
    }
    for answer in [Answer::Success, Answer::Error, Answer::Nothing] {
        let start = Instant::now();
        let local_addr: SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:3478".parse().unwrap();
        let mut client = Client::new(
            ClientConfig {
                turn_serv_addr: server_addr.to_string(),
                local_addr,
                transport_protocol: TransportProtocol::UDP,
                username: "user".to_owned(),
                password: "pass".to_owned(),
                ..Default::default()
            },
            test_crypto_provider(),
        )?;
        let from_server = |message: &Message| TransportMessage {
            now: start,
            transport: TransportContext {
                local_addr,
                peer_addr: server_addr,
                transport_protocol: TransportProtocol::UDP,
                ecn: None,
            },
            message: BytesMut::from(&message.raw[..]),
        };
        let decode = |transmit: TransportMessage<BytesMut>| -> Result<Message> {
            let mut sent = Message::new();
            sent.raw = transmit.message.to_vec();
            sent.decode()?;
            Ok(sent)
        };

        let tid = client.allocate(start)?;
        let anonymous = decode(
            client
                .poll_write()
                .expect("the anonymous Allocate goes out"),
        )?;

        // The server wants credentials.
        let mut challenge = Message::new();
        challenge.build(&[
            Box::new(anonymous.transaction_id),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
            Box::new(ErrorCodeAttribute {
                code: CODE_UNAUTHORIZED,
                reason: b"Unauthorized".to_vec(),
            }),
            Box::new(Nonce::new(ATTR_NONCE, "nonce".to_owned())),
            Box::new(Realm::new(ATTR_REALM, "realm".to_owned())),
            Box::new(FINGERPRINT),
        ])?;
        client.handle_read(from_server(&challenge))?;

        let retry = decode(
            client
                .poll_write()
                .expect("the authenticated retry goes out"),
        )?;
        assert!(
            retry.contains(ATTR_MESSAGE_INTEGRITY) && retry.contains(ATTR_NONCE),
            "{answer:?}: the retry is the authenticated Allocate"
        );
        assert_ne!(
            retry.transaction_id, anonymous.transaction_id,
            "{answer:?}: a new transaction, a new id"
        );
        assert_ne!(
            retry.transaction_id.0[..TRANSACTION_ID_SIZE - 1],
            anonymous.transaction_id.0[..TRANSACTION_ID_SIZE - 1],
            "{answer:?}: a fresh random id, not the anonymous one with its last byte bumped"
        );

        // Whatever becomes of the retry is reported under the id the caller holds.
        let reported = match answer {
            Answer::Success => {
                let mut success = Message::new();
                success.build(&[
                    Box::new(retry.transaction_id),
                    Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
                    Box::new(RelayedAddress {
                        ip: "127.0.0.1".parse().unwrap(),
                        port: 40000,
                    }),
                    Box::new(Lifetime(Duration::from_secs(600))),
                    Box::new(MessageIntegrity::new_long_term_integrity_with_provider(
                        "user".to_owned(),
                        "realm".to_owned(),
                        "pass".to_owned(),
                        test_crypto_provider().crypto(),
                    )?),
                    Box::new(FINGERPRINT),
                ])?;
                client.handle_read(from_server(&success))?;
                match client.poll_event() {
                    Some(Event::AllocateResponse(id, _)) => id,
                    other => panic!("{answer:?}: expected AllocateResponse, got {other:?}"),
                }
            }
            Answer::Error => {
                let mut refusal = Message::new();
                refusal.build(&[
                    Box::new(retry.transaction_id),
                    Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
                    Box::new(ErrorCodeAttribute {
                        code: CODE_FORBIDDEN,
                        reason: b"Forbidden".to_vec(),
                    }),
                    Box::new(FINGERPRINT),
                ])?;
                client.handle_read(from_server(&refusal))?;
                match client.poll_event() {
                    Some(Event::AllocateError(id, _)) => id,
                    other => panic!("{answer:?}: expected AllocateError, got {other:?}"),
                }
            }
            Answer::Nothing => {
                let mut timed_out = None;
                while let Some(deadline) = client.poll_timeout() {
                    client.handle_timeout(deadline)?;
                    while client.poll_write().is_some() {}
                    while let Some(event) = client.poll_event() {
                        if let Event::TransactionTimeout(id) = event {
                            timed_out = Some(id);
                        }
                    }
                }
                timed_out.expect("a retry nobody answers times out")
            }
        };
        assert_eq!(
            reported, tid,
            "{answer:?}: the event must name the allocation its caller knows"
        );
    }
    Ok(())
}

const TURN_SERVER: &str = "192.0.2.1:3478";
const STUN_SERVER: &str = "192.0.2.2:3478";
const STRANGER: &str = "192.0.2.3:3478";
const RELAYED: &str = "192.0.2.1:50000";
const PEER: &str = "198.51.100.1:6000";

fn addr(addr: &str) -> SocketAddr {
    addr.parse().unwrap()
}

/// A client, and what its servers, or others, send to it.
struct TestClient {
    now: Instant,
    client: Client,
}

impl TestClient {
    fn new() -> Result<Self> {
        let client = Client::new(
            ClientConfig {
                stun_serv_addr: STUN_SERVER.to_owned(),
                turn_serv_addr: TURN_SERVER.to_owned(),
                local_addr: addr("192.0.2.9:50000"),
                username: "user".to_owned(),
                password: "pass".to_owned(),
                ..Default::default()
            },
            test_crypto_provider(),
        )?;
        Ok(Self {
            now: Instant::now(),
            client,
        })
    }

    /// With an allocation, a permission for `PEER` and a channel bound to it.
    fn established() -> Result<Self> {
        let mut test = Self::new()?;
        test.client.allocate(test.now)?;
        test.challenge()?;
        for _ in 0..3 {
            // Allocate, CreatePermission and ChannelBind
            let request = test.request();
            test.receive(TURN_SERVER, &genuine(&request))?;
            match request.typ.method {
                METHOD_ALLOCATE => {
                    let mut relay = test.client.relay(addr(RELAYED))?;
                    relay.create_permission(test.now, addr(PEER))?;
                }
                METHOD_CREATE_PERMISSION => {
                    let mut relay = test.client.relay(addr(RELAYED))?;
                    relay.send_to(test.now, b"binds a channel", addr(PEER))?;
                }
                _ => {}
            }
        }
        while test.client.poll_write().is_some() {}
        while test.client.poll_event().is_some() {}
        assert_eq!(test.client.tr_map.size(), 0);
        Ok(test)
    }

    /// Answers the anonymous Allocate.
    fn challenge(&mut self) -> Result<()> {
        let request = self.request();
        let mut challenge = Message::new();
        challenge.build(&[
            Box::new(request.transaction_id),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
            Box::new(ErrorCodeAttribute {
                code: stun::error_code::CODE_UNAUTHORIZED,
                reason: vec![],
            }),
            Box::new(Nonce::new(ATTR_NONCE, "nonce".to_owned())),
            Box::new(Realm::new(ATTR_REALM, "realm".to_owned())),
        ])?;
        self.receive(TURN_SERVER, &challenge.raw)
    }

    /// The next request the client sends.
    fn request(&mut self) -> Message {
        while let Some(transmit) = self.client.poll_write() {
            let mut message = Message::new();
            message.raw = transmit.message.to_vec();
            if message.decode().is_ok() && message.typ.class == CLASS_REQUEST {
                return message;
            }
        }
        panic!("no request was sent");
    }

    fn receive(&mut self, from: &str, data: &[u8]) -> Result<()> {
        self.client.handle_read(TransportMessage {
            now: self.now,
            transport: TransportContext {
                local_addr: self.client.local_addr,
                peer_addr: addr(from),
                transport_protocol: TransportProtocol::UDP,
                ecn: None,
            },
            message: BytesMut::from(data),
        })
    }

    /// Everything a forged response could have changed.
    fn state(&mut self) -> String {
        let relays: Vec<_> = self
            .client
            .relays
            .iter()
            .map(|(relayed, relay)| (*relayed, relay.lifetime, relay.nonce.text.clone()))
            .collect();
        let binding = self.client.binding_mgr.find_by_addr(&addr(PEER)).copied();
        format!("{:?} {relays:?} {binding:?}", self.client.poll_event())
    }
}

/// The attributes of a successful response to `request`.
fn granted(request: &Message, relayed: &str, lifetime: u64) -> Vec<Box<dyn Setter>> {
    let mut attributes: Vec<Box<dyn Setter>> = vec![
        Box::new(request.transaction_id),
        Box::new(MessageType::new(request.typ.method, CLASS_SUCCESS_RESPONSE)),
    ];
    if request.typ.method == METHOD_ALLOCATE {
        attributes.push(Box::new(RelayedAddress {
            ip: addr(relayed).ip(),
            port: addr(relayed).port(),
        }));
    }
    if matches!(request.typ.method, METHOD_ALLOCATE | METHOD_REFRESH) {
        attributes.push(Box::new(Lifetime(Duration::from_secs(lifetime))));
    }
    attributes
}

fn build(attributes: &[Box<dyn Setter>], password: Option<&str>) -> Vec<u8> {
    let provider = test_crypto_provider();
    let mut message = Message::new();
    message.build(attributes).unwrap();
    if let Some(password) = password {
        MessageIntegrity::new_long_term_integrity_with_provider(
            "user".to_owned(),
            "realm".to_owned(),
            password.to_owned(),
            provider.crypto(),
        )
        .unwrap()
        .add_to(&mut message)
        .unwrap();
    }
    FINGERPRINT.add_to(&mut message).unwrap();
    message.raw
}

fn genuine(request: &Message) -> Vec<u8> {
    build(&granted(request, RELAYED, 600), Some("pass"))
}

/// Starts the request of each kind that is signed.
fn signed_requests() -> Result<Vec<(TestClient, Message)>> {
    let mut requests = vec![];
    for method in [
        METHOD_ALLOCATE,
        METHOD_REFRESH,
        METHOD_CREATE_PERMISSION,
        METHOD_CHANNEL_BIND,
    ] {
        let mut test = if method == METHOD_ALLOCATE {
            let mut test = TestClient::new()?;
            test.client.allocate(test.now)?;
            test.challenge()?;
            test
        } else {
            TestClient::established()?
        };
        let now = test.now;
        match method {
            METHOD_REFRESH => test.client.refresh_allocations(now)?,
            METHOD_CREATE_PERMISSION => {
                let mut relay = test.client.relay(addr(RELAYED))?;
                relay.create_permission(now, addr("198.51.100.2:6000"))?;
            }
            METHOD_CHANNEL_BIND => {
                // Overdue, so it is refreshed.
                let mut relay = test.client.relay(addr(RELAYED))?;
                relay.send_to(now + Duration::from_secs(301), b"", addr(PEER))?;
            }
            _ => {}
        }
        let request = test.request();
        assert_eq!(request.typ.method, method);
        assert!(request.contains(ATTR_MESSAGE_INTEGRITY));
        requests.push((test, request));
    }
    Ok(requests)
}

/// A response that grants something is only believed if it is signed with the key of the request.
/// A forged one leaves the transaction waiting for the genuine one.
#[test]
fn test_forged_success_responses_are_discarded() -> Result<()> {
    for (mut test, request) in signed_requests()? {
        let method = request.typ.method;
        let before = test.state();

        let forged = |lifetime| granted(&request, "203.0.113.1:1", lifetime);
        let mut altered = build(&forged(600), Some("pass"));
        altered[MESSAGE_HEADER_SIZE + 5] ^= 1;
        let mut binding = forged(600);
        binding[1] = Box::new(BINDING_SUCCESS);
        binding.push(Box::new(XorMappedAddress {
            ip: addr("203.0.113.1:1").ip(),
            port: 1,
        }));
        let mut binding_error = forged(600);
        binding_error[1] = Box::new(MessageType::new(METHOD_BINDING, CLASS_ERROR_RESPONSE));
        for (name, forged) in [
            ("unsigned", build(&forged(600), None)),
            ("unsigned, lifetime 0", build(&forged(0), None)),
            ("signed with another key", build(&forged(600), Some("word"))),
            ("altered", altered),
            ("of another method", build(&binding, None)),
            ("of another method, signed", build(&binding, Some("pass"))),
            ("error of another method", build(&binding_error, None)),
        ] {
            test.receive(TURN_SERVER, &forged)?;
            assert_eq!(test.state(), before, "{method}: {name}");
            assert!(
                test.client.has_transaction(&request.transaction_id),
                "{method}: {name}"
            );
        }

        test.receive(TURN_SERVER, &genuine(&request))?;
        assert!(!test.client.has_transaction(&request.transaction_id));
        match method {
            METHOD_ALLOCATE => assert!(matches!(
                test.client.poll_event(),
                Some(Event::AllocateResponse(_, relayed)) if relayed == addr(RELAYED)
            )),
            METHOD_CREATE_PERMISSION => assert!(matches!(
                test.client.poll_event(),
                Some(Event::CreatePermissionResponse(..))
            )),
            METHOD_CHANNEL_BIND => assert_eq!(
                test.client
                    .binding_mgr
                    .find_by_addr(&addr(PEER))
                    .map(Binding::state),
                Some(BindingState::Ready)
            ),
            _ => assert!(test.client.relays.contains_key(&addr(RELAYED))),
        }
    }
    Ok(())
}

/// Servers can't sign all of their errors. One that is signed has to be signed right, though.
#[test]
fn test_error_responses_may_be_unsigned() -> Result<()> {
    for (case, password, accepted) in [
        ("unsigned", None, true),
        ("signed with the key", Some("pass"), true),
        ("signed with another key", Some("word"), false),
    ] {
        for (mut test, request) in signed_requests()? {
            let error = build(
                &[
                    Box::new(request.transaction_id),
                    Box::new(MessageType::new(request.typ.method, CLASS_ERROR_RESPONSE)),
                    Box::new(ErrorCodeAttribute {
                        code: stun::error_code::CODE_FORBIDDEN,
                        reason: vec![],
                    }),
                ],
                password,
            );
            // A refresh that fails is an error of handle_read as well.
            let _ = test.receive(TURN_SERVER, &error);
            assert_eq!(
                !test.client.has_transaction(&request.transaction_id),
                accepted,
                "{} {case}",
                request.typ.method
            );
        }
    }
    Ok(())
}

/// Attributes after MESSAGE-INTEGRITY aren't covered by it, and have to be ignored.
#[test]
fn test_attributes_after_the_integrity_are_ignored() -> Result<()> {
    let mut test = TestClient::new()?;
    test.client.allocate(test.now)?;
    test.challenge()?;
    let request = test.request();

    // Without a relayed address, until somebody adds one.
    let mut attributes = granted(&request, RELAYED, 600);
    attributes.remove(2);
    let mut message = Message::new();
    message.raw = build(&attributes, Some("pass"));
    message.decode()?;
    RelayedAddress {
        ip: addr("203.0.113.1:1").ip(),
        port: 1,
    }
    .add_to(&mut message)?;

    assert!(test.receive(TURN_SERVER, &message.raw).is_err());
    assert!(test.client.relays.is_empty());
    assert!(test.client.poll_event().is_none());
    Ok(())
}

/// A request that was signed before the credentials were replaced is answered with the key it was
/// signed with.
#[test]
fn test_response_to_a_request_signed_with_replaced_credentials() -> Result<()> {
    let mut test = TestClient::established()?;
    test.client.refresh_allocations(test.now)?;
    let request = test.request();
    let replaced = fresh_password();
    test.client
        .update_credentials("user".to_owned(), replaced.clone())?;

    let response = granted(&request, RELAYED, 300);
    test.receive(TURN_SERVER, &build(&response, Some(&replaced)))?;
    assert!(test.client.has_transaction(&request.transaction_id));
    test.receive(TURN_SERVER, &build(&response, Some("pass")))?;
    assert!(!test.client.has_transaction(&request.transaction_id));
    assert_eq!(
        test.client.relays[&addr(RELAYED)].lifetime,
        Duration::from_secs(300)
    );

    test.client.refresh_allocations(test.now)?;
    let request = test.request();
    let response = granted(&request, RELAYED, 300);
    test.receive(TURN_SERVER, &build(&response, Some(&replaced)))?;
    assert!(!test.client.has_transaction(&request.transaction_id));
    Ok(())
}

/// Relayed data isn't authenticated, so only the TURN server is believed to relay any.
#[test]
fn test_relayed_data_is_only_accepted_from_the_turn_server() -> Result<()> {
    let mut test = TestClient::established()?;
    let indication = build(
        &[
            Box::new(TransactionId::new()),
            Box::new(MessageType::new(METHOD_DATA, CLASS_INDICATION)),
            Box::new(PeerAddress {
                ip: addr(PEER).ip(),
                port: addr(PEER).port(),
            }),
            Box::new(Data(b"hello".to_vec())),
        ],
        None,
    );
    let number = test
        .client
        .binding_mgr
        .find_by_addr(&addr(PEER))
        .unwrap()
        .number;
    let mut channel_data = ChannelData {
        number: ChannelNumber(number),
        data: b"hello".to_vec(),
        ..Default::default()
    };
    channel_data.encode();

    for data in [&indication, &channel_data.raw] {
        for (from, accepted) in [
            (STRANGER, false),
            (STUN_SERVER, false),
            ("192.0.2.1:3479", false),
            (TURN_SERVER, true),
            // as a dual-stack socket reports it
            ("[::ffff:192.0.2.1]:3478", true),
        ] {
            test.receive(from, data)?;
            match test.client.poll_event() {
                Some(Event::DataIndicationOrChannelData(_, peer, data)) => {
                    assert!(accepted, "from {from}");
                    assert_eq!((peer, &data[..]), (addr(PEER), &b"hello"[..]));
                }
                other => assert!(!accepted && other.is_none(), "from {from}: {other:?}"),
            }
        }
    }
    Ok(())
}

/// A multi-homed server may answer from another address. Once it has proved to be the server by
/// signing a response, what it relays from there is accepted as well.
#[test]
fn test_server_may_answer_from_another_address() -> Result<()> {
    const ALIAS: &str = "192.0.2.5:3478";
    let indication = build(
        &[
            Box::new(TransactionId::new()),
            Box::new(MessageType::new(METHOD_DATA, CLASS_INDICATION)),
            Box::new(PeerAddress {
                ip: addr(PEER).ip(),
                port: addr(PEER).port(),
            }),
            Box::new(Data(b"hello".to_vec())),
        ],
        None,
    );
    for (mut test, request) in signed_requests()? {
        let relays = |test: &mut TestClient, from| -> Result<bool> {
            while test.client.poll_event().is_some() {}
            test.receive(from, &indication)?;
            Ok(test.client.poll_event().is_some())
        };
        let tid = request.transaction_id;

        // Neither a forged response, nor an unsigned error, is a proof.
        test.receive(STRANGER, &build(&granted(&request, RELAYED, 600), None))?;
        test.receive(
            STRANGER,
            &build(&granted(&request, RELAYED, 600), Some("word")),
        )?;
        assert!(test.client.has_transaction(&tid));
        assert!(!relays(&mut test, STRANGER)?);

        assert!(!relays(&mut test, ALIAS)?);
        test.receive(ALIAS, &genuine(&request))?;
        assert!(!test.client.has_transaction(&tid));
        assert!(relays(&mut test, ALIAS)?);
        assert!(relays(&mut test, TURN_SERVER)?);
        assert!(!relays(&mut test, STRANGER)?);

        // Nor is a repetition of the response.
        test.receive(STRANGER, &genuine(&request))?;
        assert!(!relays(&mut test, STRANGER)?);
    }

    let (mut test, request) = signed_requests()?.swap_remove(1);
    let error = build(
        &[
            Box::new(request.transaction_id),
            Box::new(MessageType::new(request.typ.method, CLASS_ERROR_RESPONSE)),
            Box::new(ErrorCodeAttribute {
                code: stun::error_code::CODE_STALE_NONCE,
                reason: vec![],
            }),
        ],
        None,
    );
    test.receive(STRANGER, &error)?;
    test.receive(STRANGER, &indication)?;
    assert!(test.client.poll_event().is_none());
    Ok(())
}

/// A response to a request that isn't signed isn't either.
#[test]
fn test_unsigned_responses_need_the_transaction() -> Result<()> {
    let mut test = TestClient::new()?;
    let tid = test.client.send_binding_request(test.now)?;
    let binding = |tid| {
        build(
            &[
                Box::new(tid),
                Box::new(BINDING_SUCCESS),
                Box::new(XorMappedAddress {
                    ip: addr("203.0.113.1:1").ip(),
                    port: 1,
                }),
            ],
            None,
        )
    };
    test.receive(STUN_SERVER, &binding(TransactionId::new()))?;
    assert!(test.client.poll_event().is_none());
    test.receive(STUN_SERVER, &binding(tid))?;
    assert!(matches!(
        test.client.poll_event(),
        Some(Event::BindingResponse(id, _)) if id == tid
    ));
    Ok(())
}

/// What a stranger sends is not even an error, which its sender could cause at will.
#[test]
fn test_messages_from_strangers_are_silently_discarded() -> Result<()> {
    let mut test = TestClient::established()?;
    let mut malformed = build(&[Box::new(BINDING_REQUEST)], None);
    malformed.pop();
    let request = build(&[Box::new(BINDING_REQUEST)], None);
    for data in [&malformed[..], &request, &[0x4f, 0xff, 0, 1, 0, 0, 0, 0]] {
        assert_eq!(test.receive(STRANGER, data), Ok(()));
        assert!(test.receive(TURN_SERVER, data).is_err());
    }
    assert!(test.client.poll_event().is_none());

    // Who was asked something is no stranger.
    assert_eq!(test.receive(STUN_SERVER, &malformed), Ok(()));
    test.client.send_binding_request(test.now)?;
    assert!(test.receive(STUN_SERVER, &malformed).is_err());
    Ok(())
}

/// A random source that counts up and records every fill it serves, and fails once told to, over
/// the built-in provider's primitives: which bytes on the wire the client drew from its provider.
#[derive(Default)]
struct RecordingRandom {
    counter: std::sync::Mutex<u8>,
    fills: std::sync::Mutex<Vec<Vec<u8>>>,
    failing: std::sync::atomic::AtomicBool,
}

impl crypto::RTCRandom for RecordingRandom {
    fn fill(&self, output: &mut [u8]) -> std::result::Result<(), crypto::CryptoError> {
        if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crypto::CryptoError::RandomnessFailed);
        }
        let mut counter = self.counter.lock().unwrap();
        for byte in output.iter_mut() {
            *byte = *counter;
            *counter = counter.wrapping_add(1);
        }
        self.fills.lock().unwrap().push(output.to_vec());
        Ok(())
    }
}

struct RecordingProvider {
    inner: Arc<dyn RTCCryptoProvider>,
    random: RecordingRandom,
}

impl RecordingProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: test_crypto_provider(),
            random: RecordingRandom::default(),
        })
    }

    fn fills(&self) -> Vec<Vec<u8>> {
        self.random.fills.lock().unwrap().clone()
    }

    fn fail(&self) {
        self.random
            .failing
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl RTCCryptoProvider for RecordingProvider {
    fn name(&self) -> &'static str {
        "recording"
    }

    fn crypto(&self) -> &dyn crypto::RTCCrypto {
        self.inner.crypto()
    }

    fn random(&self) -> &dyn crypto::RTCRandom {
        &self.random
    }
}

fn recording_client(provider: &Arc<RecordingProvider>, software: &str) -> Result<Client> {
    Client::new(
        ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: "127.0.0.1:3478".to_owned(),
            local_addr: "127.0.0.1:40000".parse().unwrap(),
            transport_protocol: TransportProtocol::UDP,
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: "realm".to_owned(),
            software: software.to_owned(),
            rto_in_ms: 0,
            allocation_refresh_interval_cap: None,
        },
        provider.clone(),
    )
}

/// The next datagram the client sends, decoded.
fn next_sent(client: &mut Client) -> Message {
    let transmit = client.poll_write().expect("the client sends a message");
    let mut msg = Message::new();
    msg.raw = transmit.message.to_vec();
    msg.decode().expect("the client sends a STUN message");
    msg
}

/// Asserts that `msg` is a `method` message whose transaction id is the provider's fill number
/// `draw`, and that the provider has served no fill after it.
fn assert_drawn_from_provider(
    provider: &RecordingProvider,
    draw: usize,
    msg: &Message,
    method: Method,
) {
    let fills = provider.fills();
    assert_eq!(msg.typ.method, method);
    assert!(
        fills.len() > draw,
        "{method} drew its transaction id from the provider"
    );
    assert_eq!(
        fills[draw][..],
        msg.transaction_id.0[..],
        "the {method} transaction id is the provider's draw"
    );
}

fn seed_relay(client: &mut Client, relayed_addr: RelayedAddr) {
    client.relays.insert(
        relayed_addr,
        RelayState::new(
            Instant::now(),
            relayed_addr,
            vec![0u8; 16],
            Nonce::new(ATTR_NONCE, "nonce".to_owned()),
            Duration::from_secs(600),
            None,
        ),
    );
}

/// Every request and indication the client originates takes its transaction id from the crypto
/// provider it was given, never from `rand`: binding requests with and without SOFTWARE, the
/// allocation and its authenticated retry, and a relay's permission, refresh, channel binding and
/// send indication.
#[test]
fn test_transaction_ids_are_drawn_from_the_provider() -> Result<()> {
    let provider = RecordingProvider::new();
    let server: SocketAddr = "127.0.0.1:3478".parse().unwrap();
    let now = Instant::now();

    for software in ["TEST SOFTWARE", ""] {
        let mut client = recording_client(&provider, software)?;
        let drawn = provider.fills().len();
        let tid = client.send_binding_request_to(now, server)?;
        let msg = next_sent(&mut client);
        assert_drawn_from_provider(&provider, drawn, &msg, METHOD_BINDING);
        assert_eq!(provider.fills().len(), drawn + 1, "one draw");
        assert_eq!(tid, msg.transaction_id);
        client.close()?;
    }

    let mut client = recording_client(&provider, "TEST SOFTWARE")?;
    let drawn = provider.fills().len();
    let tid = client.allocate(now)?;
    let msg = next_sent(&mut client);
    assert_drawn_from_provider(&provider, drawn, &msg, METHOD_ALLOCATE);
    assert_eq!(provider.fills().len(), drawn + 1, "one draw");
    assert_eq!(tid, msg.transaction_id);

    // The authenticated retry after a 401 is a transaction of its own, under an id of its own.
    let mut challenge = Message::new();
    challenge.build(&[
        Box::new(tid),
        Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
        Box::new(ErrorCodeAttribute {
            code: stun::error_code::CODE_UNAUTHORIZED,
            reason: b"Unauthorized".to_vec(),
        }),
        Box::new(Nonce::new(ATTR_NONCE, "nonce".to_owned())),
        Box::new(Realm::new(ATTR_REALM, "realm".to_owned())),
    ])?;
    let drawn = provider.fills().len();
    client.handle_read(TransportMessage {
        now,
        transport: TransportContext {
            local_addr: "127.0.0.1:40000".parse().unwrap(),
            peer_addr: server,
            transport_protocol: TransportProtocol::UDP,
            ecn: None,
        },
        message: BytesMut::from(&challenge.raw[..]),
    })?;
    let retry = next_sent(&mut client);
    assert_drawn_from_provider(&provider, drawn, &retry, METHOD_ALLOCATE);
    assert_eq!(provider.fills().len(), drawn + 1, "one draw");

    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    let peer: SocketAddr = "127.0.0.1:60000".parse().unwrap();
    seed_relay(&mut client, relayed_addr);

    let drawn = provider.fills().len();
    let tid = client
        .relay(relayed_addr)?
        .create_permission(now, peer)?
        .expect("a new peer needs a permission");
    let msg = next_sent(&mut client);
    assert_drawn_from_provider(&provider, drawn, &msg, METHOD_CREATE_PERMISSION);
    assert_eq!(provider.fills().len(), drawn + 1, "one draw");
    assert_eq!(tid, msg.transaction_id);

    // Signed with the relay's key, as a success response to a signed request has to be.
    let mut response = Message::new();
    response.build(&[
        Box::new(tid),
        Box::new(MessageType::new(
            METHOD_CREATE_PERMISSION,
            CLASS_SUCCESS_RESPONSE,
        )),
        Box::new(MessageIntegrity::new_raw_integrity_with_provider(
            vec![0u8; 16],
            provider.crypto(),
        )),
    ])?;
    client.handle_read(TransportMessage {
        now,
        transport: TransportContext {
            local_addr: "127.0.0.1:40000".parse().unwrap(),
            peer_addr: server,
            transport_protocol: TransportProtocol::UDP,
            ecn: None,
        },
        message: BytesMut::from(&response.raw[..]),
    })?;

    let drawn = provider.fills().len();
    client
        .relay(relayed_addr)?
        .refresh_allocation(now, Duration::from_secs(600))?;
    let msg = next_sent(&mut client);
    assert_drawn_from_provider(&provider, drawn, &msg, METHOD_REFRESH);
    assert_eq!(provider.fills().len(), drawn + 1, "one draw");

    // The first datagram to a permitted peer binds a channel and goes out as a send indication.
    let drawn = provider.fills().len();
    client.relay(relayed_addr)?.send_to(now, b"payload", peer)?;
    let channel_bind = next_sent(&mut client);
    assert_drawn_from_provider(&provider, drawn, &channel_bind, METHOD_CHANNEL_BIND);
    let indication = next_sent(&mut client);
    assert_drawn_from_provider(&provider, drawn + 1, &indication, METHOD_SEND);
    assert_eq!(provider.fills().len(), drawn + 2, "one draw for each");

    client.close()
}

/// A provider that cannot produce random bytes fails the request with a crypto error, and
/// nothing goes on the wire.
#[test]
fn test_a_failing_provider_sends_nothing() -> Result<()> {
    let provider = RecordingProvider::new();
    let mut client = recording_client(&provider, "TEST SOFTWARE")?;
    let relayed_addr: RelayedAddr = "127.0.0.1:50000".parse().unwrap();
    seed_relay(&mut client, relayed_addr);
    provider.fail();
    let now = Instant::now();

    assert!(matches!(
        client.send_binding_request_to(now, "127.0.0.1:3478".parse().unwrap()),
        Err(Error::Crypto(_))
    ));
    assert!(matches!(client.allocate(now), Err(Error::Crypto(_))));
    assert!(matches!(
        client
            .relay(relayed_addr)?
            .create_permission(now, "127.0.0.1:60000".parse().unwrap()),
        Err(Error::Crypto(_))
    ));
    assert!(client.poll_write().is_none(), "nothing was sent");

    Ok(())
}
