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
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;

use super::line::Line;
use crate::places::Page;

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
    /// Which page it is, and whether it asks to watch alone (`ws::handler::page_of`).
    pub page: Page,
    pub watches: bool,
    /// The origin the ticket was given to, which the CONNECT must name too.
    pub origin: String,
}

struct Ticket {
    secret: [u8; 32],
    issued: Instant,
    claim: Claim,
    line: Arc<Line>,
}

/// The tickets given out and not yet taken, and the lines of those and of the sessions they opened:
/// a line may come before its session and again during it.
#[derive(Default)]
pub struct Tickets {
    waiting: Mutex<VecDeque<Ticket>>,
    lines: Mutex<Vec<([u8; 32], Weak<Line>)>>,
}

fn same(a: &[u8], b: &[u8]) -> bool {
    aws_lc_rs::constant_time::verify_slices_are_equal(a, b).is_ok()
}

impl Tickets {
    /// A ticket for `claim`, as the URL path segment the page connects to.
    pub fn issue(&self, claim: Claim, now: Instant) -> String {
        let secret: [u8; 32] = rand::random();
        let line = Arc::new(Line::default());
        let mut tickets = self.waiting.lock();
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
            line: line.clone(),
        });
        drop(tickets);
        let mut lines = self.lines.lock();
        lines.retain(|(_, line)| line.strong_count() > 0);
        lines.push((secret, Arc::downgrade(&line)));
        URL_SAFE_NO_PAD.encode(secret)
    }

    /// Take the ticket `text` names, if it is one given out and still good, and its session's line.
    pub fn take(&self, text: &str, now: Instant) -> Option<(Claim, Arc<Line>)> {
        let secret = URL_SAFE_NO_PAD.decode(text).ok()?;
        let mut tickets = self.waiting.lock();
        let at = tickets.iter().position(|t| same(&t.secret, &secret))?;
        let ticket = tickets.remove(at)?;
        (now.saturating_duration_since(ticket.issued) < TICKET_LIFE)
            .then_some((ticket.claim, ticket.line))
    }

    /// The line of the session that the ticket `text` names opened or may still open.
    pub fn line(&self, text: &str) -> Option<Weak<Line>> {
        let secret = URL_SAFE_NO_PAD.decode(text).ok()?;
        let lines = self.lines.lock();
        let (_, line) = lines.iter().find(|(of, _)| same(of, &secret))?;
        (line.strong_count() > 0).then(|| line.clone())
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
            page: Page::default(),
            watches: false,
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
        let taken = |text: &str| tickets.take(text, now).map(|(claim, _)| claim);
        assert_eq!(taken(&b), Some(claim("viewer")));
        assert_eq!(taken(&b), None, "spent");
        assert_eq!(taken(&a), Some(claim("controller")));
    }

    #[test]
    fn a_line_is_found_for_as_long_as_its_session_may_stand() {
        let tickets = Tickets::default();
        let now = Instant::now();
        let text = tickets.issue(claim("controller"), now);
        assert!(tickets.line(&text).is_some(), "before the session");
        let (_, held) = tickets.take(&text, now).unwrap();
        let found = tickets.line(&text).and_then(|line| line.upgrade());
        assert!(found.is_some_and(|line| Arc::ptr_eq(&line, &held)));
        drop(held);
        assert!(tickets.line(&text).is_none(), "after it");
        assert!(tickets.line("x").is_none());
        tickets.issue(claim("controller"), now);
        assert_eq!(tickets.lines.lock().len(), 1);
    }

    #[test]
    fn a_late_or_made_up_ticket_is_refused() {
        let tickets = Tickets::default();
        let now = Instant::now();
        let late = tickets.issue(claim("controller"), now);
        assert!(tickets.take(&late, now + TICKET_LIFE).is_none());
        for text in ["", "x", "not base64!", &URL_SAFE_NO_PAD.encode([0; 32])] {
            assert!(tickets.take(text, now).is_none(), "{text}");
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
        assert_eq!(tickets.waiting.lock().len(), TICKETS_MAX);
        assert!(tickets.take(&first, now).is_none());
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
