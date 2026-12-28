/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The connections that are short of a session yet, whose peers nobody knows: how many there may be,
//! and how many of one address.
//!
//! An address has a share of the places, so that one peer does not keep every other page off. The
//! share is a quarter, for the pages of a household or an office that come from one address: each
//! needs its place for a few round trips alone. Of IPv6 a whole /64 counts as one, which is what a
//! single host may have.
//!
//! The sender of a first datagram can be forged. So past a few places a peer proves its address (a
//! QUIC Retry) before it is given one, past fewer where they are of its own address: nobody fills
//! the share of another.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use parking_lot::Mutex;

/// The places there are, and those one address may have.
const PLACES: usize = 128;
pub(super) const PLACES_OF_ONE: usize = PLACES / 4;
/// From this many taken on a peer proves its address, and from this many of its own.
const UNPROVEN: usize = 32;
pub(super) const UNPROVEN_OF_ONE: usize = 8;

/// The places taken, by address.
#[derive(Default)]
pub(super) struct Handshakes(Mutex<HashMap<IpAddr, usize>>);

/// What a new connection is answered.
pub(super) enum Answer {
    Place(Place),
    /// Its peer is to prove its address first.
    Prove,
    Full,
}

/// A connection's place, given back as this drops.
pub(super) struct Place {
    of: Arc<Handshakes>,
    who: IpAddr,
}

/// What counts as one address.
fn one(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() >> 64 << 64).into(),
        four => four,
    }
}

impl Handshakes {
    /// A place for a connection from `ip`, which is `proven` where the peer answers from there.
    pub(super) fn ask(self: &Arc<Self>, ip: IpAddr, proven: bool) -> Answer {
        let who = one(ip);
        let mut taken = self.0.lock();
        let all: usize = taken.values().sum();
        let own = taken.get(&who).copied().unwrap_or(0);
        if !proven && (all >= UNPROVEN || own >= UNPROVEN_OF_ONE) {
            return Answer::Prove;
        }
        if all >= PLACES || own >= PLACES_OF_ONE {
            return Answer::Full;
        }
        taken.insert(who, own + 1);
        let of = self.clone();
        Answer::Place(Place { of, who })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut taken = self.of.0.lock();
        if let Some(own) = taken.get_mut(&self.who) {
            *own -= 1;
            if *own == 0 {
                taken.remove(&self.who);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Take places for `ip` until there is none: those taken, and whether a proof was asked for.
    fn fill(handshakes: &Arc<Handshakes>, ip: &str, proven: bool) -> (Vec<Place>, bool) {
        let mut places = Vec::new();
        loop {
            match handshakes.ask(ip.parse().unwrap(), proven) {
                Answer::Place(place) => places.push(place),
                Answer::Prove => return (places, true),
                Answer::Full => return (places, false),
            }
        }
    }

    #[test]
    fn one_address_leaves_places_for_the_others_and_gives_its_own_back() {
        let handshakes = Arc::new(Handshakes::default());
        let (first, _) = fill(&handshakes, "192.0.2.1", true);
        assert_eq!(first.len(), PLACES_OF_ONE);
        let (mapped, _) = fill(&handshakes, "::ffff:192.0.2.1", true);
        assert!(mapped.is_empty(), "the same address");
        let (second, _) = fill(&handshakes, "2001:db8:0:1::1", true);
        assert_eq!(second.len(), PLACES_OF_ONE);
        let (beside, _) = fill(&handshakes, "2001:db8:0:1:ffff::2", true);
        assert!(beside.is_empty(), "the same /64");
        let (third, _) = fill(&handshakes, "2001:db8:0:2::1", true);
        let (fourth, _) = fill(&handshakes, "192.0.2.2", true);
        assert_eq!(third.len() + fourth.len(), 2 * PLACES_OF_ONE);
        let (fifth, _) = fill(&handshakes, "192.0.2.3", true);
        assert!(fifth.is_empty(), "every place is taken");
        drop(first);
        assert_eq!(fill(&handshakes, "192.0.2.1", true).0.len(), PLACES_OF_ONE);
        drop((second, third, fourth));
        assert!(
            handshakes.0.lock().is_empty(),
            "nothing is kept of who left"
        );
    }

    #[test]
    fn nobody_fills_the_share_of_an_address_that_is_not_theirs() {
        let handshakes = Arc::new(Handshakes::default());
        let (forged, prove) = fill(&handshakes, "192.0.2.1", false);
        assert_eq!((forged.len(), prove), (UNPROVEN_OF_ONE, true));
        let (own, _) = fill(&handshakes, "192.0.2.1", true);
        assert_eq!(own.len(), PLACES_OF_ONE - UNPROVEN_OF_ONE);
        let (other, prove) = fill(&handshakes, "192.0.2.2", false);
        assert!(other.is_empty() && prove, "enough are taken in all");
    }
}
