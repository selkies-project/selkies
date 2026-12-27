/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the streams and the datagrams of a session bring, back in the order its reader needs.
//!
//! A WebSocket hands everything over in the order it was sent, and the reader relies on that where
//! one message changes how the next is read. [`Order`] keeps that much of it: bulk messages in their
//! own order, each after the control messages sent before it, and control messages after the bulk
//! ones sent before them, but for those the server marked as standing alone (mark 0).

use std::collections::{HashMap, VecDeque};

use bytes::Bytes;

use crate::frame::Kind;
use crate::join::past;

/// The bytes and the messages that may wait for their turn: past it a peer never sends what they
/// wait for.
const WAITING_MAX: usize = 64 * 1024 * 1024;
const WAITING_MESSAGES: usize = 16 * 1024;

/// More waits for its turn than any stream leaves waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("more messages wait for their turn than any stream leaves waiting")]
pub struct Stuck;

/// A message whose turn it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn {
    Bulk(Bytes),
    Control(Kind, Bytes),
}

struct Control {
    kind: Kind,
    mark: u32,
    /// `None` for one handed over ahead of its turn, which it is still counted in.
    data: Option<Bytes>,
}

/// Puts messages in their order.
#[derive(Default)]
pub struct Order {
    /// The bulk and the control messages handed over.
    bulks: u32,
    controls: u32,
    bulk: HashMap<u32, (u32, Bytes)>,
    control: VecDeque<Control>,
    ready: VecDeque<Turn>,
    waiting: usize,
}

impl Order {
    /// The bulk messages handed over, which the server keeps no longer.
    pub fn taken(&self) -> u32 {
        self.bulks
    }

    /// Whether bulk message `number` was handed over or waits for its turn.
    pub fn has(&self, number: u32) -> bool {
        past(number, self.bulks) < 0 || self.bulk.contains_key(&number)
    }

    /// Take a bulk message, `controls` control messages having been sent before it.
    pub fn bulk(&mut self, number: u32, controls: u32, data: Bytes) -> Result<(), Stuck> {
        if self.has(number) {
            return Ok(());
        }
        self.waiting += data.len();
        self.bulk.insert(number, (controls, data));
        self.settle()
    }

    /// Take a control message, `mark` bulk messages having been sent before it.
    pub fn control(&mut self, kind: Kind, mark: u32, data: Bytes) -> Result<(), Stuck> {
        let data = if mark == 0 {
            self.ready.push_back(Turn::Control(kind, data));
            None
        } else {
            self.waiting += data.len();
            Some(data)
        };
        self.control.push_back(Control { kind, mark, data });
        self.settle()
    }

    /// Hand over every control message still waiting: no more bulk will come.
    pub fn flush(&mut self) {
        for Control { kind, data, .. } in self.control.drain(..) {
            self.ready
                .extend(data.map(|data| Turn::Control(kind, data)));
        }
    }

    /// The next message whose turn has come.
    pub fn turn(&mut self) -> Option<Turn> {
        self.ready.pop_front()
    }

    fn settle(&mut self) -> Result<(), Stuck> {
        loop {
            let first = self.control.front();
            if first.is_some_and(|c| c.data.is_none() || past(self.bulks, c.mark) >= 0)
                && let Some(Control { kind, data, .. }) = self.control.pop_front()
            {
                if matches!(kind, Kind::Text | Kind::Binary) {
                    self.controls = self.controls.wrapping_add(1);
                }
                if let Some(data) = data {
                    self.waiting -= data.len();
                    self.ready.push_back(Turn::Control(kind, data));
                }
                continue;
            }
            let next = self.bulk.get(&self.bulks);
            if next.is_some_and(|(controls, _)| past(self.controls, *controls) >= 0)
                && let Some((_, data)) = self.bulk.remove(&self.bulks)
            {
                self.bulks = self.bulks.wrapping_add(1);
                self.waiting -= data.len();
                self.ready.push_back(Turn::Bulk(data));
                continue;
            }
            break;
        }
        let messages = self.control.len() + self.bulk.len();
        if self.waiting > WAITING_MAX || messages > WAITING_MESSAGES {
            return Err(Stuck);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turns(order: &mut Order) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(turn) = order.turn() {
            let (Turn::Bulk(data) | Turn::Control(_, data)) = turn;
            out.push(String::from_utf8_lossy(&data).into_owned());
        }
        out
    }

    #[test]
    fn each_message_waits_for_what_was_sent_before_it() {
        let mut order = Order::default();
        // Sent: c0, b0, c1 (after b0), b1 (after c1), c2 (alone), c3 (after b1).
        order.bulk(1, 2, "b1".into()).unwrap();
        order.control(Kind::Text, 0, "c0".into()).unwrap();
        order.control(Kind::Text, 1, "c1".into()).unwrap();
        order.control(Kind::Text, 0, "c2".into()).unwrap();
        order.control(Kind::Text, 2, "c3".into()).unwrap();
        assert_eq!(turns(&mut order), ["c0", "c2"], "one stands alone");
        order.bulk(0, 1, "b0".into()).unwrap();
        assert_eq!(turns(&mut order), ["b0", "c1", "b1", "c3"]);
        assert_eq!(order.taken(), 2);
        order.bulk(0, 0, "twice".into()).unwrap();
        assert_eq!(turns(&mut order), [""; 0]);
    }

    #[test]
    fn a_ping_waits_and_is_not_counted() {
        let mut order = Order::default();
        order.control(Kind::Ping, 1, "ping".into()).unwrap();
        order.bulk(0, 0, "b0".into()).unwrap();
        order.bulk(1, 1, "b1".into()).unwrap();
        assert_eq!(turns(&mut order), ["b0", "ping"]);
        order.control(Kind::Text, 1, "c0".into()).unwrap();
        assert_eq!(turns(&mut order), ["c0", "b1"]);
    }

    #[test]
    fn a_close_leaves_nothing_waiting() {
        let mut order = Order::default();
        order.control(Kind::Text, 3, "c0".into()).unwrap();
        order.flush();
        assert_eq!(turns(&mut order), ["c0"]);
    }

    #[test]
    fn a_peer_that_never_sends_what_is_waited_for_is_refused() {
        let mut order = Order::default();
        let mut last = Ok(());
        for _ in 0..=WAITING_MESSAGES {
            last = order.control(Kind::Text, 9, Bytes::new());
        }
        assert_eq!(last, Err(Stuck));
        let mut order = Order::default();
        let long = Bytes::from(vec![0; WAITING_MAX / 2]);
        order.bulk(1, 0, long.clone()).unwrap();
        order.bulk(2, 0, long.clone()).unwrap();
        assert_eq!(order.bulk(3, 0, long), Err(Stuck));
    }
}
