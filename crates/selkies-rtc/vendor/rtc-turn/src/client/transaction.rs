use bytes::BytesMut;
use log::trace;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::ops::Add;
use std::time::{Duration, Instant};

use stun::message::*;

use crate::client::{Event, RelayedAddr};
use crypto::RTCRandom;
use shared::error::{Error, Result};
use shared::{TransportContext, TransportMessage, TransportProtocol};
use stun::textattrs::TextAttribute;

/// Sets a fresh STUN transaction ID drawn from the client's random provider.
///
/// [`TransactionId::new`] draws from `rand`. The client owns a [`crypto::RTCCryptoProvider`],
/// so its requests and indications take their IDs from the same source as its other
/// unpredictable values. A failing source fails the `Message::build` this setter is applied in.
pub(crate) struct RandomTransactionId<'a>(pub(crate) &'a dyn RTCRandom);

impl Setter for RandomTransactionId<'_> {
    fn add_to(&self, m: &mut Message) -> Result<()> {
        let mut id = TransactionId::default();
        self.0
            .fill(&mut id.0)
            .map_err(|error| Error::Crypto(error.to_string()))?;
        id.add_to(m)
    }
}

const MAX_RTX_INTERVAL_IN_MS: u64 = 1600;
const MAX_RTX_COUNT: u16 = 7; // total 7 requests (Rc)
/// Ti (RFC 8489 §6.2.2): over a reliable transport a request is sent once, and
/// this is how long the client waits for its answer.
const RELIABLE_TRANSACTION_TIMEOUT: Duration = Duration::from_millis(39_500);

pub(crate) enum TransactionType {
    BindingRequest,
    /// The anonymous Allocate, under the id [`Client::allocate`](crate::client::Client::allocate)
    /// hands its caller.
    AllocateAttempt,
    /// The authenticated retry after a 401. It is a new transaction under a fresh id (RFC 8489
    /// §6), so it remembers which allocation it belongs to: `allocation` is the id `allocate()`
    /// returned, and every event about this request names it, not the id on the wire.
    AllocateRequest {
        nonce: TextAttribute,
        allocation: TransactionId,
    },
    CreatePermissionRequest(RelayedAddr, Option<SocketAddr>, StaleNonceRetry),
    /// The allocation, and the lifetime the request asked for: zero when it is a `close()`.
    RefreshRequest(RelayedAddr, Duration, StaleNonceRetry),
    ChannelBindRequest(RelayedAddr, SocketAddr, StaleNonceRetry),
}

/// What a request sent again after a 438 (Stale Nonce) carries over from the first one.
///
/// RFC 8489 §9.2.5 has the client retry a request rejected with 438 using the nonce in the
/// rejection. The retry is a new transaction with a new id, but it is still the request the
/// caller made: anything reported about it names `first_id`, the id the caller was handed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StaleNonceRetry {
    pub(crate) first_id: TransactionId,
    /// How many times this request has already been rejected with 438.
    pub(crate) rejections: u16,
}

impl StaleNonceRetry {
    /// A request on its first attempt, sent under `id`.
    pub(crate) fn first(id: TransactionId) -> Self {
        Self {
            first_id: id,
            rejections: 0,
        }
    }

    /// The same request, sent again after one more 438.
    pub(crate) fn rejected(self) -> Self {
        Self {
            first_id: self.first_id,
            rejections: self.rejections + 1,
        }
    }
}

impl TransactionType {
    /// The method of the request, which its response has to have too.
    pub(crate) fn method(&self) -> Method {
        match self {
            TransactionType::BindingRequest => METHOD_BINDING,
            TransactionType::AllocateAttempt | TransactionType::AllocateRequest { .. } => {
                METHOD_ALLOCATE
            }
            TransactionType::CreatePermissionRequest(..) => METHOD_CREATE_PERMISSION,
            TransactionType::RefreshRequest(..) => METHOD_REFRESH,
            TransactionType::ChannelBindRequest(..) => METHOD_CHANNEL_BIND,
        }
    }
}

// TransactionConfig is a set of config params used by NewTransaction
pub(crate) struct TransactionConfig {
    /// The instant the transaction starts, from which its first retransmit deadline is computed.
    pub(crate) now: Instant,
    pub(crate) transaction_id: TransactionId,
    pub(crate) transaction_type: TransactionType,
    pub(crate) raw: BytesMut,
    pub(crate) local_addr: SocketAddr,
    pub(crate) peer_addr: SocketAddr,
    pub(crate) transport_protocol: TransportProtocol,
    pub(crate) interval: u64,
    /// The key the request was signed with, if it was.
    pub(crate) integrity_key: Option<Vec<u8>>,
}

// Transaction represents a transaction
pub(crate) struct Transaction {
    pub(crate) transaction_id: TransactionId,
    pub(crate) transaction_type: TransactionType,
    pub(crate) raw: BytesMut,
    pub(crate) local_addr: SocketAddr,
    pub(crate) peer_addr: SocketAddr,
    pub(crate) transport_protocol: TransportProtocol,
    pub(crate) n_rtx: u16,
    pub(crate) interval: u64,
    pub(crate) timeout: Instant,
    pub(crate) transmits: VecDeque<TransportMessage<BytesMut>>,
    /// The key the request was signed with, if it was. Kept for each request, as the credentials
    /// may be replaced before it is answered.
    pub(crate) integrity_key: Option<Vec<u8>>,
}

impl Transaction {
    // NewTransaction creates a new instance of Transaction
    pub(crate) fn new(config: TransactionConfig) -> Self {
        Self {
            transaction_id: config.transaction_id,
            transaction_type: config.transaction_type,
            raw: config.raw,
            local_addr: config.local_addr,
            peer_addr: config.peer_addr,
            transport_protocol: config.transport_protocol,
            n_rtx: 0,
            interval: config.interval,
            timeout: if is_reliable(config.transport_protocol) {
                config.now.add(RELIABLE_TRANSACTION_TIMEOUT)
            } else {
                config.now.add(Duration::from_millis(config.interval))
            },
            transmits: VecDeque::new(),
            integrity_key: config.integrity_key,
        }
    }

    pub(crate) fn poll_timeout(&self) -> Option<Instant> {
        if self.retries() < MAX_RTX_COUNT {
            Some(self.timeout)
        } else {
            None
        }
    }

    pub(crate) fn handle_timeout(&mut self, now: Instant) {
        if self.retries() < MAX_RTX_COUNT && self.timeout <= now {
            if is_reliable(self.transport_protocol) {
                // One deadline and no retransmission: TCP already retransmits, and
                // repeating the request over it only sends the server duplicates.
                // Passing Ti exhausts the transaction, which reports the timeout.
                self.n_rtx = MAX_RTX_COUNT;
                return;
            }
            self.n_rtx += 1;
            self.interval *= 2;
            if self.interval > MAX_RTX_INTERVAL_IN_MS {
                self.interval = MAX_RTX_INTERVAL_IN_MS;
            }

            self.on_rtx_timeout(now);

            self.timeout = now.add(Duration::from_millis(self.interval));
        }
    }

    pub(crate) fn poll_transmit(&mut self) -> Option<TransportMessage<BytesMut>> {
        self.transmits.pop_front()
    }

    fn on_rtx_timeout(&mut self, now: Instant) {
        if self.n_rtx == MAX_RTX_COUNT {
            return;
        }

        trace!(
            "retransmitting transaction {:?} to {} (n_rtx={})",
            self.transaction_id, self.peer_addr, self.n_rtx
        );

        self.transmits.push_back(TransportMessage {
            now,
            transport: TransportContext {
                local_addr: self.local_addr,
                peer_addr: self.peer_addr,
                transport_protocol: self.transport_protocol,
                ecn: None,
            },
            message: self.raw.clone(),
        });
    }

    // retries returns the number of retransmission it has made
    pub(crate) fn retries(&self) -> u16 {
        self.n_rtx
    }
}

/// Whether the transport delivers reliably on its own, so a request must not be
/// retransmitted over it. Anything that is not UDP is a stream.
fn is_reliable(transport_protocol: TransportProtocol) -> bool {
    transport_protocol != TransportProtocol::UDP
}

/// Whether two transport addresses are the same, also if one is an IPv4-mapped IPv6 address, as a
/// dual-stack socket reports it.
pub(crate) fn same_addr(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() == b.port() && a.ip().to_canonical() == b.ip().to_canonical()
}

// TransactionMap is a thread-safe transaction map
#[derive(Default)]
pub(crate) struct TransactionMap {
    tr_map: HashMap<TransactionId, Transaction>,
    transmits: VecDeque<TransportMessage<BytesMut>>,
    events: VecDeque<Event>,
}

impl TransactionMap {
    // NewTransactionMap create a new instance of the transaction map
    pub(crate) fn new() -> TransactionMap {
        TransactionMap {
            tr_map: HashMap::new(),
            transmits: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    pub(crate) fn poll_timout(&self) -> Option<Instant> {
        let mut eto = None;
        for tr in self.tr_map.values() {
            if let Some(to) = tr.poll_timeout()
                && (eto.is_none() || to < *eto.as_ref().unwrap())
            {
                eto = Some(to);
            }
        }
        eto
    }

    /// Retransmits what is due, and removes and returns the transactions that ran out of
    /// retransmissions, so the client can undo the state that was waiting on their answers.
    pub(crate) fn handle_timeout(&mut self, now: Instant) -> Vec<Transaction> {
        let mut keys = vec![];
        for (key, tr) in self.tr_map.iter_mut() {
            tr.handle_timeout(now);
            if tr.retries() >= MAX_RTX_COUNT {
                keys.push(*key);
            }
        }

        let mut timed_out = vec![];
        for key in keys {
            let Some(tr) = self.tr_map.remove(&key) else {
                continue;
            };
            // Where the request on the wire and the one its caller knows have different ids:
            // the authenticated Allocate retry, and a request sent again after a 438 (Stale Nonce).
            let id = match &tr.transaction_type {
                TransactionType::AllocateRequest { allocation, .. } => *allocation,
                TransactionType::CreatePermissionRequest(_, _, retry)
                | TransactionType::RefreshRequest(_, _, retry)
                | TransactionType::ChannelBindRequest(_, _, retry) => retry.first_id,
                _ => key,
            };
            self.events.push_back(Event::TransactionTimeout(id));
            timed_out.push(tr);
        }
        timed_out
    }

    pub(crate) fn poll_transmit(&mut self) -> Option<TransportMessage<BytesMut>> {
        for tr in self.tr_map.values_mut() {
            while let Some(transmit) = tr.poll_transmit() {
                self.transmits.push_back(transmit);
            }
        }
        self.transmits.pop_front()
    }

    pub(crate) fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    // Insert inserts a trasaction to the map
    pub(crate) fn insert(&mut self, tid: TransactionId, tr: Transaction) -> bool {
        self.tr_map.insert(tid, tr);
        true
    }

    // Find looks up a transaction by its key
    pub(crate) fn find(&self, tid: &TransactionId) -> Option<&Transaction> {
        self.tr_map.get(tid)
    }

    /// Whether a request to `addr` is waiting for its response.
    pub(crate) fn is_waiting_for(&self, addr: SocketAddr) -> bool {
        self.tr_map.values().any(|tr| same_addr(tr.peer_addr, addr))
    }

    /// The id the caller knows of the request for `peer`'s permission on `relayed` that is waiting
    /// for its response, if there is one.
    pub(crate) fn permission_request(
        &self,
        relayed: RelayedAddr,
        peer: SocketAddr,
    ) -> Option<TransactionId> {
        self.tr_map
            .values()
            .find_map(|tr| match tr.transaction_type {
                TransactionType::CreatePermissionRequest(on, Some(of), retry)
                    if on == relayed && of == peer =>
                {
                    Some(retry.first_id)
                }
                _ => None,
            })
    }

    pub(crate) fn get(&mut self, tid: &TransactionId) -> Option<&mut Transaction> {
        self.tr_map.get_mut(tid)
    }

    // Delete deletes a transaction by its key
    pub(crate) fn delete(&mut self, tid: &TransactionId) -> Option<Transaction> {
        self.tr_map.remove(tid)
    }

    // close_and_delete_all closes and deletes all transactions
    pub(crate) fn delete_all(&mut self) {
        self.tr_map.clear();
    }

    // Size returns the length of the transaction map
    pub(crate) fn size(&self) -> usize {
        self.tr_map.len()
    }
}
