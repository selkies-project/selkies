use log::{debug, warn};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::ops::Add;
use std::time::{Duration, Instant};
use stun::attributes::*;
use stun::error_code::*;
use stun::fingerprint::*;
use stun::integrity::*;
use stun::message::*;
use stun::textattrs::*;

use super::permission::*;
use super::transaction::*;
use crate::proto;

use crate::client::binding::BindingState;
use crate::client::{Client, Event, RelayedAddr};
use shared::error::{Error, Result};

const PERM_REFRESH_INTERVAL: Duration = Duration::from_secs(120);
// https://datatracker.ietf.org/doc/html/rfc8656#name-permissions-2
// The Permission Lifetime MUST be 300 seconds (= 5 minutes).
const PERM_LIFETIME: Duration = Duration::from_secs(300);
/// How many times in a row a request may be rejected with 438 (Stale Nonce) before the client
/// stops retrying it. Each rejection carries a fresh nonce, so a well-behaved server accepts the
/// first retry; the bound only stops a server that keeps rejecting from looping the client.
pub(super) const MAX_RETRY_ATTEMPTS: u16 = 3;
/// How soon a refresh that got no answer is tried again.
///
/// The refresh timers move a full interval ahead when a refresh is sent, not when it is
/// answered. Waiting that interval after a lost refresh leaves little or no margin: at the
/// default allocation interval of half the lifetime, the next attempt lands on the moment the
/// server expires the allocation.
const REFRESH_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Smallest step the allocation-refresh timer may advance by.
///
/// The timer advances by a fixed cadence from its own previous value, which keeps the refresh
/// schedule drift-free. That only works while the step is positive. `lifetime` is assigned
/// straight from the server's LIFETIME attribute, and a refresh carrying `LIFETIME=0` — how
/// RFC 5766 deallocates, and what [`Relay::close`] sends — makes `lifetime / 2` zero. The timer
/// then freezes on an already-expired instant and `poll_timeout` reports that same instant
/// forever. A caller that treats an expired deadline as "handle it and go round again" spins
/// on it without ever reaching its socket reads, which is
/// [webrtc#862](https://github.com/webrtc-rs/webrtc/issues/862).
const MIN_ALLOC_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

fn allocation_refresh_interval(lifetime: Duration, interval_cap: Option<Duration>) -> Duration {
    let half_lifetime = lifetime / 2;
    interval_cap
        .map_or(half_lifetime, |cap| half_lifetime.min(cap))
        .max(MIN_ALLOC_REFRESH_INTERVAL)
}

// RelayState is a set of params use by Relay
pub(crate) struct RelayState {
    pub(crate) relayed_addr: RelayedAddr,
    pub(crate) long_term_integrity_key: Vec<u8>,
    pub(crate) nonce: Nonce,
    pub(crate) lifetime: Duration,
    allocation_refresh_interval_cap: Option<Duration>,
    perm_map: HashMap<SocketAddr, Permission>,
    refresh_alloc_timer: Instant,
    refresh_perms_timer: Instant,
}

impl RelayState {
    pub(super) fn new(
        now: Instant,
        relayed_addr: RelayedAddr,
        long_term_integrity_key: Vec<u8>,
        nonce: Nonce,
        lifetime: Duration,
        allocation_refresh_interval_cap: Option<Duration>,
    ) -> Self {
        debug!("initial lifetime: {} seconds", lifetime.as_secs());

        Self {
            relayed_addr,
            long_term_integrity_key,
            nonce,
            lifetime,
            allocation_refresh_interval_cap,
            perm_map: HashMap::new(),
            refresh_alloc_timer: now.add(allocation_refresh_interval(
                lifetime,
                allocation_refresh_interval_cap,
            )),
            refresh_perms_timer: now.add(PERM_REFRESH_INTERVAL),
        }
    }

    pub(super) fn set_nonce_from_msg(&mut self, msg: &Message) {
        // Update nonce
        match Nonce::get_from_as(msg, ATTR_NONCE) {
            Ok(nonce) => {
                self.nonce = nonce;
                debug!("{}: 438 (Stale Nonce), got a new nonce", msg.typ);
            }
            Err(_) => warn!("{}: 438 (Stale Nonce) without a nonce", msg.typ),
        }
    }
}

/// A borrowed handle to one live allocation on the TURN server.
///
/// Obtained from [`Client::relay`](crate::client::Client::relay). Sending to a peer requires
/// a permission for it first — see [`Self::create_permission`].
pub struct Relay<'a> {
    pub(crate) relayed_addr: RelayedAddr,
    pub(crate) client: &'a mut Client,
}

impl Relay<'_> {
    /// Asks the server to permit traffic to and from `peer_addr`.
    ///
    /// The relay silently drops data for peers with no permission, and permissions expire after
    /// five minutes unless refreshed. Returns the transaction id to match against the resulting
    /// [`Event`], that of the request still waiting for its answer where there is one, or `None`
    /// if a permission is already in place.
    ///
    /// # Errors
    ///
    /// Fails if the allocation no longer exists or the request cannot be encoded.
    pub fn create_permission(
        &mut self,
        now: Instant,
        peer_addr: SocketAddr,
    ) -> Result<Option<TransactionId>> {
        // Asked once until it is answered: a server that says nothing would otherwise have every
        // one of these repeated at each retransmission.
        let asked = self
            .client
            .tr_map
            .permission_request(self.relayed_addr, peer_addr);
        if let Some(id) = asked {
            return Ok(Some(id));
        }
        if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            relay
                .perm_map
                .entry(peer_addr)
                .or_insert_with(Permission::default);
            if let Some(perm) = relay.perm_map.get(&peer_addr)
                && perm.state() == PermState::Idle
            {
                return Ok(Some(self.create_permissions(
                    now,
                    &[peer_addr],
                    Some(peer_addr),
                    None,
                )?));
            }
            Ok(None)
        } else {
            Err(Error::ErrConnClosed)
        }
    }

    pub(crate) fn poll_timeout(&self) -> Option<Instant> {
        if let Some(relay) = self.client.relays.get(&self.relayed_addr) {
            if relay.refresh_alloc_timer < relay.refresh_perms_timer {
                Some(relay.refresh_alloc_timer)
            } else {
                Some(relay.refresh_perms_timer)
            }
        } else {
            None
        }
    }

    pub(crate) fn handle_timeout(&mut self, now: Instant) {
        let (refresh_alloc_timer, refresh_perms_timer) =
            if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
                let refresh_alloc_timer = if relay.refresh_alloc_timer <= now {
                    // Floored so the timer always moves. A zero step would leave it pinned to an
                    // instant already in the past — see `MIN_ALLOC_REFRESH_INTERVAL`.
                    let step = allocation_refresh_interval(
                        relay.lifetime,
                        relay.allocation_refresh_interval_cap,
                    );
                    relay.refresh_alloc_timer = now.add(step);
                    Some(relay.lifetime)
                } else {
                    None
                };

                let refresh_perms_timer = if relay.refresh_perms_timer <= now {
                    relay.refresh_perms_timer = now.add(PERM_REFRESH_INTERVAL);
                    true
                } else {
                    false
                };

                (refresh_alloc_timer, refresh_perms_timer)
            } else {
                (None, false)
            };

        if let Some(lifetime) = refresh_alloc_timer {
            let _ = self.refresh_allocation(now, lifetime);
        }
        if refresh_perms_timer {
            let _ = self.refresh_permissions(now);
        }
    }

    /// Sends `p` to `peer_addr` through the relay.
    ///
    /// Uses ChannelData framing if a channel is bound for that peer, otherwise a Data indication.
    ///
    /// # Errors
    ///
    /// Fails if the allocation is gone, or if no permission exists for `peer_addr`.
    pub fn send_to(&mut self, now: Instant, p: &[u8], peer_addr: SocketAddr) -> Result<()> {
        // check if we have a permission for the destination IP addr
        let result = if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            if let Some(perm) = relay.perm_map.get_mut(&peer_addr) {
                if perm.state() != PermState::Permitted {
                    Err(Error::ErrNoPermission)
                } else {
                    Ok((relay.long_term_integrity_key.clone(), relay.nonce.clone()))
                }
            } else {
                Err(Error::ErrNoPermission)
            }
        } else {
            Err(Error::ErrConnClosed)
        };

        let (long_term_integrity_key, nonce) = result?;

        self.send(now, p, peer_addr, long_term_integrity_key, nonce)
    }

    fn send(
        &mut self,
        now: Instant,
        p: &[u8],
        peer_addr: SocketAddr,
        long_term_integrity_key: Vec<u8>,
        nonce: Nonce,
    ) -> Result<()> {
        let channel_number = {
            let (bind_st, bind_at, bind_number, bind_addr) = {
                let b = if let Some(b) = self.client.binding_mgr.find_by_addr(&peer_addr) {
                    b
                } else {
                    self.client
                        .binding_mgr
                        .create(now, peer_addr)
                        .ok_or_else(|| Error::Other("Addr not found".to_owned()))?
                };
                (b.state(), b.refreshed_at(), b.number, b.addr)
            };

            if bind_st == BindingState::Idle
                || bind_st == BindingState::Request
                || bind_st == BindingState::Failed
            {
                // block only callers with the same binding until
                // the binding transaction has been complete
                // binding state may have been changed while waiting. check again.
                if bind_st == BindingState::Idle {
                    if let Some(b) = self.client.binding_mgr.get_by_addr(&bind_addr) {
                        b.set_state(BindingState::Request);
                    }
                    self.channel_bind(
                        now,
                        self.relayed_addr,
                        bind_addr,
                        bind_number,
                        nonce,
                        long_term_integrity_key,
                        None,
                    )?;
                }

                // send data using SendIndication
                let mut msg = Message::new();
                msg.build(&[
                    Box::new(RandomTransactionId(self.client.crypto_provider.random())),
                    Box::new(MessageType::new(METHOD_SEND, CLASS_INDICATION)),
                    Box::new(proto::data::Data(p.to_vec())),
                    Box::new(proto::peeraddr::PeerAddress {
                        ip: peer_addr.ip(),
                        port: peer_addr.port(),
                    }),
                    Box::new(FINGERPRINT),
                ])?;

                // indication has no transaction (fire-and-forget)
                self.client
                    .write_to(now, &msg.raw, self.client.turn_server_addr()?);
                return Ok(());
            }

            // binding is ready
            // check if the binding needs a refresh
            if bind_st == BindingState::Ready
                && now.saturating_duration_since(bind_at) > PERM_LIFETIME
            {
                if let Some(b) = self.client.binding_mgr.get_by_addr(&bind_addr) {
                    b.set_state(BindingState::Refresh);
                }
                self.channel_bind(
                    now,
                    self.relayed_addr,
                    bind_addr,
                    bind_number,
                    nonce,
                    long_term_integrity_key,
                    None,
                )?;
            }

            bind_number
        };

        // send via ChannelData
        self.send_channel_data(now, p, channel_number)
    }

    // Close closes the connection.
    // Any blocked ReadFrom or write_to operations will be unblocked and return errors.
    /// Releases the allocation by refreshing it with a zero lifetime.
    ///
    /// # Errors
    ///
    /// Fails if the refresh request cannot be sent.
    pub fn close(&mut self, now: Instant) -> Result<()> {
        self.refresh_allocation(now, Duration::from_secs(0))
    }

    fn create_permissions(
        &mut self,
        now: Instant,
        peer_addrs: &[SocketAddr],
        peer_addr_opt: Option<SocketAddr>,
        retry: Option<StaleNonceRetry>,
    ) -> Result<TransactionId> {
        let (username, realm) = (self.client.username(), self.client.realm());
        if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            let msg = {
                let mut setters: Vec<Box<dyn Setter + '_>> = vec![
                    Box::new(RandomTransactionId(self.client.crypto_provider.random())),
                    Box::new(MessageType::new(METHOD_CREATE_PERMISSION, CLASS_REQUEST)),
                ];

                for addr in peer_addrs {
                    setters.push(Box::new(proto::peeraddr::PeerAddress {
                        ip: addr.ip(),
                        port: addr.port(),
                    }));
                }

                setters.push(Box::new(username));
                setters.push(Box::new(realm));
                setters.push(Box::new(relay.nonce.clone()));
                setters.push(Box::new(MessageIntegrity::new_raw_integrity_with_provider(
                    relay.long_term_integrity_key.clone(),
                    self.client.crypto_provider.crypto(),
                )));
                setters.push(Box::new(FINGERPRINT));

                let mut msg = Message::new();
                msg.build(&setters)?;
                msg
            };

            let retry = retry.unwrap_or_else(|| StaleNonceRetry::first(msg.transaction_id));
            let integrity_key = relay.long_term_integrity_key.clone();
            Ok(self.client.perform_transaction(
                now,
                &msg,
                self.client.turn_server_addr()?,
                TransactionType::CreatePermissionRequest(self.relayed_addr, peer_addr_opt, retry),
                Some(integrity_key),
            ))
        } else {
            Err(Error::ErrConnClosed)
        }
    }

    pub(super) fn handle_create_permission_response(
        &mut self,
        now: Instant,
        res: Message,
        peer_addr_opt: Option<SocketAddr>,
        retry: StaleNonceRetry,
    ) -> Result<()> {
        let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) else {
            return Err(Error::ErrConnClosed);
        };

        if res.typ.class != CLASS_ERROR_RESPONSE {
            if let Some(peer_addr) = peer_addr_opt
                && let Some(perm) = relay.perm_map.get_mut(&peer_addr)
            {
                perm.set_state(PermState::Permitted);
                self.client
                    .events
                    .push_back(Event::CreatePermissionResponse(retry.first_id, peer_addr));
            }
            return Ok(());
        }

        let mut code = ErrorCodeAttribute::default();
        let err = if code.get_from(&res).is_err() {
            Error::Other(format!("{}", res.typ))
        } else if code.code == CODE_STALE_NONCE {
            relay.set_nonce_from_msg(&res);
            if retry.rejections < MAX_RETRY_ATTEMPTS {
                // Send the same request again with the new nonce (RFC 8489 §9.2.5). A periodic
                // refresh covers every permission the relay holds now, as it would have.
                let peer_addrs: Vec<SocketAddr> = match peer_addr_opt {
                    Some(peer_addr) => vec![peer_addr],
                    None => relay.perm_map.keys().copied().collect(),
                };
                if !peer_addrs.is_empty() {
                    self.create_permissions(
                        now,
                        &peer_addrs,
                        peer_addr_opt,
                        Some(retry.rejected()),
                    )?;
                }
                return Ok(());
            }
            Error::ErrTryAgain
        } else {
            Error::Other(format!("{} (error {})", res.typ, code))
        };

        match peer_addr_opt {
            Some(peer_addr) => {
                relay.perm_map.remove(&peer_addr);
                self.client
                    .events
                    .push_back(Event::CreatePermissionError(retry.first_id, err));
            }
            // Nobody asked for a periodic refresh, so there is no one to report it to; but its
            // failure means the permissions lapse when their 5 minutes run out.
            None => warn!("refreshing permissions failed: {err}"),
        }
        Ok(())
    }

    pub(super) fn refresh_allocation(&mut self, now: Instant, lifetime: Duration) -> Result<()> {
        self.send_refresh(now, lifetime, None)
    }

    fn send_refresh(
        &mut self,
        now: Instant,
        lifetime: Duration,
        retry: Option<StaleNonceRetry>,
    ) -> Result<()> {
        let (username, realm) = (self.client.username(), self.client.realm());
        if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            let mut msg = Message::new();
            msg.build(&[
                Box::new(RandomTransactionId(self.client.crypto_provider.random())),
                Box::new(MessageType::new(METHOD_REFRESH, CLASS_REQUEST)),
                Box::new(proto::lifetime::Lifetime(lifetime)),
                Box::new(username),
                Box::new(realm),
                Box::new(relay.nonce.clone()),
                Box::new(MessageIntegrity::new_raw_integrity_with_provider(
                    relay.long_term_integrity_key.clone(),
                    self.client.crypto_provider.crypto(),
                )),
                Box::new(FINGERPRINT),
            ])?;

            let retry = retry.unwrap_or_else(|| StaleNonceRetry::first(msg.transaction_id));
            let integrity_key = relay.long_term_integrity_key.clone();
            let _ = self.client.perform_transaction(
                now,
                &msg,
                self.client.turn_server_addr()?,
                TransactionType::RefreshRequest(self.relayed_addr, lifetime, retry),
                Some(integrity_key),
            );

            Ok(())
        } else {
            Err(Error::ErrConnClosed)
        }
    }

    pub(super) fn handle_refresh_allocation_response(
        &mut self,
        now: Instant,
        res: Message,
        lifetime: Duration,
        retry: StaleNonceRetry,
    ) -> Result<()> {
        let mut released = false;
        let mut send_again = false;
        let result = if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            if res.typ.class == CLASS_ERROR_RESPONSE {
                let mut code = ErrorCodeAttribute::default();
                let result = code.get_from(&res);
                if result.is_err() {
                    Err(Error::Other(format!("{}", res.typ)))
                } else if code.code == CODE_STALE_NONCE {
                    relay.set_nonce_from_msg(&res);
                    // The refresh has to be sent again now (RFC 8489 §9.2.5): the next one is
                    // only due half a lifetime away, which is when the allocation expires.
                    send_again = retry.rejections < MAX_RETRY_ATTEMPTS;
                    if !send_again {
                        warn!(
                            "refresh allocation: rejected with 438 (Stale Nonce) {} times in a row",
                            retry.rejections + 1
                        );
                    }
                    Ok(())
                } else {
                    Err(Error::Other(format!("{} (error {})", res.typ, code)))
                }
            } else {
                // Getting lifetime from response
                let mut updated_lifetime = proto::lifetime::Lifetime::default();
                updated_lifetime.get_from(&res)?;

                relay.lifetime = updated_lifetime.0;
                relay.refresh_alloc_timer = now.add(allocation_refresh_interval(
                    relay.lifetime,
                    relay.allocation_refresh_interval_cap,
                ));
                debug!("updated lifetime: {} seconds", relay.lifetime.as_secs());

                // A zero lifetime is the server confirming deallocation — the reply to the
                // refresh `close()` sends. The allocation no longer exists, so neither should
                // the relay: leaving it in the map means it keeps reporting refresh deadlines
                // for something that is gone, and keeps trying to refresh it.
                released = relay.lifetime.is_zero();

                Ok(())
            }
        } else {
            Err(Error::ErrConnClosed)
        };

        if released {
            self.client.relays.remove(&self.relayed_addr);
            debug!("allocation released; relay {} dropped", self.relayed_addr);
        }
        if send_again {
            // With the lifetime the request asked for: a `close()` must stay a close.
            self.send_refresh(now, lifetime, Some(retry.rejected()))?;
        }

        result
    }

    pub(super) fn refresh_permissions(&mut self, now: Instant) -> Result<()> {
        if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            #[allow(clippy::map_clone)]
            let addrs: Vec<SocketAddr> = relay.perm_map.keys().map(|addr| *addr).collect();
            if addrs.is_empty() {
                debug!("no permission to refresh");
                return Ok(());
            }
            let _ = self.create_permissions(now, &addrs, None, None)?;
            Ok(())
        } else {
            Err(Error::ErrConnClosed)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn channel_bind(
        &mut self,
        now: Instant,
        relayed_addr: RelayedAddr,
        bind_addr: SocketAddr,
        bind_number: u16,
        nonce: Nonce,
        long_term_integrity_key: Vec<u8>,
        retry: Option<StaleNonceRetry>,
    ) -> Result<()> {
        let (msg, turn_server_addr) = {
            let setters: Vec<Box<dyn Setter + '_>> = vec![
                Box::new(RandomTransactionId(self.client.crypto_provider.random())),
                Box::new(MessageType::new(METHOD_CHANNEL_BIND, CLASS_REQUEST)),
                Box::new(proto::peeraddr::PeerAddress {
                    ip: bind_addr.ip(),
                    port: bind_addr.port(),
                }),
                Box::new(proto::channum::ChannelNumber(bind_number)),
                Box::new(self.client.username()),
                Box::new(self.client.realm()),
                Box::new(nonce),
                // Built here rather than by the caller: it borrows `crypto_provider`, and that
                // borrow must end with `setters` so the `&mut self` transaction below is free.
                Box::new(MessageIntegrity::new_raw_integrity_with_provider(
                    long_term_integrity_key.clone(),
                    self.client.crypto_provider.crypto(),
                )),
                Box::new(FINGERPRINT),
            ];

            let mut msg = Message::new();
            msg.build(&setters)?;

            (msg, self.client.turn_server_addr()?)
        };

        debug!("UDPConn.bind call PerformTransaction 1");
        let retry = retry.unwrap_or_else(|| StaleNonceRetry::first(msg.transaction_id));
        let _ = self.client.perform_transaction(
            now,
            &msg,
            turn_server_addr,
            TransactionType::ChannelBindRequest(relayed_addr, bind_addr, retry),
            Some(long_term_integrity_key),
        );

        Ok(())
    }

    pub(super) fn handle_channel_bind_response(
        &mut self,
        now: Instant,
        res: Message,
        bind_addr: SocketAddr,
        retry: StaleNonceRetry,
    ) -> Result<()> {
        if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            let result = if res.typ.class == CLASS_ERROR_RESPONSE {
                let mut code = ErrorCodeAttribute::default();
                let result = code.get_from(&res);
                if result.is_err() {
                    Err(Error::Other(format!("{}", res.typ)))
                } else if code.code == CODE_STALE_NONCE {
                    relay.set_nonce_from_msg(&res);
                    let (nonce, long_term_integrity_key) =
                        (relay.nonce.clone(), relay.long_term_integrity_key.clone());
                    return self.handle_channel_bind_stale_nonce(
                        now,
                        bind_addr,
                        nonce,
                        long_term_integrity_key,
                        retry,
                    );
                } else {
                    Err(Error::Other(format!("{} (error {})", res.typ, code)))
                }
            } else if res.typ != MessageType::new(METHOD_CHANNEL_BIND, CLASS_SUCCESS_RESPONSE) {
                Err(Error::ErrUnexpectedResponse)
            } else {
                Ok(())
            };

            if let Err(err) = result {
                if Error::ErrUnexpectedResponse != err {
                    self.client.binding_mgr.delete_by_addr(&bind_addr);
                } else if let Some(b) = self.client.binding_mgr.get_by_addr(&bind_addr) {
                    b.set_state(BindingState::Failed);
                }

                // keep going...
                warn!("bind() failed: {}", err);
            } else if let Some(b) = self.client.binding_mgr.get_by_addr(&bind_addr) {
                b.set_refreshed_at(now);
                b.set_state(BindingState::Ready);
                debug!("channel binding successful: {}", bind_addr);
            }
            Ok(())
        } else {
            Err(Error::ErrConnClosed)
        }
    }

    /// A ChannelBind rejected with 438 (Stale Nonce) is sent again with the new nonce and the
    /// same channel number.
    ///
    /// A 438 only says the nonce was stale; the server may hold the binding all the same. It
    /// does when this is a refresh of a binding that already exists, and it can when an earlier
    /// transmission of the same request got through, for example a retransmission that crossed
    /// the nonce change. Dropping the binding made the next packet to the peer bind it to a new
    /// number, which RFC 8656 §12.2 has the server refuse with 400 while the peer is bound to
    /// the old one: for the rest of that binding's life the peer could not be bound, and the
    /// server's ChannelData on the old number found no binding here.
    fn handle_channel_bind_stale_nonce(
        &mut self,
        now: Instant,
        bind_addr: SocketAddr,
        nonce: Nonce,
        long_term_integrity_key: Vec<u8>,
        retry: StaleNonceRetry,
    ) -> Result<()> {
        let Some(bind_number) = self
            .client
            .binding_mgr
            .get_by_addr(&bind_addr)
            .map(|b| b.number)
        else {
            return Ok(());
        };

        if retry.rejections < MAX_RETRY_ATTEMPTS {
            self.channel_bind(
                now,
                self.relayed_addr,
                bind_addr,
                bind_number,
                nonce,
                long_term_integrity_key,
                Some(retry.rejected()),
            )?;
        } else if let Some(b) = self.client.binding_mgr.get_by_addr(&bind_addr) {
            // Still the same number, bound again by the next packet sent to the peer.
            b.set_state(BindingState::Idle);
            warn!(
                "bind() for {bind_addr}: rejected with 438 (Stale Nonce) {} times in a row",
                retry.rejections + 1
            );
        }
        Ok(())
    }

    /// Puts a binding whose ChannelBind went unanswered back where it was before the request,
    /// with its channel number: a first bind back to `Idle`, a refresh back to `Ready`. Either
    /// way the next send binds again.
    pub(super) fn rewind_binding(&mut self, bind_addr: SocketAddr) {
        if let Some(b) = self.client.binding_mgr.get_by_addr(&bind_addr) {
            match b.state() {
                BindingState::Request => b.set_state(BindingState::Idle),
                BindingState::Refresh => b.set_state(BindingState::Ready),
                _ => {}
            }
        }
    }

    /// Reports a keep-alive Refresh that got no answer, and tries again soon rather than a full
    /// interval later.
    pub(super) fn handle_refresh_allocation_timeout(&mut self, now: Instant, id: TransactionId) {
        if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            relay.refresh_alloc_timer = relay
                .refresh_alloc_timer
                .min(now.add(REFRESH_RETRY_INTERVAL));
            self.client.events.push_back(Event::RefreshAllocationError(
                id,
                self.relayed_addr,
                Error::ErrTimeout,
            ));
        }
    }

    /// Reports a timer-driven permission refresh that got no answer, and tries again soon rather
    /// than a full interval later.
    pub(super) fn handle_refresh_permissions_timeout(&mut self, now: Instant, id: TransactionId) {
        if let Some(relay) = self.client.relays.get_mut(&self.relayed_addr) {
            relay.refresh_perms_timer = relay
                .refresh_perms_timer
                .min(now.add(REFRESH_RETRY_INTERVAL));
            self.client.events.push_back(Event::RefreshPermissionsError(
                id,
                self.relayed_addr,
                Error::ErrTimeout,
            ));
        }
    }

    fn send_channel_data(&mut self, now: Instant, data: &[u8], channel_number: u16) -> Result<()> {
        let mut ch_data = proto::chandata::ChannelData {
            data: data.to_vec(),
            number: proto::channum::ChannelNumber(channel_number),
            ..Default::default()
        };
        ch_data.encode();

        self.client
            .write_to(now, &ch_data.raw, self.client.turn_server_addr()?);

        Ok(())
    }
}
