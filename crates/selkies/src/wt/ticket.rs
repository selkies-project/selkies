/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The tickets a page opens a WebTransport session with.
//!
//! A CONNECT request carries none of what the HTTP gate reads: browsers send no cookies and no
//! credentials with it, and a session token never goes into a URL. So the page asks the gate on
//! its own origin first, and the answer holds a ticket that stands for what the gate found. It is
//! random, taken once, and short-lived, so one that leaks through a log is worth nothing.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;

/// How long a page has from the answer to the CONNECT.
pub const TICKET_LIFE: Duration = Duration::from_secs(10);
/// The tickets kept at once; past it the oldest of the page asking goes, else the oldest of whoever
/// has the most, so one who only asks spends no other page's.
const TICKETS_MAX: usize = 256;

/// Who the gate found a page to be, as a WebSocket handshake would have been
/// (`ws::handler::Handshake`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    /// The session token of secure mode, empty elsewhere.
    pub token: String,
    pub role: String,
    pub slot: Option<String>,
    /// The origin the ticket was given to, which the CONNECT must name too.
    pub origin: String,
}

struct Ticket {
    secret: [u8; 32],
    issued: Instant,
    claim: Claim,
}

/// The tickets given out and not yet taken.
#[derive(Default)]
pub struct Tickets(Mutex<VecDeque<Ticket>>);

impl Tickets {
    /// A ticket for `claim`, as the URL path segment the page connects to.
    pub fn issue(&self, claim: Claim, now: Instant) -> String {
        let secret: [u8; 32] = rand::random();
        let mut tickets = self.0.lock();
        tickets.retain(|t| now.saturating_duration_since(t.issued) < TICKET_LIFE);
        if tickets.len() >= TICKETS_MAX {
            let of =
                |t: &Ticket, who: &Claim| t.claim.token == who.token && t.claim.role == who.role;
            let count = |who: &Claim| tickets.iter().filter(|t| of(t, who)).count();
            let most = tickets
                .iter()
                .map(|t| &t.claim)
                .max_by_key(|who| count(who));
            let who = if count(&claim) > 0 {
                Some(&claim)
            } else {
                most
            };
            let oldest = who.and_then(|who| tickets.iter().position(|t| of(t, who)));
            tickets.remove(oldest.unwrap_or(0));
        }
        tickets.push_back(Ticket {
            secret,
            issued: now,
            claim,
        });
        URL_SAFE_NO_PAD.encode(secret)
    }

    /// Take the ticket `text` names, if it is one given out and still good.
    pub fn take(&self, text: &str, now: Instant) -> Option<Claim> {
        let secret = URL_SAFE_NO_PAD.decode(text).ok()?;
        let mut tickets = self.0.lock();
        let at = tickets.iter().position(|t| {
            aws_lc_rs::constant_time::verify_slices_are_equal(&t.secret, &secret).is_ok()
        })?;
        let ticket = tickets.remove(at)?;
        (now.saturating_duration_since(ticket.issued) < TICKET_LIFE).then_some(ticket.claim)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(role: &str) -> Claim {
        Claim {
            token: String::new(),
            role: role.into(),
            slot: None,
            origin: "https://desk.example".into(),
        }
    }

    #[test]
    fn a_ticket_is_taken_once_and_stands_for_its_claim() {
        let tickets = Tickets::default();
        let now = Instant::now();
        let (a, b) = (
            tickets.issue(claim("controller"), now),
            tickets.issue(claim("viewer"), now),
        );
        assert_ne!(a, b);
        assert_eq!(tickets.take(&b, now), Some(claim("viewer")));
        assert_eq!(tickets.take(&b, now), None, "spent");
        assert_eq!(tickets.take(&a, now), Some(claim("controller")));
    }

    #[test]
    fn a_late_or_made_up_ticket_is_refused() {
        let tickets = Tickets::default();
        let now = Instant::now();
        let late = tickets.issue(claim("controller"), now);
        assert_eq!(tickets.take(&late, now + TICKET_LIFE), None);
        for text in ["", "x", "not base64!", &URL_SAFE_NO_PAD.encode([0; 32])] {
            assert_eq!(tickets.take(text, now), None, "{text}");
        }
    }

    #[test]
    fn a_client_that_only_asks_costs_the_oldest_tickets() {
        let tickets = Tickets::default();
        let now = Instant::now();
        let other = tickets.issue(claim("controller"), now);
        let first = tickets.issue(claim("viewer"), now);
        let rest: Vec<_> = (0..TICKETS_MAX)
            .map(|_| tickets.issue(claim("viewer"), now))
            .collect();
        assert_eq!(tickets.0.lock().len(), TICKETS_MAX);
        assert_eq!(tickets.take(&first, now), None);
        assert!(tickets.take(&rest[TICKETS_MAX - 1], now).is_some());
        let third = Claim {
            token: "third".into(),
            ..claim("viewer")
        };
        let third = tickets.issue(third, now);
        let last = tickets.issue(claim("viewer"), now);
        for ticket in [&other, &third, &last] {
            assert!(tickets.take(ticket, now).is_some(), "the one who asks pays");
        }
    }
}
